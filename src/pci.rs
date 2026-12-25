//! Finds the cards through sysfs and checks whether one may be used. Never touches the
//! card's memory.

use crate::{error::Error, image::version_text};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const DEVICES: &str = "/sys/bus/pci/devices";
const VENDOR: &str = "0x1b21";
const DEVICE: &str = "0x1166";
/// The command register in PCI configuration space, and the bit that lets the card answer
/// to accesses to its memory.
const COMMAND_OFFSET: usize = 0x04;
const MEMORY_ON: u8 = 0x02;
/// Where the running firmware puts its version in PCI configuration space.
const VERSION_OFFSET: usize = 0xf0;
/// The version of the program that is built into the chip.
pub const BUILT_IN: [u8; 6] = [0x19, 0x06, 0x06, 0xff, 0xf0, 0x00];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciDevice {
    /// PCI address, for example `0000:01:00.0`.
    pub bdf: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PciBar {
    start: u64,
    end: u64,
    flags: u64,
}

/// The part of BAR0 that is mapped. The registers for the flash chip end here.
pub const SPI_WINDOW_END: u64 = 0x1b08;

// Linux resource flags, include/linux/ioport.h.
const IORESOURCE_IO: u64 = 0x100;
const IORESOURCE_MEM: u64 = 0x200;
const IORESOURCE_DISABLED: u64 = 0x1000_0000;
const IORESOURCE_UNSET: u64 = 0x2000_0000;

impl PciBar {
    /// Page-aligned memory that the kernel has assigned and not disabled, and that is long
    /// enough.
    fn is_usable(&self) -> bool {
        let kind = IORESOURCE_IO | IORESOURCE_MEM | IORESOURCE_DISABLED | IORESOURCE_UNSET;
        let size = self
            .end
            .checked_sub(self.start)
            .and_then(|size| size.checked_add(1));
        self.flags & kind == IORESOURCE_MEM
            && self.start != 0
            && self.start.is_multiple_of(4096)
            && size.is_some_and(|size| size >= SPI_WINDOW_END)
    }
}

impl PciDevice {
    fn text(&self, file: &str) -> Option<String> {
        read_trimmed(&self.path.join(file))
    }

    pub fn driver(&self) -> Option<String> {
        let text = self.text("uevent")?;
        let name = text.lines().find_map(|line| line.strip_prefix("DRIVER="))?;
        Some(name.to_owned())
    }

    /// The version of the firmware that the card runs. Linux shows these bytes only to root.
    pub fn running_version(&self) -> Option<[u8; 6]> {
        let config = fs::read(self.path.join("config")).ok()?;
        let bytes = config.get(VERSION_OFFSET..VERSION_OFFSET + 6)?;
        let version: [u8; 6] = bytes.try_into().unwrap();
        (version != [0xff; 6] && version != [0; 6]).then_some(version)
    }

    /// Everything about the PC's side of the card that must be right before its memory is
    /// touched. Reads the current state each time.
    pub fn check_ready(&self) -> Result<(), Error> {
        let bdf = &self.bdf;
        let driver = self.driver();
        match driver.as_deref() {
            // A card whose firmware hangs can be left without a driver. It needs repair most.
            Some("ahci") | None => {}
            Some("vfio-pci") => {
                return Err(Error::refused(format!(
                    "the card {bdf} is reserved for a virtual machine (driver vfio-pci). Stop the VM and give the card back to this PC, so that it uses the driver ahci again. Or run this tool inside the VM"
                )));
            }
            Some(other) => {
                return Err(Error::refused(format!(
                    "the card {bdf} uses the driver {other}. This tool only works with the driver ahci"
                )));
            }
        }
        let control = self.text("power/control");
        let status = self.text("power/runtime_status");
        let is = |value: &Option<String>, wanted| value.as_deref().is_none_or(|v| v == wanted);
        if !is(&control, "on") || !is(&status, "active") {
            return Err(Error::refused(format!(
                "Linux may switch the card {bdf} off to save power (power/control is \"{}\", power/runtime_status is \"{}\"). Keep it on with this command, then try again:\n  echo on | sudo tee {DEVICES}/{bdf}/power/control",
                control.as_deref().unwrap_or("unknown"),
                status.as_deref().unwrap_or("unknown"),
            )));
        }
        if driver.is_none() && !self.memory_is_on() {
            return Err(Error::refused(format!(
                "the card {bdf} has no driver, and access to its memory is switched off. Switch it on with this command, then try again:\n  echo 1 | sudo tee {DEVICES}/{bdf}/enable"
            )));
        }
        // The controller for the flash chip sits in BAR0. Never fall back to another BAR: the
        // other memory BAR of this chip holds the registers for the drives.
        if !self.bar0().is_some_and(|bar| bar.is_usable()) {
            return Err(Error::refused(format!(
                "the PC has not assigned the memory range of the card {bdf} that leads to its flash chip (BAR0)"
            )));
        }
        Ok(())
    }

    fn memory_is_on(&self) -> bool {
        let config = fs::read(self.path.join("config")).unwrap_or_default();
        config
            .get(COMMAND_OFFSET)
            .is_some_and(|command| command & MEMORY_ON != 0)
    }

    fn bar0(&self) -> Option<PciBar> {
        let text = self.text("resource")?;
        let mut fields = text
            .lines()
            .next()?
            .split_whitespace()
            .map(|field| u64::from_str_radix(field.trim_start_matches("0x"), 16).ok());
        let bar = PciBar {
            start: fields.next()??,
            end: fields.next()??,
            flags: fields.next()??,
        };
        fields.next().is_none().then_some(bar)
    }

    /// What `list` prints.
    pub fn describe(&self) -> String {
        let known = |file: &str| self.text(file).unwrap_or_else(|| "unknown".into());
        let id = |file: &str| known(file).trim_start_matches("0x").to_owned();
        let version = self.running_version();
        let shown = fs::read(self.path.join("config")).map_or(0, |config| config.len());
        let no_version = if shown < VERSION_OFFSET + 6 {
            "unknown. Run this command as root to see it"
        } else {
            "unknown. The card does not show a version"
        };
        let mut text = format!(
            "ASM1166 card at {}\n  Running firmware: {}\n  Subsystem ID:     {}:{}\n  Driver:           {}\n  PCIe link:        {}, {} lanes\n",
            self.bdf,
            version.map_or(no_version.into(), version_text),
            id("subsystem_vendor"),
            id("subsystem_device"),
            self.driver().as_deref().unwrap_or("none"),
            known("current_link_speed").trim_end_matches(" PCIe"),
            known("current_link_width"),
        );
        if version == Some(BUILT_IN) {
            text.push_str(
                "  Note: this version is the program that is built into the chip. The chip found no\n  firmware in its flash that it accepts. See \"If something goes wrong\" in the README.\n",
            );
        }
        text
    }
}

/// All ASM1166 cards, in the order of their addresses.
pub fn discover(root: &Path) -> Result<Vec<PciDevice>, Error> {
    let failed =
        |error: io::Error| Error::failed(format!("cannot read {}: {error}", root.display()));
    let mut devices = vec![];
    for entry in fs::read_dir(root).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let path = entry.path();
        let is = |file: &str, wanted: &str| {
            read_trimmed(&path.join(file)).is_some_and(|id| id.eq_ignore_ascii_case(wanted))
        };
        if is("vendor", VENDOR) && is("device", DEVICE) {
            devices.push(PciDevice {
                bdf: entry.file_name().to_string_lossy().into_owned(),
                path,
            });
        }
    }
    devices.sort_by(|left, right| left.bdf.cmp(&right.bdf));
    Ok(devices)
}

/// `01:00.0`, as `lspci` prints it, becomes `0000:01:00.0`.
fn full_address(address: &str) -> String {
    let address = address.trim().to_ascii_lowercase();
    if address.matches(':').count() == 1 {
        format!("0000:{address}")
    } else {
        address
    }
}

/// Select exactly one card. Never pick one of several silently.
pub fn select(devices: &[PciDevice], requested: Option<&str>) -> Result<PciDevice, Error> {
    let addresses = || {
        let all: Vec<_> = devices.iter().map(|device| device.bdf.as_str()).collect();
        all.join(", ")
    };
    if devices.is_empty() {
        return Err(Error::refused("there is no ASM1166 card in this PC"));
    }
    if let Some(address) = requested {
        let wanted = full_address(address);
        let found = devices.iter().find(|device| device.bdf == wanted);
        return found.cloned().ok_or_else(|| {
            Error::refused(format!(
                "there is no ASM1166 card at {address}. Found: {}",
                addresses()
            ))
        });
    }
    match devices {
        [device] => Ok(device.clone()),
        _ => Err(Error::refused(format!(
            "there are {} ASM1166 cards in this PC: {}. Choose one with --device",
            devices.len(),
            addresses()
        ))),
    }
}

/// Whether Unraid's array uses this drive, for example `sdb`. Its driver does not reserve
/// its drives, so opening them exclusively does not show it. `mdstat` is the text of
/// `/proc/mdstat`, which on Unraid has lines like `mdState=STARTED` and `rdevName.1=sdb`,
/// sometimes with the number of a partition.
pub fn in_unraid_array(mdstat: &str, drive: &str) -> bool {
    let is_member = |line: &str| {
        let member = line.strip_prefix("rdevName.").and_then(|rest| {
            let (_, name) = rest.split_once('=')?;
            name.trim().strip_prefix(drive)
        });
        // `sdb1`, but `nvme0n1p1`: a name that ends with a digit needs the `p`.
        let number = match member {
            None => return false,
            Some("") => return true,
            Some(rest) if drive.ends_with(|c: char| c.is_ascii_digit()) => rest.strip_prefix('p'),
            Some(rest) => Some(rest),
        };
        number.is_some_and(|n| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()))
    };
    mdstat.lines().any(|line| line.trim() == "mdState=STARTED") && mdstat.lines().any(is_member)
}

fn read_trimmed(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    Some(text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::tests::Folder;

    const GOOD_BAR: &str = "0x00000000f7200000 0x00000000f7201fff 0x0000000000040200";

    /// A folder like the one Linux shows for a card, ready to be used.
    fn card(root: &Folder, name: &str) -> PciDevice {
        let path = root.0.join(name);
        fs::create_dir_all(path.join("power")).unwrap();
        let config = [
            &[0, 0, 0, 0, 0x06][..],
            &[0; 0xeb],
            &[0x22, 0x11, 0x18, 0, 0, 0, 1, 0],
            &[0; 8],
        ]
        .concat();
        fs::write(path.join("config"), config).unwrap();
        for (file, text) in [
            ("vendor", "0x1b21\n"),
            ("device", "0x1166\n"),
            ("subsystem_vendor", "0x1b21\n"),
            ("subsystem_device", "0x2116\n"),
            ("uevent", "DRIVER=ahci\nPCI_CLASS=10601\n"),
            ("current_link_speed", "8.0 GT/s PCIe\n"),
            ("current_link_width", "2\n"),
            ("power/control", "on\n"),
            ("power/runtime_status", "active\n"),
        ] {
            fs::write(path.join(file), text).unwrap();
        }
        fs::write(path.join("resource"), format!("{GOOD_BAR}\n0x0 0x0 0x0\n")).unwrap();
        PciDevice {
            bdf: name.into(),
            path,
        }
    }

    #[track_caller]
    fn refused(device: &PciDevice, reason: &str) {
        match device.check_ready() {
            Err(Error::Refused(text)) => assert!(text.contains(reason), "{text}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_the_exact_chip_is_found() {
        let root = Folder::new();
        // `:` is not allowed in Windows file names.
        card(&root, "card-b");
        card(&root, "card-a");
        let other = card(&root, "other");
        fs::write(other.path.join("device"), "0x1164\n").unwrap();
        fs::create_dir(root.0.join("empty")).unwrap();
        let found = discover(&root.0).unwrap();
        let names: Vec<_> = found.iter().map(|device| device.bdf.as_str()).collect();
        assert_eq!(names, ["card-a", "card-b"]);
        assert!(discover(&root.0.join("missing")).is_err());
    }

    #[test]
    fn one_of_several_cards_is_never_picked_silently() {
        let at = |bdf: &str| PciDevice {
            bdf: bdf.into(),
            path: PathBuf::new(),
        };
        let two = [at("0000:01:00.0"), at("0000:0a:00.0")];
        let error = select(&two, None).unwrap_err().to_string();
        assert!(error.contains("0000:01:00.0, 0000:0a:00.0"), "{error}");
        for name in ["0000:0a:00.0", "0a:00.0", "0A:00.0"] {
            assert_eq!(select(&two, Some(name)).unwrap(), two[1]);
        }
        assert_eq!(select(&two[..1], None).unwrap(), two[0]);
        for name in ["02:00.0", "0a:00", "", "0001:0a:00.0"] {
            assert!(select(&two, Some(name)).is_err(), "{name}");
            assert!(select(&two[..1], Some(name)).is_err(), "{name}");
        }
        assert!(select(&[], None).is_err());
    }

    #[test]
    fn a_card_with_another_driver_than_ahci_is_refused() {
        let root = Folder::new();
        let device = card(&root, "card");
        device.check_ready().unwrap();
        for (uevent, reason) in [
            ("DRIVER=vfio-pci\n", "virtual machine"),
            ("DRIVER=other\n", "uses the driver other"),
        ] {
            fs::write(device.path.join("uevent"), uevent).unwrap();
            refused(&device, reason);
        }
    }

    #[test]
    fn a_card_without_a_driver_is_ready_if_its_memory_is_switched_on() {
        let root = Folder::new();
        let device = card(&root, "card");
        fs::write(device.path.join("uevent"), "PCI_CLASS=10601\n").unwrap();
        device.check_ready().unwrap();
        // Bit 0 is for I/O ports, bit 2 lets the card use the memory of the PC.
        for config in [&[0, 0, 0, 0, 0x05, 0][..], &[0; 64], &[0; 4], &[]] {
            fs::write(device.path.join("config"), config).unwrap();
            refused(
                &device,
                "echo 1 | sudo tee /sys/bus/pci/devices/card/enable",
            );
        }
        fs::write(device.path.join("config"), [0, 0, 0, 0, 0x02]).unwrap();
        device.check_ready().unwrap();
        // All other rules hold as well.
        fs::write(device.path.join("power/control"), "auto\n").unwrap();
        refused(&device, "power/control");
        fs::write(device.path.join("power/control"), "on\n").unwrap();
        fs::write(device.path.join("resource"), "0x0 0x0 0x0\n").unwrap();
        refused(&device, "BAR0");
    }

    #[test]
    fn a_running_unraid_array_is_noticed() {
        let text = |state: &str| {
            format!(
                "sbName=/boot/config/super.dat\nmdVersion=2.9.35\nmdState={state}\nmdNumDisks=5\n\
                 diskName.1=md1p1\nrdevStatus.0=DISK_OK\nrdevName.0=sdc\nrdevName.1=sdaa1\n\
                 rdevName.2=\nrdevName.3=nvme0n1p1\nrdevName.10=nvme1n1\n"
            )
        };
        for (drive, used) in [
            ("sdc", true),
            ("sdaa", true),
            ("nvme0n1", true),
            ("nvme1n1", true),
            ("sda", false),
            ("sdb", false),
            ("sd", false),
            ("nvme1n2", false),
            ("nvme0n11", false),
        ] {
            assert_eq!(in_unraid_array(&text("STARTED"), drive), used, "{drive}");
            assert!(!in_unraid_array(&text("STOPPED"), drive), "{drive}");
        }
        // The same file on other systems. There, opening the drive shows that it is used.
        let normal = "Personalities : [raid1]\nmd0 : active raid1 sdb1[1] sda1[0]\n";
        assert!(!in_unraid_array(normal, "sda") && !in_unraid_array("", "sda"));
    }

    #[test]
    fn a_card_that_may_sleep_is_refused_with_the_command_that_helps() {
        let root = Folder::new();
        let device = card(&root, "card");
        fs::write(device.path.join("power/control"), "auto\n").unwrap();
        refused(
            &device,
            "echo on | sudo tee /sys/bus/pci/devices/card/power/control",
        );
        fs::write(device.path.join("power/control"), "on\n").unwrap();
        fs::write(device.path.join("power/runtime_status"), "suspended\n").unwrap();
        refused(&device, "\"suspended\"");
        fs::remove_dir_all(device.path.join("power")).unwrap();
        device.check_ready().unwrap();
    }

    #[test]
    fn only_a_usable_bar0_is_accepted() {
        let root = Folder::new();
        let device = card(&root, "card");
        let long_enough = "0x1000 0x2b07 0x40200";
        for (bar, good) in [
            (long_enough, true),
            ("0x1000 0x2b06 0x40200", false),    // too short
            ("0x1000 0x2fff 0x40101", false),    // I/O ports
            ("0x1000 0x2fff 0x20040200", false), // unset
            ("0x1000 0x2fff 0x10040200", false), // disabled
            ("0x1000 0x2fff 0x0", false),
            ("0x1800 0x3fff 0x40200", false), // not page-aligned
            ("0x0 0x1fff 0x40200", false),
            ("0x0 0x0 0x0", false),
            ("0x2000 0x1000 0x40200", false),
            ("nonsense", false),
            ("", false),
        ] {
            // A good BAR5, which holds the registers for the drives, must not help.
            let text = format!(
                "{bar}\n0x0 0x0 0x0\n0x0 0x0 0x0\n0x0 0x0 0x0\n0x0 0x0 0x0\n{long_enough}\n"
            );
            fs::write(device.path.join("resource"), text).unwrap();
            if good {
                device.check_ready().unwrap();
            } else {
                refused(&device, "BAR0");
            }
        }
        fs::remove_file(device.path.join("resource")).unwrap();
        refused(&device, "BAR0");
    }

    #[test]
    fn the_description_shows_the_version_and_explains_the_built_in_one() {
        let root = Folder::new();
        let device = card(&root, "card");
        assert_eq!(
            device.describe(),
            "ASM1166 card at card\n  Running firmware: 221118-0000-00\n  Subsystem ID:     1b21:2116\n  Driver:           ahci\n  PCIe link:        8.0 GT/s, 2 lanes\n"
        );
        let built_in = [&[0; 0xf0][..], &BUILT_IN, &[0; 10]].concat();
        fs::write(device.path.join("config"), built_in).unwrap();
        let text = device.describe();
        assert!(text.contains("190606-FFF0-00") && text.contains("built into the chip"));
        // Without root, Linux gives only the first 64 bytes.
        fs::write(device.path.join("config"), [0; 64]).unwrap();
        assert!(device.describe().contains("as root"));
        fs::write(device.path.join("config"), [0xff; 256]).unwrap();
        assert_eq!(device.running_version(), None);
        assert!(device.describe().contains("does not show a version"));
    }
}
