//! rgt-probe: strictly read-only diagnostic for the RGT I2C path.
//!
//! It finds the "AMDGPU SMU 0" I2C adapter and issues only SMBus *read*
//! transactions (read byte / read word) to the VRM controllers. It never
//! writes a PMBus register, never changes PAGE, and stops at the first
//! error per device. Every failure is reported with its raw errno so we
//! can tell a firmware rejection (EIO) from a busy SMU (EBUSY), a driver
//! refusal (EINVAL/EOPNOTSUPP), a timeout (ETIME) or a permission issue.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;

// From <linux/i2c-dev.h> and <linux/i2c.h>
const I2C_SLAVE: u64 = 0x0703;
const I2C_SMBUS: u64 = 0x0720;
const I2C_FUNCS: u64 = 0x0705;
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_SMBUS_WORD_DATA: u32 = 3;

// PMBus registers (read only here)
const PMBUS_PAGE: u8 = 0x00;
const PMBUS_IC_DEVICE_ID: u8 = 0x9A;
const PMBUS_READ_VOUT: u8 = 0x8B;

const VR_ADDRESSES: [(u16, &str); 3] = [(0x22, "vr1"), (0x24, "vr2"), (0x26, "vr3")];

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
}

fn errno_name(e: i32) -> &'static str {
    match e {
        1 => "EPERM",
        5 => "EIO (SMU firmware reported command failure, or no ACK)",
        6 => "ENXIO (no ACK from device)",
        11 => "EAGAIN",
        13 => "EACCES (blocked, e.g. RAS filter)",
        16 => "EBUSY (SMU busy or DPM disabled)",
        22 => "EINVAL (driver refused the request)",
        62 => "ETIME (SMU did not answer in time)",
        71 => "EPROTO",
        95 => "EOPNOTSUPP (unknown command / adapter quirk)",
        110 => "ETIMEDOUT",
        121 => "EREMOTEIO (SMU hung or unexpected response)",
        _ => "other",
    }
}

fn find_smu_bus(label: &str) -> io::Result<Option<(u32, String)>> {
    let mut found = None;
    for entry in fs::read_dir("/sys/class/i2c-dev")? {
        let entry = entry?;
        let name_os = entry.file_name();
        let dev = name_os.to_string_lossy();
        let Some(num) = dev.strip_prefix("i2c-").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let adapter = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
        let adapter = adapter.trim().to_string();
        if adapter == label {
            let pci = fs::canonicalize(entry.path().join("device"))
                .ok()
                .and_then(|p| p.parent().map(|q| q.display().to_string()))
                .unwrap_or_default();
            found = Some((num, pci));
            break;
        }
    }
    Ok(found)
}

fn smbus_read(f: &File, addr: u16, cmd: u8, word: bool) -> Result<u16, i32> {
    let fd = f.as_raw_fd();
    unsafe {
        if ioctl(fd, I2C_SLAVE, addr as u64) < 0 {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(-1));
        }
        let mut data = SmbusData { block: [0; 34] };
        let mut args = SmbusIoctlData {
            read_write: I2C_SMBUS_READ,
            command: cmd,
            size: if word { I2C_SMBUS_WORD_DATA } else { I2C_SMBUS_BYTE_DATA },
            data: &mut data,
        };
        if ioctl(fd, I2C_SMBUS, &mut args as *mut SmbusIoctlData) < 0 {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(-1));
        }
        Ok(if word { data.word } else { data.byte as u16 })
    }
}

fn report(what: &str, r: Result<u16, i32>) -> bool {
    match r {
        Ok(v) => {
            println!("    {what:<22} ok   0x{v:04X}");
            true
        }
        Err(e) => {
            println!("    {what:<22} FAIL errno {e} {}", errno_name(e));
            false
        }
    }
}

fn single(bus: u32, addr: u16, reg: u8) {
    let f = OpenOptions::new().read(true).write(true).open(format!("/dev/i2c-{bus}"))
        .unwrap_or_else(|e| { eprintln!("open: {e}"); std::process::exit(3) });
    report(&format!("i2c-{bus} 0x{addr:02X} reg 0x{reg:02X}"), smbus_read(&f, addr, reg, false));
}

fn main() {
    // Optional: rgt-probe <bus> <addr-hex> <reg-hex>  -> one SMBus read-byte, nothing else.
    let a: Vec<String> = std::env::args().collect();
    if a.len() == 4 {
        let hex = |s: &str| u16::from_str_radix(s.trim_start_matches("0x"), 16).expect("hex");
        single(a[1].parse().expect("bus"), hex(&a[2]), hex(&a[3]) as u8);
        return;
    }
    println!("rgt-probe (read-only)\n");
    for f in ["/proc/version", "/sys/module/amdgpu/parameters/ppfeaturemask"] {
        if let Ok(s) = fs::read_to_string(f) {
            println!("{f}: {}", s.trim());
        }
    }

    let (bus, pci) = match find_smu_bus("AMDGPU SMU 0") {
        Ok(Some(b)) => b,
        Ok(None) => {
            eprintln!("No 'AMDGPU SMU 0' I2C adapter found. Is i2c_dev loaded? (sudo modprobe i2c-dev)");
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("Could not list /sys/class/i2c-dev: {e}");
            std::process::exit(2);
        }
    };
    println!("SMU 0 adapter: /dev/i2c-{bus}  ({pci})");
    if let Ok(v) = fs::read_to_string(format!("{pci}/vbios_version")) {
        println!("VBIOS: {}", v.trim());
    }

    let path = format!("/dev/i2c-{bus}");
    let f = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Cannot open {path}: {e}. Run with sudo or join the 'i2c' group.");
            std::process::exit(3);
        }
    };
    let mut funcs: u64 = 0;
    unsafe { ioctl(f.as_raw_fd(), I2C_FUNCS, &mut funcs as *mut u64) };
    println!("adapter functionality: 0x{funcs:08X}\n");

    let mut any_ok = false;
    for (addr, name) in VR_ADDRESSES {
        println!("  0x{addr:02X} ({name})");
        // Stop at the first failure per device: no retries, no hammering.
        if !report("PAGE (byte)", smbus_read(&f, addr, PMBUS_PAGE, false)) { continue; }
        any_ok = true;
        if !report("IC_DEVICE_ID (word)", smbus_read(&f, addr, PMBUS_IC_DEVICE_ID, true)) { continue; }
        report("READ_VOUT (word)", smbus_read(&f, addr, PMBUS_READ_VOUT, true));
    }

    println!();
    if any_ok {
        println!("RESULT: controllers are answering.");
    } else {
        println!("RESULT: no controller answered. Check 'sudo dmesg | tail' for SMU messages.");
        std::process::exit(1);
    }
}
