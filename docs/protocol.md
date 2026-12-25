# How the tool reaches the flash chip

The ASM1166 has a small controller through which the PC can send commands to the card's flash chip (SPI). There is no public
document about it. ASMedia's updater for Linux uses it in the same way.

This page marks where a statement comes from:

- **updater**: ASMedia's updater for Linux does it this way
- **measured**: seen on our test card (PCIe, flash chip BY25D10)
- **ours**: a rule of this tool

## Registers

The registers are in the card's first memory range, BAR0. The tool maps the first `0x1B08` bytes of it through the file
`resource0` in sysfs. The driver `ahci` stays bound. It uses another range, BAR5. A card without a driver works too, if access to its memory
is switched on (bit 1 of the command register, byte `0x04` of the PCI configuration space). The tool only checks this bit.

`ahci` reserves all memory ranges of the card, also BAR0. Linux kernels that were built with `CONFIG_IO_STRICT_DEVMEM` then refuse to map it,
with the error "invalid argument". The kernel option `iomem=relaxed` switches this check off. With Secure Boot, Linux can refuse it with
"operation not permitted".

| Offset | Width | Content |
|---|---|---|
| `0x1B00` | 32 bits | Data, up to four bytes. The first byte is in the lowest bits. |
| `0x1B04` | 32 bits | Control, see below |
| `0x1B06` | 8 bits | State of the bus request. This is a part of the control register. |

| Bits of the control register | Meaning |
|---|---|
| 0 to 2 | number of bytes of a transfer, 1 to 4 |
| 3 (`0x08`) | direction: 1 sends to the flash chip, 0 receives |
| 4 (`0x10`) | 1 deselects the flash chip and ends a command |
| 5 (`0x20`) | set to start a transfer, cleared by the controller when it is done |
| 16 (`0x10000`) | the PC requests the bus |
| 17 (`0x20000`) | the PC has the bus. The same bit is `0x02` at `0x1B06`. |

All other bits are written back as they were read.

**Only single 8-bit and 32-bit accesses are allowed.** Once a PC lost the PCIe link to the card. Its error log showed that the card
had answered a request for 8 bytes with only 4, which PCIe does not allow. We think that this was the cause. Tools such as `dd` or
`hexdump` may read 8 bytes at once. Do not use them on the card's memory.

## Take the bus and give it back (updater)

1. Read the control register. All ones mean that the card does not answer. If a transfer runs, if the bus is already requested, or
   if the flash chip is still selected, the tool stops here and writes nothing (ours).
2. Set bit 16 and wait until bit 17 is set, 3 seconds at most. If that fails, clear bit 16 again.
3. Work.
4. Clear bit 16 and set bit 4. Read the register again to see that the bus is free (ours).

Measured: at rest the control register is `0x00000010`. With the bus it is `0x00030010`, after less than 3 microseconds.

## One command to the flash chip

1. Clear bit 4 of the control register. This selects the chip.
2. Send the bytes of the command, up to four at a time:
   wait until bit 5 is clear, write the data register, then write the control register with the number of bytes, bit 3 and bit 5.
3. Receive the answer, up to four bytes at a time: write the control register with the number of bytes and bit 5, wait until bit 5 is
   clear, read the data register.
4. Set bit 4. This deselects the chip.

Each transfer may take 1 second at most.

This tool adds two checks that ASMedia's updater does not have (ours). Before it starts to send, it reads the data register back. After
sending, it checks that the control register shows a send of the right length. Without these checks, a lost register write would send
old data, and the flash chip could take it for another command. Measured: both registers can be read back this way.

## Commands

| Bytes | Command | Used for |
|---|---|---|
| `9F` | read ID | 3 bytes |
| `05` | read status register | bit 0: busy, bit 1: writing is on, others: protection |
| `03` + address | read data | up to 4096 bytes per command |
| `06` | switch writing on | before every command below |
| `04` | switch writing off | cleaning up |
| `20` + address | erase a sector of 4 KiB | |
| `02` + address + data | write a page of 256 bytes | |
| `01 00` | write 0 to the status register | only with `--unprotect` |

An address has three bytes, the highest first. The tool sends no other commands.

## Reading

The tool reads the status register, the ID, and the status register again. A busy chip gets no other command. From an unknown chip it
reads nothing else. It reads the whole chip twice, and both results must be equal.

If writing is still switched on after a run that was interrupted, the tool first switches it off with `04`. Otherwise the chip could take a
broken read command for a write.

## Writing

After your `yes` the tool takes the bus again. The ID, the status register and the whole content must be the same as in the backup. Then:

1. Send one read command in pieces, at a place with known content. This shows that the checks between the pieces do not disturb a
   command. On a blank chip this step is left out.
2. With `--unprotect`: clear the protection. The status register must then be 0.
3. If the drivers for the PC change: erase the sector at `0x2000`.
4. For each 4 KiB sector that differs, in the order below: erase it, check that it is blank, write the pages that are not blank, and check the
   sector.
5. Read the whole chip and compare it.

The order protects against a power failure in the middle of the write:

- **The first sector comes last.** It holds the checksums. Before that, they do not match the rest. Our test card ignored an image with one
  wrong checksum and ran its built-in program.
- **The sector at `0x2000` comes last but one, if the drivers for the PC change.** The PC does not know the checksums of the image. As far as we
  know, it runs the drivers if it finds their header at `0x2000`. This header is erased before everything else and written after everything else, so the PC never
  finds a mixture of old and new drivers. Inside this sector the page with the header comes last, after a check of the other pages.
- All other sectors are written from the highest address down.

"The drivers change" means: a sector differs that lies between `0x2000` and the start of the program. If `restore` writes something that is not
an image, every sector from `0x2000` on counts. If only the program changes, nothing extra is erased.

If a write fails, the tool reads the chip once more. If the chip still holds the old content, and that was a complete image or blank, nothing was
changed, and the exit code is 1.

For every erase and every page: switch writing on, check that the status register is exactly `02`, send the command, wait until the chip
is ready, and check that the status register is 0. Only then the tool reads data again. The first wrong value stops everything. There is no
automatic second try.

The tool waits 1 second at most for a page and 3 seconds for a sector.

Nothing is printed and no file is written while the tool has the bus. The signals of Ctrl-C, Ctrl-Z, `kill` and a closed terminal wait until the
bus is free. After the write has begun, they wait until the result is printed.

| Measured with the BY25D10 | Time |
|---|---|
| read 128 KiB | 0.2 s |
| write a page of 256 bytes | 1.0 ms |
| erase a sector of 4 KiB | 50 to 58 ms |
| the largest write: 28 sectors, with all checks | 2.9 s |

## Limits

- Some chips have a second status register with more protection bits. The tool does not read it. If such a bit protects a sector, the
  erase has no effect. The tool then notices that the sector is not blank, or that writing is still switched on, and stops. If nothing on the
  chip has changed, it says so and names such a protection as a possible cause.
- A power failure during the erase or the write of a single page can leave this page half done. The tests on the simulated card treat an erase
  as one step.
- On some chips bit 6 of the status register does not protect anything. It switches on a faster way to read (QE, for example on the
  MX25V and IS25LQ types). The tool treats it like protection.
- A pin of the flash chip can lock the status register. Then `--unprotect` has no effect, and the tool says so.
- If the program is killed with `kill -9` during a write, the bus stays taken. Later runs then refuse to
  work, and the PC has to be switched off completely.
