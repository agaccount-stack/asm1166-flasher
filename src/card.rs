//! Opens a real card. Linux only.

use crate::{
    backup::name_part,
    commands::Target,
    error::Error,
    mmio::linux::MappedMmio,
    pci::{self, PciDevice, SPI_WINDOW_END},
    session::Session,
    spi_ctrl::{Clock, Timeouts},
};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Instant,
};

/// Microseconds, as in ASMedia's updater.
const TIMEOUTS: Timeouts = Timeouts {
    grant: 3_000_000,
    idle: 1_000_000,
};

pub struct MonotonicClock(Instant);

impl Clock for MonotonicClock {
    fn now_ticks(&self) -> u64 {
        self.0.elapsed().as_micros() as u64
    }
    fn yield_now(&mut self) {
        std::thread::yield_now();
    }
}

/// One card, reserved and mapped. The fields drop in this order: the session gives the bus
/// back and unmaps, then the drives and the lock go.
pub struct Card {
    session: Session<MappedMmio, MonotonicClock>,
    /// Open exclusively, so that nothing can mount them meanwhile.
    drives: Vec<(PathBuf, File)>,
    _lock: File,
    device: PciDevice,
}

impl Card {
    pub fn open(requested: Option<&str>) -> Result<Self, Error> {
        // SAFETY: no arguments, cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            return Err(Error::refused(
                "this command needs root. Run it again with sudo",
            ));
        }
        let devices = pci::discover(Path::new(pci::DEVICES))?;
        let device = pci::select(&devices, requested)?;
        device.check_ready()?;
        let lock = lock(&device.bdf)?;
        let drives = reserve_drives(&device.bdf)?;
        let mmio = MappedMmio::map(&device.path.join("resource0"), SPI_WINDOW_END as usize)
            .map_err(mapping_error)?;
        Ok(Self {
            session: Session::new(mmio, MonotonicClock(Instant::now()), TIMEOUTS),
            drives,
            _lock: lock,
            device,
        })
    }

    pub fn device(&self) -> &PciDevice {
        &self.device
    }
}

impl Target for Card {
    type Io = MappedMmio;
    type Clock = MonotonicClock;

    fn session(&mut self) -> &mut Session<MappedMmio, MonotonicClock> {
        &mut self.session
    }

    fn check_ready(&self) -> Result<(), Error> {
        self.device.check_ready()?;
        let reserved = self.drives.iter().map(|(path, _)| path);
        if !drives_on(&self.device.bdf)?.iter().eq(reserved.clone()) {
            return Err(Error::refused(
                "a drive on the card was added or removed since the command started",
            ));
        }
        let used = in_running_array(reserved)?;
        if !used.is_empty() {
            return Err(Error::refused(format!(
                "an array was started since the command started:\n{}",
                used.join("\n")
            )));
        }
        Ok(())
    }
}

/// One process per card. The kernel releases the lock when the process ends.
fn lock(bdf: &str) -> Result<File, Error> {
    let path = format!("/run/asm1166-flasher-{}.lock", name_part(bdf));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| Error::failed(format!("cannot open {path}: {error}")))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::refused(format!(
            "another asm1166-flasher is working on the card {bdf}"
        ))),
        Err(TryLockError::Error(error)) => {
            Err(Error::failed(format!("cannot lock {path}: {error}")))
        }
    }
}

/// The device files of all drives on the card, in a fixed order.
fn drives_on(bdf: &str) -> Result<Vec<PathBuf>, Error> {
    let failed = |error: io::Error| Error::failed(format!("cannot read /sys/block: {error}"));
    let mut drives = vec![];
    for entry in fs::read_dir("/sys/block").map_err(failed)? {
        let entry = entry.map_err(failed)?;
        // Resolves to a path like /sys/devices/pci0000:00/.../0000:01:00.0/ata1/.../block/sda.
        let place = match fs::canonicalize(entry.path()) {
            Ok(place) => place,
            // The device went away meanwhile.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(failed(error)),
        };
        if place.iter().any(|part| part == bdf) {
            let name = entry.file_name().to_string_lossy().replace('!', "/");
            drives.push(Path::new("/dev").join(name));
        }
    }
    drives.sort();
    Ok(drives)
}

/// The drives of these that belong to a running Unraid array, one line for each.
fn in_running_array<'a>(drives: impl Iterator<Item = &'a PathBuf>) -> Result<Vec<String>, Error> {
    let mdstat = match fs::read_to_string("/proc/mdstat") {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(Error::failed(format!("cannot read /proc/mdstat: {error}")));
        }
    };
    let is_member = |path: &&PathBuf| {
        path.strip_prefix("/dev")
            .is_ok_and(|name| pci::in_unraid_array(&mdstat, &name.to_string_lossy()))
    };
    let line = |path: &PathBuf| format!("  - {} belongs to the running array", path.display());
    Ok(drives.filter(is_member).map(line).collect())
}

/// Open every drive on the card exclusively. On a block device `O_EXCL` fails if the drive
/// or one of its partitions is mounted or belongs to ZFS, RAID, LVM or swap, and as long as
/// it is open, those cannot take the drive. Unraid's array driver neither sets nor respects
/// this, so its own list is read too, and once more before the write.
fn reserve_drives(bdf: &str) -> Result<Vec<(PathBuf, File)>, Error> {
    let drives = drives_on(bdf)?;
    let mut reserved = vec![];
    let mut problems = in_running_array(drives.iter())?;
    for path in drives {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EXCL | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path);
        match opened {
            Ok(file) => reserved.push((path, file)),
            Err(error) if error.raw_os_error() == Some(libc::EBUSY) => {
                problems.push(format!("  - {} is in use", path.display()));
            }
            Err(error) => problems.push(format!("  - {}: {error}", path.display())),
        }
    }
    if problems.is_empty() {
        return Ok(reserved);
    }
    Err(Error::refused(format!(
        "not all drives on the card {bdf} are free:\n{}\nA drive is in use if it is mounted, or if it belongs to a ZFS pool, a RAID, an Unraid array, LVM or swap.\nUnmount it, export the pool or stop the array, then try again",
        problems.join("\n")
    )))
}

fn mapping_error(error: io::Error) -> Error {
    let hint = match error.raw_os_error() {
        Some(libc::EPERM | libc::EACCES) => {
            ". If Secure Boot is switched on in the BIOS, Linux blocks this access also for root. Switch Secure Boot off for the time of the update"
        }
        Some(libc::EINVAL) => {
            ".\nSome Linux kernels, such as those of Debian, Arch and Fedora, block this access while the driver uses the card.\nThe simplest way is to start the PC from a USB stick with a live system of Linux Mint or Ubuntu and to run this tool there.\nOr start your Linux with the kernel option iomem=relaxed for the time of the update"
        }
        _ => "",
    };
    Error::refused(format!(
        "Linux did not give access to the memory of the card: {error}{hint}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_mapping_is_explained() {
        for (code, hint) in [
            (libc::EINVAL, "live system of Linux Mint or Ubuntu"),
            (libc::EINVAL, "iomem=relaxed"),
            (libc::EPERM, "Secure Boot"),
        ] {
            let text = mapping_error(io::Error::from_raw_os_error(code)).to_string();
            assert!(text.contains(hint), "{text}");
        }
        let other = mapping_error(io::Error::from_raw_os_error(libc::ENOENT)).to_string();
        assert!(!other.contains("Secure Boot") && !other.contains("iomem"));
    }
}
