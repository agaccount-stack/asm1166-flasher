//! Flash chips this tool knows.
//!
//! All of them use 24-bit addresses, `9F` for the ID, `05` for the status register,
//! `06`/`04` to switch writing on and off, and `03` to read. A chip is writable here if it
//! also erases 4 KiB with `20` and writes pages of 256 bytes with `02`, according to its
//! data sheet and to the table of flashrom.

#[derive(Debug, PartialEq, Eq)]
pub struct Chip {
    pub id: [u8; 3],
    pub kib: u32,
    pub name: &'static str,
    pub writable: bool,
}

impl Chip {
    /// Size in bytes.
    pub fn capacity(&self) -> usize {
        self.kib as usize * 1024
    }

    /// The only chip that this code has written to on a real card.
    pub fn tested(&self) -> bool {
        self.id == [0x68, 0x40, 0x11]
    }
}

pub fn find(id: [u8; 3]) -> Option<&'static Chip> {
    CHIPS.iter().find(|chip| chip.id == id)
}

const fn writable(id: [u8; 3], kib: u32, name: &'static str) -> Chip {
    Chip {
        id,
        kib,
        name,
        writable: true,
    }
}

/// Needs other commands to write, or there is no second source for its commands.
const fn read_only(id: [u8; 3], kib: u32, name: &'static str) -> Chip {
    Chip {
        id,
        kib,
        name,
        writable: false,
    }
}

pub static CHIPS: &[Chip] = &[
    writable([0x37, 0x30, 0x11], 128, "A25L010"),
    writable([0x37, 0x30, 0x12], 256, "A25L020"),
    writable([0x37, 0x30, 0x13], 512, "A25L040"),
    writable([0x1c, 0x31, 0x11], 128, "EN25F10"),
    writable([0x1c, 0x31, 0x12], 256, "EN25F20"),
    writable([0x1c, 0x31, 0x13], 512, "EN25F40"),
    writable([0xc2, 0x20, 0x11], 128, "MX25L1006E"),
    writable([0xc2, 0x20, 0x12], 256, "MX25L2006E"),
    writable([0xc2, 0x20, 0x13], 512, "MX25L4006E"),
    writable([0xc2, 0x23, 0x11], 128, "MX25V1035F"),
    writable([0xc2, 0x23, 0x12], 256, "MX25V2035F"),
    writable([0xc2, 0x23, 0x13], 512, "MX25V4035F"),
    writable([0xef, 0x30, 0x11], 128, "W25X10CL"),
    writable([0xef, 0x30, 0x12], 256, "W25X20CL"),
    writable([0xef, 0x30, 0x13], 512, "W25X40CL"),
    writable([0xef, 0x40, 0x12], 256, "W25Q20CL"),
    writable([0xef, 0x40, 0x13], 512, "W25Q40CL"),
    writable([0xc8, 0x40, 0x11], 128, "GD25Q10"),
    writable([0xc8, 0x40, 0x12], 256, "GD25Q20"),
    writable([0xc8, 0x40, 0x13], 512, "GD25Q40"),
    writable([0xc8, 0x40, 0x15], 2048, "GD25Q16"),
    writable([0xc8, 0x64, 0x11], 128, "GD25WD10"),
    writable([0xc8, 0x64, 0x12], 256, "GD25WD20"),
    writable([0xc8, 0x64, 0x13], 512, "GD25WD40"),
    writable([0x68, 0x40, 0x11], 128, "BY25D10"),
    writable([0x68, 0x40, 0x12], 256, "BY25D20"),
    writable([0x68, 0x40, 0x13], 512, "BY25D40"),
    writable([0x85, 0x60, 0x11], 128, "P25Q10H"),
    writable([0x85, 0x40, 0x11], 128, "P25Q11H"),
    writable([0x85, 0x60, 0x12], 256, "P25Q20H"),
    writable([0x85, 0x40, 0x12], 256, "P25Q21H"),
    writable([0x85, 0x60, 0x13], 512, "P25Q40H"),
    writable([0x9d, 0x40, 0x11], 128, "IS25LQ010"),
    writable([0x9d, 0x40, 0x12], 256, "IS25LQ020"),
    writable([0x9d, 0x40, 0x13], 512, "IS25LQ040"),
    writable([0x8c, 0x30, 0x13], 512, "F25L04PA"),
    writable([0x5e, 0x60, 0x12], 256, "ZB25VQ20"),
    writable([0x5e, 0x60, 0x13], 512, "ZB25VQ40"),
    writable([0x7f, 0x9d, 0x21], 128, "Pm25LD010C"),
    writable([0x7f, 0x9d, 0x22], 256, "Pm25LD020C"),
    read_only([0xbf, 0x25, 0x8c], 256, "25VF020B"),
    read_only([0xbf, 0x25, 0x8d], 512, "25VF040B"),
    read_only([0x7f, 0x9d, 0x7c], 128, "Pm25LV010A"),
    read_only([0x7f, 0x9d, 0x7d], 256, "Pm25LV020A"),
    read_only([0x7f, 0x9d, 0x7e], 512, "Pm25LV040"),
    read_only([0xc2, 0x22, 0x11], 128, "MX25L1021E"),
    read_only([0x8c, 0x30, 0x11], 128, "F25L01PA"),
    read_only([0x8c, 0x30, 0x12], 256, "F25L02PA"),
    read_only([0x20, 0x20, 0x11], 128, "M25P10"),
    read_only([0x20, 0x20, 0x12], 256, "M25P20"),
    read_only([0x20, 0x20, 0x13], 512, "M25P40"),
    read_only([0x20, 0x80, 0x11], 128, "M25PE10"),
    read_only([0x20, 0x80, 0x12], 256, "M25PE20"),
    read_only([0x20, 0x80, 0x13], 512, "M25PE40"),
    read_only([0x1f, 0x43, 0x00], 256, "AT25DF021"),
    read_only([0x1f, 0x44, 0x01], 512, "AT25DF041A"),
    read_only([0xc8, 0x41, 0x12], 256, "GD25Q21B"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_and_names_are_unique_and_sizes_fit_24_bit_addresses() {
        let ids: HashSet<_> = CHIPS.iter().map(|chip| chip.id).collect();
        let names: HashSet<_> = CHIPS.iter().map(|chip| chip.name).collect();
        assert_eq!((ids.len(), names.len()), (CHIPS.len(), CHIPS.len()));
        assert!(CHIPS.iter().all(|c| [128, 256, 512, 2048].contains(&c.kib)));
        assert_eq!(CHIPS.iter().filter(|chip| chip.writable).count(), 40);
        assert_eq!(CHIPS.iter().filter(|chip| !chip.writable).count(), 17);
        assert_eq!(CHIPS.iter().filter(|chip| chip.tested()).count(), 1);
    }

    /// Most makers put the size into the last ID byte: 2 to the power of it, in bytes.
    /// The Pm25LD types, whose ID begins with 7F, count from 21 for 128 KiB.
    #[test]
    fn sizes_match_the_id_where_the_id_tells_the_size() {
        for chip in CHIPS.iter().filter(|chip| chip.writable) {
            let power = match chip.id {
                [0x7f, _, last] => last - 0x10,
                [.., last] => last,
            };
            assert_eq!(chip.capacity(), 1 << power, "{}", chip.name);
        }
    }

    #[test]
    fn no_answer_is_not_a_chip() {
        assert_eq!(find([0; 3]), None);
        assert_eq!(find([0xff; 3]), None);
        assert_eq!(find([0x68, 0x40, 0x11]).unwrap().name, "BY25D10");
    }
}
