# The layout of an ASM1166 firmware image

An image has exactly 128 KiB (`0x20000`) or 256 KiB (`0x40000`). It is written to the start of the flash chip. We compared nine firmware
releases from 191114 to 250613. All of them have this layout.

| Address | Content |
|---|---|
| `0x000` | address of the program, then settings for the two PCIe lanes |
| `0x100` | header, 256 bytes, begins with `ASMT` |
| `0x200` | directory, 256 bytes |
| `0x300` to `0x1FFF` | blank. ASMedia's Windows updater knows areas here for settings of the card's maker and for a record of the firmware. |
| `0x2000` | drivers for the PC, called option ROMs |
| `0x16000`, `0x16400` or `0x1BC00` | the program for the processor in the ASM1166 (type 8051), 32 KiB |

Unused space is filled with `FF`.

## Header at `0x100`

Numbers in the header are big-endian: the highest byte comes first.

| Address | Content |
|---|---|
| `0x100` | `ASMT` |
| `0x104` | signature, 16 bytes: `2C 47 67 21 F2 73 90 47 88 F4 26 0C B1 3E 3E 98` |
| `0x114` | address of the program |
| `0x118` | size of the program |
| `0x11C` | CRC-32 of the program |
| `0x12F` | sum of the bytes `0x100` to `0x12E`, lowest 8 bits |

## Directory at `0x200`

Numbers in the directory are little-endian: the lowest byte comes first.

| Address | Content |
|---|---|
| `0x200` | the same signature, 16 bytes |
| `0x220` | drivers for the PC: address (always `0x2000`), size, CRC-32 |
| `0x230` | header: address `0x100`, size `0x100`, CRC-32 |
| `0x240` | program: address, size, CRC-32 |
| `0x250` | one more part, optional. All zeros in every release we know. |
| `0x2F4` | size of the image |
| `0x2FF` | sum of the bytes `0x200` to `0x2FE`, lowest 8 bits |

The CRC-32 is the usual one, as in zlib.

## The checksums and their order

Some checksums cover others. After a change to the program, compute these five fields again, in this order:

1. `0x11C`: CRC-32 of the program, big-endian
2. `0x12F`: sum of the header, which covers `0x11C`
3. `0x238`: CRC-32 of the header, which covers `0x11C` and `0x12F`
4. `0x248`: CRC-32 of the program, little-endian
5. `0x2FF`: sum of the directory, which covers `0x238` and `0x248`

After a change to the drivers for the PC, compute `0x228` before `0x2FF`.

**Do not forget `0x11C`.** ASMedia's own updaters do not check it. But our test card ignored an image whose only wrong field was
this one. It ran the program that is built into the chip instead, version 190606. The same card accepts changed programs if all five
fields are right.

No known checksum covers the first 256 bytes and the blank areas. In the blank areas `check` cannot notice a changed byte. In the first 256 bytes
it checks the address of the program at `0x000`, and it compares the settings for the PCIe lanes (`0x004` to `0x0FF`) with those of the releases
we know:

| SHA-256 of `0x004` to `0x0FF` | Firmware |
|---|---|
| `b28a7d4e53efc24eebb71f74965603e87363494dafba9d1ead81880042d6a785` | 191114 |
| `a5157af39a529b58ee6c2d89093fd4625365d6ada0be4164895bb0189b2abf9e` | 201105 to 221118 |
| `a1145a31d559750e1686f6568e0f93cd1dc46665372bb061be246469677f508c` | 241025 to 250613 |

Other settings are not an error. The tool only prints a note.

## A file that is longer than its image

A backup of a bigger flash chip goes on behind the image. The size at `0x2F4` tells where the image ends. What comes after it can be blank or
the rest of an older, longer image. This is not an error. `flash` writes only the image, `restore` writes the whole file.

## The program

| Address in the program | Content |
|---|---|
| `0x10` | version, 6 bytes. `22 11 18 00 00 00` is 221118-0000-00. The first three bytes are the date. |
| `0x16` | name `2116RAM` |

The program copies its version to the PCI configuration space of the card, at `0xF0`. `list` reads it there.

Some releases have bad reports. The tool prints a warning for them, but does not refuse them:

- 221118-003E and 221118-0048: owners report many PCIe errors and lost disks.
- 191114: in one PC the card was not found any more with this release.

## Drivers for the PC

The option ROMs follow each other from `0x2000`. Each begins with `55 AA`. The 16-bit number at `0x18` of the ROM leads to a structure that
begins with `PCIR`. It holds the length in units of 512 bytes (at `0x10` of the structure), the type (at `0x14`: 0 for an old BIOS, 3 for UEFI),
and a mark for the last ROM (bit 7 at `0x15`).

In a ROM for UEFI, the 16-bit number at `0x16` leads to the driver. The driver goes on to the end of this ROM.

## The fault on disks larger than 2 TiB

The PC can load the UEFI driver from the card before the operating system starts. In older releases this driver cuts sector numbers to 32
bits. A write beyond 2 TiB then goes to a wrong place on the disk and destroys what is there.

Some BIOSes write to the end of a disk on their own, to repair the second copy of the partition table. Owners of cards with the firmware
211108 and 191017 reported that they lost file data this way.

The tool knows the drivers by their SHA-256:

| Driver SHA-256 | Firmware | Fault |
|---|---|---|
| `b1057e8c0c3b422e297fa141ba5a67aad37747ad5e001e17264228fbcc2d295b` | 191114 | yes |
| `be6d9405ad8eb6e5b3d4df8ee32624b528871de5c15f3eebf5394718b68a6135` | 201105, 211108 | yes |
| `e5ce35cb77e8a6006f3c170f6c450111c1e45f1f1dada766405475e04be2c2fc` | 221118 | no |
| `525fcd9abb708518941a44103ba3be388fadcb356d88808f564cdeb867901e01` | 241025 | no |
| `e7e11b5d20c2041c2c5232934d24c0893789fa253b4e592b061def2d309758b7` | 241224, 250613 | no |

We found this in the machine code, and by running all five drivers in an interpreter. We did not try it with a real disk.

- Disks of 2 TiB or less are not affected.
- Linux does not use this driver. The danger is before Linux starts.
- The driver for old BIOSes does not have the fault.
- The card's own program does not matter. A card that runs its built-in program can still offer the faulty driver to the PC.
- Until you have a firmware without the fault, do not connect a disk larger than 2 TiB. In some BIOSes you can also switch off the option
  ROMs of storage cards.
