//! RGT (RDNA GPU Tuner), Rust port.
//!
//! Layers, bottom up:
//! * [`i2c`]: raw SMBus through /dev/i2c-N, plus a simulated bus.
//! * [`vr`]: paged access with the write policy, verification and journal.
//! * [`tuner`]: board detection, snapshots, telemetry, transactional apply.
//! * [`gpu`], [`pmbus`], [`profile`]: register maps, encodings, JSON files.

pub mod firmware;
pub mod gpu;
pub mod i2c;
pub mod mangohud;
pub mod pmbus;
pub mod power;
pub mod profile;
pub mod sensors;
pub mod session;
pub mod settings;
pub mod stop;
pub mod telemetry;
pub mod tuner;
pub mod vr;
pub mod worker;
