//! Access to the card's registers, one 32-bit or 8-bit access at a time.
//!
//! Never wider: after an 8-byte read a PC once lost the PCIe link to the card. The error log
//! showed that the card had answered with only 4 bytes, which PCIe does not allow.
use std::fmt;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MmioRangeError {
    #[error("register range {offset:#x}..{end:#x} exceeds the mapped length {bar_len:#x}")]
    OutOfRange { offset: u64, end: u64, bar_len: u64 },
    #[error("register access of {0} bytes is unsupported")]
    InvalidWidth(u64),
    #[error("register offset {offset:#x} is not aligned for {width} bytes")]
    Unaligned { offset: u64, width: u64 },
}

pub trait RegisterIo {
    type Error: fmt::Display;
    fn read8(&mut self, offset: u32) -> Result<u8, Self::Error>;
    fn read32(&mut self, offset: u32) -> Result<u32, Self::Error>;
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), Self::Error>;
    fn barrier(&mut self);
}

pub fn check_window(bar_len: u64, offset: u64, width: u64) -> Result<(), MmioRangeError> {
    if !matches!(width, 1 | 4) {
        return Err(MmioRangeError::InvalidWidth(width));
    }
    if width == 4 && !offset.is_multiple_of(4) {
        return Err(MmioRangeError::Unaligned { offset, width });
    }
    let end = offset
        .checked_add(width)
        .ok_or(MmioRangeError::OutOfRange {
            offset,
            end: u64::MAX,
            bar_len,
        })?;
    if end > bar_len {
        Err(MmioRangeError::OutOfRange {
            offset,
            end,
            bar_len,
        })
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use std::{
        fs::{File, OpenOptions},
        io,
        os::fd::AsRawFd,
        path::Path,
        ptr,
    };

    /// The first bytes of one PCI memory range, mapped through its `resourceN` file. The
    /// kernel maps these files uncached.
    pub struct MappedMmio {
        ptr: *mut u8,
        len: usize,
        _file: File,
    }

    impl MappedMmio {
        pub fn map(resource: &Path, len: usize) -> io::Result<Self> {
            let file = OpenOptions::new().read(true).write(true).open(resource)?;
            // SAFETY: a new shared mapping of an open file; the result is checked.
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                ptr: ptr.cast(),
                len,
                _file: file,
            })
        }

        fn checked(&self, offset: u32, width: u64) -> Result<(), MmioRangeError> {
            check_window(self.len as u64, offset.into(), width)
        }
    }

    // SAFETY of all accesses: `checked` keeps them aligned and inside the mapping, which
    // lives as long as `self`.
    impl RegisterIo for MappedMmio {
        type Error = MmioRangeError;
        fn read8(&mut self, offset: u32) -> Result<u8, Self::Error> {
            self.checked(offset, 1)?;
            Ok(unsafe { ptr::read_volatile(self.ptr.add(offset as usize)) })
        }
        fn read32(&mut self, offset: u32) -> Result<u32, Self::Error> {
            self.checked(offset, 4)?;
            Ok(unsafe { ptr::read_volatile(self.ptr.add(offset as usize).cast()) })
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<(), Self::Error> {
            self.checked(offset, 4)?;
            unsafe { ptr::write_volatile(self.ptr.add(offset as usize).cast(), value) };
            Ok(())
        }
        fn barrier(&mut self) {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for MappedMmio {
        fn drop(&mut self) {
            // SAFETY: exactly the mapping made in `map`.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_are_checked_without_a_mapping() {
        assert!(check_window(0x2000, 0x1b04, 4).is_ok());
        assert!(check_window(0x2000, 0x1b06, 1).is_ok());
        assert!(check_window(0x2000, 0x1b00, 8).is_err());
        assert!(check_window(0x2000, 0x1b02, 4).is_err());
        assert!(check_window(0x1b07, 0x1b04, 4).is_err());
        assert!(check_window(0x2000, u64::MAX, 4).is_err());
    }
}
