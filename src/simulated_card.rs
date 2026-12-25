//! Test-only register model of the SPI controller with a NOR flash behind it.

use crate::{
    chips::{self, Chip},
    mmio::RegisterIo,
    session::Session,
    spi_ctrl::{Clock, Timeouts},
};
use std::{cell::RefCell, rc::Rc};

/// The chip of a new `Card`, 256 KiB.
pub fn part() -> &'static Chip {
    chips::find([0xc2, 0x20, 0x12]).unwrap()
}
// Offsets as in ASMedia's updater, on purpose not shared with the driver.
const FIFO: u32 = 0x1b00;
const CONTROL: u32 = 0x1b04;
const GRANT_STATUS: u32 = 0x1b06;
/// Bits that every write must preserve, including the other three grant requests.
pub const OTHER_BITS: u32 = 0x5a54_a500;
/// Control word at rest: chip deselected, plus two bits that transfers must clear.
pub const AT_REST: u32 = OTHER_BITS | 0xd0;

#[derive(Default)]
pub struct Clicks(u64);
impl Clock for Clicks {
    fn now_ticks(&self) -> u64 {
        self.0
    }
    fn yield_now(&mut self) {
        self.0 += 1;
    }
}

/// Ways in which the simulated flash can misbehave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    IgnoresEnable,
    /// A single FIFO read lies about the contents of a nonblank word.
    OnesOnce(usize),
    /// One byte that neither a page program nor an erase can change.
    StuckByte(usize),
    NeverReady,
    StaysEnabled,
    /// The whole chip is protected, but the status register does not show it. The value
    /// tells whether writing stays switched on after a command that was ignored.
    HiddenProtection(bool),
    /// The protection bits cannot be cleared.
    StaysProtected,
    /// Every write also clears this byte.
    AlsoChanges(usize),
    /// The data register returns the last received word, not what was written.
    DataNotReadable,
    /// The control register does not show the transfer direction.
    SendBitHidden,
    /// Reading the data register back sends its bytes once more.
    CheckSendsAgain,
}

/// Register-level model of the controller with a NOR flash behind it. It panics on
/// anything that ASMedia's updater would not do: transfers without grant or
/// chip-select, or an unknown opcode.
pub struct Card {
    pub flash: Vec<u8>,
    pub id: [u8; 3],
    pub control: u32,
    fifo: u32,
    /// Last word received, for `Fault::DataNotReadable`.
    received: u32,
    sent: Vec<u8>,
    returned: usize,
    busy_polls: u32,
    pub grants: bool,
    /// Transfers start but never finish.
    pub stuck: bool,
    /// Register accesses until the device vanishes from the bus.
    pub lifetime: Option<u32>,
    /// Register accesses until a single one fails.
    pub glitch: Option<u32>,
    /// Changes of stored data until the device vanishes from the bus.
    pub changes_left: Option<usize>,
    pub writes: Vec<(u32, u32)>,
    pub opcodes: Vec<u8>,
    /// Everything sent in each chip-select period.
    pub commands: Vec<Vec<u8>>,
    /// The request bit cannot be cleared.
    pub ignores_release: bool,
    /// Accept write commands; otherwise any of them fails the test.
    pub writable: bool,
    /// Status register bits other than "busy" and "enabled".
    pub protection: u8,
    pub enabled: bool,
    flash_busy: u32,
    pub fault: Option<Fault>,
}

impl Card {
    pub fn new() -> Self {
        Self {
            flash: (0..part().capacity() as u32)
                .map(|at| (at ^ (at >> 8) ^ (at >> 16).wrapping_mul(0x35)) as u8)
                .collect(),
            id: part().id,
            control: AT_REST,
            fifo: 0,
            received: 0,
            sent: vec![],
            returned: 0,
            busy_polls: 0,
            grants: true,
            stuck: false,
            lifetime: None,
            glitch: None,
            changes_left: None,
            writes: vec![],
            opcodes: vec![],
            commands: vec![],
            ignores_release: false,
            writable: false,
            protection: 0x1c,
            enabled: false,
            flash_busy: 0,
            fault: None,
        }
    }
    /// A card with this chip, blank and without protection. Write commands are accepted
    /// if this tool knows the chip as writable; otherwise they fail the test.
    pub fn with_chip(id: [u8; 3]) -> Self {
        let chip = chips::find(id).unwrap();
        Self {
            flash: vec![0xff; chip.capacity()],
            id,
            protection: 0,
            writable: chip.writable,
            ..Self::new()
        }
    }
    /// The same card after the PC was switched off and on. Only the flash keeps its content.
    pub fn power_cycle(self) -> Self {
        Self {
            flash: self.flash,
            id: self.id,
            protection: self.protection,
            writable: self.writable,
            ..Self::new()
        }
    }
    fn alive(&mut self) -> bool {
        if let Some(left) = &mut self.glitch {
            if *left == 0 {
                self.glitch = None;
                return false;
            }
            *left -= 1;
        }
        match &mut self.lifetime {
            Some(0) => false,
            Some(left) => {
                *left -= 1;
                true
            }
            None => true,
        }
    }
    fn next_byte(&mut self) -> u8 {
        let at = self.returned;
        self.returned += 1;
        if self.sent.is_empty() && self.writable {
            return 0xff; // the command got lost, so the flash does not answer
        }
        match (self.sent[0], self.sent.len()) {
            (0x9f, 1) => self.id[at % 3],
            (0x05, 1) => {
                let busy = self.flash_busy > 0;
                if self.fault != Some(Fault::NeverReady) {
                    self.flash_busy = self.flash_busy.saturating_sub(1);
                }
                self.protection | (self.enabled as u8) << 1 | busy as u8
            }
            (0x03, 4) => {
                let start = u32::from_be_bytes([0, self.sent[1], self.sent[2], self.sent[3]]);
                self.flash[(start as usize + at) % self.flash.len()]
            }
            // Two commands run together because the end of the first one got lost.
            _ if self.writable => 0,
            other => panic!("not a read command: {other:x?}"),
        }
    }
    /// Bit 17 is the grant, set by the card.
    fn visible_control(&self) -> u32 {
        let shown = self.control | if self.granted() { 0x0002_0000 } else { 0 };
        if self.fault == Some(Fault::SendBitHidden) {
            shown & !0x08
        } else {
            shown
        }
    }
    /// What the flash does when it is deselected after a command. It also sees bits
    /// while the host receives; zeros are the worst case for a page program.
    fn finish_command(&mut self, sent: &[u8], received: usize) {
        assert!(
            self.flash_busy == 0 || sent[0] == 0x05,
            "command {:02x} while the flash is busy",
            sent[0]
        );
        if matches!(sent[0], 0x9f | 0x05 | 0x03) {
            return;
        }
        assert!(self.writable, "write command {sent:x?} in a read-only test");
        let address = |bytes: &[u8]| u32::from_be_bytes([0, bytes[1], bytes[2], bytes[3]]) as usize;
        let ready = self.enabled && self.protection == 0;
        if let (Some(Fault::HiddenProtection(stays)), 0x02 | 0x20) = (self.fault, sent[0]) {
            self.enabled &= stays;
            return;
        }
        let seen = [sent, &vec![0; received]].concat();
        match (sent[0], seen.len()) {
            (0x06, 1) => self.enabled = self.fault != Some(Fault::IgnoresEnable),
            (0x04, 1) => self.enabled = false,
            (0x02, 5..) if ready => {
                let start = address(sent) % self.flash.len();
                for (at, byte) in seen[4..].iter().enumerate() {
                    // Running past the page end wraps to its start.
                    let target = (start & !0xff) | ((start + at) & 0xff);
                    if self.fault != Some(Fault::StuckByte(target)) {
                        self.flash[target] &= byte;
                    }
                }
                self.finish_write();
            }
            (0x20, 4) if ready => {
                let start = (address(sent) % self.flash.len()) & !0xfff;
                for at in start..start + 0x1000 {
                    if self.fault != Some(Fault::StuckByte(at)) {
                        self.flash[at] = 0xff;
                    }
                }
                self.finish_write();
            }
            (0x01, 2) if self.enabled => {
                if self.fault != Some(Fault::StaysProtected) {
                    self.protection = seen[1] & 0xfc;
                }
                self.finish_write();
            }
            // Cut short, not enabled or protected: a real chip ignores it.
            (0x06 | 0x04 | 0x02 | 0x20 | 0x01, _) => {}
            _ => panic!("not a command of this tool: {sent:x?}"),
        }
    }
    fn finish_write(&mut self) {
        if let Some(left) = &mut self.changes_left {
            *left -= 1;
            if *left == 0 {
                self.lifetime = Some(0);
            }
        }
        self.flash_busy = 3;
        self.enabled = self.fault == Some(Fault::StaysEnabled);
        if let Some(Fault::AlsoChanges(at)) = self.fault {
            self.flash[at] = 0;
        }
    }
    pub fn granted(&self) -> bool {
        self.grants && self.control & 0x0001_0000 != 0
    }
}

#[derive(Clone)]
pub struct Bus(Rc<RefCell<Card>>);
impl RegisterIo for Bus {
    type Error = &'static str;
    fn read8(&mut self, offset: u32) -> Result<u8, Self::Error> {
        assert_eq!(offset, GRANT_STATUS);
        let mut card = self.0.borrow_mut();
        Ok(if card.alive() {
            (card.visible_control() >> 16) as u8
        } else {
            0xff
        })
    }
    fn read32(&mut self, offset: u32) -> Result<u32, Self::Error> {
        let mut card = self.0.borrow_mut();
        if !card.alive() {
            return Ok(u32::MAX);
        }
        Ok(match offset {
            CONTROL if card.busy_polls > 0 => {
                if !card.stuck {
                    card.busy_polls -= 1;
                }
                card.visible_control() | 0x20
            }
            CONTROL => card.visible_control(),
            FIFO if card.fault == Some(Fault::DataNotReadable) => card.received,
            FIFO => {
                if let (Some(Fault::OnesOnce(address)), [0x03, high, mid, low]) =
                    (card.fault, card.sent.as_slice())
                {
                    let start = u32::from_be_bytes([0, *high, *mid, *low]) as usize;
                    if card.returned >= 4 && start + card.returned - 4 == address {
                        card.fault = None;
                        return Ok(u32::MAX);
                    }
                }
                let sending = card.control & 0x18 == 0x08 && !card.sent.is_empty();
                if sending && card.fault == Some(Fault::CheckSendsAgain) {
                    let again = card.fifo.to_le_bytes();
                    let count = (card.control & 7) as usize;
                    card.sent.extend_from_slice(&again[..count]);
                }
                card.fifo
            }
            _ => panic!("unexpected read at {offset:#x}"),
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), Self::Error> {
        let mut card = self.0.borrow_mut();
        card.writes.push((offset, value));
        if !card.alive() {
            return Ok(());
        }
        if offset == FIFO {
            card.fifo = value;
            return Ok(());
        }
        assert_eq!(offset, CONTROL);
        // While writing, a failed read can end a transfer early. A real chip ignores
        // a command cut off within a byte; here it still counts, which is the worst case.
        assert!(
            card.busy_polls == 0 || card.stuck || card.writable,
            "control written during a transfer"
        );
        assert_eq!(value & 0xfffc_ff00, OTHER_BITS, "unrelated bits changed");
        card.control = value & !0x0002_0020;
        if card.ignores_release {
            card.control |= 0x0001_0000;
        }
        if value & 0x10 != 0 {
            let sent = std::mem::take(&mut card.sent);
            if !sent.is_empty() {
                let received = card.returned;
                card.finish_command(&sent, received);
                card.commands.push(sent);
            }
            card.returned = 0;
        }
        if value & 0x20 != 0 {
            assert!(card.granted(), "transfer without grant");
            assert_eq!(value & 0x10, 0, "transfer without chip-select");
            assert_eq!(value & 0xc0, 0, "stale bits in a transfer");
            let count = (value & 7) as usize;
            assert!((1..=4).contains(&count));
            if value & 0x08 != 0 {
                let bytes = card.fifo.to_le_bytes();
                if card.sent.is_empty() {
                    card.opcodes.push(bytes[0]);
                }
                card.sent.extend_from_slice(&bytes[..count]);
            } else {
                let mut word = [0xee; 4];
                for byte in &mut word[..count] {
                    *byte = card.next_byte();
                }
                card.fifo = u32::from_le_bytes(word);
                card.received = card.fifo;
            }
            card.busy_polls = 2;
        }
        Ok(())
    }
    fn barrier(&mut self) {}
}

const TIMEOUTS: Timeouts = Timeouts {
    grant: 50,
    idle: 50,
};

pub fn session(card: Card) -> (Session<Bus, Clicks>, Rc<RefCell<Card>>) {
    let card = Rc::new(RefCell::new(card));
    (
        Session::new(Bus(card.clone()), Clicks::default(), TIMEOUTS),
        card,
    )
}
