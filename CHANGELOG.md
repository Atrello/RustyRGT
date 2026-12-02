# Changelog

## Unreleased

- Renamed to RustyRGT (window, package). Commands and data folders are unchanged.
- New GUI: Card, Tune, Profiles, Monitor and Settings pages; true black dark mode; review dialog before every write.
- Monitor brings Goose Power Monitor's GPU telemetry: driver sensors, GPM board power correction filled in from
  the card and driver, peaks, graph groups, CSV logging, power limit calculator, and MangoHud mode for in-game display.
- RGT.py's power-ramped rail correction and the manual power limit override are gone; rails use stock / set IGain.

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
