//! Checks a firmware image. The layout is described in `docs/image-format.md`.

use sha2::{Digest, Sha256};
use std::ops::Range;

const HEADER: usize = 0x100;
const DIRECTORY: usize = 0x200;
/// Start of the drivers for the PC.
pub const OPTION_ROMS: usize = 0x2000;
/// 16 bytes at the start of the directory, and in the header behind `ASMT`.
const SIGNATURE: [u8; 16] = [
    0x2c, 0x47, 0x67, 0x21, 0xf2, 0x73, 0x90, 0x47, 0x88, 0xf4, 0x26, 0x0c, 0xb1, 0x3e, 0x3e, 0x98,
];
const SIZES: [usize; 2] = [0x20_000, 0x40_000];

/// ASMedia's updater knows areas for settings of the card's maker here, between the
/// directory and the drivers for the PC. They are empty in all known firmware files.
pub const MAKER_AREA: Range<usize> = 0x300..OPTION_ROMS;

/// The UEFI drivers of ASMedia's releases: SHA-256, release, and whether the driver cuts
/// sector numbers to 32 bits, which is the fault on disks over 2 TiB.
const DRIVERS: [(&str, &str, bool); 5] = [
    (
        "b1057e8c0c3b422e297fa141ba5a67aad37747ad5e001e17264228fbcc2d295b",
        "191114",
        true,
    ),
    (
        "be6d9405ad8eb6e5b3d4df8ee32624b528871de5c15f3eebf5394718b68a6135",
        "201105 and 211108",
        true,
    ),
    (
        "e5ce35cb77e8a6006f3c170f6c450111c1e45f1f1dada766405475e04be2c2fc",
        "221118",
        false,
    ),
    (
        "525fcd9abb708518941a44103ba3be388fadcb356d88808f564cdeb867901e01",
        "241025",
        false,
    ),
    (
        "e7e11b5d20c2041c2c5232934d24c0893789fa253b4e592b061def2d309758b7",
        "241224 and 250613",
        false,
    ),
];

/// SHA-256 of the settings for the PCIe lanes, 0x004 to 0x0FF, in ASMedia's releases. No
/// checksum in the image covers them.
const LANE_SETTINGS: [&str; 3] = [
    // 201105 to 221118
    "a5157af39a529b58ee6c2d89093fd4625365d6ada0be4164895bb0189b2abf9e",
    // 241025 to 250613
    "a1145a31d559750e1686f6568e0f93cd1dc46665372bb061be246469677f508c",
    // 191114
    "b28a7d4e53efc24eebb71f74965603e87363494dafba9d1ead81880042d6a785",
];

/// The driver that a PC with a UEFI BIOS loads from the card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Driver {
    None,
    Unknown,
    Known {
        release: &'static str,
        /// Writes to the wrong place on disks over 2 TiB.
        faulty: bool,
    },
}

impl Driver {
    fn from_sha256(digest: &str) -> Self {
        match DRIVERS.iter().find(|(known, ..)| *known == digest) {
            Some(&(_, release, faulty)) => Self::Known { release, faulty },
            None => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    /// Length of the image. The file can be longer.
    pub size: usize,
    pub version: Option<[u8; 6]>,
    pub driver: Driver,
    /// The drivers for the PC begin at `OPTION_ROMS` and lie before this address. For a file
    /// that is not a good image this is its end.
    pub drivers_end: usize,
    /// The settings for the PCIe lanes are those of a release by ASMedia.
    pub known_lanes: bool,
    /// The file goes on behind the image, and not only with blank bytes.
    pub data_behind: bool,
    /// What is wrong. Empty for a good image.
    pub problems: Vec<String>,
}

/// `221118-0000-00` for the bytes `22 11 18 00 00 00`.
pub fn version_text(version: [u8; 6]) -> String {
    let [a, b, c, d, e, f] = version;
    format!("{a:02X}{b:02X}{c:02X}-{d:02X}{e:02X}-{f:02X}")
}

pub fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The usual CRC-32, as in zlib.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 }
        })
    })
}

fn byte_sum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |sum, byte| sum.wrapping_add(*byte))
}

fn little(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn big(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// Address, length and CRC-32 of one part of the image, as stored in the directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    start: u32,
    length: u32,
    crc: u32,
}

impl Entry {
    fn range(self, size: usize) -> Option<Range<usize>> {
        let start = self.start as usize;
        let end = start.checked_add(self.length as usize)?;
        (self.length > 0 && end <= size).then_some(start..end)
    }
}

/// Check everything and list every problem, not only the first.
pub fn check(file: &[u8]) -> Report {
    let mut report = Report {
        size: file.len(),
        version: None,
        driver: Driver::None,
        drivers_end: file.len(),
        known_lanes: false,
        data_behind: false,
        problems: vec![],
    };
    if file.len() < OPTION_ROMS {
        report.problems.push(format!(
            "The file has only {} bytes. That is too short for an image.",
            file.len()
        ));
        return report;
    }
    let mut problems = vec![];

    if file[DIRECTORY..][..16] != SIGNATURE {
        problems.push("The signature at 0x200 is missing. This is not an ASM1166 image.".into());
    }
    if file[HEADER..][..4] != *b"ASMT" || file[HEADER + 4..][..16] != SIGNATURE {
        problems.push("The signature in the header at 0x100 is missing.".into());
    }

    let declared = little(file, 0x2f4) as usize;
    if !SIZES.contains(&declared) {
        problems.push(format!(
            "The size stored at 0x2F4 is {declared} bytes. Only 131072 and 262144 are possible."
        ));
    } else if file.len() < declared {
        problems.push(format!(
            "The file has {} bytes, but the image should have {declared}. A part is missing.",
            file.len()
        ));
    } else {
        report.size = declared;
        report.data_behind = file[declared..].iter().any(|byte| *byte != 0xff);
    }
    let image = &file[..report.size];
    report.known_lanes = LANE_SETTINGS.contains(&sha256(&image[4..HEADER]).as_str());

    let entry = |at| Entry {
        start: little(image, at),
        length: little(image, at + 4),
        crc: little(image, at + 8),
    };
    let roms = entry(0x220);
    let header = entry(0x230);
    let program = entry(0x240);
    let extra = entry(0x250);
    if roms.start as usize != OPTION_ROMS {
        problems.push("The entry at 0x220 does not point to 0x2000.".into());
    }
    if (header.start, header.length) != (HEADER as u32, 0x100) {
        problems.push("The entry at 0x230 does not point to the header at 0x100.".into());
    }
    let mut parts = vec![
        ("drivers for the PC", 0x220, roms),
        ("header", 0x230, header),
        ("program", 0x240, program),
    ];
    if (extra.start, extra.length, extra.crc) != (0, 0, 0) {
        parts.push(("extra part", 0x250, extra));
    }
    for (name, at, entry) in parts {
        match entry.range(image.len()) {
            None => problems.push(format!(
                "The entry at {at:#x} ({name}) points outside the image."
            )),
            Some(range) if crc32(&image[range.clone()]) != entry.crc => problems.push(format!(
                "The checksum of the part \"{name}\" is wrong (CRC-32 at {:#x}).",
                at + 8
            )),
            Some(_) => {}
        }
    }

    if (big(image, 0x114), big(image, 0x118)) != (program.start, program.length) {
        problems.push(
            "The address or size of the program in the header (0x114, 0x118) differs from the entry at 0x240."
                .into(),
        );
    }
    if big(image, 0x11c) != program.crc {
        problems.push(
            "The second copy of the program's checksum (0x11C) is wrong. The chip would ignore this image and run its built-in program 190606. ASMedia's updaters do not notice this fault."
                .into(),
        );
    }
    if little(image, 0) != program.start {
        problems.push("The address at 0x000 does not point to the program.".into());
    }
    for (start, end) in [(HEADER, 0x12f), (DIRECTORY, 0x2ff)] {
        if byte_sum(&image[start..end]) != image[end] {
            problems.push(format!("The byte sum at {end:#x} is wrong."));
        }
    }

    match program
        .range(image.len())
        .and_then(|at| image[at].get(..0x1d))
    {
        Some(start) if start[0x16..] == *b"2116RAM" => {
            report.version = Some(start[0x10..0x16].try_into().unwrap());
        }
        _ => problems.push(
            "The program does not carry the name 2116RAM. It is not a program for the ASM1166."
                .into(),
        ),
    }

    let end = roms.range(image.len()).map_or(0, |range| range.end);
    match uefi_driver(image, end) {
        Ok(Some(driver)) => report.driver = Driver::from_sha256(&sha256(driver)),
        Ok(None) => {}
        Err(at) => {
            report.driver = Driver::Unknown;
            problems.push(format!(
                "The drivers for the PC cannot be read: there is no complete option ROM at {at:#x}."
            ));
        }
    }
    if problems.is_empty() {
        report.drivers_end = end.max(program.start as usize);
    }
    report.problems = problems;
    report
}

/// Walk the option ROMs from 0x2000, which must all lie before `end`. Returns the UEFI
/// driver, or the address of the ROM that is not one.
fn uefi_driver(image: &[u8], end: usize) -> Result<Option<&[u8]>, usize> {
    let word = |rom: &[u8], at: usize| {
        let bytes = rom.get(at..at + 2)?;
        Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
    };
    let mut at = OPTION_ROMS;
    let mut driver = None;
    loop {
        // Length, type, last-image bit and offset of the driver.
        let parsed = (|| {
            let rest = image.get(at..end)?;
            if rest.get(..2)? != [0x55, 0xaa] {
                return None;
            }
            let data = rest.get(word(rest, 0x18)?..)?;
            if data.get(..4)? != b"PCIR" {
                return None;
            }
            let rom = rest.get(..word(data, 0x10)? * 512)?;
            let kind = *data.get(0x14)?;
            let last = data.get(0x15)? & 0x80 != 0;
            if kind == 3 {
                driver = driver.or(Some(rom.get(word(rom, 0x16)?..)?));
            }
            (!rom.is_empty()).then_some((rom.len(), last))
        })();
        match parsed {
            None => return Err(at),
            Some((_, true)) => return Ok(driver),
            Some((length, false)) => at += length,
        }
    }
}

/// Small valid images for the tests. They hold no code from ASMedia.
#[cfg(test)]
pub(crate) mod sample {
    use super::*;

    pub const PROGRAM: usize = 0x16400;
    pub const LEGACY_ROM: usize = 0x2000;
    pub const UEFI_ROM: usize = 0x2400;
    pub const ROMS_END: usize = 0x2a00;

    /// Bring all checksums up to date, in the order in which they depend on each other.
    pub fn seal(image: &mut [u8]) {
        let part = |image: &[u8], at: usize| {
            let start = little(image, at) as usize;
            let end = start + little(image, at + 4) as usize;
            crc32(&image[start..end])
        };
        let crc = part(image, 0x240);
        image[0x11c..0x120].copy_from_slice(&crc.to_be_bytes());
        image[0x12f] = byte_sum(&image[0x100..0x12f]);
        for at in [0x220, 0x230, 0x240] {
            let crc = part(image, at);
            image[at + 8..at + 12].copy_from_slice(&crc.to_le_bytes());
        }
        image[0x2ff] = byte_sum(&image[0x200..0x2ff]);
    }

    /// Only the sums, which do not depend on what the entries say.
    pub fn reseal_sums(image: &mut [u8]) {
        image[0x12f] = byte_sum(&image[0x100..0x12f]);
        image[0x2ff] = byte_sum(&image[0x200..0x2ff]);
    }

    /// `seed` changes the content of the program and of the drivers.
    pub fn image(kib: usize, seed: u8) -> Vec<u8> {
        let mut image = vec![0xff; kib * 1024];
        let put = |image: &mut Vec<u8>, at: usize, bytes: &[u8]| {
            image[at..at + bytes.len()].copy_from_slice(bytes);
        };
        let program = PROGRAM as u32;
        let size = 0x8000_u32;
        image[..0x300].fill(0);
        put(&mut image, 0, &program.to_le_bytes());
        put(&mut image, 0x100, b"ASMT");
        put(&mut image, 0x104, &SIGNATURE);
        put(&mut image, 0x114, &program.to_be_bytes());
        put(&mut image, 0x118, &size.to_be_bytes());
        put(&mut image, 0x200, &SIGNATURE);
        for (at, start, length) in [
            (0x220, 0x2000, (ROMS_END - 0x2000) as u32),
            (0x230, 0x100, 0x100),
            (0x240, program, size),
        ] {
            put(&mut image, at, &u32::to_le_bytes(start));
            put(&mut image, at + 4, &length.to_le_bytes());
        }
        let length = (kib * 1024) as u32;
        put(&mut image, 0x2f4, &length.to_le_bytes());

        for (at, end, kind, last) in [(LEGACY_ROM, UEFI_ROM, 0, 0), (UEFI_ROM, ROMS_END, 3, 0x80)] {
            for (n, byte) in image[at..end].iter_mut().enumerate() {
                *byte = (n as u8).wrapping_mul(7) ^ seed;
            }
            put(&mut image, at, &[0x55, 0xaa]);
            put(&mut image, at + 0x16, &[0x40, 0, 0x1c, 0]);
            put(&mut image, at + 0x1c, b"PCIR");
            put(&mut image, at + 0x1c + 0x10, &[((end - at) / 512) as u8, 0]);
            put(&mut image, at + 0x1c + 0x14, &[kind, last]);
        }

        for (n, byte) in image[PROGRAM..PROGRAM + 0x5000].iter_mut().enumerate() {
            *byte = (n as u8) ^ (n >> 8) as u8 ^ seed;
        }
        image[PROGRAM + 0x5000..PROGRAM + 0x8000].fill(0);
        let name = [&[0x22, 0x11, 0x18, 0, seed, 0][..], b"2116RAM"].concat();
        put(&mut image, PROGRAM + 0x10, &name);
        seal(&mut image);
        image
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems_after(change: impl FnOnce(&mut Vec<u8>), seal: bool) -> Vec<String> {
        let mut image = sample::image(128, 1);
        change(&mut image);
        if seal {
            sample::seal(&mut image);
        }
        check(&image).problems
    }

    #[track_caller]
    fn only(problems: Vec<String>, expected: &str) {
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains(expected), "{problems:?}");
    }

    #[test]
    fn crc_is_the_usual_one() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn good_images_of_both_sizes_pass() {
        for kib in [128, 256] {
            let report = check(&sample::image(kib, 5));
            assert_eq!(report.problems, NONE);
            assert_eq!(report.size, kib * 1024);
            assert_eq!(version_text(report.version.unwrap()), "221118-0005-00");
            assert_eq!(report.driver, Driver::Unknown);
        }
    }
    const NONE: [String; 0] = [];

    #[test]
    fn a_longer_file_is_an_image_whatever_is_behind_it() {
        let mut file = sample::image(128, 1);
        file.resize(0x80000, 0xff);
        for data_behind in [false, true] {
            let report = check(&file);
            assert_eq!((report.problems, report.size), (vec![], 0x20000));
            assert_eq!(report.data_behind, data_behind);
            file[0x7ffff] = 0;
        }
        file[0x2100] ^= 1;
        only(check(&file).problems, "drivers for the PC");
    }

    #[test]
    fn the_drivers_end_before_the_program_or_with_a_bad_file() {
        let mut image = sample::image(256, 1);
        assert_eq!(check(&image).drivers_end, sample::PROGRAM);
        image[0x2100] ^= 1;
        assert_eq!(check(&image).drivers_end, 0x40000);
        assert_eq!(check(&[0; 0x20000]).drivers_end, 0x20000);
    }

    /// The real settings are ASMedia's and not in this source, so only the unknown case can
    /// be shown here. The test with real images shows the other one.
    #[test]
    fn unknown_lane_settings_are_noticed_but_are_no_problem() {
        let report = check(&sample::image(128, 1));
        assert!(!report.known_lanes);
        assert_eq!(report.problems, NONE);
        assert!(LANE_SETTINGS.iter().all(|digest| digest.len() == 64));
    }

    #[test]
    fn a_short_or_empty_file_is_refused() {
        only(check(&[]).problems, "too short");
        only(check(&[0xff; 0x1fff]).problems, "too short");
        let image = sample::image(256, 1);
        let problems = check(&image[..0x20000]).problems;
        only(problems, "A part is missing");
    }

    #[test]
    fn signatures_must_be_right() {
        for at in [0x200, 0x20f] {
            only(problems_after(|image| image[at] ^= 1, true), "at 0x200");
        }
        for at in [0x100, 0x103, 0x104, 0x113] {
            only(problems_after(|image| image[at] ^= 1, true), "at 0x100");
        }
    }

    #[test]
    fn the_stored_size_must_be_possible_and_match_the_file() {
        only(
            problems_after(|image| image[0x2f4] = 1, true),
            "Only 131072 and 262144",
        );
        only(
            problems_after(|image| image[0x2f6] = 4, true),
            "A part is missing",
        );
    }

    /// One wrong bit in each checksum. The second copy of the program's checksum is inside
    /// the header, so its own error is the only one after the others were brought up to date.
    #[test]
    fn every_checksum_is_checked() {
        for (at, expected) in [(0x228, "CRC-32 at 0x228"), (0x238, "CRC-32 at 0x238")] {
            let problems = problems_after(
                |image| {
                    image[at] ^= 1;
                    image[0x2ff] = byte_sum(&image[0x200..0x2ff]);
                },
                false,
            );
            only(problems, expected);
        }
        only(problems_after(|image| image[0x2ff] ^= 1, false), "0x2ff");
        let reseal_header = |image: &mut Vec<u8>| {
            let crc = crc32(&image[0x100..0x200]);
            image[0x238..0x23c].copy_from_slice(&crc.to_le_bytes());
            image[0x2ff] = byte_sum(&image[0x200..0x2ff]);
        };
        let problems = problems_after(
            |image| {
                image[0x12f] ^= 1;
                reseal_header(image);
            },
            false,
        );
        only(problems, "0x12f");
        let problems = problems_after(
            |image| {
                image[0x11c] ^= 1;
                image[0x12f] = byte_sum(&image[0x100..0x12f]);
                reseal_header(image);
            },
            false,
        );
        only(problems, "run its built-in program 190606");
    }

    #[test]
    fn a_changed_byte_in_each_part_is_noticed() {
        for (at, part) in [
            (0x2100, "drivers for the PC"),
            (0x1f0, "header"),
            (sample::PROGRAM + 0x7fff, "program"),
        ] {
            only(problems_after(|image| image[at] ^= 1, false), part);
        }
    }

    #[test]
    fn several_problems_are_all_listed() {
        let problems = problems_after(
            |image| {
                image[0] ^= 1;
                image[0x2100] ^= 1;
                image[sample::PROGRAM + 0x100] ^= 1;
            },
            false,
        );
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn entries_must_point_to_the_right_places() {
        let set = |at: usize, value: u32| {
            move |image: &mut Vec<u8>| {
                image[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
        };
        let has = |problems: Vec<String>, expected: &str| {
            assert!(
                problems.iter().any(|p| p.contains(expected)),
                "{problems:?}"
            );
        };
        has(problems_after(set(0x220, 0x2200), true), "at 0x220");
        has(problems_after(set(0x230, 0x110), true), "at 0x230");
        has(problems_after(set(0x234, 0x80), true), "at 0x230");
        for at in [0x220, 0x230, 0x240] {
            for (field, value) in [(at + 4, 0), (at + 4, u32::MAX), (at, 0x1ffff)] {
                has(problems_after(set(field, value), false), "outside");
            }
        }
    }

    #[test]
    fn the_optional_entry_is_checked_only_if_it_is_used() {
        let with_extra = |crc_change: u32| {
            problems_after(
                |image| {
                    let crc = crc32(&image[0x3000..0x3100]) ^ crc_change;
                    for (at, value) in [(0x250, 0x3000), (0x254, 0x100), (0x258, crc)] {
                        image[at..at + 4].copy_from_slice(&u32::to_le_bytes(value));
                    }
                },
                true,
            )
        };
        assert_eq!(with_extra(0), NONE);
        only(with_extra(1), "CRC-32 at 0x258");
    }

    #[test]
    fn the_copy_in_the_header_must_equal_the_directory() {
        for at in [0x114, 0x116, 0x118, 0x11b] {
            only(problems_after(|image| image[at] ^= 1, true), "0x114, 0x118");
        }
    }

    #[test]
    fn pointer_and_name_of_the_program_are_checked() {
        only(problems_after(|image| image[1] ^= 1, true), "at 0x000");
        let name = sample::PROGRAM + 0x16;
        let problems = problems_after(|image| image[name] = b'3', true);
        only(problems, "2116RAM");
    }

    #[test]
    fn the_option_roms_must_form_a_complete_chain() {
        use sample::{LEGACY_ROM, ROMS_END, UEFI_ROM};
        for (at, value) in [
            (LEGACY_ROM, 0),               // 55 AA
            (LEGACY_ROM + 0x19, 0xff),     // pointer to PCIR
            (LEGACY_ROM + 0x1c, 0),        // PCIR
            (LEGACY_ROM + 0x1c + 0x10, 0), // length
            (UEFI_ROM, 0),                 // second ROM
            (UEFI_ROM + 0x1c + 0x10, 4),   // reaches beyond the checked area
            (UEFI_ROM + 0x1c + 0x15, 0),   // no last ROM
            (UEFI_ROM + 0x17, 0xff),       // driver outside its ROM
        ] {
            let problems = problems_after(|image| image[at] = value, true);
            only(problems, "no complete option ROM");
        }
        assert_eq!(ROMS_END, 0x2a00);
    }

    #[test]
    fn the_driver_is_hashed_from_its_start_to_the_end_of_its_rom() {
        let image = sample::image(128, 1);
        let driver = uefi_driver(&image, sample::ROMS_END).unwrap().unwrap();
        assert!(*driver == image[sample::UEFI_ROM + 0x40..sample::ROMS_END]);
        // Without a UEFI ROM.
        let mut legacy = image.clone();
        legacy[sample::LEGACY_ROM + 0x1c + 0x15] = 0x80;
        sample::seal(&mut legacy);
        assert_eq!(check(&legacy).driver, Driver::None);
    }

    #[test]
    fn releases_up_to_211108_have_the_faulty_driver() {
        for (digest, release, faulty) in DRIVERS {
            assert_eq!(digest.len(), 64);
            assert_eq!(release[..6] < *"221118", faulty, "{release}");
            assert_eq!(
                Driver::from_sha256(digest),
                Driver::Known { release, faulty }
            );
        }
        assert_eq!(Driver::from_sha256("00"), Driver::Unknown);
    }

    /// Whatever a file holds, the checks end without a crash.
    #[test]
    fn damaged_files_never_crash_the_checks() {
        let good = sample::image(128, 1);
        let mut random = 1_u32;
        let mut next = || {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (random >> 8) as usize
        };
        for _ in 0..300 {
            let mut image = good.clone();
            for _ in 0..4 {
                let at = [0, 0x100, 0x200, 0x2f0, 0x2010, 0x2410][next() % 6] + next() % 0x60;
                image[at] = next() as u8;
            }
            sample::reseal_sums(&mut image);
            let length = [good.len(), 0x2000 + next() % 0x1e000][next() % 2];
            check(&image[..length]);
        }
    }
}
