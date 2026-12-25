//! Owns the bus to the flash chip, and reads the chip.
//!
//! `ReadCommand` is the complete list of what this module sends. The commands that change
//! the chip are in `writer`. Generic over `RegisterIo`, so that the exact register traffic
//! also runs against a simulated card.

use crate::{
    chips::Chip,
    mmio::RegisterIo,
    spi_ctrl::{Clock, ControllerError, Registers, SpiController, Timeouts},
};

pub const READ_OPCODE: u8 = 0x03;
/// Bytes per read command.
const CHUNK: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Controller(#[from] ControllerError),
    #[error("the card's flash bus is not free: {0}")]
    NotFree(&'static str),
    #[error("a flash command was attempted without the bus")]
    NoGrant,
    #[error("the size of the flash chip is not known yet")]
    NoChip,
    #[error("{length} bytes at {address:#x} are outside the flash chip")]
    Range { address: u32, length: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadCommand {
    Id,
    Status,
    Data { address: u32 },
}

impl ReadCommand {
    fn bytes(self) -> Vec<u8> {
        match self {
            Self::Id => vec![0x9f],
            Self::Status => vec![0x05],
            Self::Data { address } => {
                let [_, high, middle, low] = address.to_be_bytes();
                vec![READ_OPCODE, high, middle, low]
            }
        }
    }
}

/// What this session has sent that can change the chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Touched {
    Nothing,
    /// The protection bits, but no stored data.
    Protection,
    Data,
}

/// Owns the register backend and, between `acquire_grant` and `release_grant`, the bus.
/// Dropping the session gives the bus back.
pub struct Session<R: RegisterIo, C: Clock> {
    io: R,
    clock: C,
    timeouts: Timeouts,
    grant_held: bool,
    capacity: Option<usize>,
    touched: Touched,
}

impl<R: RegisterIo, C: Clock> Session<R, C> {
    pub fn new(io: R, clock: C, timeouts: Timeouts) -> Self {
        Self {
            io,
            clock,
            timeouts,
            grant_held: false,
            capacity: None,
            touched: Touched::Nothing,
        }
    }

    fn controller(&mut self) -> SpiController<'_, R, C> {
        SpiController::new(&mut self.io, &mut self.clock, self.timeouts)
    }

    /// Direct use of the bus, for `writer` only.
    pub(crate) fn controller_with_bus(&mut self) -> Result<SpiController<'_, R, C>, SessionError> {
        if self.grant_held {
            Ok(self.controller())
        } else {
            Err(SessionError::NoGrant)
        }
    }

    pub(crate) fn touch(&mut self, what: Touched) {
        self.touched = self.touched.max(what);
    }

    pub fn touched(&self) -> Touched {
        self.touched
    }

    /// Read the controller state. Writes nothing.
    pub fn registers(&mut self) -> Result<Registers, SessionError> {
        Ok(self.controller().registers()?)
    }

    pub fn acquire_grant(&mut self) -> Result<(), SessionError> {
        if self.grant_held {
            return Ok(());
        }
        if let Some(obstacle) = self.registers()?.unfinished() {
            return Err(SessionError::NotFree(obstacle));
        }
        self.controller().acquire_grant()?;
        self.grant_held = true;
        Ok(())
    }

    pub fn release_grant(&mut self) -> Result<(), SessionError> {
        if self.grant_held {
            // The controller verifies release and handles a lost write once.
            // Even on error, ownership is no longer safe to assume in Drop.
            let released = self.controller().release_grant();
            self.grant_held = false;
            released?;
        }
        Ok(())
    }

    pub fn id(&mut self) -> Result<[u8; 3], SessionError> {
        let mut id = [0; 3];
        self.transaction(ReadCommand::Id, &mut id)?;
        Ok(id)
    }

    /// Flash status register 1. Bits 2 and up usually hold the write protection.
    pub fn status(&mut self) -> Result<u8, SessionError> {
        let mut status = [0];
        self.transaction(ReadCommand::Status, &mut status)?;
        Ok(status[0])
    }

    pub fn set_chip(&mut self, chip: &Chip) {
        self.capacity = Some(chip.capacity());
    }

    pub fn read(&mut self, address: u32, output: &mut [u8]) -> Result<(), SessionError> {
        let capacity = self.capacity.ok_or(SessionError::NoChip)?;
        let length = output.len();
        let inside = usize::try_from(address)
            .ok()
            .and_then(|start| start.checked_add(length))
            .is_some_and(|end| end <= capacity);
        if !inside {
            return Err(SessionError::Range { address, length });
        }
        if output.is_empty() {
            return Ok(());
        }
        self.transaction(ReadCommand::Data { address }, output)
    }

    /// Every byte of the chip.
    pub fn read_chip(&mut self) -> Result<Vec<u8>, SessionError> {
        let mut content = vec![0; self.capacity.ok_or(SessionError::NoChip)?];
        for (index, chunk) in content.chunks_mut(CHUNK).enumerate() {
            self.read((index * CHUNK) as u32, chunk)?;
        }
        Ok(content)
    }

    /// One chip-select period: send `command`, then fill `output`.
    fn transaction(&mut self, command: ReadCommand, output: &mut [u8]) -> Result<(), SessionError> {
        if !self.grant_held {
            return Err(SessionError::NoGrant);
        }
        let header = command.bytes();
        let mut controller = self.controller();
        controller.start()?;
        let transfer = (|| {
            controller.write(&header)?;
            for chunk in output.chunks_mut(4) {
                chunk.copy_from_slice(&controller.read(chunk.len())?);
            }
            Ok::<(), ControllerError>(())
        })();
        let terminate = controller.terminate();
        transfer?;
        terminate?;
        Ok(())
    }
}

impl<R: RegisterIo, C: Clock> Drop for Session<R, C> {
    fn drop(&mut self) {
        let _ = self.release_grant();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        simulated_card::{AT_REST, Card, OTHER_BITS, part, session},
        spi_ctrl::{CONTROL, FIFO},
    };

    #[test]
    fn a_full_read_through_the_simulated_controller_is_exact() {
        let (mut spi, card) = session(Card::new());
        spi.acquire_grant().unwrap();
        assert_eq!(spi.id().unwrap(), part().id);
        assert_eq!(spi.status().unwrap(), 0x1c);
        spi.set_chip(part());
        let dump = spi.read_chip().unwrap();
        spi.release_grant().unwrap();

        let card = card.borrow();
        assert!(dump == card.flash, "dump differs from the simulated flash");
        assert_eq!(card.opcodes[..2], [0x9f, 0x05]);
        assert!(card.opcodes[2..].iter().all(|opcode| *opcode == 0x03));
        assert_eq!(card.opcodes.len(), 2 + part().capacity() / 4096);
        assert_eq!(card.control, OTHER_BITS | 0x10 | (card.control & 0x0f));
        assert_eq!(spi.touched(), Touched::Nothing);
    }

    #[test]
    fn unaligned_and_odd_sized_reads_are_exact() {
        let (mut spi, card) = session(Card::new());
        spi.acquire_grant().unwrap();
        spi.set_chip(part());
        for (address, length) in [(0, 1), (1, 2), (0x1fffd, 7), (0x3ffff, 1), (0x12345, 4097)] {
            let mut data = vec![0; length];
            spi.read(address, &mut data).unwrap();
            assert_eq!(
                data,
                card.borrow().flash[address as usize..address as usize + length]
            );
        }
    }

    #[test]
    fn register_writes_match_the_sequence_of_asmedias_updater() {
        let (mut spi, card) = session(Card::new());
        spi.acquire_grant().unwrap();
        spi.id().unwrap();
        spi.release_grant().unwrap();
        // The grant bit reads back as set and is written back, as the updater does.
        let held = OTHER_BITS | 0x0003_0000;
        assert_eq!(
            card.borrow().writes,
            [
                (CONTROL, AT_REST | 0x0001_0000), // request the bus
                (CONTROL, held | 0xc0),           // START
                (FIFO, 0x9f),
                (CONTROL, held | 0x29), // send one byte
                (CONTROL, held | 0x23), // receive three bytes
                (CONTROL, held | 0x13), // TERMINATE
                (CONTROL, OTHER_BITS | 0x0002_0013),
            ]
        );
    }

    #[test]
    fn a_bus_that_is_not_free_is_left_alone() {
        for (control, reason) in [
            (u32::MAX, "does not answer"),
            (OTHER_BITS | 0x30, "transfer"),
            (OTHER_BITS, "still selected"),
            (OTHER_BITS | 0x0001_0010, "request is set"),
        ] {
            let mut card = Card::new();
            card.control = control;
            let (mut spi, card) = session(card);
            let error = spi.acquire_grant().unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            drop(spi);
            assert_eq!(card.borrow().writes, []);
        }
    }

    #[test]
    fn a_refused_grant_is_withdrawn() {
        let mut card = Card::new();
        card.grants = false;
        let (mut spi, card) = session(card);
        assert!(matches!(
            spi.acquire_grant(),
            Err(SessionError::Controller(ControllerError::Timeout(_)))
        ));
        assert!(matches!(spi.id(), Err(SessionError::NoGrant)));
        assert_eq!(card.borrow().control, AT_REST);
        assert_eq!(card.borrow().opcodes, []);
    }

    #[test]
    fn a_vanishing_device_stops_the_read_and_is_never_written_all_ones() {
        for lifetime in 0..80 {
            let mut card = Card::new();
            card.lifetime = Some(lifetime);
            let (mut spi, card) = session(card);
            spi.set_chip(part());
            let result = spi
                .acquire_grant()
                .and_then(|()| spi.read(0, &mut [0; 256]));
            drop(spi);
            assert!(result.is_err(), "lifetime {lifetime}");
            assert!(
                card.borrow().writes.iter().all(|(_, v)| v >> 24 != 0xff),
                "lifetime {lifetime}: {:x?}",
                card.borrow().writes
            );
        }
    }

    #[test]
    fn a_stuck_transfer_is_ended_without_being_started_again() {
        let mut card = Card::new();
        card.stuck = true;
        let (mut spi, card) = session(card);
        spi.acquire_grant().unwrap();
        assert!(matches!(
            spi.id(),
            Err(SessionError::Controller(ControllerError::Timeout(_)))
        ));
        drop(spi);
        let card = card.borrow();
        let started = card
            .writes
            .iter()
            .filter(|(offset, value)| *offset == CONTROL && value & 0x20 != 0);
        assert_eq!(started.count(), 1, "{:x?}", card.writes);
        assert!(!card.granted());
        assert_eq!(card.control & 0x10, 0x10, "chip still selected");
    }

    #[test]
    fn dropped_release_is_cleaned_up_once_but_reported() {
        for permanent in [false, true] {
            let (mut spi, card) = session(Card::new());
            spi.acquire_grant().unwrap();
            if permanent {
                card.borrow_mut().ignores_release = true;
            } else {
                card.borrow_mut().glitch = Some(1); // read succeeds, write lost
            }
            let error = spi.release_grant().unwrap_err().to_string();
            assert_eq!(error.contains("now free"), !permanent);
            drop(spi);
            assert_eq!(card.borrow().writes.len(), 3); // acquire, release, cleanup
            assert_eq!(card.borrow().granted(), permanent);
            assert!(card.borrow().opcodes.is_empty());
        }
    }

    #[test]
    fn dropping_the_session_gives_the_bus_back() {
        let (mut spi, card) = session(Card::new());
        spi.acquire_grant().unwrap();
        assert!(card.borrow().granted());
        drop(spi);
        assert!(!card.borrow().granted());
    }

    #[test]
    fn a_panic_gives_the_bus_back() {
        let (mut spi, card) = session(Card::new());
        spi.acquire_grant().unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = spi;
            panic!("expected in this test");
        }));
        assert!(result.is_err() && !card.borrow().granted());
    }

    #[test]
    fn reads_outside_the_chip_cause_no_traffic() {
        let (mut spi, card) = session(Card::new());
        spi.acquire_grant().unwrap();
        assert!(matches!(
            spi.read(0, &mut [0; 4]),
            Err(SessionError::NoChip)
        ));
        spi.set_chip(part());
        let before = card.borrow().writes.len();
        let end = part().capacity() as u32;
        assert!(spi.read(end - 2, &mut [0; 4]).is_err());
        assert!(spi.read(u32::MAX, &mut [0; 4]).is_err());
        assert_eq!(card.borrow().writes.len(), before);
    }
}
