//! Reads and writes the flash chip of ASM1166 SATA cards.
//!
//! From the bottom up: `mmio` and `spi_ctrl` talk to the card's registers, `session` owns
//! the bus to the flash chip and can only read, `writer` holds the few commands that
//! change the chip, `commands` puts them together. `card` and `signals` are the only parts
//! that need Linux. Everything else also runs against `simulated_card` in the tests.

pub mod backup;
#[cfg(target_os = "linux")]
pub mod card;
pub mod chips;
pub mod cli;
pub mod commands;
pub mod error;
pub mod image;
pub mod mmio;
pub mod pci;
pub mod session;
pub mod signals;
#[cfg(test)]
mod simulated_card;
pub mod spi_ctrl;
pub mod writer;
