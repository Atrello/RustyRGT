# rgt-rs

A Rust port of RGT (RDNA GPU Tuner) with a safety-first I2C layer. It adjusts
voltage offset, IGain and (RDNA4) load-line gain on RDNA3/4 cards through the
`AMDGPU SMU 0` I2C adapter, like RGT.py 1.2.8-alpha, and reads the same
profile and backup JSON files.

**Status:** core, CLI and simulated card done (30 tests incl. GUI). Read-only probe works on a 7900 XTX on kernel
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

## Write safety

Tested on the simulated card only. **Default builds refuse `--write` on a real card**; the `live-writes` feature
enables it and has never been used.

- Only registers behind a setting can be written. There is no raw write, so store/restore commands are unreachable
  by number; but 0x16/0x18 mean RESTORE on page 0, which is why paging is checked.
- PAGE is read back after every select, checked again after the access, then returned to 0 and checked.
- Controllers are identified with pure reads first. A PAGE left over from a killed run is reported and reset.
- 0xFFFF is refused; values used for a write must read the same twice.
- Each setting is changed by exactly one write of exactly the value asked for, then read back twice.
- After a failed transfer during a write, nothing but PAGE=0 is sent and the connection refuses further use.
- Ranges are RGT.py's, unchanged: full control. Risky values get a warning that never blocks. A value that does not
  fit its field is refused, never masked or clamped.
- Exclusive lock on the I2C device; writes also refuse if another visible program has it open.
- Ctrl-C/TERM/HUP finish the current access, undo a partial apply and leave PAGE at 0.
- Journal line on disk before each data write; backups are fsynced and never overwritten.

**Remaining risks.** The bus cannot do "page + data" atomically: the SMU, or a program that ignores the lock
(RGT.py), could move PAGE between the last check and the write. That is detected afterwards, not prevented.
SIGKILL or power loss can leave PAGE non-zero. Programs run by other users may not be visible. That settings are
RAM-only, and what these registers do on other pages, is unconfirmed (no datasheet). The driver does not report
a NACK. Undervolting can still hang the GPU. No claim of zero brick risk.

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

## Compatible firmware (Settings tab, or `rgt firmware ...`)

Offered only on the tested GPU (1002:744c rev c8) on mkinitcpio systems with zstd firmware. Files are bundled
unmodified with AMD's licence and pinned by SHA-256. Stock files are never touched, foreign files are never
overwritten, and a failed boot-image rebuild is undone. Limine systems use `limine-mkinitcpio`.
The override applies to every kernel: mkinitcpio does not search `updates/<kernel>/`, so a per-kernel override would
not reach early boot. The installer has only been tested in temporary directories. pkexec runs `rgt` from wherever
it is, so install it root-owned before giving it to others.
