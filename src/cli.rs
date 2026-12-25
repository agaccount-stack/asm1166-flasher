//! Arguments, files and the terminal.

use crate::{
    commands::{self, Console},
    error::Error,
    image::{self, Driver, version_text},
};
use clap::{Args, Parser, Subcommand};
use std::{
    fs::File,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

/// Reads and writes the firmware of SATA cards with the chip ASMedia ASM1166.
#[derive(Debug, Parser)]
#[command(version, max_term_width = 100, after_help = EXIT_CODES)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

const EXIT_CODES: &str = "Exit codes:
  0  done
  1  error, nothing was written (verify: also if the contents differ)
  2  refused, nothing was written
  3  the flash chip was changed, but something went wrong. Read the message";

#[derive(Debug, Args)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct CardArgs {
    /// PCI address of the card, for example 0000:01:00.0. Needed only if there are several
    #[arg(long, value_name = "ADDRESS")]
    device: Option<String>,
}

#[derive(Debug, Args)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct WriteArgs {
    #[command(flatten)]
    card: CardArgs,
    /// Where to save the present content of the flash chip. Default: a new file in the current
    /// folder
    #[arg(long, value_name = "FILE")]
    backup: Option<PathBuf>,
    /// Remove the write protection of the flash chip, if there is one
    #[arg(long)]
    unprotect: bool,
    /// Do not ask before writing
    #[arg(long)]
    yes: bool,
}

#[derive(Debug, Subcommand)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum Command {
    /// Show the ASM1166 cards in this PC and the firmware they run
    List,
    /// Check a firmware file. Needs no card and no root
    Check {
        /// Firmware file
        image: PathBuf,
    },
    /// Read the ID of the card's flash chip
    Identify {
        #[command(flatten)]
        card: CardArgs,
    },
    /// Save the whole flash chip to a new file
    Backup {
        /// New file. It must not exist yet
        file: PathBuf,
        #[command(flatten)]
        card: CardArgs,
    },
    /// Compare the flash chip with a file. Writes nothing
    Verify {
        /// Firmware file or backup
        file: PathBuf,
        #[command(flatten)]
        card: CardArgs,
    },
    /// Write a firmware image
    Flash {
        /// Firmware file
        image: PathBuf,
        #[command(flatten)]
        options: WriteArgs,
    },
    /// Write a full backup back, byte for byte
    Restore {
        /// File made by backup, flash or restore
        #[arg(value_name = "BACKUP")]
        backup_file: PathBuf,
        #[command(flatten)]
        options: WriteArgs,
    },
}

/// A closed terminal or pipe is no reason to stop, so errors of the output are ignored.
struct Terminal {
    yes: bool,
}

impl Console for Terminal {
    fn say(&mut self, text: &str) {
        let _ = writeln!(io::stdout(), "{text}");
    }

    fn confirm(&mut self) -> Result<bool, Error> {
        if self.yes {
            return Ok(true);
        }
        if !io::stdin().is_terminal() {
            return Err(Error::refused(
                "there is no terminal to ask you. Use --yes to write without a question",
            ));
        }
        let mut out = io::stdout();
        let _ = write!(out, "\nType yes to write to the card: ").and_then(|()| out.flush());
        let mut answer = String::new();
        io::stdin()
            .lock()
            .read_line(&mut answer)
            .map_err(|error| Error::failed(format!("cannot read your answer: {error}")))?;
        Ok(answer.trim() == "yes")
    }
}

pub fn main_entry() -> ExitCode {
    let command = Cli::parse().command;
    let writes = matches!(command, Command::Flash { .. } | Command::Restore { .. });
    let Err(error) = run(command) else {
        return ExitCode::SUCCESS;
    };
    let (word, end) = match error {
        Error::Failed(_) => ("Error", "\nNothing was written to the flash chip."),
        Error::Refused(_) => ("Refused", "\nNothing was written to the flash chip."),
        Error::Changed(_) => ("ERROR", ""),
    };
    let end = if writes { end } else { "" };
    let _ = writeln!(io::stderr(), "{word}: {error}{end}");
    ExitCode::from(error.exit_code())
}

fn run(command: Command) -> Result<(), Error> {
    match command {
        Command::Check { image } => check(&image, &mut Terminal { yes: false }),
        other => run_with_card(other),
    }
}

#[cfg(not(target_os = "linux"))]
fn run_with_card(_: Command) -> Result<(), Error> {
    Err(Error::refused(
        "this command works only on Linux. On this system only check works",
    ))
}

#[cfg(target_os = "linux")]
fn run_with_card(command: Command) -> Result<(), Error> {
    use crate::commands::{Job, Kind};

    let open = |card: &CardArgs| crate::card::Card::open(card.device.as_deref());
    let write = |kind: Kind, path: &Path, options: WriteArgs| {
        let content = read_file(path)?;
        let report = image::check(&content);
        commands::refuse_bad_image(kind, &report)?;
        let mut card = open(&options.card)?;
        let device = card.device().clone();
        let job = Job {
            running: device.running_version(),
            backup: options.backup.as_deref(),
            unprotect: options.unprotect,
            ..Job::new(kind, path, &content, report, &device.bdf)
        };
        commands::install(&mut card, &job, &mut Terminal { yes: options.yes })
    };
    let mut terminal = Terminal { yes: false };
    match command {
        Command::Check { image } => check(&image, &mut terminal),
        Command::List => list(&mut terminal),
        Command::Identify { card } => commands::identify(&mut open(&card)?, &mut terminal),
        Command::Backup { file, card } => commands::backup(&mut open(&card)?, &file, &mut terminal),
        Command::Verify { file, card } => {
            let content = read_file(&file)?;
            commands::verify(&mut open(&card)?, &content, &mut terminal)
        }
        Command::Flash { image, options } => write(Kind::Flash, &image, options),
        Command::Restore {
            backup_file,
            options,
        } => write(Kind::Restore, &backup_file, options),
    }
}

#[cfg(target_os = "linux")]
fn list(console: &mut dyn Console) -> Result<(), Error> {
    use crate::pci;
    let devices = pci::discover(Path::new(pci::DEVICES))?;
    if devices.is_empty() {
        console.say("No ASM1166 card found (PCI ID 1b21:1166).");
    }
    for device in devices {
        console.say(device.describe().trim_end());
    }
    Ok(())
}

/// The biggest flash chip that 24-bit addresses can reach.
const LONGEST_FILE: u64 = 16 * 1024 * 1024;

fn read_file(path: &Path) -> Result<Vec<u8>, Error> {
    let mut content = vec![];
    File::open(path)
        .and_then(|file| file.take(LONGEST_FILE + 1).read_to_end(&mut content))
        .map_err(|error| Error::failed(format!("cannot read {}: {error}", path.display())))?;
    if content.len() as u64 > LONGEST_FILE {
        return Err(Error::refused(format!(
            "{} is larger than any flash chip that this tool knows",
            path.display()
        )));
    }
    Ok(content)
}

fn check(path: &Path, console: &mut dyn Console) -> Result<(), Error> {
    let file = read_file(path)?;
    console.say(&check_text(path, &file));
    if image::check(&file).problems.is_empty() {
        Ok(())
    } else {
        Err(Error::refused("do not write this file to a card"))
    }
}

fn check_text(path: &Path, file: &[u8]) -> String {
    let report = image::check(file);
    let mut lines = vec![
        format!("File:        {}", path.display()),
        format!("Size:        {} bytes", file.len()),
        format!("SHA-256:     {}", image::sha256(file)),
    ];
    if let Some(version) = report.version {
        lines.push(format!("Firmware:    {}", version_text(version)));
    }
    lines.push(format!(
        "UEFI driver: {}",
        match report.driver {
            Driver::None => "none".into(),
            Driver::Unknown => "unknown".into(),
            Driver::Known { release, faulty } => format!(
                "from firmware {release}, {} on disks larger than 2 TiB",
                if faulty {
                    "with the fault"
                } else {
                    "without the fault"
                }
            ),
        }
    ));
    if report.problems.is_empty() {
        if report.size < file.len() {
            lines.push(format!(
                "Only the first {} bytes are the image (SHA-256 {}). {}",
                report.size,
                image::sha256(&file[..report.size]),
                if report.data_behind {
                    "Behind it the file holds other data, which flash does not write."
                } else {
                    "The rest of the file is blank."
                }
            ));
        }
        lines.push(
            "\nThis is a complete ASM1166 image. All its checksums are right.\nThe check does not show whether the firmware works well."
                .into(),
        );
    } else {
        lines.push(format!("\nProblems:\n{}", commands::problem_list(&report)));
    }
    lines.extend(
        commands::warnings(&report)
            .iter()
            .map(|text| format!("\n{text}")),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::sample;
    use clap::CommandFactory;

    #[test]
    fn arguments_are_as_documented() {
        Cli::command().debug_assert();
        for (line, good) in [
            ("list", true),
            ("check a.rom", true),
            ("identify --device 01:00.0", true),
            ("backup a.rom --device 0000:01:00.0", true),
            ("verify a.rom", true),
            ("flash a.rom --backup b.rom --unprotect --yes", true),
            ("restore a.rom --yes", true),
            ("check a.rom --device 01:00.0", false),
            ("identify --yes", false),
            ("flash", false),
            ("erase", false),
            ("", false),
        ] {
            let words = ["asm1166-flasher"]
                .into_iter()
                .chain(line.split_whitespace());
            assert_eq!(Cli::try_parse_from(words).is_ok(), good, "{line}");
        }
    }

    #[test]
    fn a_good_file_is_described() {
        let mut file = sample::image(128, 0);
        let text = check_text(Path::new("a.rom"), &file);
        assert!(text.contains("Firmware:    221118-0000-00"), "{text}");
        assert!(text.contains("All its checksums are right"), "{text}");
        assert!(text.contains("does not know the UEFI driver"), "{text}");
        file.resize(0x80000, 0xff);
        let text = check_text(Path::new("a.rom"), &file);
        assert!(text.contains("Only the first 131072 bytes"), "{text}");
        assert!(text.contains("rest of the file is blank"), "{text}");
        assert!(!text.contains("WARNING"), "{text}");
        assert!(text.contains("settings for the PCIe lanes"), "{text}");
        file[0x40000] = 0;
        let text = check_text(Path::new("a.rom"), &file);
        assert!(text.contains("complete ASM1166 image"), "{text}");
        assert!(text.contains("holds other data"), "{text}");
    }

    #[test]
    fn releases_with_bad_reports_are_named() {
        for (release, trouble) in [
            ([0x22, 0x11, 0x18, 0, 0x3e, 0], "lost disks"),
            ([0x22, 0x11, 0x18, 0, 0x48, 0], "lost disks"),
            ([0x19, 0x11, 0x14, 0, 0, 0], "not found any more"),
        ] {
            let mut file = sample::image(128, 0);
            file[sample::PROGRAM + 0x10..][..6].copy_from_slice(&release);
            sample::seal(&mut file);
            let text = check_text(Path::new("a.rom"), &file);
            assert!(text.contains("complete ASM1166 image"), "{text}");
            assert!(text.contains("WARNING") && text.contains(trouble), "{text}");
        }
    }

    #[test]
    fn a_bad_file_is_never_called_complete() {
        let mut file = sample::image(128, 0);
        file[0x11c] ^= 1;
        let text = check_text(Path::new("a.rom"), &file);
        assert!(!text.contains("complete"), "{text}");
        assert_eq!(text.matches("\n  - ").count(), 3, "{text}");
    }
}
