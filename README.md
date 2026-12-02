# rgt-rs

A Rust port of RGT (RDNA GPU Tuner) with a safety-first I2C layer. It adjusts
voltage offset, IGain and (RDNA4) load-line gain on RDNA3/4 cards through the
`AMDGPU SMU 0` I2C adapter, like RGT.py 1.2.8-alpha, and reads the same
profile and backup JSON files.

**Status:** core, CLI and simulated card done (29 unit tests). Read-only probe works on a 7900 XTX on kernel
7.3.5 with the older firmware below. No settings have been written to a real card with this tool.

## Build

```bash
cargo build --release
```

Binaries: `target/release/rgt` (the tool) and `target/release/rgt-probe`
(a diagnostic that only ever reads).

## Use

```bash
rgt --sim status                     # try everything against a simulated card
rgt status                           # detect, show settings and telemetry
rgt telemetry --rails core,mem --interval 500
rgt backup                           # saves to ~/.local/share/rgt/backups/
rgt set core vid -50                 # preview only
rgt set core vid -50 --write         # back up, confirm, write, verify
rgt apply ~/RGT_Profiles/STOCK.json  # preview a RGT.py profile
rgt restore --write                  # back to the latest automatic backup
```

## Safety, compared with RGT.py

| | RGT.py | rgt-rs |
|---|---|---|
| Default mode | writes immediately | read-only; writes need `--write` |
| Before touching the bus | page select (a write) | pure reads of PAGE first; aborts if the bus is dead |
| Profile values | writes the whole register from the file | changes only the setting's bits; the card's other bits are kept, and differences are reported |
| Write check | read-back, error on mismatch | read-back; on mismatch the old value is written back and checked |
| Failed write | retried up to 2 times | never retried blindly; reads to see if it landed, then restores |
| Several settings at once | stops part way on error | transaction: earlier writes are rolled back in reverse order |
| Backup | before each change | before each live change; refuses to write if the backup can't be saved; atomic file write |
| Board check | before first use | before every apply |
| PAGE register | any value | only 0, 1, 2; reset to 0 after every access |
| Audit | console | `~/.local/share/rgt/write-journal.log` |

Limits are refused, never clamped: Core VID -80..+400 mV, Mem -150..+145 mV,
SoC/USR/DDCI -100..+100 mV (5 mV steps), IGain 1..2047, load-line 0..255.
Positive voltage offsets, LL=0 and LL>128 need an explicit confirmation.

Settings live in the controllers' RAM: they survive driver reloads and reset
on a full power-off.

## Firmware requirement (Navi31)

Linux 7.3.5 with SMU 78.131 or 78.135 (stock PSP of their time): every SMU I2C read fails with EIO. With SMU 78.128,
SOS 0x310032 and the matching TA (linux-firmware 20250311): 0x22/0x24/0x26 answer. So firmware is the cause, not the
kernel. Which of the three files matters is untested. See `../RGT-firmware-override`.

## Layout

- `src/i2c.rs`: SMBus via /dev/i2c-N ioctls, plus `SimBus`
- `src/vr.rs`: paging, write policy, verify, restore, journal
- `src/tuner.rs`: detection, validation, snapshot, telemetry, transactional apply
- `src/gpu.rs`: RDNA3/RDNA4 register maps and limits
- `src/pmbus.rs`: encodings (LINEAR11, VOUT, VID, IGain, LL)
- `src/profile.rs`: RGT.py-compatible JSON
- `src/bin/probe.rs`: read-only diagnostic

## GUI (first version)

```bash
cargo run --release --features gui --bin rgt-gui
```

Starts on the simulated card. Shows settings and telemetry and previews changes against the limits. It opens the
bus read-only and cannot write settings. Connecting to the real card is a button; paged reads write page selects.
Not done yet: graphs, profiles, writing, stock IGain correction. Not yet run on a real card.
