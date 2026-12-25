//! The only code that changes the flash chip.
//!
//! It rewrites the 4 KiB sectors that differ, from the highest address down and the first
//! sector last. The first sector holds the checksums of an image, so a chip whose power
//! failed half way holds an image that does not match them.
//!
//! The PC does not look at these checksums. It runs the drivers for the PC if it finds their
//! header at 0x2000. So if anything in them changes, that sector is erased before all others
//! and written after them: a mixture of old and new drivers never has a header.

use crate::{
    error::Error,
    image::OPTION_ROMS,
    mmio::RegisterIo,
    session::{READ_OPCODE, Session, SessionError, Touched},
    spi_ctrl::Clock,
};
use std::{
    cmp::Reverse,
    ops::Range,
    time::{Duration, Instant},
};

const SECTOR_SIZE: usize = 0x1000;
const PAGE_SIZE: usize = 0x100;

// Status register: a write is in progress, writing is enabled.
pub const BUSY: u8 = 0x01;
pub const ENABLED: u8 = 0x02;

/// Number of a 4 KiB sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sector(u16);

impl Sector {
    const FIRST: Self = Self(0);
    /// Holds the header of the drivers for the PC in its first page.
    const DRIVERS: Self = Self((OPTION_ROMS / SECTOR_SIZE) as u16);

    fn start(self) -> usize {
        usize::from(self.0) * SECTOR_SIZE
    }

    fn range(self) -> Range<usize> {
        self.start()..self.start() + SECTOR_SIZE
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Erase `Sector::DRIVERS` before anything else.
    hide_drivers: bool,
    /// To be rewritten, in this order.
    sectors: Vec<Sector>,
}

impl Plan {
    /// How many sectors are rewritten.
    pub fn len(&self) -> usize {
        self.sectors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sectors.is_empty()
    }
}

/// What to do to turn `old` into `new`, whose drivers for the PC end before `drivers_end`.
pub fn plan(old: &[u8], new: &[u8], drivers_end: usize) -> Plan {
    assert_eq!(old.len(), new.len());
    assert_eq!(old.len() % SECTOR_SIZE, 0);
    let count = (old.len() / SECTOR_SIZE) as u16;
    let differs = |sector: &Sector| old[sector.range()] != new[sector.range()];
    let hide_drivers = (Sector::DRIVERS.0..count)
        .map(Sector)
        .take_while(|sector| sector.start() < drivers_end)
        .any(|sector| differs(&sector));
    let mut sectors: Vec<_> = (0..count)
        .map(Sector)
        .filter(|sector| differs(sector) || hide_drivers && *sector == Sector::DRIVERS)
        .collect();
    sectors.sort_by_key(|sector| {
        let last = *sector == Sector::FIRST;
        let last_but_one = *sector == Sector::DRIVERS;
        (last, last_but_one, Reverse(sector.0))
    });
    Plan {
        hide_drivers,
        sectors,
    }
}

/// The complete list of commands that can change the chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteCommand<'a> {
    Enable,
    Disable,
    /// Clear all protection bits.
    Unprotect,
    /// Write one of the 16 pages of a sector.
    Program(Sector, u8, &'a [u8]),
    Erase(Sector),
}

impl WriteCommand<'_> {
    fn bytes(self) -> Vec<u8> {
        let address = |sector: Sector, page: u8| {
            let [_, high, middle, low] =
                (sector.start() as u32 | u32::from(page % 16) << 8).to_be_bytes();
            [high, middle, low]
        };
        match self {
            Self::Enable => vec![0x06],
            Self::Disable => vec![0x04],
            Self::Unprotect => vec![0x01, 0x00],
            Self::Program(sector, page, data) => {
                [&[0x02], &address(sector, page)[..], data].concat()
            }
            Self::Erase(sector) => [&[0x20], &address(sector, 0)[..]].concat(),
        }
    }

    fn touches(self) -> Touched {
        match self {
            Self::Enable | Self::Disable => Touched::Nothing,
            Self::Unprotect => Touched::Protection,
            Self::Program(..) | Self::Erase(_) => Touched::Data,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub program: Duration,
    /// For an erase and for a write to the status register.
    pub erase: Duration,
}

/// ASMedia's updater allows 1 s for a page. Data sheets give at most a few milliseconds
/// for a page and a few hundred for a sector.
pub const LIMITS: Limits = Limits {
    program: Duration::from_secs(1),
    erase: Duration::from_secs(3),
};

/// Turn the content of the chip from `old`, which was read just before, into `new`. `plan`
/// was made from these two. The caller holds the bus and gives it back afterwards.
pub fn rewrite<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    old: &[u8],
    new: &[u8],
    plan: &Plan,
    unprotect: bool,
    limits: Limits,
) -> Result<(), Error> {
    if let Some(at) = telling_place(old)
        && read_in_pieces(spi, at)? != old[at..at + 4]
    {
        return Err(Error::failed(
            "a command that is sent in pieces does not work on this card",
        ));
    }
    if unprotect {
        remove_protection(spi, limits)?;
    }
    if plan.hide_drivers {
        erase_sector(spi, Sector::DRIVERS, limits)?;
    }
    for &sector in &plan.sectors {
        write_sector(spi, sector, &new[sector.range()], limits)?;
    }
    match difference(&spi.read_chip()?, new, 0) {
        Some(difference) => Err(Error::failed(format!(
            "the last check of the whole chip failed: {difference}"
        ))),
        None => Ok(()),
    }
}

fn write_sector<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    sector: Sector,
    content: &[u8],
    limits: Limits,
) -> Result<(), Error> {
    erase_sector(spi, sector, limits)?;
    if sector == Sector::DRIVERS {
        // The PC runs the drivers if it finds the header in the first page. So that page
        // comes last, and only if the rest is right.
        let (header, rest) = content.split_at(PAGE_SIZE);
        program_pages(spi, sector, 1, rest, limits)?;
        verify(spi, sector, &[&[0xff; PAGE_SIZE], rest].concat())?;
        program_pages(spi, sector, 0, header, limits)?;
    } else {
        program_pages(spi, sector, 0, content, limits)?;
    }
    verify(spi, sector, content)
}

/// Write the pages that are not blank, beginning with page `first` of a blank sector.
fn program_pages<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    sector: Sector,
    first: u8,
    content: &[u8],
    limits: Limits,
) -> Result<(), Error> {
    for (page, data) in (first..).zip(content.chunks(PAGE_SIZE)) {
        if data.iter().any(|byte| *byte != 0xff) {
            change(spi, WriteCommand::Program(sector, page, data), limits)?;
        }
    }
    Ok(())
}

fn erase_sector<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    sector: Sector,
    limits: Limits,
) -> Result<(), Error> {
    change(spi, WriteCommand::Erase(sector), limits)?;
    // Old content that an erase left alone is better than a mixture.
    verify(spi, sector, &[0xff; SECTOR_SIZE])
}

fn remove_protection<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    limits: Limits,
) -> Result<(), Error> {
    change(spi, WriteCommand::Unprotect, limits)
        .map_err(|error| Error::failed(format!("the write protection was not removed: {error}")))
}

/// Switch off writing that an interrupted run left switched on. Changes no stored data.
pub fn clear_leftover_enable<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    before: u8,
) -> Result<(), Error> {
    send(spi, WriteCommand::Disable)?;
    let status = settled_status(spi, LIMITS.erase)?;
    if status != before & !ENABLED {
        return Err(Error::failed(format!(
            "writing is switched on in the flash chip and cannot be switched off (status register {status:#04x})"
        )));
    }
    Ok(())
}

fn verify<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    sector: Sector,
    expected: &[u8],
) -> Result<(), Error> {
    let mut actual = vec![0; expected.len()];
    spi.read(sector.start() as u32, &mut actual)?;
    difference(&actual, expected, sector.start()).map_or(Ok(()), |difference| {
        Err(Error::failed(format!(
            "a 4 KiB sector does not hold what was written: {difference}"
        )))
    })
}

/// Switch writing on, send one command, wait until it is done and leave writing
/// switched off. With writing on, a following read command that went wrong could be
/// taken for a page program.
fn change<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    command: WriteCommand,
    limits: Limits,
) -> Result<(), Error> {
    let outcome = write(spi, command, limits);
    let status = settled_status(spi, limits.erase);
    if let (Ok(()), Ok(0)) = (&outcome, &status) {
        return Ok(());
    }
    // Unless it reports ready, the chip gets nothing but status requests. When it
    // finishes, it switches writing off by itself.
    if status.is_ok() {
        let _ = send(spi, WriteCommand::Disable);
    }
    outcome?;
    Err(Error::failed(format!(
        "the status register was {:#04x} after the step, not 0",
        status?
    )))
}

/// The only place that switches writing on.
fn write<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    command: WriteCommand,
    limits: Limits,
) -> Result<(), Error> {
    let expected = match command {
        // The protection bits are still set.
        WriteCommand::Unprotect => spi.status()? | ENABLED,
        _ => ENABLED,
    };
    send(spi, WriteCommand::Enable)?;
    let status = spi.status()?;
    if status != expected {
        return Err(Error::failed(format!(
            "write enable gave status {status:#04x}, not {expected:#04x}; the command was not sent"
        )));
    }
    let limit = match command {
        WriteCommand::Program(..) => limits.program,
        _ => limits.erase,
    };
    send(spi, command)?;
    wait_until_ready(spi, limit)
}

/// One chip-select period without an answer. Deselecting after a transport
/// failure can still commit a partial page; never assume the old data survived.
fn send<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    command: WriteCommand,
) -> Result<(), SessionError> {
    let bytes = command.bytes();
    spi.touch(command.touches());
    let mut controller = spi.controller_with_bus()?;
    controller.start()?;
    let transfer = bytes
        .chunks(4)
        .try_for_each(|chunk| controller.write(chunk));
    let terminate = controller.terminate();
    transfer?;
    terminate?;
    Ok(())
}

/// The last four bytes in a row that all differ from each other. No fixed place would do:
/// an aborted run can leave any sector blank. A blank chip has none.
fn telling_place(chip: &[u8]) -> Option<usize> {
    let all_differ = |word: &[u8; 4]| (1..4).all(|at| !word[..at].contains(&word[at]));
    let last = chip.as_chunks().0.iter().rposition(all_differ)?;
    Some(last * 4)
}

/// A read command sent in pieces, at a place with known content. It shows that the
/// register checks between pieces do not disturb a command, before the pieces are
/// data to be written.
fn read_in_pieces<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    place: usize,
) -> Result<Vec<u8>, SessionError> {
    let [_, high, middle, low] = (place as u32).to_be_bytes();
    let pieces: [&[u8]; 3] = [&[READ_OPCODE], &[high, middle], &[low]];
    let mut controller = spi.controller_with_bus()?;
    controller.start()?;
    let answer = pieces
        .iter()
        .try_for_each(|piece| controller.write(piece))
        .and_then(|()| controller.read(4));
    let terminate = controller.terminate();
    let answer = answer?;
    terminate?;
    Ok(answer)
}

fn wait_until_ready<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    limit: Duration,
) -> Result<(), Error> {
    let started = Instant::now();
    while spi.status()? & BUSY != 0 {
        if started.elapsed() > limit {
            return Err(Error::failed(format!(
                "the flash chip still reports a write in progress after {} ms",
                limit.as_millis()
            )));
        }
        std::thread::sleep(Duration::from_micros(50));
    }
    Ok(())
}

/// The status register of a chip that is ready. It has to say so twice: after an
/// error the first answer may still belong to a command that had not ended.
fn settled_status<R: RegisterIo, C: Clock>(
    spi: &mut Session<R, C>,
    limit: Duration,
) -> Result<u8, Error> {
    wait_until_ready(spi, limit)?;
    wait_until_ready(spi, limit)?;
    Ok(spi.status()?)
}

/// `start` is the address of the first byte of both.
pub fn difference(actual: &[u8], expected: &[u8], start: usize) -> Option<String> {
    let differs = |at: &usize| actual.get(*at) != expected.get(*at);
    let length = expected.len().max(actual.len());
    let first = (0..length).find(differs)?;
    let last = (0..length).rfind(differs)?;
    let count = (first..=last).filter(differs).count();
    let (first, last) = (start + first, start + last);
    if count == 1 {
        return Some(format!("1 byte differs, at {first:#x}"));
    }
    Some(format!(
        "{count} bytes differ, the first at {first:#x}, the last at {last:#x}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chips,
        simulated_card::{Card, Fault, session},
    };

    /// Only for a chip that is not expected to answer. A busy computer can take a test
    /// off the processor for longer than this; everywhere else the real `LIMITS` hold.
    const QUICK: Limits = Limits {
        program: Duration::from_millis(20),
        erase: Duration::from_millis(20),
    };
    const BY25D10: [u8; 3] = [0x68, 0x40, 0x11];
    const READS: [u8; 3] = [0x9f, 0x05, 0x03];
    const NONE: [Vec<u8>; 0] = [];
    const CHIP_SIZE: usize = 0x20000;
    /// Here the program begins, as in release 221118.
    const PROGRAM: usize = 0x16000;

    /// Start addresses of all sectors, in the order of writing.
    fn places() -> Vec<usize> {
        let others = (0x3000..CHIP_SIZE).step_by(4096).rev();
        others.chain([0x1000, 0x2000, 0]).collect()
    }

    /// Content for a 128 KiB chip, and a card that holds it.
    fn filled_card() -> (Vec<u8>, Card) {
        let mut card = Card::with_chip(BY25D10);
        card.flash = Card::new().flash[..CHIP_SIZE].to_vec();
        (card.flash.clone(), card)
    }

    /// Other content that differs in every sector, where it uses three pages.
    fn other(content: &[u8]) -> Vec<u8> {
        other_in(content, &places())
    }

    fn other_in(content: &[u8], places: &[usize]) -> Vec<u8> {
        let mut other = content.to_vec();
        for &start in places {
            for (page, data) in other[start..start + 4096].chunks_mut(256).enumerate() {
                match page {
                    0 | 2 | 15 => data.iter_mut().for_each(|byte| *byte ^= 0x5a),
                    _ => data.fill(0xff),
                }
            }
        }
        other
    }

    fn attempt(new: &[u8], unprotect: bool, card: Card) -> (Result<(), Error>, Card) {
        let silent = card.fault == Some(Fault::NeverReady);
        let limits = if silent { QUICK } else { LIMITS };
        let old = card.flash.clone();
        let chip = chips::find(card.id).unwrap();
        let plan = plan(&old, new, PROGRAM);
        let (mut spi, card) = session(card);
        spi.set_chip(chip);
        let result = spi
            .acquire_grant()
            .map_err(Error::from)
            .and_then(|()| rewrite(&mut spi, &old, new, &plan, unprotect, limits));
        drop(spi);
        let card = std::rc::Rc::into_inner(card).unwrap().into_inner();
        (result, card)
    }

    fn write_commands(card: &Card) -> Vec<Vec<u8>> {
        let mut commands = card.commands.clone();
        commands.retain(|command| !READS.contains(&command[0]));
        commands
    }

    fn erase(start: usize) -> [Vec<u8>; 2] {
        let command = vec![0x20, (start >> 16) as u8, (start >> 8) as u8, 0];
        [vec![0x06], command]
    }

    /// The commands that write `content` into these sectors, spelled out byte by byte.
    fn expected_commands(content: &[u8], sectors: &[usize]) -> Vec<Vec<u8>> {
        let mut commands = vec![];
        for start in sectors {
            commands.extend(erase(*start));
            let mut pages: Vec<_> = (*start..start + 4096).step_by(256).collect();
            if *start == 0x2000 {
                // The page with the header comes last.
                pages.retain(|at| *at != 0x2000);
                pages.push(0x2000);
            }
            for at in pages {
                let data = &content[at..at + 256];
                if data != [0xff; 256] {
                    let header = [0x02, (at >> 16) as u8, (at >> 8) as u8, 0];
                    commands.extend([vec![0x06], [&header, data].concat()]);
                }
            }
        }
        commands
    }

    #[test]
    fn commands_are_exactly_these_bytes() {
        assert_eq!(WriteCommand::Enable.bytes(), [0x06]);
        assert_eq!(WriteCommand::Disable.bytes(), [0x04]);
        assert_eq!(WriteCommand::Unprotect.bytes(), [0x01, 0x00]);
        for (sector, address) in [
            (Sector(0x1ff), [0x1f, 0xf0, 0]), // the last one of 2 MiB
            (Sector(0x1f), [1, 0xf0, 0]),
            (Sector(0x10), [1, 0, 0]),
            (Sector(0x0f), [0, 0xf0, 0]),
            (Sector(2), [0, 0x20, 0]),
            (Sector(0), [0, 0, 0]),
        ] {
            let [high, middle, low] = address;
            assert_eq!(
                WriteCommand::Erase(sector).bytes(),
                [0x20, high, middle, low]
            );
            for page in 0..16 {
                let command = WriteCommand::Program(sector, page, &[0xaa, 0xbb]);
                assert_eq!(
                    command.bytes(),
                    [0x02, high, middle + page, low, 0xaa, 0xbb]
                );
            }
        }
    }

    #[test]
    fn only_sectors_that_differ_are_planned_and_the_first_one_comes_last() {
        for size in [0x20000, 0x40000, 0x80000, 0x200000] {
            let old = vec![0xff; size];
            assert!(plan(&old, &old, PROGRAM).is_empty());
            let last = (size / 4096 - 1) as u16;
            let planned = |places: &[usize], drivers_end| {
                let mut new = old.clone();
                places.iter().for_each(|at| new[*at] = 0);
                let plan = plan(&old, &new, drivers_end);
                let sectors: Vec<_> = plan.sectors.iter().map(|sector| sector.0).collect();
                (plan.hide_drivers, sectors)
            };
            // The drivers do not change.
            assert_eq!(
                planned(&[0, 0x1fff, 0x16000, 0x18000, size - 1], PROGRAM),
                (false, vec![last, 0x18, 0x16, 1, 0])
            );
            // They change, in their first sector or in others only.
            assert_eq!(
                planned(&[0, 0x1fff, 0x2000, 0x5000, 0x18000], PROGRAM),
                (true, vec![0x18, 5, 1, 2, 0])
            );
            for at in [0x3000, 0x15fff] {
                let sector = (at / 4096) as u16;
                assert_eq!(planned(&[at], PROGRAM), (true, vec![sector, 2]));
            }
            // A sector that holds the end of the drivers and the start of the program.
            assert_eq!(planned(&[0x16800], 0x16400), (true, vec![0x16, 2]));
            assert_eq!(planned(&[0x17000], 0x16400), (false, vec![0x17]));
            // Not an image, so everything from 0x2000 on counts.
            assert_eq!(planned(&[size - 1], size), (true, vec![last, 2]));
            assert_eq!(planned(&[0x1fff], size), (false, vec![1]));
        }
    }

    #[test]
    fn the_place_for_the_test_read_has_four_different_bytes() {
        let mut chip = vec![0xff; 4096];
        assert_eq!(telling_place(&chip), None);
        chip[0x100..0x108].copy_from_slice(&[1, 2, 3, 1, 9, 9, 8, 7]);
        assert_eq!(telling_place(&chip), None);
        chip[0x82..0x86].copy_from_slice(&[1, 2, 3, 4]); // not at a multiple of four
        assert_eq!(telling_place(&chip), None);
        chip[0x40..0x44].copy_from_slice(&[4, 3, 2, 1]);
        chip[0x20..0x24].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(telling_place(&chip), Some(0x40));
    }

    #[test]
    fn content_can_be_written_and_reversed() {
        let (old, mut card) = filled_card();
        let new = other(&old);
        for content in [&new, &old] {
            let (result, done) = attempt(content, false, card);
            result.unwrap();
            assert!(done.flash == *content);
            assert!(!done.enabled && !done.granted());
            let expected = [&erase(0x2000)[..], &expected_commands(content, &places())].concat();
            assert!(write_commands(&done) == expected);
            card = done.power_cycle();
        }
    }

    #[test]
    fn without_a_change_of_the_drivers_nothing_extra_is_erased() {
        let (old, card) = filled_card();
        let places = [0x1f000, 0x16000, 0x1000, 0];
        let new = other_in(&old, &places);
        let (result, card) = attempt(&new, false, card);
        result.unwrap();
        assert!(card.flash == new);
        assert!(write_commands(&card) == expected_commands(&new, &places));
    }

    #[test]
    fn sectors_that_are_right_already_are_left_alone() {
        let (old, mut card) = filled_card();
        let new = other(&old);
        card.flash = new.clone();
        card.flash[0x16000..0x17000].fill(0x12);
        let (result, card) = attempt(&new, false, card);
        result.unwrap();
        assert!(card.flash == new);
        assert!(write_commands(&card) == expected_commands(&new, &[0x16000]));
    }

    /// Two register behaviours that a real card did not show, and a possible side effect
    /// of checking for them.
    #[test]
    fn unexpected_register_behaviour_stops_before_any_write_command() {
        for fault in [
            Fault::DataNotReadable,
            Fault::SendBitHidden,
            Fault::CheckSendsAgain,
        ] {
            let (old, mut card) = filled_card();
            card.fault = Some(fault);
            let (result, card) = attempt(&other(&old), false, card);
            assert!(result.is_err(), "{fault:?}");
            assert_eq!(write_commands(&card), NONE, "{fault:?}");
        }
    }

    #[test]
    fn a_chip_that_misbehaves_is_reported_and_left_with_writing_off() {
        for (fault, reason) in [
            (Fault::IgnoresEnable, "the command was not sent"),
            (Fault::NeverReady, "still reports a write"),
            (Fault::StaysEnabled, "was 0x02 after the step"),
            (Fault::AlsoChanges(0x1823), "1 byte differs, at 0x1823"),
        ] {
            let (old, mut card) = filled_card();
            card.fault = Some(fault);
            // Leave sector 1 alone, so that only the last check can see `AlsoChanges`.
            let places: Vec<_> = places().into_iter().filter(|at| *at != 0x1000).collect();
            let (result, card) = attempt(&other_in(&old, &places), false, card);
            let error = result.unwrap_err().to_string();
            assert!(error.contains(reason), "{fault:?}: {error}");
            assert!(!card.granted() && !card.enabled, "{fault:?}");
            if fault == Fault::IgnoresEnable {
                assert_eq!(write_commands(&card), [vec![0x06], vec![0x04]]);
                assert!(card.flash == old);
            }
            if fault == Fault::StaysEnabled {
                let write = |sent: &Vec<u8>| [0x02, 0x20].contains(&sent[0]);
                let first = card.commands.iter().position(write).unwrap();
                let later = &card.commands[first..];
                assert!(later.iter().all(|sent| sent[0] != 0x03), "read while on");
            }
        }
    }

    /// A byte that cannot be erased stops the run before anything is programmed, a
    /// byte that cannot be programmed stops it before the next sector.
    #[test]
    fn a_sector_that_did_not_take_its_content_stops_the_run() {
        let (old, _) = filled_card();
        let new = other_in(&old, &[0x1f000, 0x1e000]);
        for (from, to, commands) in [
            (&old, &new, 2),      // enable, erase
            (&new, &old, 2 + 32), // blank before, so only the pages show it
        ] {
            let mut card = filled_card().1;
            card.flash = from.clone();
            card.fault = Some(Fault::StuckByte(0x1f123));
            let (result, card) = attempt(to, false, card);
            let error = result.unwrap_err().to_string();
            assert!(error.contains("1 byte differs, at 0x1f123"), "{error}");
            assert_eq!(write_commands(&card).len(), commands);
            assert!(card.flash[..0x1f000] == from[..0x1f000]);
        }
    }

    #[test]
    fn the_header_of_the_drivers_is_written_only_if_the_rest_of_its_sector_is_right() {
        let (mut old, mut card) = filled_card();
        old[0x2600] = 0xff;
        card.flash = old.clone();
        card.fault = Some(Fault::StuckByte(0x2600));
        let mut new = other_in(&old, &[0x2000]);
        new[0x2600] = 0x12;
        let (result, card) = attempt(&new, false, card);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("1 byte differs, at 0x2600"), "{error}");
        assert!(card.flash[0x2000..0x2100].iter().all(|byte| *byte == 0xff));
    }

    #[test]
    fn protection_is_removed_before_the_first_erase() {
        let (old, mut card) = filled_card();
        card.protection = 0x8c;
        let new = other_in(&old, &[0x17000]);
        let (result, card) = attempt(&new, true, card);
        result.unwrap();
        assert!(card.flash == new && card.protection == 0);
        let unprotect = [vec![0x06], vec![0x01, 0x00]];
        let expected = [&unprotect[..], &expected_commands(&new, &[0x17000])].concat();
        assert!(write_commands(&card) == expected);
    }

    #[test]
    fn a_chip_that_keeps_its_protection_gets_no_erase() {
        let (old, mut card) = filled_card();
        card.protection = 0x1c;
        card.fault = Some(Fault::StaysProtected);
        let (result, card) = attempt(&other(&old), true, card);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("protection was not removed"), "{error}");
        assert!(card.flash == old && !card.enabled);
        assert_eq!(
            write_commands(&card),
            [vec![0x06], vec![0x01, 0x00], vec![0x04]]
        );
    }

    /// Leftover data sent instead of a read command would be a page program if
    /// writing were still on. One lost register access must not be enough.
    #[test]
    fn a_read_with_writing_left_on_cannot_program() {
        for at in 0..400 {
            let mut card = filled_card().1;
            (card.enabled, card.glitch) = (true, Some(at));
            // Leftovers that spell "program", as a real image has at 0x16ffc.
            card.flash[0x16ffc..0x17000].copy_from_slice(&[0x02, 0x0f, 0x93, 0x90]);
            let before = card.flash.clone();
            let (mut spi, card) = session(card);
            if spi.acquire_grant().is_ok() {
                spi.set_chip(chips::find(BY25D10).unwrap());
                let _ = spi.status();
                let _ = spi.read(0x16ffc, &mut [0; 4]);
                let _ = spi.read(0x17000, &mut [0; 64]);
            }
            drop(spi);
            assert!(card.borrow().flash == before, "access {at}");
        }
    }

    /// Break the connection at every single register access of every kind of command,
    /// for good or for that one read or write only. Whatever then reaches the chip must
    /// start as this command, "enable" or "disable", and nothing outside its page or
    /// sector may change.
    #[test]
    fn a_broken_connection_at_any_access_touches_only_the_intended_place() {
        let content = filled_card().0;
        let page: [u8; PAGE_SIZE] = std::array::from_fn(|at| at as u8 ^ 0xa5);
        let sectors = [0x1f, 0x1e, 0x10, 2, 0].map(Sector);
        let commands = [
            (WriteCommand::Disable, 0..0),
            (WriteCommand::Unprotect, 0..0),
        ]
        .into_iter()
        .chain(sectors.map(|sector| (WriteCommand::Erase(sector), sector.range())))
        .chain(sectors.map(|sector| {
            let start = sector.start() + 0xb00;
            let command = WriteCommand::Program(sector, 0xb, &page);
            (command, start..start + PAGE_SIZE)
        }));
        let break_at_every_access = |command: WriteCommand, place: Range<usize>| {
            let listed = [command, WriteCommand::Enable, WriteCommand::Disable];
            let listed = listed.map(WriteCommand::bytes);
            let write = |lifetime: Option<u32>, glitch: Option<u32>| {
                let mut card = filled_card().1;
                (card.lifetime, card.glitch) = (lifetime, glitch);
                let disturbed = lifetime != Some(u32::MAX);
                let limits = if disturbed { QUICK } else { LIMITS };
                let (mut spi, card) = session(card);
                let result = spi
                    .acquire_grant()
                    .map_err(Error::from)
                    .and_then(|()| change(&mut spi, command, limits));
                drop(spi);
                let card = std::rc::Rc::into_inner(card).unwrap().into_inner();
                assert!(card.flash[..place.start] == content[..place.start]);
                assert!(card.flash[place.end..] == content[place.end..]);
                assert!(card.writes.iter().all(|(_, value)| *value != u32::MAX));
                for sent in write_commands(&card) {
                    let known = listed.iter().any(|bytes| {
                        let start = sent.len().min(bytes.len()).min(4);
                        sent[..start] == bytes[..start]
                    });
                    assert!(known, "{command:?}: {sent:x?}");
                }
                (result.is_ok(), card)
            };
            let (ok, card) = write(Some(u32::MAX), None);
            assert!(ok);
            let accesses = u32::MAX - card.lifetime.unwrap();
            for at in 0..accesses {
                write(Some(at), None);
                write(None, Some(at));
            }
        };
        std::thread::scope(|scope| {
            for (command, place) in commands {
                let break_at_every_access = &break_at_every_access;
                scope.spawn(move || break_at_every_access(command, place));
            }
        });
    }
}
