# asm1166-flasher

A Linux command line tool for SATA cards with the chip ASMedia ASM1166. It shows which firmware a card runs, saves the
firmware to a file, and writes another one.

These cards add six SATA ports to a PC. Their firmware is stored in a small flash chip on the card. The tool reaches this
flash chip through the PCIe slot. You do not have to open the PC or take the card out.

The tool contains no firmware. Modified firmware files with descriptions are in the project
[ASM1166_hang_fix](https://github.com/agaccount-stack/ASM1166_hang_fix).

## Warning

- A wrong image can make a card unusable. Then only a hardware programmer helps, a device that writes to the flash chip
  directly.
- The ASM1166 can also be soldered on a mainboard or in a NAS. There you cannot take it out if the firmware does not work, and
  nobody has tried this tool there. Ask the maker of the device for a firmware first.
- An image with right checksums can still contain bad firmware. The tool cannot see that. Use only images that you trust.
- There is no warranty. You use this tool at your own risk.
- This project has no connection with ASMedia.
- Some firmware can destroy files on disks larger than 2 TiB. The tool warns you about it. See
  [docs/image-format.md](docs/image-format.md#the-fault-on-disks-larger-than-2-tib).

## Tested

This version has worked on **one real card** (PCIe, ASM1166, flash chip Boya BY25D10 with 128 KiB) in one older Intel PC with Linux Mint. We changed the
firmware several times, also back to an older one. Each time a second, separate program found the right content in the chip, and the card started with it.

**All other flash chips in the table are supported according to their data sheets, but nobody has tried them with this tool.** If you use one, please
report how it went.

We tried errors and a power failure in the middle of a write only on a simulated card. Not tested: `--unprotect` on a real card, several cards in one PC,
M.2 cards, other Linux systems, a PC with Secure Boot, and the tool inside a virtual machine.

## What you need

- A PC with Linux on an Intel or AMD processor (x86-64), and root rights.
- A card with the chip ASM1166, with the normal Linux driver `ahci` or without a driver.
- No drive on the card may be in use. Best is a card without drives.
- A flash chip from this table. You do not have to look at the card, `identify` tells you the chip.

| Size | Chips that can be read and written |
|---|---|
| 128 KiB | **BY25D10 (tested)**, A25L010, EN25F10, GD25Q10, GD25WD10, IS25LQ010, MX25L1006E, MX25V1035F, P25Q10H, P25Q11H, Pm25LD010C, W25X10CL |
| 256 KiB | A25L020, BY25D20, EN25F20, GD25Q20, GD25WD20, IS25LQ020, MX25L2006E, MX25V2035F, P25Q20H, P25Q21H, Pm25LD020C, W25Q20CL, W25X20CL, ZB25VQ20 |
| 512 KiB | A25L040, BY25D40, EN25F40, F25L04PA, GD25Q40, GD25WD40, IS25LQ040, MX25L4006E, MX25V4035F, P25Q40H, W25Q40CL, W25X40CL, ZB25VQ40 |
| 2 MiB | GD25Q16 |

These chips can only be read: 25VF020B, 25VF040B, AT25DF021, AT25DF041A, F25L01PA, F25L02PA, GD25Q21B, M25P10, M25P20,
M25P40, M25PE10, M25PE20, M25PE40, MX25L1021E, Pm25LV010A, Pm25LV020A, Pm25LV040.

A firmware image has 128 or 256 KiB. It must not be larger than the flash chip.

## Get the tool

Download `asm1166-flasher-0.1.0-x86_64-linux.tar.gz` and `SHA256SUMS` from the releases page into one folder. Then:

```sh
sha256sum -c SHA256SUMS
tar xf asm1166-flasher-0.1.0-x86_64-linux.tar.gz
cd asm1166-flasher-0.1.0-x86_64-linux
./asm1166-flasher --help
```

The first command must print `OK`. The program is one file and needs no installation.

Use a folder from which programs can start: the home folder of a live system, or `/root` on Unraid. Programs do not start from
Unraid's `/boot`, from a USB stick with a FAT file system, or on TrueNAS from `/home`. Do not use a drive on the card.

Or build the tool yourself. You need [rustup](https://rustup.rs) and a C compiler (on Debian and Ubuntu:
`sudo apt install gcc`). In the source folder:

```sh
cargo build --release --target x86_64-unknown-linux-musl
cp target/x86_64-unknown-linux-musl/release/asm1166-flasher .
```

## Step by step

**The simplest way for everybody: start the PC from a USB stick with a live system of Linux Mint or Ubuntu.** A live system runs
from the stick and leaves your installed system alone. Normally it uses no drive on the card, and its kernel allows the access that
this tool needs. Our test PC ran Linux Mint.

Best unplug the SATA cables from the card first, with the PC switched off. **Then do not start your normal system before all
cables are back.** If drives of a RAID or a pool are missing, it may start the array without them.

You can also use your normal Linux. The kernels of Debian, Arch and Fedora block the access while the driver uses the card, those
of Unraid (6.1 to 6.18) and TrueNAS do not. We read this in their settings and have not tried it.

The examples use a file `new.rom` in the same folder. If you are already logged in as root, as on Unraid, leave out `sudo`.

**1. Look at the card.**

```sh
sudo ./asm1166-flasher list
```

```
ASM1166 card at 0000:01:00.0
  Running firmware: 211108-0000-00
  Subsystem ID:     2116:2116
  Driver:           ahci
  PCIe link:        8.0 GT/s, 2 lanes
```

If the PC has several cards, add the address to the later commands, for example `--device 0000:01:00.0`. Only `list` and `check`
do not take it.

**2. Check the image.**

```sh
./asm1166-flasher check new.rom
```

It must say `This is a complete ASM1166 image. All its checksums are right.` Read the warnings too.

**3. Stop using the drives on the card.** Skip this step if no drive is connected to it. The tool refuses to run while a drive is in
use.

| Used by | How to free the drive |
|---|---|
| a mounted file system | `sudo umount <folder>` |
| ZFS | `sudo zpool export <pool>` |
| Unraid | stop the array on the page "Main" |
| RAID (md) | `sudo mdadm --stop /dev/md0` |
| LVM | `sudo vgchange -an <group>` |
| swap | `sudo swapoff -a` |
| encryption | `sudo cryptsetup close <name>` |
| the running system itself | use the live system |
| a virtual machine | shut it down. The tool may not notice a VM that was given a single drive, so check this yourself. |

**4. Write.**

```sh
sudo ./asm1166-flasher flash new.rom
```

The tool saves the old content of the flash chip to a new file in the current folder. Then it shows what it is going to do:

```
File:             new.rom (128 KiB, firmware 221118-0000-00, complete)
Card:             0000:01:00.0
Running firmware: 211108-0000-00
Flash chip:       BY25D10, 128 KiB (firmware 211108-0000-00, complete)
Backup:           ./asm1166-backup-0000_01_00_0-85ebea4c832a.rom
Backup SHA-256:   85ebea4c832a844f571b0d40113993cb752a104ff5b5fbb50429d644809a153c
To write:         28 of 32 sectors of 4 KiB

Writing usually takes less than 10 seconds. The PC must stay on until it is finished.

Type yes to write to the card: 
```

Type `yes`. Any other answer stops the tool, and nothing is written. Wait until it says
`Done. All 131072 bytes of the flash chip were read back and are right.`

**5. Copy the backup file to another device right away.** On Unraid and on a live system the current folder is in memory, and the
file is lost when the PC is switched off. Copy it to a USB stick. On Unraid you can save it there directly:
`flash new.rom --backup /boot/asm1166-old.rom`.

**6. Shut the PC down and switch the power off completely**, at the power supply or at the wall. A restart was enough for our
test card, but this is the safer way. If you ran the tool in a virtual machine, switch off the whole PC, not only the VM.

**7. Start the PC and look again.**

```sh
sudo ./asm1166-flasher list
```

`Running firmware` must show the version of the new image. If you like, compare the flash chip with the file once more. The drives
must not be in use.

```sh
sudo ./asm1166-flasher verify new.rom
```

## Go back to the old firmware

```sh
sudo ./asm1166-flasher restore asm1166-backup-0000_01_00_0-85ebea4c832a.rom
```

Use the name of your own backup file. `restore` works like `flash`: it makes a backup of the present content, asks you, writes
and compares. The file must have the same size as the flash chip. Then switch the PC off completely, as in step 6.

## If something goes wrong

| What you see | What it means | What to do |
|---|---|---|
| `Refused: ...`, exit code 2 | A rule of the tool was not met. Nothing was written. | The message says what to do. |
| `Error: ...`, exit code 1 | Something did not work. The flash chip was not changed. | Run the command again. If the error comes back, switch the PC off completely, try once more, and report it. |
| `ERROR: writing stopped ...`, exit code 3 | The flash chip was changed but does not hold what it should. | Leave the PC on. Run the same command again. It writes only what is wrong. Or use `restore`. Keep the backup of the first run, it holds the old firmware. |
| `reserved for a virtual machine (driver vfio-pci)` | The card belongs to a VM. | Stop the VM and give the card back to the PC. Or run the tool inside the VM. |
| `Linux did not give access to the memory of the card` | Secure Boot or the Linux kernel blocks this access. | Use a live system of Linux Mint or Ubuntu, with Secure Boot switched off. Or start your Linux with the kernel option `iomem=relaxed`, which we have not tried. Undo these changes afterwards. |
| `the card's flash bus is not free` | An earlier run was killed, or the card does not answer. | Switch the PC off completely, start it and run the command again. |
| The power failed during the write | The flash chip holds a part of the new firmware. | Start the PC. If `list` shows the card, run the same command again. If the PC hangs before Linux starts, switch off the option ROMs for storage in the BIOS, or take the card out. Keep the backup of the first run. |
| `list` shows the driver `none` | Linux could not start the card, perhaps because its firmware hangs. | The tool works anyway. If it asks you to switch on the memory of the card, run the command from the message. |
| `list` shows `190606-FFF0-00` | The chip runs its built-in program. It found no firmware in its flash that it accepts. | Check your image with `check` and write a good one. Our test card could be written to in this state. |
| The first start gives no picture | We saw this once and do not know why. | Switch the PC off completely and start it again. |
| The card is gone, or the PC does not start with it | The new firmware may not work with this card or PC. | Take the card out. Try it without drives, in another slot or in another PC. If `list` shows it there, use `restore`. If not, only a hardware programmer helps. |

## All commands

All commands that read or write the flash chip need root and free drives. That includes `identify`, `backup` and `verify`.

| Command | What it does |
|---|---|
| `list` | Show the ASM1166 cards in this PC and the firmware they run. The version is shown only to root. |
| `check <IMAGE>` | Check a firmware file. Needs no card and no root. It also works on Windows if you build the tool there. |
| `identify` | Read the ID of the card's flash chip. |
| `backup <FILE>` | Save the whole flash chip to a new file. |
| `verify <FILE>` | Compare the flash chip with a file. Writes nothing. |
| `flash <IMAGE>` | Write a firmware image. |
| `restore <BACKUP>` | Write a full backup back, byte for byte. |

| Option | Commands | What it does |
|---|---|---|
| `--device <ADDRESS>` | all except `list` and `check` | Choose the card, for example `0000:01:00.0` or `01:00.0`. |
| `--backup <FILE>` | `flash`, `restore` | Where to save the present content. The file must not exist yet. |
| `--unprotect` | `flash`, `restore` | Remove the write protection of the flash chip, if there is one. |
| `--yes` | `flash`, `restore` | Do not ask before writing. |

| Exit code | Meaning |
|---|---|
| 0 | Done. |
| 1 | Error, nothing was written. `verify` also uses it if the contents differ. |
| 2 | Refused, or wrong usage. Nothing was written. `check` also uses it for a bad image. |
| 3 | The flash chip was changed, but something went wrong. Read the message. |

## How the tool protects the card

- It checks all known checksums of the image, also one that ASMedia's own updaters do not check.
- It does not write to a flash chip that it does not know.
- It reads the whole chip twice and saves a backup before it asks you.
- It never writes to the drives. It opens them only for reading, so that nothing else can take them during the work.
- It rewrites only the 4 KiB sectors that differ, and checks each one. At the first mistake it stops.
- It writes the sector with the checksums last. If the power fails before that, the chip holds an image with wrong checksums.
- If the drivers for the PC change, it erases their first part before everything else and writes it almost last. After a power
  failure the PC then finds no driver on the card instead of a mixture of two.
- At the end it reads the whole chip again and compares it.
- Ctrl-C and a closed terminal do not interrupt a write.

If the flash chip is larger than the image, the rest of the chip stays as it is.

## Not supported

- Other chips than the ASM1166, for example ASM1062, ASM1064 or ASM1164.
- Other operating systems than Linux, except for `check`.
- Changing settings inside a firmware image.
- Overriding a check. If the tool refuses a good card or image, please report it.

## Reports are welcome

Please open an issue, also if everything worked. Useful are:

- the output of `identify` and the text that is printed on the flash chip
- maker and model of the card
- the Linux system
- the commands that you ran and what they printed

## For developers

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

The tests need no card. They run the real code against a simulated one (`src/simulated_card.rs`), also on Windows.
If the environment variable `ASM1166_TEST_IMAGES` names a folder with firmware files (`*.ROM`), one test writes every pair of them over each other. No firmware file is part of this repository.

`bash build-release.sh` builds the archive for a release in `dist/`.

- [docs/protocol.md](docs/protocol.md): how the tool reaches the flash chip
- [docs/image-format.md](docs/image-format.md): the layout of a firmware image and its checksums

## Licence

[MIT](LICENSE). The release archive also contains the licences of the libraries in the program.
