//! The controller in the ASM1166 through which a PC reaches the flash chip.
//!
//! Registers, bits and sequences are described in `docs/protocol.md`.

use crate::mmio::RegisterIo;

pub const FIFO: u32 = 0x1b00;
pub const CONTROL: u32 = 0x1b04;
pub const GRANT_STATUS: u32 = 0x1b06;
const GRANT_REQUEST: u32 = 0x0001_0000;
const GRANT_READY: u8 = 0x02;
/// Set by software to start a transfer, cleared by the controller when done.
const BUSY: u32 = 0x20;
const TERMINATE: u32 = 0x10;
/// Transfer direction: towards the flash.
const SEND: u32 = 0x08;

/// Monotonic clock. Tests use one that only moves while the code waits.
pub trait Clock {
    fn now_ticks(&self) -> u64;
    fn yield_now(&mut self);
}

#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error("register access failed: {0}")]
    Io(String),
    #[error("invalid transfer length {0}, only 1 to 4 bytes are possible")]
    InvalidLength(usize),
    #[error("the card did not answer in time ({0})")]
    Timeout(&'static str),
    #[error("the card does not answer")]
    NotResponding,
    #[error("the card's {0} register does not hold what was written to it")]
    NotAsWritten(&'static str),
    #[error("the flash bus was not given back cleanly: {0}")]
    Release(&'static str),
}

/// Controller state as read from the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registers {
    pub control: u32,
    pub grant_status: u8,
}

impl Registers {
    /// Why the host must not take the bus in this state, if there is a reason.
    pub fn obstacle(self) -> Option<&'static str> {
        if self.control == u32::MAX {
            Some("the card does not answer")
        } else if self.control & BUSY != 0 {
            Some("a transfer is in progress")
        } else if self.control & GRANT_REQUEST != 0 {
            Some("the host request is set, perhaps by a run that was interrupted")
        } else {
            None
        }
    }

    /// What is wrong if this is the state after the bus was given back.
    pub fn unfinished(self) -> Option<&'static str> {
        self.obstacle()
            .or((self.control & TERMINATE == 0).then_some("the flash is still selected"))
    }
}

/// Longest waits, in clock ticks. ASMedia's updater allows 3 s for the grant and 1 s for
/// each transfer.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub grant: u64,
    pub idle: u64,
}

pub struct SpiController<'a, R, C> {
    io: &'a mut R,
    clock: &'a mut C,
    timeouts: Timeouts,
}

impl<'a, R: RegisterIo, C: Clock> SpiController<'a, R, C> {
    pub fn new(io: &'a mut R, clock: &'a mut C, timeouts: Timeouts) -> Self {
        Self {
            io,
            clock,
            timeouts,
        }
    }

    fn io<T>(result: Result<T, R::Error>) -> Result<T, ControllerError> {
        result.map_err(|error| ControllerError::Io(error.to_string()))
    }

    fn wait_for(
        &mut self,
        what: &'static str,
        timeout: u64,
        mut ready: impl FnMut(&mut Self) -> Result<bool, ControllerError>,
    ) -> Result<(), ControllerError> {
        let deadline = self.clock.now_ticks().saturating_add(timeout);
        loop {
            if ready(self)? {
                return Ok(());
            }
            if self.clock.now_ticks() >= deadline {
                return Err(ControllerError::Timeout(what));
            }
            self.clock.yield_now();
        }
    }

    /// Control word. A device that has left the bus reads as all ones; that value
    /// is an error here, so no read-modify-write can send it back.
    fn control(&mut self) -> Result<u32, ControllerError> {
        match Self::io(self.io.read32(CONTROL))? {
            u32::MAX => Err(ControllerError::NotResponding),
            value => Ok(value),
        }
    }

    /// Clear and set control bits, leaving the others alone. Writing `BUSY` starts
    /// a transfer, so a `BUSY` read back from a stuck controller is dropped; only
    /// `write` and `read` set it on purpose.
    fn update_control(&mut self, clear: u32, set: u32) -> Result<(), ControllerError> {
        let control = self.control()?;
        Self::io(self.io.write32(CONTROL, (control & !(clear | BUSY)) | set))?;
        self.io.barrier();
        Ok(())
    }

    /// Read the controller state without writing anything.
    pub fn registers(&mut self) -> Result<Registers, ControllerError> {
        Ok(Registers {
            control: Self::io(self.io.read32(CONTROL))?,
            grant_status: Self::io(self.io.read8(GRANT_STATUS))?,
        })
    }

    pub fn acquire_grant(&mut self) -> Result<(), ControllerError> {
        self.update_control(0, GRANT_REQUEST)?;
        let result = self.wait_for(
            "request for the flash bus",
            self.timeouts.grant,
            |controller| match Self::io(controller.io.read8(GRANT_STATUS))? {
                u8::MAX => Err(ControllerError::NotResponding),
                value => Ok(value & GRANT_READY != 0),
            },
        );
        if result.is_err() {
            // Withdraw the request, as ASMedia's updater does. Someone else has the
            // bus, so no other bit may change.
            let _ = self.update_control(GRANT_REQUEST, 0);
        }
        result
    }

    /// Give the bus back. Deselects the chip too, in case `terminate` failed.
    pub fn release_grant(&mut self) -> Result<(), ControllerError> {
        self.update_control(GRANT_REQUEST, TERMINATE)?;
        let after = self.registers()?;
        let Some(reason) = after.unfinished() else {
            return Ok(());
        };
        // A dropped release may leave our own request *and* grant asserted.
        // Only in that case, while idle and still locked, try one deselect/release
        // again. Never replay a transfer or report a flaky bus as a clean run.
        let owned = GRANT_REQUEST | (u32::from(GRANT_READY) << 16);
        if after.control != u32::MAX
            && after.control & (owned | BUSY) == owned
            && after.grant_status != u8::MAX
            && after.grant_status & 3 == 3
        {
            let now = self.control()?;
            if now == after.control {
                Self::io(self.io.write32(CONTROL, (now & !GRANT_REQUEST) | TERMINATE))?;
                self.io.barrier();
                if self.registers()?.unfinished().is_none() {
                    return Err(ControllerError::Release(
                        "needed a second release; now free",
                    ));
                }
            }
        }
        Err(ControllerError::Release(reason))
    }

    pub fn start(&mut self) -> Result<(), ControllerError> {
        self.update_control(TERMINATE, 0)
    }

    pub fn terminate(&mut self) -> Result<(), ControllerError> {
        self.update_control(0, TERMINATE)
    }

    /// Send 1 to 4 bytes. Nothing is sent unless the data register reads back as
    /// these exact bytes, and afterwards the control register must show a send of
    /// this length. ASMedia's updater does neither. Without it, a register write that
    /// got lost would send leftover data, which the flash could take for a command.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), ControllerError> {
        let word = pack_fifo(bytes)?;
        self.idle()?;
        Self::io(self.io.write32(FIFO, word))?;
        self.io.barrier();
        if Self::io(self.io.read32(FIFO))? != word {
            return Err(ControllerError::NotAsWritten("data"));
        }
        let transfer = bytes.len() as u32 | SEND;
        self.update_control(0xff, transfer | BUSY)?;
        self.idle()?;
        if self.control()? & 0xff != transfer {
            return Err(ControllerError::NotAsWritten("control"));
        }
        Ok(())
    }

    pub fn read(&mut self, length: usize) -> Result<Vec<u8>, ControllerError> {
        validate_length(length)?;
        self.idle()?;
        self.update_control(0xff, length as u32 | BUSY)?;
        self.idle()?;
        let word = Self::io(self.io.read32(FIFO))?;
        Ok(word.to_le_bytes()[..length].to_vec())
    }

    pub fn idle(&mut self) -> Result<(), ControllerError> {
        self.wait_for("end of a transfer", self.timeouts.idle, |controller| {
            Ok(controller.control()? & BUSY == 0)
        })
    }
}

pub fn pack_fifo(bytes: &[u8]) -> Result<u32, ControllerError> {
    validate_length(bytes.len())?;
    Ok(bytes.iter().enumerate().fold(0u32, |word, (index, byte)| {
        word | (*byte as u32) << (index * 8)
    }))
}
fn validate_length(length: usize) -> Result<(), ControllerError> {
    if (1..=4).contains(&length) {
        Ok(())
    } else {
        Err(ControllerError::InvalidLength(length))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    const TIMEOUTS: Timeouts = Timeouts { grant: 2, idle: 2 };
    #[derive(Default)]
    struct Io {
        reads: VecDeque<u32>,
        writes: Vec<(u32, u32)>,
    }
    impl RegisterIo for Io {
        type Error = &'static str;
        fn read8(&mut self, _: u32) -> Result<u8, Self::Error> {
            Ok(self.reads.pop_front().unwrap_or(2) as u8)
        }
        /// Scripted values first, then whatever was last written there.
        fn read32(&mut self, offset: u32) -> Result<u32, Self::Error> {
            let written = self.writes.iter().rev().find(|(at, _)| *at == offset);
            let held = written.map_or(0, |(_, value)| value & !BUSY);
            Ok(self.reads.pop_front().unwrap_or(held))
        }
        fn write32(&mut self, o: u32, v: u32) -> Result<(), Self::Error> {
            self.writes.push((o, v));
            Ok(())
        }
        fn barrier(&mut self) {}
    }
    #[derive(Default)]
    struct FakeClock(u64);
    impl Clock for FakeClock {
        fn now_ticks(&self) -> u64 {
            self.0
        }
        fn yield_now(&mut self) {
            self.0 += 1;
        }
    }
    #[test]
    fn fifo_is_little_endian() {
        assert_eq!(pack_fifo(&[0x03, 0x12, 0x34, 0x56]).unwrap(), 0x5634_1203);
    }
    #[test]
    fn rejects_bad_transfer_lengths() {
        assert!(pack_fifo(&[]).is_err());
        assert!(pack_fifo(&[0; 5]).is_err());
    }
    #[test]
    fn write_uses_the_known_sequence() {
        let mut io = Io::default();
        let mut clock = FakeClock::default();
        SpiController::new(&mut io, &mut clock, TIMEOUTS)
            .write(&[0x9f])
            .unwrap();
        assert_eq!(io.writes, vec![(FIFO, 0x9f), (CONTROL, 0x29)]);
    }
    #[test]
    fn timeout_is_bounded() {
        let mut io = Io {
            reads: VecDeque::from(vec![0, 0, 0, 0]),
            writes: vec![],
        };
        let mut clock = FakeClock::default();
        assert!(matches!(
            SpiController::new(&mut io, &mut clock, TIMEOUTS).acquire_grant(),
            Err(ControllerError::Timeout(_))
        ));
    }
}
