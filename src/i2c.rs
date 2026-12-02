//! Raw SMBus access.
//!
//! `Bus` is the only thing that touches hardware. Everything above it goes
//! through `vr::Vr`, which adds paging, verification and the write policy.
//! `LinuxBus` talks to /dev/i2c-N through the i2c-dev ioctls. `SimBus` is an
//! in-memory model of the PMBus controllers so the logic above can be tested
//! without a GPU.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

/// An SMBus error, keeping the raw errno so callers can tell the SMU
/// rejecting a transfer (EIO) from a busy SMU, a missing device and so on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusError {
    pub errno: i32,
    pub context: String,
}

impl BusError {
    pub fn new(errno: i32, context: impl Into<String>) -> Self {
        Self { errno, context: context.into() }
    }

    /// Transient errors worth one careful retry on a *read*.
    pub fn is_transient(&self) -> bool {
        matches!(self.errno, EIO | EREMOTEIO | EBUSY | EAGAIN | ETIME)
    }
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: errno {} ({})", self.context, self.errno, errno_name(self.errno))
    }
}

impl std::error::Error for BusError {}

pub const EPERM: i32 = 1;
pub const EIO: i32 = 5;
pub const ENXIO: i32 = 6;
pub const EAGAIN: i32 = 11;
pub const EACCES: i32 = 13;
pub const EBUSY: i32 = 16;
pub const EINVAL: i32 = 22;
pub const ETIME: i32 = 62;
pub const EOPNOTSUPP: i32 = 95;
pub const ETIMEDOUT: i32 = 110;
pub const EREMOTEIO: i32 = 121;

pub fn errno_name(e: i32) -> &'static str {
    match e {
        EPERM => "EPERM, not permitted",
        EIO => "EIO, SMU firmware reported the transfer failed",
        ENXIO => "ENXIO, no ACK from device",
        EAGAIN => "EAGAIN",
        EACCES => "EACCES, access denied",
        EBUSY => "EBUSY, SMU busy or power management disabled",
        EINVAL => "EINVAL, driver refused the request",
        ETIME => "ETIME, SMU did not answer in time",
        EOPNOTSUPP => "EOPNOTSUPP, not supported by the adapter",
        ETIMEDOUT => "ETIMEDOUT",
        EREMOTEIO => "EREMOTEIO, SMU hung or gave an unexpected answer",
        _ => "unknown",
    }
}

/// Minimal SMBus surface RGT needs. Byte and word data transfers only.
pub trait Bus {
    fn read_byte_data(&mut self, addr: u16, cmd: u8) -> Result<u8, BusError>;
    fn read_word_data(&mut self, addr: u16, cmd: u8) -> Result<u16, BusError>;
    fn write_byte_data(&mut self, addr: u16, cmd: u8, value: u8) -> Result<(), BusError>;
    fn write_word_data(&mut self, addr: u16, cmd: u8, value: u16) -> Result<(), BusError>;
}

/// Lets callers pick the real or simulated bus at run time.
impl Bus for Box<dyn Bus + Send> {
    fn read_byte_data(&mut self, addr: u16, cmd: u8) -> Result<u8, BusError> {
        (**self).read_byte_data(addr, cmd)
    }
    fn read_word_data(&mut self, addr: u16, cmd: u8) -> Result<u16, BusError> {
        (**self).read_word_data(addr, cmd)
    }
    fn write_byte_data(&mut self, addr: u16, cmd: u8, value: u8) -> Result<(), BusError> {
        (**self).write_byte_data(addr, cmd, value)
    }
    fn write_word_data(&mut self, addr: u16, cmd: u8, value: u16) -> Result<(), BusError> {
        (**self).write_word_data(addr, cmd, value)
    }
}

// ---------------------------------------------------------------------------
// Linux i2c-dev
// ---------------------------------------------------------------------------

const I2C_SLAVE: u64 = 0x0703;
const I2C_FUNCS: u64 = 0x0705;
const I2C_SMBUS: u64 = 0x0720;
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_WRITE: u8 = 0;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_SMBUS_WORD_DATA: u32 = 3;

#[repr(C)]
union SmbusData {
    byte: u8,
    word: u16,
    block: [u8; 34],
}

#[repr(C)]
struct SmbusIoctlData {
    read_write: u8,
    command: u8,
    size: u32,
    data: *mut SmbusData,
}

extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn flock(fd: i32, op: i32) -> i32;
}

fn last_errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

/// Information about an I2C adapter found in sysfs.
#[derive(Debug, Clone)]
pub struct Adapter {
    pub number: u32,
    pub name: String,
    /// sysfs path of the PCI device the adapter belongs to, if any.
    pub pci_path: Option<PathBuf>,
}

impl Adapter {
    pub fn pci_slot(&self) -> Option<String> {
        self.pci_path.as_ref().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().into_owned())
    }
}

/// List I2C adapters through /sys/class/i2c-dev (needs the i2c-dev module).
pub fn list_adapters() -> io::Result<Vec<Adapter>> {
    let mut out = Vec::new();
    for entry in fs::read_dir("/sys/class/i2c-dev")? {
        let entry = entry?;
        let dev = entry.file_name().to_string_lossy().into_owned();
        let Some(number) = dev.strip_prefix("i2c-").and_then(|n| n.parse().ok()) else { continue };
        let name = fs::read_to_string(entry.path().join("name")).unwrap_or_default().trim().to_string();
        // .../0000:03:00.0/i2c-1 -> parent is the PCI device
        let pci_path = fs::canonicalize(entry.path().join("device"))
            .ok()
            .and_then(|p| p.parent().map(|q| q.to_path_buf()))
            .filter(|p| p.join("vendor").exists());
        out.push(Adapter { number, name, pci_path });
    }
    out.sort_by_key(|a| a.number);
    Ok(out)
}

/// The GPU's SMU adapter. The name must match exactly, even when `number` is
/// given, and several matches need an explicit number.
pub fn smu_adapter(number: Option<u32>) -> Result<Adapter, String> {
    let all = list_adapters().map_err(|e| format!("cannot list I2C adapters: {e}"))?;
    let mut hits: Vec<Adapter> = all
        .into_iter()
        .filter(|a| a.name == "AMDGPU SMU 0" && number.is_none_or(|n| n == a.number))
        .collect();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => Err("no matching 'AMDGPU SMU 0' adapter (is i2c-dev loaded?)".into()),
        _ => Err("several GPUs have an SMU adapter; choose one with --bus".into()),
    }
}

impl Adapter {
    fn pci(&self, f: &str) -> String {
        self.pci_path.as_ref().and_then(|p| fs::read_to_string(p.join(f)).ok()).unwrap_or_default().trim().to_string()
    }

    /// "1002:744c rev c8", for display.
    pub fn pci_id(&self) -> String {
        let h = |f: &str| self.pci(f).trim_start_matches("0x").to_string();
        format!("{}:{} rev {}", h("vendor"), h("device"), h("revision"))
    }

    pub fn vbios(&self) -> String {
        self.pci("vbios_version")
    }

    /// Stable per-card ID, for the stock file name.
    pub fn card_id(&self) -> Option<String> {
        let id = self.pci("unique_id");
        (!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
    }
}

pub struct LinuxBus {
    file: File,
    number: u32,
    current_addr: Option<u16>,
}

impl LinuxBus {
    pub fn open(number: u32) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(format!("/dev/i2c-{number}"))?;
        // Lock the device node itself: no lock-file permissions to get wrong,
        // and root and user sessions share it. Held until the file is closed.
        // SAFETY: flock on a valid fd. LOCK_EX | LOCK_NB.
        if unsafe { flock(file.as_raw_fd(), 2 | 4) } < 0 {
            return Err(io::Error::other("another RGT program is using this bus"));
        }
        Ok(Self { file, number, current_addr: None })
    }

    /// Other processes with this bus open, as far as we may see. Programs
    /// like RGT.py do not honour the lock, so writes also check this.
    pub fn other_users(&self) -> Vec<String> {
        let me = std::process::id().to_string();
        let dev = format!("/dev/i2c-{}", self.number);
        let mut out = Vec::new();
        for p in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let pid = p.file_name().to_string_lossy().into_owned();
            if pid == me || !pid.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let open = fs::read_dir(p.path().join("fd")).into_iter().flatten().flatten()
                .any(|f| fs::read_link(f.path()).is_ok_and(|l| l.to_string_lossy() == dev));
            if open {
                out.push(pid);
            }
        }
        out
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn functionality(&self) -> Option<u64> {
        let mut funcs: u64 = 0;
        // SAFETY: I2C_FUNCS writes one unsigned long into the pointer.
        let r = unsafe { ioctl(self.file.as_raw_fd(), I2C_FUNCS, &mut funcs as *mut u64) };
        (r >= 0).then_some(funcs)
    }

    fn select(&mut self, addr: u16) -> Result<(), BusError> {
        if self.current_addr == Some(addr) {
            return Ok(());
        }
        if addr > 0x7F {
            return Err(BusError::new(EINVAL, format!("address 0x{addr:X} out of 7-bit range")));
        }
        // SAFETY: I2C_SLAVE takes the address by value.
        let r = unsafe { ioctl(self.file.as_raw_fd(), I2C_SLAVE, addr as u64) };
        if r < 0 {
            return Err(BusError::new(last_errno(), format!("select 0x{addr:02X}")));
        }
        self.current_addr = Some(addr);
        Ok(())
    }

    fn xfer(&mut self, addr: u16, rw: u8, cmd: u8, size: u32, data: &mut SmbusData) -> Result<(), BusError> {
        self.select(addr)?;
        let mut args = SmbusIoctlData { read_write: rw, command: cmd, size, data };
        // SAFETY: args points at valid, live memory for the duration of the call.
        let r = unsafe { ioctl(self.file.as_raw_fd(), I2C_SMBUS, &mut args as *mut SmbusIoctlData) };
        if r < 0 {
            let dir = if rw == I2C_SMBUS_READ { "read" } else { "write" };
            return Err(BusError::new(last_errno(), format!("{dir} 0x{addr:02X} reg 0x{cmd:02X}")));
        }
        Ok(())
    }
}

impl Bus for LinuxBus {
    fn read_byte_data(&mut self, addr: u16, cmd: u8) -> Result<u8, BusError> {
        let mut d = SmbusData { block: [0; 34] };
        self.xfer(addr, I2C_SMBUS_READ, cmd, I2C_SMBUS_BYTE_DATA, &mut d)?;
        // SAFETY: the kernel filled the byte member.
        Ok(unsafe { d.byte })
    }

    fn read_word_data(&mut self, addr: u16, cmd: u8) -> Result<u16, BusError> {
        let mut d = SmbusData { block: [0; 34] };
        self.xfer(addr, I2C_SMBUS_READ, cmd, I2C_SMBUS_WORD_DATA, &mut d)?;
        // SAFETY: the kernel filled the word member.
        Ok(unsafe { d.word })
    }

    fn write_byte_data(&mut self, addr: u16, cmd: u8, value: u8) -> Result<(), BusError> {
        let mut d = SmbusData { byte: value };
        self.xfer(addr, I2C_SMBUS_WRITE, cmd, I2C_SMBUS_BYTE_DATA, &mut d)
    }

    fn write_word_data(&mut self, addr: u16, cmd: u8, value: u16) -> Result<(), BusError> {
        let mut d = SmbusData { word: value };
        self.xfer(addr, I2C_SMBUS_WRITE, cmd, I2C_SMBUS_WORD_DATA, &mut d)
    }
}

// ---------------------------------------------------------------------------
// Simulated bus for tests and offline development
// ---------------------------------------------------------------------------

/// A model of PMBus controllers with a PAGE register (0x00).
/// Paged registers are keyed by (addr, page, reg).
#[derive(Debug, Default, Clone)]
pub struct SimBus {
    pub regs: HashMap<(u16, u8, u8), u16>,
    pub page: HashMap<u16, u8>,
    pub present: Vec<u16>,
    /// Log of every write the code above issued: (addr, reg, value).
    pub writes: Vec<(u16, u8, u16)>,
    /// Make the next N transfers fail with this errno.
    pub fail_next: Option<(usize, i32)>,
    /// Let N transfers pass, then fail exactly one.
    pub fail_after: Option<(u32, i32)>,
    /// Registers that silently ignore writes (to test verification).
    pub stuck: Vec<(u16, u8, u8)>,
    /// PAGE writes are acknowledged but ignored, except to 0.
    pub stuck_page: bool,
    /// After the Nth page select (counted down), PAGE jumps back to 0 after
    /// this many more transfers: another program on the bus.
    pub race: Option<u32>,
    /// All word reads except the ID return 0xFFFF.
    pub all_ones: bool,
    /// Consecutive word reads of the same register differ.
    pub noisy: bool,
    /// Every read fails after the first data write.
    pub die_after_write: bool,
    /// Data writes store this instead of what was sent, this many times.
    pub corrupt: Option<(u32, u16)>,
    /// Request a stop (like Ctrl-C) right after the Nth data write.
    pub stop_after: Option<usize>,
    pub data_writes: usize,
    flip: bool,
    /// Fail every write to this (addr, page, reg) with EIO.
    pub reject_writes: Vec<(u16, u8, u8)>,
    /// READ_VOUT/READ_IOUT return moving, plausible readings (GUI demo).
    /// Reads only; never affects writes or settings registers.
    pub wobble: bool,
    tick: u32,
}

impl SimBus {
    /// A stock RDNA3 card (Navi31 reference layout) with plausible values.
    pub fn rdna3() -> Self {
        let mut s = SimBus { present: vec![0x22, 0x24, 0x26], ..Default::default() };
        let ids = [(0x22, 0x5702u16), (0x24, 0x5602), (0x26, 0x5602)];
        for (addr, id) in ids {
            for page in 0..3u8 {
                s.regs.insert((addr, page, 0x9A), id);
                s.regs.insert((addr, page, 0x23), 0x0000); // VID offset 0
                s.regs.insert((addr, page, 0x8B), 0x00B2); // ~695 mV
                s.regs.insert((addr, page, 0x8C), 0x0001);
                s.regs.insert((addr, page, 0x5E), 1 << 11); // direct VOUT
            }
        }
        s.regs.insert((0x22, 2, 0x08), 0x22AB);
        s.regs.insert((0x24, 2, 0x08), 0x4201);
        s.regs.insert((0x24, 2, 0x18), 0x629C);
        s.regs.insert((0x26, 2, 0x08), 0x629C);
        s.regs.insert((0x26, 2, 0x18), 0x629C);
        s
    }

    /// A stock RDNA4 card (MP2868A controllers at 0x22/0x24).
    pub fn rdna4() -> Self {
        let mut s = SimBus { present: vec![0x22, 0x24], ..Default::default() };
        for addr in [0x22u16, 0x24] {
            for page in 0..3u8 {
                s.regs.insert((addr, page, 0x9A), 0x0068);
                s.regs.insert((addr, page, 0x23), 0);
                s.regs.insert((addr, page, 0x8B), 0x00B2);
                s.regs.insert((addr, page, 0x8C), 0x0001);
                s.regs.insert((addr, page, 0x5E), 1 << 11);
            }
            s.regs.insert((addr, 2, 0x08), 0x2200);
            s.regs.insert((addr, 2, 0x18), 0x2200);
            s.regs.insert((addr, 2, 0x06), 0x0040);
            s.regs.insert((addr, 2, 0x16), 0x0040);
        }
        s
    }

    fn check(&mut self, addr: u16) -> Result<(), BusError> {
        if let Some((n, errno)) = self.fail_next {
            if n > 0 {
                self.fail_next = if n > 1 { Some((n - 1, errno)) } else { None };
                return Err(BusError::new(errno, "simulated failure"));
            }
        }
        if let Some((n, errno)) = self.fail_after {
            self.fail_after = if n == 0 { None } else { Some((n - 1, errno)) };
            if n == 0 {
                return Err(BusError::new(errno, "simulated failure"));
            }
        }
        if let Some(n) = self.race {
            if n == 0 {
                self.page.insert(addr, 0);
                self.race = None;
            } else if self.cur_page(addr) != 0 {
                self.race = Some(n - 1);
            }
        }
        if !self.present.contains(&addr) {
            return Err(BusError::new(ENXIO, format!("no device at 0x{addr:02X}")));
        }
        Ok(())
    }

    fn wobble_reading(&mut self, addr: u16, page: u8, cmd: u8) -> u16 {
        self.tick = self.tick.wrapping_add(1);
        let (mv, amps) = match (addr, page) {
            (0x22, 0) => (1000.0, 240.0),
            (0x24, 0) => (900.0, 22.0),
            (0x24, 1) => (750.0, 3.0),
            (0x26, 0) => (1350.0, 18.0),
            (0x26, 1) => (850.0, 10.0),
            _ => (900.0, 15.0),
        };
        let t = self.tick as f64 * 0.05 + addr as f64 + page as f64 * 3.0;
        let load = 0.75 + 0.2 * t.sin() + 0.05 * (t * 3.7).sin();
        if cmd == 0x8B {
            ((mv * (0.97 + 0.03 * load)) * 256.0 / 1000.0) as u16 & 0x3FF // direct mode
        } else {
            let mant = ((amps * load * 4.0) as u16).min(1023); // LINEAR11, exponent -2
            (0x1E << 11) | mant
        }
    }

    fn cur_page(&self, addr: u16) -> u8 {
        *self.page.get(&addr).unwrap_or(&0)
    }
}

impl Bus for SimBus {
    fn read_byte_data(&mut self, addr: u16, cmd: u8) -> Result<u8, BusError> {
        self.check(addr)?;
        if self.die_after_write && self.data_writes > 0 {
            return Err(BusError::new(EIO, "simulated dead read"));
        }
        if cmd == 0x00 {
            return Ok(self.cur_page(addr));
        }
        let p = self.cur_page(addr);
        Ok(*self.regs.get(&(addr, p, cmd)).unwrap_or(&0) as u8)
    }

    fn read_word_data(&mut self, addr: u16, cmd: u8) -> Result<u16, BusError> {
        self.check(addr)?;
        if self.die_after_write && self.data_writes > 0 {
            return Err(BusError::new(EIO, "simulated dead read"));
        }
        if self.all_ones && cmd != 0x9A {
            return Ok(0xFFFF);
        }
        let p = self.cur_page(addr);
        if self.wobble && (cmd == 0x8B || cmd == 0x8C) {
            return Ok(self.wobble_reading(addr, p, cmd));
        }
        let v = *self.regs.get(&(addr, p, cmd)).unwrap_or(&0);
        self.flip = !self.flip;
        Ok(if self.noisy && self.flip && cmd != 0x9A { v ^ 1 } else { v })
    }

    fn write_byte_data(&mut self, addr: u16, cmd: u8, value: u8) -> Result<(), BusError> {
        self.check(addr)?;
        self.writes.push((addr, cmd, value as u16));
        if cmd == 0x00 && (value == 0 || !self.stuck_page) {
            self.page.insert(addr, value);
        }
        Ok(())
    }

    fn write_word_data(&mut self, addr: u16, cmd: u8, value: u16) -> Result<(), BusError> {
        self.check(addr)?;
        let p = self.cur_page(addr);
        if self.reject_writes.contains(&(addr, p, cmd)) {
            return Err(BusError::new(EIO, "simulated write rejection"));
        }
        self.writes.push((addr, cmd, value));
        self.data_writes += 1;
        if self.stop_after == Some(self.data_writes) {
            crate::stop::set_for_test(true);
        }
        let mut value = value;
        if let Some((n, v)) = self.corrupt {
            if n > 0 {
                self.corrupt = Some((n - 1, v));
                value = v;
            }
        }
        if !self.stuck.contains(&(addr, p, cmd)) {
            self.regs.insert((addr, p, cmd), value);
        }
        Ok(())
    }
}
