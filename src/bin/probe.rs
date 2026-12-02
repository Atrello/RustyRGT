//! rgt-probe: strictly read-only. No page selects. Stops at the first error
//! per controller. Takes the same bus lock as rgt.
use rgt::i2c::{self, Bus, LinuxBus};

fn main() {
    let fail = |e: String| -> ! {
        eprintln!("rgt-probe: {e}");
        std::process::exit(2)
    };
    let a = i2c::smu_adapter(None).unwrap_or_else(|e| fail(e));
    let mut bus = LinuxBus::open(a.number).unwrap_or_else(|e| fail(e.to_string()));
    println!("/dev/i2c-{} GPU {}", a.number, a.pci_slot().unwrap_or_default());
    let mut ok = 0;
    for addr in [0x22u16, 0x24, 0x26] {
        let r = (|| {
            let page = bus.read_byte_data(addr, 0x00)?;
            Ok::<_, i2c::BusError>((page, bus.read_word_data(addr, 0x9A)?, bus.read_word_data(addr, 0x8B)?))
        })();
        match r {
            Ok((p, id, v)) => {
                ok += 1;
                println!("0x{addr:02X} page {p} id 0x{id:04X} vout 0x{v:04X}");
            }
            Err(e) => println!("0x{addr:02X} {e}"),
        }
    }
    std::process::exit(if ok == 3 { 0 } else { 1 });
}
