# Changelog

## 0.2.0-alpha.2 (2026-12-02)

Fixes from the first test on a real card.

- KDE no longer reports the window as not responding while a game covers it (vsync off; the window was
  blocking in buffer swap while hidden).
- MangoHud mode kept showing "-": values are now written by the sensor thread, so they keep coming while the
  window is hidden, and the files live in the data folder in your home folder, which Steam's Proton container
  can read (it does not see all of /run/user). RustyRGT rewrites its MangoHud config at start, so
  nothing needs redoing.
- GPU sensors are read as often as the card puts out new values (measured, up to 20 Hz, checked again every
  15 s) instead of at the VRM rail rate. The setting is now called "VRM rail rate" and only affects I2C reads.
- Card and Settings pages stack their boxes in narrow windows and wrap long values instead of overflowing.
- MangoHud size and position can be set in RustyRGT (Settings, and the MangoHud box on Monitor). They go into
  RustyRGT's MangoHud config as font_scale and position, replacing those lines from your MangoHud.conf; "Your
  config" keeps yours. A running game's MangoHud reloads the change straight away.
- New MangoHud setting "Corrected power in MangoHud's GPU section": corrected board power goes on the row right
  under MangoHud's GPU row, and MangoHud's own (uncorrected) GPU power is switched off. MangoHud cannot put an
  outside value inside the GPU row itself.
- RustyRGT's MangoHud lines now fill each table row, so every label sits next to its value with the next item on
  a new row (follows your table_columns).

## 0.2.0-alpha.1 (2026-12-02): major version change

This is a big change from 0.1. Most of the GUI is new, and power correction works differently. Read this
before updating, and keep 0.1.0-alpha.1 if you need the old behaviour.

What changes for you
- Power and current correction now follow Goose Power Monitor and are on by default. Board power comes from the
  driver and is corrected by stock / set Core IGain, ramped in from 5 W up to the driver's highest power limit.
  Rails are scaled by their own stock / set IGain. The RGT.py formula, its "Method" switch and the manual power
  limit override are removed, so readings and logs are not comparable with 0.1.
- Graph-rate logs are now CSV (GPM's columns plus each rail) with an info file. "CSV + fast rail log" also writes the
  RGT.py-style rail log alongside.
- The program is called RustyRGT. The `rgt`, `rgt-gui` and `rgt-probe` commands, settings and data folders keep
  their names, so existing profiles, backups and stock values carry over.
- Write safety is unchanged: lock, page checks, register allowlist, read-back, journal and backups all work as
  in 0.1.

What is new
- New GUI: Card, Tune, Profiles, Monitor and Settings pages; true black dark mode; review dialog before every write.
- Monitor brings Goose Power Monitor's GPU telemetry: driver sensors, GPM board power correction filled in from
  the card and driver, peaks, graph groups, CSV logging, power limit calculator, and MangoHud mode for in-game display.
- Card page system check also lists which GPU sensors the driver offers.

Known limits
- Monitoring and MangoHud mode are tested on the simulated card only; writing is still tested on the simulator only.
- Stock IGain is the first value read on first connect. If IGain was already changed then, fix it in Settings.

## 0.1.0-alpha.1 (2026-12-02)

First early version of the Rust port of RGT 1.2.8-alpha.

- GUI (`rgt-gui`) and CLI (`rgt`): detect, voltage offset, IGain, load-line gain, profiles, backups, telemetry
- Every write is confirmed, backed up, page-checked, sent once and read back twice
- Compatible firmware installer in Settings (tested GPU and mkinitcpio systems only)
- `rgt-probe`: read-only check

Known limits
- Reading tested on one RX 7900 XTX. Writing tested on a simulated card only. RDNA4 only simulated.
- The firmware installer has never been run on a real system.
- Newer SMU firmware blocks access; see README.
- Close RGT.py and other I2C tools first. Another program or the SMU could switch pages just before a write; this is
  detected afterwards, not prevented.
