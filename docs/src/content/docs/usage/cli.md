---
title: CLI reference
description: Every etch341 subcommand and global flag, with examples for detect / read / write / erase / verify / blank-check / i2c / chips / strings / search / bios / ifd.
editUrl: https://github.com/packetThrower/etch341/edit/main/docs/src/content/docs/usage/cli.md
---

The same binary is the CLI. Any subcommand runs in CLI mode; no
subcommand opens the GUI. `etch341 --help` and `etch341 <command>
--help` are the canonical references — this page is a navigable
overview.

## Global flags

These apply to every subcommand that touches hardware:

| Flag | Meaning |
|---|---|
| `-c, --chip <NAME>` | Override JEDEC autodetect with a name from the [chip database](/etch341/reference/chips/) (e.g. `W25Q128JV`). Required for I²C ops (no JEDEC equivalent) and for `--dry-run`. |
| `-s, --speed <KHZ>` | Bus clock speed in kHz. Supported on the CH341A: `20`, `100`, `400`, `750`. Default `750`. Applies to both SPI and I²C. |
| `-v, --verbose` | Log every SPI or I²C transaction to stderr. Invaluable for debugging in-circuit issues; every `-> OUT` line should be followed by a sensible `<- IN`. |
| `-n, --dry-run` | Validate everything possible offline (chip name, range, input file readable) and print a `[dry-run]` summary of what *would* happen, without opening the CH341A. Hardware-touching commands only — offline commands (`chips`, `strings`, `search`) ignore the flag. |

## Interrupting with Ctrl-C

Press **Ctrl-C** once and the running operation stops after the chunk,
erase block or page that's in flight, so the bus is left idle, and
`etch341` exits with status 130:

- **read** (SPI and I²C) deletes its partial dump so a truncated file
  can't pass for a full one. With `-o -` the stream just stops.
- **write** reports that the chip is left partly erased or written; re-run
  it to finish. For I²C the data goes out in one call, so Ctrl-C stops the
  verify pass after it.
- **verify**, **blank-check** and a ranged **erase** stop early.
- A full-chip **erase** can't be stopped: the chip finishes it on its
  own, and `etch341` waits for it.

Press Ctrl-C a second time to quit immediately. If that interrupts a USB
transfer, the next command clears the leftover state when it opens the
CH341A.

## SPI flash commands

```sh
etch341 detect                              # JEDEC ID + chip lookup
etch341 read -o bios.bin                    # dump entire chip
etch341 read -o -                           # dump to stdout — pipe to anything
etch341 read -o - | sha256sum               # hash a chip without a temp file
etch341 read -o - | diff - bios.bin         # quick "did anything change"
etch341 read -o head.bin --length 0x1000    # first 4 KB only
etch341 read -o tail.bin --start 0x10000 --length 0x10000   # 64 KB block
etch341 write -i bios.bin                   # erase + write + verify
etch341 write -i bios.bin --no-erase --no-verify   # raw program (advanced)
etch341 erase                               # full chip erase
etch341 erase --range 0x10000:0x10000       # erase one 64 KB block
etch341 verify -i bios.bin                  # readback compare
etch341 blank-check                         # confirm all 0xFF
etch341 sr                                  # dump SR1/SR2/SR3 with decoded bits
etch341 otp read                            # dump the security/OTP registers
```

Address parsing accepts decimal (`65536`) or `0x`-prefixed hex
(`0x10000`). `--range START:LEN` uses the same format on either
side of the colon.

For chips bigger than 16 MB, etch341 automatically switches to
4-byte addressing (opcodes `0x13` / `0x12` / `0x21` / `0xDC`) so the
operations work transparently up to the maximum 32-bit address
space.

## Security / OTP registers

```sh
etch341 otp read                                  # dump the 3 security registers
etch341 otp erase --register 1 --yes              # erase register 1 back to 0xFF
etch341 otp write -i serial.bin --register 1 --yes        # program from a file
etch341 otp write -i mac.bin --register 2 --start 0x10 --yes   # at an offset
```

Most Winbond W25Q and GigaDevice GD25Q parts carry three 256-byte
"security registers" separate from the main array, read via opcode
`0x48`. They commonly hold serial numbers, MAC addresses, or vendor
keys. `otp read` dumps all three as offset / hex / ASCII; a register
that's still blank (all `0xFF`) collapses to a one-line note rather
than 16 identical rows.

`otp erase` clears one register back to `0xFF`; `otp write` programs
one register from a file at an optional `--start` offset. Both are
read-back verified and both require `--yes` to run. Programming only
clears bits (`1`→`0`), so **erase the register first** for an
arbitrary write — `otp write` does not erase implicitly, and the
verify step will flag a write that didn't land because the target
bytes weren't blank.

Erase and write are repeatable: etch341 never sets a register's
one-time lock bit, so a register only becomes permanently frozen if
something else locks it. (etch341 has no command to set those lock
bits — that's a deliberate non-goal.)

This is the W25Q / GD25Q `0x48` convention. Macronix uses a
different opcode for its single security register and isn't covered.
On chips bigger than 16 MB the security registers are still accessed
with 3-byte addresses, which is what etch341 sends.

## I²C EEPROM commands

Unlike SPI there's no JEDEC ID register, so `--chip <NAME>` is
mandatory:

```sh
etch341 i2c scan                            # probe 0x08..0x77, list ACKers
etch341 -c 24C256 i2c read -o eeprom.bin
etch341 -c 24C256 i2c write -i eeprom.bin
etch341 -c 24C256 i2c verify -i eeprom.bin
etch341 -c 24C02 i2c blank-check
etch341 -c 24C02 i2c erase                  # write 0xFF to every byte
```

The `--straps <0..7>` flag selects the A0/A1/A2 pin value if the
chip is wired non-default. The 24C04 / 24C08 / 24C16 use
bit-stuffing in the slave address byte for their high memory bits;
this is handled automatically.

:::note
The I²C path is silicon-validated on a 24C02 (1-byte address), a 24C08
(bit-stuffed) and a 24C64 (2-byte address): read / write / erase /
verify / blank-check all byte-exact. See the
[I²C workflow](/etch341/usage/i2c/) page for the details.
:::

## Offline / file-inspection commands

These don't touch the CH341A. They work on local files or the
embedded chip database.

```sh
etch341 chips                                  # list every supported chip
etch341 chips --find mx25                      # substring filter on name or JEDEC
etch341 chips --bus i2c                        # filter to one bus family

etch341 strings -i dump.bin                    # printable ASCII strings ≥4 chars
etch341 strings -i dump.bin --min-len 8        # higher threshold = less noise

etch341 search "55 AA" -i dump.bin             # find hex pattern
etch341 search "Award" -i dump.bin             # ASCII (case-insensitive)
etch341 search "DEADBEEF" -i dump.bin --context 32   # widen the gutter
```

`chips` prints one table per bus — SPI flash (name, JEDEC, size,
`VOLT`, page, sector, notes) and I²C EEPROMs (name, size, `VOLT`,
page, addr). Voltage is the single rail for SPI parts (3.3V / 2.3V /
1.8V, derived from the JEDEC id) and the `1.8–5.5V` family range for
the wide-range 24Cxx — the same data the GUI's
[chip-database browser](/etch341/usage/gui/#chip-database-browser)
shows in colour.

`search` interprets the pattern as hex bytes when the condensed
form is even-length and all hex digits (so `55AA`, `55 AA`, and
`DE AD BE EF` all become byte sequences). Anything else is ASCII.
Matched bytes print in upper-case hex; surrounding context in
lower-case for visual contrast.

```sh
etch341 diff old.bin new.bin                   # side-by-side hex diff of two dumps
```

`diff` prints only the differing regions of two files — red for the
left, green for the right, with a couple of context lines around each
run — and exits 1 on any difference (0 when identical), so it drops
into scripts like `diff(1)`. The same view is available against live
hardware with `verify --diff`.

## Firmware inspection (UEFI / IFD)

These also run offline, on a full flash dump, and decode its
*structure* rather than its raw bytes.

```sh
etch341 bios settings -i dump.bin              # UEFI Setup options: label, value, choices
etch341 bios settings -i dump.bin --find vt-d  # filter by label substring
etch341 bios settings -i dump.bin --changed    # only options that differ from default
etch341 bios settings -i dump.bin --json       # machine-readable output
etch341 bios diff -a old.bin -b new.bin        # Setup options that changed between dumps
etch341 bios boot -i dump.bin                  # decode BootOrder + Boot#### entries
etch341 bios id   -i dump.bin                  # vendor / project / platform identity
etch341 bios set  -i dump.bin -o new.bin 'VT-d=Enabled' 'Setup+0x053e=12'   # change options → new image

etch341 ifd -i dump.bin                        # Intel Flash Descriptor: region map + lock state
```

`bios` reconstructs the firmware Setup menu from a UEFI image: it walks
the firmware volumes, decompresses the section trees (LZMA / EFI-Tiano /
Insyde's type-2 LZMA), parses the IFR Setup-form bytecode and HII string
packages, and joins them against the on-chip NVRAM store (AMI `NVAR` and
the standard EDK2 `$VSS`) for live values. `bios settings` lists options
grouped by menu page — the label, current value, and the choices behind
each variable byte (e.g. `VT-d — Enabled; Disabled/Enabled`); options
the firmware may hide or lock at runtime are marked. `bios set` changes
options and saves the result as a new image (the input is never
modified): name a setting by its label, `PAGE/Label` when the label
repeats, or the `Variable+0xOFFSET` that `bios settings` prints, and give
a choice label or a number. Each value is checked against the form,
written into every live NVRAM copy of the variable with NVAR checksums
kept valid, and read back; flash the output with `write`. `-n` prints
the changes without saving. AMI Aptio is validated end-to-end; Insyde
and Phoenix images parse, but their factory values only populate from a
live chip dump (a BIOS *update* ships blank NVRAM). `bios diff` exits 1
when the two dumps' Setup values differ, like `diff(1)`.

`ifd` parses the Intel Flash Descriptor at the start of an
Intel-chipset flash: the region layout (Descriptor / BIOS / ME / GbE /
…) with exact offsets and sizes, the chip density, the per-master
write-access matrix, and a plain-language lock summary (whether the
host can write the Descriptor and ME regions). Worth a look before
touching a modern Intel board, where writing the ME region can brick
it. Descriptor-less or BIOS-region-only dumps report no descriptor.

## `--dry-run` examples

```sh
$ etch341 -n detect
[dry-run] would open CH341A and read JEDEC ID at 750 kHz

$ etch341 -n -c MX25L12835F read -o foo.bin
[dry-run] would read 16777216 bytes (0x00000000..0x01000000) from MX25L12835F → foo.bin

$ etch341 -n -c W25Q128JV write -i bios.bin
[dry-run] would erase + write 16777216 bytes from bios.bin to W25Q128JV at 0x00000000 + verify

$ etch341 -n -c W25QQQ128 read -o foo.bin
Error: "--chip W25QQQ128: not in chip DB (try `etch341 chips --find W25QQQ128`)"
```
