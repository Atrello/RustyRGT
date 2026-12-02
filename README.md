# RustyRGT

> **0.2.0-alpha.1 is a major version change from 0.1:** a new GUI, GPU monitoring with Goose Power Monitor's
> power correction, CSV logs and MangoHud mode. Power correction works differently from 0.1. See CHANGELOG.md.

A Rust port of RGT (RDNA GPU Tuner) with a safety-first I2C layer. It adjusts
voltage offset, IGain and (RDNA4) load-line gain on RDNA3/4 cards through the
`AMDGPU SMU 0` I2C adapter, like RGT.py 1.2.8-alpha, and reads the same
profile and backup JSON files.

**Status:** full port of RGT.py 1.2.8-alpha (CLI and GUI). Tested on a simulated card and, for reading only, a
7900 XTX. It has never written to a real card. `--write` in the CLI and Write in the GUI do write.

**Early version (0.1.0-alpha.1): you can damage your GPU with it.**

## Build and run

```bash
cargo build --release --features gui
./target/release/rgt-gui            # Detection tab: real card, or simulated
./target/release/rgt --sim status   # simulated card
./target/release/rgt set core vid -50           # preview
./target/release/rgt set core vid -50 --write   # write, asks first
./target/release/rgt apply profile.json --write
./target/release/rgt restore --write            # last automatic backup
```

Data: `~/.local/share/rgt` (backups, write-journal.log, logs). Settings: `~/.config/rgt/settings.json`.

## Monitor

GPU telemetry only, read-only, at the Monitor rate set in Settings.

- GPU: the amdgpu driver's sensors for this card (found by the PCI slot of its SMU I2C adapter, so an integrated
  GPU is never read): board power, edge, hotspot and memory temperature, core voltage, shader and memory clock.
- Board power is corrected with Goose Power Monitor's formula: stock / set Core IGain, ramped in from 5 W up to the
  driver's highest power limit (power1_cap_max), never below the reported value. Set IGain is read from the card,
  stock IGain is the first value read, the power limits come from the driver. Nothing has to be typed.
- Peaks for board power, core current, hotspot and shader clock; graphs per group.
- VRM rails: each rail's voltage, current and power read over I2C, current corrected by that rail's own
  stock / set IGain.
- CSV log in GPM's columns plus three per rail, with an info file listing what the card was set to.
- Power limit calculator: what the driver's limit really allows after correction, and the reverse.
- MangoHud mode: shows board power (corrected), hotspot, core voltage, scaling, memory temperature and shader clock
  inside games through MangoHud. RustyRGT writes its own MangoHud config (a copy of your MangoHud.conf plus its
  lines) next to its settings; start games with the launch option it gives, e.g.
  `MANGOHUD_CONFIGFILE="$HOME/.config/rgt/mangohud.conf" mangohud %command%`. Values older than 5 s show "-".
  HUD size and position are set in Settings (MangoHud) and change in a running game straight away.

## Differences from RGT.py

- One thread owns the bus, so polling and writes cannot interleave. Every access checks the page.
- A profile changes only each setting's own bits. Unknown keys, or keys the card lacks, are refused.
- Detect loads no packages. Profiles and backups are never overwritten. No automatic reboot, only a reminder.
- Telemetry stops after three failures in a row. Logs contain only rails that were read.
- "Full" logging is as fast as the bus allows, up to 20 Hz, and cannot reach 20 Hz with many rails.
- Stock IGain is the first value read, as in RGT.py, and can be edited in Settings. It is only used for power and
  current correction and warnings.
- Boards are accepted by ID byte, as in RGT.py. Only the 7900 XTX has ever been read; RDNA4 is untested.

## Write safety

Tested on the simulated card only.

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

## Compatible firmware (Settings tab, or `rgt firmware ...`)

Offered only on the tested GPU (1002:744c rev c8) on mkinitcpio systems with zstd firmware. Files are bundled
unmodified with AMD's licence and pinned by SHA-256. Stock files are never touched, foreign files are never
overwritten, and a failed boot-image rebuild is undone. Limine systems use `limine-mkinitcpio`.
The override applies to every kernel: mkinitcpio does not search `updates/<kernel>/`, so a per-kernel override would
not reach early boot. The installer has only been tested in temporary directories. pkexec runs `rgt` from wherever
it is, so install it root-owned before giving it to others.
