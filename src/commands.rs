//! The commands that use the flash chip, independent of Linux so that the tests can run
//! them on a simulated card.
//!
//! Nothing is printed and no file is written while the bus to the chip is taken: a stalled
//! terminal or a slow disk must not keep it.

use crate::{
    backup::{self, Saved},
    chips::{self, Chip},
    error::Error,
    image::{self, Driver, version_text},
    mmio::RegisterIo,
    session::{Session, SessionError, Touched},
    signals::{self, SignalHold},
    spi_ctrl::Clock,
    writer::{self, BUSY, ENABLED, difference},
};
use std::path::Path;

/// One card, opened and reserved for this program.
pub trait Target {
    type Io: RegisterIo;
    type Clock: Clock;
    fn session(&mut self) -> &mut Session<Self::Io, Self::Clock>;
    /// Check again that nothing else has started to use the card.
    fn check_ready(&self) -> Result<(), Error>;
}

pub trait Console {
    fn say(&mut self, text: &str);
    /// Ask the user whether to write.
    fn confirm(&mut self) -> Result<bool, Error>;
}

type SessionOf<T> = Session<<T as Target>::Io, <T as Target>::Clock>;

/// Take the bus, do the work and give the bus back, whatever happened. The second result
/// tells whether giving it back worked. Termination signals wait until then.
fn on_bus<T: Target, V>(
    target: &mut T,
    work: impl FnOnce(&mut SessionOf<T>) -> Result<V, Error>,
) -> Result<(V, Result<(), SessionError>), Error> {
    let _held = SignalHold::new()
        .map_err(|error| Error::failed(format!("cannot hold back signals: {error}")))?;
    let session = target.session();
    session.acquire_grant()?;
    let outcome = work(session);
    let released = session.release_grant();
    match (outcome, released) {
        (Ok(value), released) => Ok((value, released)),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(release)) => {
            let both = format!("{error}. After that, {release}");
            Err(match error {
                Error::Refused(_) => Error::Refused(both),
                Error::Failed(_) => Error::Failed(both),
                Error::Changed(_) => Error::Changed(both),
            })
        }
    }
}

/// What the chip says about itself.
struct Found {
    id: [u8; 3],
    status: u8,
}

fn hex(id: [u8; 3]) -> String {
    id.map(|byte| format!("{byte:02X}")).join(" ")
}

/// ID and status register. A chip that still works on a command answers nothing but
/// questions for its status, so that comes first.
fn look<R: RegisterIo, C: Clock>(spi: &mut Session<R, C>) -> Result<Found, Error> {
    let busy = |status: u8| {
        Error::refused(format!(
            "the flash chip is still busy with an earlier command (status register {status:#04x}). Wait a minute and try again"
        ))
    };
    let status = spi.status()?;
    // All ones is what the bus shows if there is no chip.
    if status & BUSY != 0 && status != 0xff {
        return Err(busy(status));
    }
    let id = spi.id()?;
    if id == [0; 3] || id == [0xff; 3] {
        return Err(Error::failed(format!(
            "no flash chip answered (ID {})",
            hex(id)
        )));
    }
    if spi.status()? != status {
        return Err(Error::failed(
            "the flash chip gave two different answers for its status register",
        ));
    }
    if status & BUSY != 0 {
        return Err(busy(status));
    }
    Ok(Found { id, status })
}

fn unknown_chip(found: &Found) -> String {
    format!(
        "This tool does not know the flash chip with the ID {} (status register {:#04x}). Nothing else was read from it. Please report this ID and the text that is printed on the chip.",
        hex(found.id),
        found.status
    )
}

pub fn identify<T: Target>(target: &mut T, console: &mut dyn Console) -> Result<(), Error> {
    let (found, released) = on_bus(target, look)?;
    let Some(chip) = chips::find(found.id) else {
        console.say(&unknown_chip(&found));
        return Ok(released?);
    };
    let writing = match (chip.writable, chip.tested()) {
        (true, true) => "supported, tested on a real card",
        (true, false) => "supported according to the data sheet, not tested on a real card",
        (false, _) => "not supported, this tool can only read this chip",
    };
    let status = match found.status {
        0 => "nothing is protected",
        ENABLED => "writing is switched on, left by a run that was interrupted",
        _ => "probably write protected",
    };
    console.say(&format!(
        "Flash chip ID:   {}\nFlash chip:      {}, {} KiB\nStatus register: {:#04x} ({status})\nWriting:         {writing}",
        hex(chip.id),
        chip.name,
        chip.kib,
        found.status
    ));
    Ok(released?)
}

/// What was on the chip before anything was changed.
struct Survey {
    chip: &'static Chip,
    status: u8,
    /// An interrupted run had left writing switched on.
    cleared: bool,
    content: Vec<u8>,
}

/// Identify the chip and read all of it twice. `accept` can stop before it is read.
fn survey<T: Target>(
    target: &mut T,
    accept: impl FnOnce(&'static Chip) -> Result<(), Error>,
) -> Result<Survey, Error> {
    let (survey, released) = on_bus(target, |spi| {
        let mut found = look(spi)?;
        let chip = chips::find(found.id).ok_or_else(|| Error::refused(unknown_chip(&found)))?;
        accept(chip)?;
        let cleared = found.status & ENABLED != 0;
        if cleared {
            // With writing on, a read command that went wrong could be taken for a write.
            if !chip.writable {
                return Err(Error::refused(format!(
                    "writing is switched on in the flash chip (status register {:#04x}), so it is not read. Switch the PC off completely, start it again and repeat the command",
                    found.status
                )));
            }
            writer::clear_leftover_enable(spi, found.status)?;
            found.status &= !ENABLED;
        }
        spi.set_chip(chip);
        let content = spi.read_chip()?;
        if let Some(difference) = difference(&spi.read_chip()?, &content, 0) {
            return Err(Error::failed(format!(
                "two reads of the flash chip gave different results: {difference}"
            )));
        }
        Ok(Survey {
            chip,
            status: found.status,
            cleared,
            content,
        })
    })?;
    released?;
    Ok(survey)
}

const CLEARED: &str = "Note: a run that was interrupted had left writing switched on in the flash chip. It is switched off now.";

pub fn backup<T: Target>(
    target: &mut T,
    path: &Path,
    console: &mut dyn Console,
) -> Result<(), Error> {
    backup::refuse_existing(path)?;
    let survey = survey(target, |_| Ok(()))?;
    if survey.cleared {
        console.say(CLEARED);
    }
    let saved = backup::save(&survey.content, path)?;
    console.say(&format!(
        "Flash chip: {}, {} KiB, read twice with the same result\n{}\nSaved to:   {}\nSHA-256:    {}",
        survey.chip.name,
        survey.chip.kib,
        content_line(&survey.content),
        saved.path.display(),
        saved.sha256
    ));
    Ok(())
}

fn content_line(content: &[u8]) -> String {
    format!("Content:    {}", describe_content(content))
}

fn is_blank(content: &[u8]) -> bool {
    content.iter().all(|byte| *byte == 0xff)
}

/// Not what an interrupted write leaves behind.
fn is_intact(content: &[u8]) -> bool {
    is_blank(content) || image::check(content).problems.is_empty()
}

/// What is on a chip or in a file, in a few words.
fn describe_content(content: &[u8]) -> String {
    if is_blank(content) {
        return "blank".into();
    }
    let report = image::check(content);
    match report.version {
        Some(version) if report.problems.is_empty() => {
            let behind = if report.data_behind {
                "; other data behind it"
            } else {
                ""
            };
            format!("firmware {}, complete{behind}", version_text(version))
        }
        _ => "not a complete firmware image".into(),
    }
}

/// A path as one word for the shell, so that a command in a message can be copied.
fn shell_word(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:,@%=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

const LIST: &str = "sudo ./asm1166-flasher list";

pub fn verify<T: Target>(
    target: &mut T,
    file: &[u8],
    console: &mut dyn Console,
) -> Result<(), Error> {
    if file.is_empty() {
        return Err(Error::refused("the file is empty"));
    }
    let image = image::check(file);
    let mut compared = file.len();
    let survey = survey(target, |chip| {
        if compared > chip.capacity() && image.problems.is_empty() {
            compared = image.size;
        }
        if compared > chip.capacity() {
            return Err(Error::refused(format!(
                "the file has {} bytes, but the flash chip {} holds only {}",
                file.len(),
                chip.name,
                chip.capacity()
            )));
        }
        Ok(())
    })?;
    if survey.cleared {
        console.say(CLEARED);
    }
    let same = |length: usize| survey.content[..length] == file[..length];
    match difference(&survey.content[..compared], &file[..compared], 0) {
        Some(difference) => {
            let only_behind = image.problems.is_empty() && image.size < compared;
            let note = if only_behind && same(image.size) {
                ". The firmware image itself is the same, only the data behind it differs"
            } else {
                ""
            };
            Err(Error::failed(format!(
                "the flash chip does not hold the content of the file: of {compared} bytes, {difference}{note}"
            )))
        }
        None => {
            let note = if compared < file.len() {
                "\nThe file is larger than the chip. Only the image in it was compared."
            } else {
                ""
            };
            console.say(&format!(
                "Same: the first {compared} bytes of the flash chip {} are equal to the file.{note}",
                survey.chip.name
            ));
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Write a checked image and leave the rest of a bigger chip as it is.
    Flash,
    /// Write a full backup, whatever it contains.
    Restore,
}

pub struct Job<'a> {
    pub kind: Kind,
    /// As the user gave it, for messages.
    pub file: &'a Path,
    pub content: &'a [u8],
    /// Result of the checks of `content`.
    pub image: image::Report,
    pub bdf: &'a str,
    pub running: Option<[u8; 6]>,
    /// Chosen by the user. Otherwise the name is made from the content.
    pub backup: Option<&'a Path>,
    /// Where a backup without a chosen name goes.
    pub folder: &'a Path,
    pub unprotect: bool,
}

impl<'a> Job<'a> {
    pub fn new(
        kind: Kind,
        file: &'a Path,
        content: &'a [u8],
        image: image::Report,
        bdf: &'a str,
    ) -> Self {
        Self {
            kind,
            file,
            content,
            image,
            bdf,
            running: None,
            backup: None,
            folder: Path::new("."),
            unprotect: false,
        }
    }

    /// Whether this content can go on this chip.
    fn accept(&self, chip: &Chip) -> Result<(), Error> {
        if !chip.writable {
            return Err(Error::refused(format!(
                "this tool can read the flash chip {} but not write to it. The chip needs other commands, or its commands could not be confirmed. A hardware programmer can write to it",
                chip.name
            )));
        }
        match self.kind {
            Kind::Flash if self.image.size > chip.capacity() => Err(Error::refused(format!(
                "the image needs {} KiB, but the flash chip {} holds only {} KiB",
                self.image.size / 1024,
                chip.name,
                chip.kib
            ))),
            Kind::Restore if self.content.len() != chip.capacity() => Err(Error::refused(format!(
                "the file has {} bytes, but the flash chip {} holds {}. restore needs a full backup of a chip of the same size. For a firmware image use flash",
                self.content.len(),
                chip.name,
                chip.capacity()
            ))),
            _ => Ok(()),
        }
    }

    /// What the whole chip should hold afterwards.
    fn intended(&self, present: &[u8]) -> Vec<u8> {
        let part = match self.kind {
            Kind::Flash => &self.content[..self.image.size],
            Kind::Restore => self.content,
        };
        [part, &present[part.len()..]].concat()
    }

    fn command(&self) -> &'static str {
        match self.kind {
            Kind::Flash => "flash",
            Kind::Restore => "restore",
        }
    }

    fn save_backup(&self, content: &[u8]) -> Result<Saved, Error> {
        match self.backup {
            Some(path) => backup::save(content, path),
            None => backup::save_by_content(content, self.folder, self.bdf),
        }
    }

    fn summary(&self, survey: &Survey, saved: &Saved, sectors: usize) -> String {
        let chip = survey.chip;
        let mut lines = vec![
            format!(
                "File:             {} ({} KiB, {})",
                self.file.display(),
                self.content.len() / 1024,
                describe_content(self.content)
            ),
            format!("Card:             {}", self.bdf),
            format!(
                "Running firmware: {}",
                self.running.map_or("unknown".into(), version_text)
            ),
            format!(
                "Flash chip:       {}, {} KiB ({})",
                chip.name,
                chip.kib,
                describe_content(&survey.content)
            ),
            format!(
                "Backup:           {}{}",
                saved.path.display(),
                if saved.reused {
                    " (from an earlier run, same content)"
                } else {
                    ""
                }
            ),
            format!("Backup SHA-256:   {}", saved.sha256),
            format!(
                "To write:         {sectors} of {} sectors of 4 KiB",
                chip.kib / 4
            ),
        ];
        let behind = chip.capacity() - self.image.size.min(chip.capacity());
        if self.kind == Kind::Flash && behind > 0 {
            lines.push(format!(
                "The chip is larger than the image. The {} KiB behind the image stay as they are.",
                behind / 1024
            ));
        }
        if self.kind == Kind::Flash && self.image.data_behind {
            lines.push(format!(
                "Only the first {} KiB of the file are the image. The data behind it is not written.",
                self.image.size / 1024
            ));
        }
        if !chip.tested() {
            lines.push(format!(
                "\nNote: the {} is supported according to its data sheet, but nobody has tested it with this tool.",
                chip.name
            ));
        }
        if self.unprotect && survey.status != 0 {
            lines.push(format!(
                "\nThe write protection of the chip will be removed (status register {:#04x}).",
                survey.status
            ));
        }
        if self.kind == Kind::Flash {
            let area = image::MAKER_AREA;
            let lost = |at: &usize| {
                survey.content[*at] != 0xff && survey.content[*at] != self.content[*at]
            };
            let count = area.filter(lost).count();
            if count > 0 {
                lines.push(format!(
                    "\nWARNING: the chip holds {count} bytes between 0x300 and 0x1FFF that the image does not have.\nThe maker of the card may have stored settings there. They will be lost on the chip.\nThe backup keeps them."
                ));
            }
        }
        if !self.image.problems.is_empty() {
            lines.push(format!(
                "\nWARNING: this file is not a good ASM1166 image:\n{}\nIt will be written as it is, byte for byte.",
                problem_list(&self.image)
            ));
        }
        lines.extend(warnings(&self.image).iter().map(|text| format!("\n{text}")));
        lines.push(format!(
            "\nWriting usually takes {}. The PC must stay on until it is finished.",
            duration(sectors, chip)
        ));
        lines.join("\n")
    }

    /// `intact` tells what the chip held before this run, and so what its backup is worth.
    fn success(&self, chip: &Chip, saved: &Saved, intact: bool) -> String {
        let backup = if intact {
            format!(
                "Copy the backup file to another device: {}",
                saved.path.display()
            )
        } else {
            OLDER_BACKUP.into()
        };
        let loads = match self.image.version {
            Some(version) if self.image.problems.is_empty() => {
                format!("It should show the firmware {}.", version_text(version))
            }
            _ => "It shows which firmware the card runs.".into(),
        };
        format!(
            "Done. All {} bytes of the flash chip were read back and are right.\nThe card still runs its old firmware until the next start.\n\nWhat to do now:\n  1. {backup}\n  2. Shut the PC down and switch the power off completely.\n  3. Start the PC and run: {LIST}\n     {loads}",
            chip.capacity()
        )
    }

    fn failure(&self, data: bool, reason: &Error, saved: &Saved, intact: bool) -> Error {
        let state = if data {
            "The flash chip was changed and does not hold what it should."
        } else {
            "The write protection of the flash chip was changed. The stored data was not."
        };
        let name = if self.backup.is_some() {
            "\n     Give another file name after --backup."
        } else {
            ""
        };
        let back = if intact {
            format!(
                "If you want the old content back, run:\n     sudo ./asm1166-flasher restore --device {} {}\n     This file holds what was on the chip before this run. Keep it.",
                self.bdf,
                shell_word(&saved.path)
            )
        } else {
            OLDER_BACKUP.into()
        };
        Error::Changed(format!(
            "writing stopped: {reason}.\n{state}\n\nLeave the PC on and do not restart it. The card still runs the firmware that it loaded\nat the last start. What to do now:\n  1. Run the same {} command again. It reads the chip and writes only what is wrong.{name}\n  2. {back}",
            self.command()
        ))
    }
}

/// If the chip held only a part of a firmware before this run.
const OLDER_BACKUP: &str =
    "Before this run the chip did not hold a complete firmware, so the new backup file does not
     hold the old firmware. If an earlier run did not finish, the backup file of that first run
     holds it. Copy that file to another device and keep it. Only that one is good for restore.";

/// The problems of an image, one per line.
pub fn problem_list(report: &image::Report) -> String {
    let lines: Vec<_> = report.problems.iter().map(|p| format!("  - {p}")).collect();
    lines.join("\n")
}

/// What the user should know about an image, although it is no reason to refuse it.
pub fn warnings(image: &image::Report) -> Vec<String> {
    let mut warnings = vec![];
    warnings.extend(image.version.and_then(release_warning));
    warnings.extend(driver_warning(&image.driver));
    if image.problems.is_empty() && !image.known_lanes {
        warnings.push(
            "Note: the settings for the PCIe lanes in this file (0x004 to 0x0FF) are not those of any release\nthat this tool knows. No checksum covers them, so nobody can tell whether they are damaged."
                .into(),
        );
    }
    warnings
}

/// Releases that caused trouble according to reports of owners.
fn release_warning(version: [u8; 6]) -> Option<String> {
    let trouble = match version {
        [0x22, 0x11, 0x18, 0x00, 0x3e | 0x48, _] => {
            "owners report many PCIe errors and lost disks with this release"
        }
        [0x19, 0x11, 0x14, ..] => "in one PC the card was not found any more with this release",
        _ => return None,
    };
    Some(format!(
        "WARNING: this is firmware {}: {trouble}.",
        version_text(version)
    ))
}

/// The warning about disks over 2 TiB, if the image needs one.
fn driver_warning(driver: &Driver) -> Option<String> {
    match driver {
        Driver::Known {
            release,
            faulty: true,
        } => Some(format!(
            "WARNING: this image can destroy files on disks larger than 2 TiB.\nIt contains the UEFI driver of firmware {release}, which has a fault.\nIf the UEFI BIOS of the PC writes to a disk larger than 2 TiB through this driver, the data\nlands in the wrong place and destroys files. Do not connect such a disk to a card with this image."
        )),
        Driver::Unknown => Some(
            "Note: this tool does not know the UEFI driver in this file. It cannot say whether the driver\nhas the fault that destroys files on disks larger than 2 TiB."
                .into(),
        ),
        _ => None,
    }
}

/// How long writing takes, from what was measured with a BY25D10: 0.09 s for a sector and
/// 0.2 s to read 128 KiB, plus some reserve. The whole chip is read twice.
fn duration(sectors: usize, chip: &Chip) -> String {
    let seconds = 0.1 * sectors as f64 + 0.4 * f64::from(chip.kib) / 128.0;
    if seconds < 9.0 {
        "less than 10 seconds".into()
    } else {
        format!("about {} seconds", (seconds / 10.0).ceil() * 10.0)
    }
}

/// `flash` writes only images that pass every check. `restore` writes any backup.
pub fn refuse_bad_image(kind: Kind, report: &image::Report) -> Result<(), Error> {
    if kind == Kind::Restore || report.problems.is_empty() {
        return Ok(());
    }
    Err(Error::refused(format!(
        "this file is not a good ASM1166 image:\n{}",
        problem_list(report)
    )))
}

/// `flash` and `restore`.
pub fn install<T: Target>(
    target: &mut T,
    job: &Job,
    console: &mut dyn Console,
) -> Result<(), Error> {
    refuse_bad_image(job.kind, &job.image)?;
    if let Some(path) = job.backup {
        backup::refuse_existing(path)?;
    }
    let survey = survey(target, |chip| job.accept(chip))?;
    if survey.cleared {
        console.say(CLEARED);
    }
    let chip = survey.chip;
    let intended = job.intended(&survey.content);
    let plan = writer::plan(&survey.content, &intended, job.image.drivers_end);
    if plan.is_empty() {
        console.say(&format!(
            "Nothing to do: the flash chip {} already holds this content. Nothing was written.",
            chip.name
        ));
        if !job.image.problems.is_empty() {
            console.say(&format!(
                "\nWARNING: this content is not a good ASM1166 image:\n{}",
                problem_list(&job.image)
            ));
        }
        return Ok(());
    }
    let protected = survey.status != 0;
    if protected && !job.unprotect {
        return Err(Error::refused(format!(
            "the flash chip {} is write protected (status register {:#04x}). To remove the protection, run the command again with --unprotect",
            chip.name, survey.status
        )));
    }
    let intact = is_intact(&survey.content);
    let saved = job.save_backup(&survey.content)?;
    console.say(&job.summary(&survey, &saved, plan.len()));
    if !console.confirm()? {
        return Err(Error::refused("you did not answer yes"));
    }

    target.check_ready()?;
    signals::hold_until_exit()
        .map_err(|error| Error::failed(format!("cannot hold back signals: {error}")))?;
    console.say("Writing ...");
    let mut touched = Touched::Nothing;
    let written = on_bus(target, |spi| {
        let found = look(spi)?;
        if found.id != chip.id || found.status != survey.status {
            return Err(Error::refused(
                "the flash chip does not answer as it did before the question",
            ));
        }
        spi.set_chip(chip);
        if let Some(difference) = difference(&spi.read_chip()?, &survey.content, 0) {
            return Err(Error::refused(format!(
                "the content of the flash chip has changed since the backup was made: {difference}"
            )));
        }
        let result = writer::rewrite(
            spi,
            &survey.content,
            &intended,
            &plan,
            protected,
            writer::LIMITS,
        );
        touched = spi.touched();
        let Err(error) = result else {
            return Ok(());
        };
        if touched == Touched::Protection
            && spi.status().is_ok_and(|status| status == survey.status)
        {
            touched = Touched::Nothing; // the chip ignored it
        }
        // Some chips have protection bits that the status register does not show.
        if touched == Touched::Data
            && intact
            && spi.status().is_ok_and(|status| status == 0)
            && spi.read_chip().is_ok_and(|now| now == survey.content)
        {
            touched = if protected {
                Touched::Protection
            } else {
                Touched::Nothing
            };
            return Err(Error::failed(format!(
                "{error}. But the flash chip still holds its old content. If this happens again, the chip ignores the command, perhaps because of a protection that this tool cannot see"
            )));
        }
        Err(error)
    });
    match written {
        Ok(((), Ok(()))) => {
            console.say(&job.success(chip, &saved, intact));
            Ok(())
        }
        Ok(((), Err(error))) => Err(Error::Changed(format!(
            "the new content is on the flash chip, and all of it was read back and is right. But after that: {error}.\nShut the PC down, switch the power off completely, start it again and run: {LIST}"
        ))),
        Err(error) if touched == Touched::Nothing => Err(error),
        Err(error) => Err(job.failure(touched == Touched::Data, &error, &saved, intact)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backup::tests::Folder,
        image::sample,
        simulated_card::{Bus, Card, Clicks, Fault, session},
    };
    use std::{
        cell::RefCell,
        fs,
        rc::Rc,
        sync::atomic::{AtomicU32, Ordering},
    };

    const BY25D10: [u8; 3] = [0x68, 0x40, 0x11];
    /// One chip of each size: 128, 256, 512 and 2048 KiB.
    const SIZES: [[u8; 3]; 4] = [
        BY25D10,
        [0xc2, 0x20, 0x12],
        [0xef, 0x30, 0x13],
        [0xc8, 0x40, 0x15],
    ];
    const UNKNOWN: [u8; 3] = [0x12, 0x34, 0x56];
    const READ_ONLY: [u8; 3] = [0xbf, 0x25, 0x8c];

    struct Simulated {
        session: Session<Bus, Clicks>,
        ready: bool,
    }

    impl Target for Simulated {
        type Io = Bus;
        type Clock = Clicks;
        fn session(&mut self) -> &mut Session<Bus, Clicks> {
            &mut self.session
        }
        fn check_ready(&self) -> Result<(), Error> {
            if self.ready {
                Ok(())
            } else {
                Err(Error::refused("no longer ready"))
            }
        }
    }

    /// Collects the output. `at_question` can change the card before the answer.
    struct Script<'a> {
        text: String,
        card: Rc<RefCell<Card>>,
        answer: bool,
        at_question: &'a dyn Fn(&mut Card),
    }

    impl Console for Script<'_> {
        fn say(&mut self, text: &str) {
            assert!(!self.card.borrow().granted(), "printed with the bus taken");
            self.text.push_str(text);
            self.text.push('\n');
        }
        fn confirm(&mut self) -> Result<bool, Error> {
            self.text.push_str("QUESTION\n");
            (self.at_question)(&mut self.card.borrow_mut());
            Ok(self.answer)
        }
    }

    struct Outcome {
        result: Result<(), Error>,
        text: String,
        card: Card,
    }

    impl Outcome {
        #[track_caller]
        fn refused(&self, reason: &str) {
            match &self.result {
                Err(Error::Refused(text)) => assert!(text.contains(reason), "{text}"),
                other => panic!("{other:?}"),
            }
            assert_eq!(self.changes(), 0);
        }
        /// Commands sent that can change stored data or the protection.
        fn changes(&self) -> usize {
            changes(&self.card)
        }
    }

    fn changes(card: &Card) -> usize {
        let change = |command: &&Vec<u8>| [0x01, 0x02, 0x20].contains(&command[0]);
        card.commands.iter().filter(change).count()
    }

    fn on(
        card: Card,
        work: impl FnOnce(&mut Simulated, &mut Script) -> Result<(), Error>,
    ) -> Outcome {
        with(card, true, true, &|_| {}, work)
    }

    fn with(
        card: Card,
        ready: bool,
        answer: bool,
        at_question: &dyn Fn(&mut Card),
        work: impl FnOnce(&mut Simulated, &mut Script) -> Result<(), Error>,
    ) -> Outcome {
        let (session, card) = session(card);
        let mut target = Simulated { session, ready };
        let mut console = Script {
            text: String::new(),
            card: card.clone(),
            answer,
            at_question,
        };
        let result = work(&mut target, &mut console);
        drop(target);
        let text = std::mem::take(&mut console.text);
        drop(console);
        let card = Rc::into_inner(card).unwrap().into_inner();
        Outcome { result, text, card }
    }

    fn job<'a>(kind: Kind, content: &'a [u8], folder: &'a Folder) -> Job<'a> {
        Job {
            folder: &folder.0,
            ..Job::new(
                kind,
                Path::new("new.rom"),
                content,
                image::check(content),
                "0000:01:00.0",
            )
        }
    }

    fn flash(card: Card, image: &[u8], folder: &Folder) -> Outcome {
        on(card, |target, console| {
            install(target, &job(Kind::Flash, image, folder), console)
        })
    }

    /// A chip that holds this content at its start.
    fn holding(id: [u8; 3], content: &[u8]) -> Card {
        let mut card = Card::with_chip(id);
        card.flash[..content.len()].copy_from_slice(content);
        card
    }

    #[test]
    fn images_of_both_sizes_go_on_every_chip_that_is_large_enough() {
        for id in SIZES {
            for kib in [128, 256] {
                let folder = Folder::new();
                let image = sample::image(kib, 2);
                let mut card = holding(id, &sample::image(128, 1));
                // Data behind the image, which must stay.
                for at in (kib * 1024..card.flash.len()).step_by(1000) {
                    card.flash[at] = at as u8;
                }
                let before = card.flash.clone();
                let done = flash(card, &image, &folder);
                if image.len() > before.len() {
                    done.refused("needs 256 KiB");
                    assert!(done.card.flash == before && folder.files().is_empty());
                    continue;
                }
                done.result.unwrap();
                assert!(done.card.flash[..image.len()] == image);
                assert!(done.card.flash[image.len()..] == before[image.len()..]);
                assert_eq!(
                    done.text.contains("stay as they are"),
                    before.len() > image.len()
                );
                assert_eq!(done.text.contains("nobody has tested it"), id != BY25D10);
                assert!(done.text.contains("Done. All"), "{}", done.text);
                let files = folder.files();
                assert_eq!(files.len(), 1);
                assert!(fs::read(&files[0]).unwrap() == before);
            }
        }
    }

    #[test]
    fn a_backup_of_a_bigger_chip_with_a_blank_tail_works_as_an_image() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        let mut file = image.clone();
        file.resize(0x80000, 0xff);
        let done = flash(holding(BY25D10, &sample::image(128, 1)), &file, &folder);
        done.result.unwrap();
        assert!(done.card.flash == image);
        let same = on(done.card.power_cycle(), |target, console| {
            verify(target, &file, console)
        });
        same.result.unwrap();
        assert!(same.text.contains("first 131072 bytes"), "{}", same.text);
    }

    #[test]
    fn data_behind_the_image_is_no_fault_and_is_not_written() {
        let folder = Folder::new();
        let mut old = sample::image(128, 1);
        old.resize(0x80000, 0xff);
        old[0x50000] = 0x12;
        // This chip had a longer content before. Its firmware is complete all the same.
        let path = folder.0.join("a.rom");
        let done = on(holding(SIZES[2], &old), |target, console| {
            backup(target, &path, console)
        });
        done.result.unwrap();
        let complete = "firmware 221118-0001-00, complete; other data behind it";
        assert!(done.text.contains(complete), "{}", done.text);

        // Its backup goes on a smaller chip with `flash`, and `verify` agrees.
        let image = sample::image(128, 2);
        let done = flash(holding(BY25D10, &image), &old, &folder);
        done.result.unwrap();
        assert!(done.card.flash == old[..0x20000]);
        assert!(done.text.contains(complete), "{}", done.text);
        assert!(done.text.contains("data behind it is not written"));
        assert!(!done.text.contains("WARNING"), "{}", done.text);
        let done = on(done.card, |target, console| verify(target, &old, console));
        done.result.unwrap();
        assert!(done.text.contains("Only the image in it was compared"));

        // On a chip of the same size `flash` leaves the end alone, `restore` does not.
        let done = flash(holding(SIZES[2], &image), &old, &folder);
        done.result.unwrap();
        assert!(done.card.flash[0x20000..].iter().all(|byte| *byte == 0xff));
        let done = on(done.card, |target, console| verify(target, &old, console));
        let error = done.result.unwrap_err().to_string();
        assert!(error.contains("image itself is the same"), "{error}");
        let done = on(done.card, |target, console| {
            install(target, &job(Kind::Restore, &old, &folder), console)
        });
        done.result.unwrap();
        assert!(done.card.flash == old);
        assert!(!done.text.contains("WARNING"), "{}", done.text);
    }

    #[test]
    fn a_second_run_has_nothing_to_do_and_writes_nothing() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        let mut card = holding(BY25D10, &image);
        card.protection = 0x1c;
        let done = flash(card, &image, &folder);
        done.result.as_ref().unwrap();
        assert!(done.text.contains("Nothing to do"));
        assert_eq!((done.changes(), folder.files().len()), (0, 0));
        assert!(!done.text.contains("WARNING"));

        // Then the user must know if what the chip holds already is bad.
        let mut bad = image.clone();
        bad[0x2100] ^= 1;
        let done = on(holding(BY25D10, &bad), |target, console| {
            install(target, &job(Kind::Restore, &bad, &folder), console)
        });
        done.result.as_ref().unwrap();
        assert!(done.text.contains("Nothing to do"));
        assert!(done.text.contains("CRC-32 at 0x228"), "{}", done.text);
        assert_eq!(done.changes(), 0);
    }

    #[test]
    fn a_bad_image_is_refused_before_the_card_is_touched() {
        let folder = Folder::new();
        let mut image = sample::image(128, 2);
        image[0x2100] ^= 1;
        let done = flash(Card::with_chip(BY25D10), &image, &folder);
        done.refused("drivers for the PC");
        assert_eq!(done.card.writes, []);
    }

    #[test]
    fn chips_that_cannot_be_written_get_no_write_command() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        // The simulated card fails the test at any write command.
        let done = flash(Card::with_chip(READ_ONLY), &image, &folder);
        done.refused("not write to it");
        assert!(!done.card.opcodes.contains(&0x03));

        let unknown = || {
            let mut card = Card::new();
            card.id = UNKNOWN;
            card
        };
        let done = flash(unknown(), &image, &folder);
        done.refused("12 34 56");
        assert_eq!(done.card.opcodes, [0x05, 0x9f, 0x05]);

        let done = on(unknown(), |target, console| {
            backup(target, &folder.0.join("a.rom"), console)
        });
        done.refused("Please report this ID");
        assert_eq!(done.card.opcodes, [0x05, 0x9f, 0x05]);
        assert!(folder.files().is_empty());
    }

    #[test]
    fn identify_tells_what_is_known_about_the_chip() {
        for (id, expected) in [
            (
                BY25D10,
                "BY25D10, 128 KiB\nStatus register: 0x00 (nothing is protected)\nWriting:         supported, tested on a real card",
            ),
            ([0xc8, 0x40, 0x15], "not tested on a real card"),
            (READ_ONLY, "can only read this chip"),
        ] {
            let done = on(Card::with_chip(id), |target, console| {
                identify(target, console)
            });
            done.result.unwrap();
            assert!(done.text.contains(expected), "{}", done.text);
            assert_eq!(done.card.opcodes, [0x05, 0x9f, 0x05]);
        }
        let mut card = Card::new();
        card.id = UNKNOWN;
        let done = on(card, |target, console| identify(target, console));
        done.result.unwrap();
        assert!(
            done.text.contains("12 34 56 (status register 0x1c)"),
            "{}",
            done.text
        );
    }

    #[test]
    fn a_missing_flash_chip_is_reported() {
        for (id, protection, enabled) in [([0xff; 3], 0xfd, true), ([0; 3], 0, false)] {
            let mut card = Card::new();
            (card.id, card.protection, card.enabled) = (id, protection, enabled);
            let done = on(card, |target, console| identify(target, console));
            let error = done.result.unwrap_err();
            assert!(
                matches!(&error, Error::Failed(text) if text.contains("no flash chip answered")),
                "{error}"
            );
        }
    }

    #[test]
    fn a_busy_chip_gets_only_status_requests() {
        let mut card = Card::with_chip(BY25D10);
        card.protection = BUSY;
        let done = flash(card, &sample::image(128, 1), &Folder::new());
        done.refused("still busy");
        assert_eq!(done.card.opcodes, [0x05]);
    }

    #[test]
    fn protection_is_removed_only_on_request() {
        let old = sample::image(128, 1);
        let image = sample::image(128, 2);
        let run = |unprotect, fault| {
            let folder = Folder::new();
            let mut card = holding(BY25D10, &old);
            (card.protection, card.fault) = (0x1c, fault);
            on(card, |target, console| {
                let job = Job {
                    unprotect,
                    ..job(Kind::Flash, &image, &folder)
                };
                install(target, &job, console)
            })
        };
        let done = run(false, None);
        done.refused("--unprotect");
        assert!(!done.text.contains("QUESTION"));

        let done = run(true, None);
        done.result.unwrap();
        assert!(done.text.contains("protection of the chip will be removed"));
        assert!(done.card.flash == image && done.card.protection == 0);

        // Nothing has changed then, so this is exit code 1 and not 3.
        let done = run(true, Some(Fault::StaysProtected));
        let error = done.result.unwrap_err();
        assert!(
            matches!(&error, Error::Failed(text) if text.contains("not removed")),
            "{error}"
        );
        assert!(done.card.flash == old && done.card.protection == 0x1c);
    }

    /// "Nothing was written" (exit code 1 or 2) must be true, wherever the removal of the
    /// protection goes wrong.
    #[test]
    fn a_fault_near_the_removal_of_the_protection_is_reported_as_it_is() {
        let old = sample::image(128, 1);
        let image = sample::image(128, 2);
        let run = |lifetime, glitch| {
            let folder = Folder::new();
            let mut card = holding(BY25D10, &old);
            card.protection = 0x1c;
            let change = move |card: &mut Card| (card.lifetime, card.glitch) = (lifetime, glitch);
            with(card, true, true, &change, |target, console| {
                let job = Job {
                    unprotect: true,
                    ..job(Kind::Flash, &image, &folder)
                };
                install(target, &job, console)
            })
        };
        // The number of the access after which the protection is gone.
        let (mut before, mut after) = (0, 400_000);
        while after - before > 1 {
            let middle = (before + after) / 2;
            match run(Some(middle), None).card.protection {
                0 => after = middle,
                _ => before = middle,
            }
        }
        let codes = [const { AtomicU32::new(0) }; 4];
        let try_at = |at| {
            for (lifetime, glitch) in [(Some(at), None), (None, Some(at))] {
                let done = run(lifetime, glitch);
                let code = done.result.map_or_else(|error| error.exit_code(), |()| 0);
                codes[usize::from(code)].fetch_add(1, Ordering::Relaxed);
                match code {
                    0 => assert!(done.card.flash == image && done.card.protection == 0),
                    3 => {}
                    _ => assert!(
                        done.card.flash == old && done.card.protection == 0x1c,
                        "access {at}"
                    ),
                }
            }
        };
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let try_at = &try_at;
                let points = (after - 120 + thread..after + 120).step_by(8);
                scope.spawn(move || points.for_each(try_at));
            }
        });
        let seen = codes.map(AtomicU32::into_inner);
        assert!(seen[1] > 0 && seen[3] > 0, "{seen:?}");
    }

    #[test]
    fn a_chip_that_ignores_every_write_is_reported_as_unchanged() {
        let old = sample::image(128, 1);
        let image = sample::image(128, 2);
        let mut half = old.clone();
        half[0x10000..0x18000].fill(0xff);
        let blank = vec![0xff; 0x20000];
        for stays_enabled in [false, true] {
            for (present, protection, code) in [
                (&old, 0, 1),
                (&blank, 0, 1),
                // Left by an interrupted run, so the user must go on.
                (&half, 0, 3),
                // The visible protection was removed, so something was changed.
                (&old, 0x1c, 3),
            ] {
                let folder = Folder::new();
                let mut card = holding(BY25D10, present);
                card.protection = protection;
                card.fault = Some(Fault::HiddenProtection(stays_enabled));
                let done = on(card, |target, console| {
                    let job = Job {
                        unprotect: protection != 0,
                        ..job(Kind::Flash, &image, &folder)
                    };
                    install(target, &job, console)
                });
                assert!(done.card.flash == *present && !done.card.enabled);
                let error = done.result.unwrap_err();
                assert_eq!(error.exit_code(), code, "{error}");
                let text = error.to_string();
                let told = text.contains("a protection that this tool cannot see");
                assert_eq!(told, *present != half, "{text}");
                let stored = text.contains("The stored data was not.");
                assert_eq!(stored, protection != 0, "{text}");
            }
        }
    }

    #[test]
    fn writing_that_was_left_on_is_switched_off_first() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        let mut card = holding(BY25D10, &sample::image(128, 1));
        card.enabled = true;
        let done = flash(card, &image, &folder);
        done.result.unwrap();
        assert!(done.card.flash == image);
        assert!(done.text.starts_with(CLEARED), "{}", done.text);
        assert_eq!(done.card.opcodes[..4], [0x05, 0x9f, 0x05, 0x04]);

        // On a chip that this tool cannot write, not even that is sent.
        let mut card = Card::with_chip(READ_ONLY);
        card.enabled = true;
        let done = on(card, |target, console| {
            backup(target, &folder.0.join("a.rom"), console)
        });
        done.refused("Switch the PC off");
        assert!(!done.card.opcodes.contains(&0x03));
    }

    #[test]
    fn a_blank_chip_can_be_written() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        let done = flash(Card::with_chip(BY25D10), &image, &folder);
        done.result.unwrap();
        assert!(done.card.flash == image);
        assert!(
            done.text.contains("BY25D10, 128 KiB (blank)"),
            "{}",
            done.text
        );
    }

    #[test]
    fn nothing_is_written_without_a_yes() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        let old = sample::image(128, 1);
        let done = with(holding(BY25D10, &old), true, false, &|_| {}, |t, c| {
            install(t, &job(Kind::Flash, &image, &folder), c)
        });
        done.refused("did not answer yes");
        assert!(done.card.flash == old);
    }

    #[test]
    fn changes_between_the_question_and_the_write_stop_it() {
        type Change = fn(&mut Card);
        let cases: [(bool, Change, &str); 6] = [
            (
                true,
                |card| card.flash[0x1234] ^= 1,
                "1 byte differs, at 0x1234",
            ),
            (
                true,
                |card| card.protection = 4,
                "does not answer as it did",
            ),
            (
                true,
                |card| card.enabled = true,
                "does not answer as it did",
            ),
            (
                true,
                |card| card.id = [0xef, 0x30, 0x11],
                "does not answer as it did",
            ),
            (true, |card| card.control |= 0x20, "not free"),
            (false, |_| {}, "no longer ready"),
        ];
        for (ready, change, reason) in cases {
            let folder = Folder::new();
            let image = sample::image(128, 2);
            let card = holding(BY25D10, &sample::image(128, 1));
            let done = with(card, ready, true, &change, |target, console| {
                install(target, &job(Kind::Flash, &image, &folder), console)
            });
            done.refused(reason);
        }
    }

    #[test]
    fn one_false_word_in_the_first_reads_stops_everything() {
        let folder = Folder::new();
        let mut card = holding(BY25D10, &sample::image(128, 1));
        card.fault = Some(Fault::OnesOnce(0x16400));
        let done = flash(card, &sample::image(128, 2), &folder);
        let error = done.result.as_ref().unwrap_err().to_string();
        assert!(error.contains("two reads"), "{error}");
        assert_eq!((done.changes(), folder.files().len()), (0, 0));
    }

    #[test]
    fn a_failed_backup_stops_before_the_question() {
        let folder = Folder::new();
        let missing = folder.0.join("missing").join("a.rom");
        let image = sample::image(128, 2);
        let done = on(
            holding(BY25D10, &sample::image(128, 1)),
            |target, console| {
                let job = Job {
                    backup: Some(&missing),
                    ..job(Kind::Flash, &image, &folder)
                };
                install(target, &job, console)
            },
        );
        assert!(matches!(done.result, Err(Error::Failed(_))));
        assert_eq!(done.changes(), 0);
        assert!(!done.text.contains("QUESTION"));
    }

    #[test]
    fn a_failed_write_says_what_to_do() {
        for chosen in [false, true] {
            let folder = Folder::new();
            let path = folder.0.join("mine.rom");
            let image = sample::image(128, 2);
            let mut card = holding(BY25D10, &sample::image(128, 1));
            card.fault = Some(Fault::StuckByte(0x16405));
            let done = on(card, |target, console| {
                let job = Job {
                    backup: chosen.then_some(path.as_path()),
                    ..job(Kind::Flash, &image, &folder)
                };
                install(target, &job, console)
            });
            let error = done.result.unwrap_err();
            assert_eq!(error.exit_code(), 3);
            let text = error.to_string();
            for part in [
                "at 0x16405",
                "Leave the PC on",
                "same flash command again",
                "sudo ./asm1166-flasher restore --device 0000:01:00.0 ",
            ] {
                assert!(text.contains(part), "{text}");
            }
            assert_eq!(text.contains("another file name"), chosen);
            assert!(text.contains(&folder.files()[0].display().to_string()));
        }
    }

    /// After a failed run the chip holds a mixture, and the next run saves that. Its file
    /// must not be offered as the old firmware.
    #[test]
    fn only_the_backup_of_the_first_run_is_recommended() {
        let folder = Folder::new();
        let old = sample::image(128, 1);
        let image = sample::image(128, 2);
        let mut card = holding(BY25D10, &old);
        card.fault = Some(Fault::StuckByte(0x16405));
        let first = flash(card, &image, &folder);
        let text = first.result.unwrap_err().to_string();
        assert!(text.contains("restore --device"), "{text}");
        assert!(!text.contains("first run"), "{text}");

        let mut second = flash(first.card, &image, &folder);
        let text = second.result.unwrap_err().to_string();
        assert!(!text.contains("restore --device"), "{text}");
        assert!(text.contains("backup file of that first run"), "{text}");

        second.card.fault = None;
        let third = flash(second.card, &image, &folder);
        third.result.unwrap();
        let (_, end) = third.text.split_once("Done. All").unwrap();
        assert!(end.contains("backup file of that first run"), "{end}");
        assert!(!end.contains(".rom"), "{end}");

        // Nothing went wrong before this one, so its own backup is the one to keep.
        let good = flash(holding(BY25D10, &old), &image, &Folder::new());
        let (_, end) = good.text.split_once("Done. All").unwrap();
        assert!(end.contains("Copy the backup file") && end.contains(".rom"));
        assert!(!end.contains("first run"), "{end}");
    }

    #[test]
    fn a_path_in_a_command_can_be_copied_to_a_shell() {
        for (path, word) in [
            ("./a-1_2.rom", "./a-1_2.rom"),
            ("/mnt/my disk/a.rom", "'/mnt/my disk/a.rom'"),
            ("it's $HOME", r"'it'\''s $HOME'"),
            ("", "''"),
        ] {
            assert_eq!(shell_word(Path::new(path)), word);
        }
    }

    #[test]
    fn a_bus_that_is_not_given_back_after_a_good_write_is_reported() {
        let folder = Folder::new();
        let image = sample::image(128, 2);
        let card = holding(BY25D10, &sample::image(128, 1));
        let stuck = |card: &mut Card| card.ignores_release = true;
        let done = with(card, true, true, &stuck, |target, console| {
            install(target, &job(Kind::Flash, &image, &folder), console)
        });
        let error = done.result.unwrap_err();
        assert_eq!(error.exit_code(), 3);
        assert!(error.to_string().contains("not given back"), "{error}");
        assert!(done.card.flash == image);
    }

    #[test]
    fn warnings_come_before_the_question() {
        let image = sample::image(128, 2);
        let mut old = sample::image(128, 1);
        old[0x1000] = 0x55;
        let ask = |old: &[u8], driver: Driver| {
            let folder = Folder::new();
            let done = on(holding(BY25D10, old), |target, console| {
                let mut job = job(Kind::Flash, &image, &folder);
                job.image.driver = driver;
                install(target, &job, console)
            });
            done.result.unwrap();
            done.text.split("QUESTION").next().unwrap().to_owned()
        };
        let known = |faulty| Driver::Known {
            release: "211108",
            faulty,
        };
        let text = ask(&old, known(true));
        assert!(text.contains("larger than 2 TiB"), "{text}");
        assert!(text.contains("1 bytes between 0x300 and 0x1FFF"), "{text}");
        let text = ask(&sample::image(128, 1), known(false));
        assert!(!text.contains("WARNING"), "{text}");
        let text = ask(&old, Driver::Unknown);
        assert!(text.contains("cannot say whether"));
        assert!(text.contains("settings for the PCIe lanes"), "{text}");
        assert!(!text.contains("owners report"), "{text}");

        let mut bad_release = image.clone();
        bad_release[sample::PROGRAM + 0x14] = 0x48;
        sample::seal(&mut bad_release);
        let done = flash(holding(BY25D10, &old), &bad_release, &Folder::new());
        done.result.unwrap();
        let (before, _) = done.text.split_once("QUESTION").unwrap();
        assert!(before.contains("owners report many PCIe errors"));
    }

    #[test]
    fn restore_brings_every_byte_back() {
        for id in SIZES {
            let folder = Folder::new();
            let mut card = holding(id, &sample::image(128, 1));
            let end = card.flash.len();
            card.flash[end - 3] = 0x77;
            card.flash[0x1800] = 0x33;
            let original = card.flash.clone();
            let path = folder.0.join("first.rom");
            let done = on(card, |target, console| backup(target, &path, console));
            done.result.unwrap();
            let kept = fs::read(&path).unwrap();
            assert!(kept == original);

            let done = flash(done.card, &sample::image(128, 2), &folder);
            done.result.unwrap();
            assert!(done.card.flash != original);
            let done = on(done.card, |target, console| {
                install(target, &job(Kind::Restore, &kept, &folder), console)
            });
            done.result.unwrap();
            assert!(done.card.flash == original);
        }
    }

    #[test]
    fn restore_takes_any_content_of_the_right_size_and_warns() {
        let folder = Folder::new();
        let card = || holding(BY25D10, &sample::image(128, 1));
        let restore = |content: &[u8]| {
            on(card(), |target, console| {
                install(target, &job(Kind::Restore, content, &folder), console)
            })
        };
        let content = vec![0x5a; 0x20000];
        let done = restore(&content);
        done.result.unwrap();
        assert!(done.card.flash == content);
        assert!(
            done.text
                .contains("WARNING: this file is not a good ASM1166 image")
        );
        for size in [0, 0x1ffff, 0x20001, 0x40000] {
            restore(&vec![0xff; size]).refused("same size");
        }
    }

    #[test]
    fn verify_reports_where_the_contents_differ() {
        let image = sample::image(128, 1);
        let compare = |file: &[u8]| {
            on(holding(SIZES[1], &image), |target, console| {
                verify(target, file, console)
            })
        };
        compare(&image).result.unwrap();
        let mut full = image.clone();
        full.resize(0x40000, 0xff);
        compare(&full).result.unwrap();
        let mut file = image.clone();
        (file[0x10], file[0x20], file[0x30]) = (1, 1, 1);
        let done = compare(&file);
        assert_eq!(done.changes(), 0);
        let error = done.result.unwrap_err();
        assert_eq!(error.exit_code(), 1);
        let expected = "of 131072 bytes, 3 bytes differ, the first at 0x10, the last at 0x30";
        assert!(error.to_string().contains(expected), "{error}");
        compare(&vec![0; 0x40001]).refused("holds only 262144");
        compare(&[]).refused("empty");
    }

    #[test]
    fn a_backup_never_overwrites_and_does_not_touch_the_card_then() {
        let folder = Folder::new();
        let path = folder.0.join("a.rom");
        fs::write(&path, "mine").unwrap();
        let done = on(Card::with_chip(BY25D10), |target, console| {
            backup(target, &path, console)
        });
        done.refused("never overwrites");
        assert_eq!(done.card.writes, []);
        assert_eq!(fs::read(&path).unwrap(), b"mine");
    }

    /// The PC runs what it finds at 0x2000 and looks at no checksum of the image. So there
    /// must be no header, or all sectors of the drivers must be from the same content.
    fn drivers_are_no_mixture(state: &[u8], old: &[u8], new: &[u8], end: usize) -> bool {
        let area = 0x2000..end.next_multiple_of(4096);
        let hidden = is_blank(&state[0x2000..0x2100]);
        hidden || state[area.clone()] == old[area.clone()] || state[area.clone()] == new[area]
    }

    /// Cut the power after every single erase and every single page, which are the only
    /// commands that change stored data.
    #[test]
    fn a_power_failure_after_any_step_leaves_no_mixture_of_drivers() {
        let old = sample::image(128, 1);
        let differing = |places: &[usize]| {
            let mut new = old.clone();
            places.iter().for_each(|at| new[*at] ^= 0x5a);
            sample::seal(&mut new);
            new
        };
        // Sector 0x1000 is not a part of the drivers. 0x16000 holds the end of their area
        // and the start of the program.
        let everything = differing(&[0x1800, 0x2030, 0x2100, 0x2800, 0x5000, 0x15fff, 0x17500]);
        let not_the_header = differing(&[0x5000, 0x18500]);
        let end_of_the_area = differing(&[0x16500]);
        let only_the_program = differing(&[0x1800, 0x17500, 0x18500]);
        let mut no_image = old.clone();
        for at in [0x1800, 0x2030, 0x1f500] {
            no_image[at] ^= 0x5a;
        }
        for (kind, new, end, hides) in [
            (Kind::Flash, &everything, sample::PROGRAM, true),
            (Kind::Flash, &not_the_header, sample::PROGRAM, true),
            (Kind::Flash, &end_of_the_area, sample::PROGRAM, true),
            (Kind::Flash, &only_the_program, sample::PROGRAM, false),
            (Kind::Restore, &no_image, 0x20000, true),
        ] {
            let run = |card: Card, kind, content: &[u8], changes_left| {
                let folder = Folder::new();
                let cut = move |card: &mut Card| card.changes_left = changes_left;
                with(card, true, true, &cut, |target, console| {
                    install(target, &job(kind, content, &folder), console)
                })
            };
            let whole = run(holding(BY25D10, &old), kind, new, None);
            whole.result.as_ref().unwrap();
            assert!(whole.card.flash == *new);
            let erased = |command: &Vec<u8>| *command == [0x20, 0, 0x20, 0];
            assert_eq!(whole.card.commands.iter().any(erased), hides);
            let steps = whole.changes();
            let try_after = |step: usize| {
                let done = run(holding(BY25D10, &old), kind, new, Some(step));
                assert_eq!(done.result.unwrap_err().exit_code(), 3);
                assert_eq!(changes(&done.card), step);
                let state = done.card.flash.clone();
                assert!(state != old);
                assert!(drivers_are_no_mixture(&state, &old, new, end), "{step}");
                // The first sector is the last to be written.
                assert!(state[..4096] == old[..4096] || state[4096..] == new[4096..]);
                // The same command again, and the way back.
                let cut_off = |content: &[u8]| holding(BY25D10, content);
                for (kind, wanted) in [(kind, new), (Kind::Restore, &old)] {
                    let again = run(cut_off(&state), kind, wanted, None);
                    again.result.unwrap();
                    assert!(again.card.flash == *wanted);
                }
                // The power fails in the second run as well.
                for second in [1, 2, 9] {
                    let again = run(cut_off(&state), kind, new, Some(second));
                    let state = &again.card.flash;
                    assert!(drivers_are_no_mixture(state, &old, new, end));
                }
            };
            std::thread::scope(|scope| {
                for thread in 1..=8 {
                    let try_after = &try_after;
                    let points = (thread..=steps).step_by(8);
                    scope.spawn(move || points.for_each(try_after));
                }
            });
        }
    }

    /// Stop the write at many register accesses, for good (then the PC is switched off and
    /// on) or for one access only (then the next run follows at once). The same command
    /// again must give the right content. And whenever the first sector is the new one,
    /// everything else is right already.
    #[test]
    fn after_an_abort_at_any_point_the_same_command_repairs_the_chip() {
        let old = sample::image(128, 1);
        // Differs in four sectors, or this would take minutes. All are written alike.
        let mut new = old.clone();
        for at in [0x2100, 0x16500, 0x17500] {
            new[at] ^= 0x5a;
        }
        sample::seal(&mut new);
        let abort = |lifetime, glitch| {
            let folder = Folder::new();
            let change = move |card: &mut Card| (card.lifetime, card.glitch) = (lifetime, glitch);
            with(
                holding(BY25D10, &old),
                true,
                true,
                &change,
                |target, console| install(target, &job(Kind::Flash, &new, &folder), console),
            )
        };
        let whole = abort(Some(u32::MAX), None);
        whole.result.unwrap();
        let accesses = u32::MAX - whole.card.lifetime.unwrap();
        let changed = AtomicU32::new(0);
        let try_at = |at: u32| {
            for (lifetime, glitch) in [(Some(at), None), (None, Some(at))] {
                let done = abort(lifetime, glitch);
                let state = &done.card.flash;
                assert!(state[..0x1000] != new[..0x1000] || state[0x1000..] == new[0x1000..]);
                let complete = image::check(state).problems.is_empty();
                assert!(!complete || *state == old || *state == new, "access {at}");
                // A page that was cut off can only be the last one of the drivers.
                let mut cut_page = state.clone();
                if state[0x2100..0x17000] == new[0x2100..0x17000] {
                    cut_page[0x2000..0x2100].copy_from_slice(&new[0x2000..0x2100]);
                }
                let end = sample::PROGRAM;
                assert!(
                    drivers_are_no_mixture(&cut_page, &old, &new, end),
                    "access {at}"
                );
                match done.result {
                    Ok(()) => assert!(*state == new),
                    Err(Error::Changed(_)) => _ = changed.fetch_add(1, Ordering::Relaxed),
                    Err(_) => assert!(*state == old, "access {at}"),
                }
                let card = match lifetime {
                    Some(_) => done.card.power_cycle(),
                    None => done.card,
                };
                let folder = Folder::new();
                let again = flash(card, &new, &folder);
                again.result.unwrap();
                assert!(again.card.flash == new && !again.card.enabled);
            }
        };
        const THREADS: u32 = 8;
        const POINTS: u32 = 160;
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let points = (thread..POINTS).step_by(THREADS as usize);
                let try_at = &try_at;
                scope.spawn(move || points.for_each(|point| try_at(accesses / POINTS * point)));
            }
        });
        assert!(changed.into_inner() > 100);
    }

    /// Writes every pair of real images over each other. Needs a folder with .ROM files.
    #[test]
    fn real_images_can_replace_each_other() {
        let Ok(folder) = std::env::var("ASM1166_TEST_IMAGES") else {
            return;
        };
        let mut images = vec![];
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|end| end == "ROM") {
                let content = fs::read(&path).unwrap();
                let report = image::check(&content);
                assert_eq!(report.problems, Vec::<String>::new(), "{path:?}");
                assert!(report.known_lanes, "{path:?}");
                println!(
                    "{:?}: {} {:?}",
                    path.file_name().unwrap(),
                    version_text(report.version.unwrap()),
                    report.driver
                );
                images.push((content, report.size));
            }
        }
        assert!(images.len() > 1);
        let pairs = |(old, _): &(Vec<u8>, usize)| {
            for (new, size) in &images {
                let work = Folder::new();
                let card = holding(SIZES[2], old);
                let before = card.flash.clone();
                let done = flash(card, new, &work);
                done.result.unwrap();
                assert!(done.card.flash[..*size] == new[..*size]);
                assert!(done.card.flash[*size..] == before[*size..]);
            }
        };
        std::thread::scope(|scope| {
            for old in &images {
                scope.spawn(|| pairs(old));
            }
        });
        println!("{} pairs written and checked", images.len().pow(2));
    }
}
