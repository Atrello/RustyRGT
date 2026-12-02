//! `rgt` command line. Read-only by default: commands that change the card
//! only preview their changes unless `--write` is given, and even then they
//! back up first, ask for confirmation, verify every write, and roll back
//! on failure.

use rgt::firmware;
use rgt::gpu::{self, GpuType, Kind, Rail, Setting};
use rgt::i2c::{self, Bus, LinuxBus, SimBus};
use rgt::pmbus;
use rgt::profile;
use rgt::stop;
use rgt::tuner::{Change, Snapshot, Tuner, TunerError};
use rgt::vr::{Outcome, Policy, Vr};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE: &str = "\
rgt: RDNA GPU Tuner (Rust port)

USAGE: rgt [--bus N] [--sim] <command> [args]

Read-only commands:
  status                       detect the card, show settings and telemetry
  telemetry [--rails a,b] [--interval MS] [--count N]
                               poll voltage/current/power
  backup [FILE]                save all settings (RGT.py-compatible JSON)

Commands that change the card (preview only unless --write):
  set <rail> <vid|igain|ll> <value> [--write] [--yes]
                               rail: core|soc|usr|mem|ddci
                               vid in mV (5 mV steps), igain 1-2047, ll 0-255
  apply <profile.json> [--write] [--yes]
  restore [FILE] [--write] [--yes]   default: this card's saved stock values
  stock save                   save stock values once, right after a full
                               power-off and before any tuning

Firmware override (see README; install and uninstall need root):
  firmware status | recovery | license
  firmware install | uninstall [--yes]

Options:
  --bus N    use /dev/i2c-N instead of finding 'AMDGPU SMU 0'
  --sim      use a simulated RDNA3 card (for trying the tool safely)
  --write    actually write (otherwise: dry run)
  --yes      skip the normal confirmation 
";

struct Opts {
    bus: Option<u32>,
    sim: bool,
    write: bool,
    yes: bool,
    rails: Option<String>,
    interval_ms: u64,
    count: Option<u64>,
    args: Vec<String>,
}

fn parse_args() -> Opts {
    let mut o = Opts { bus: None, sim: false, write: false, yes: false, rails: None, interval_ms: 1000, count: None, args: vec![] };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bus" => o.bus = Some(it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| die("--bus needs a number"))),
            "--sim" => o.sim = true,
            "--write" => o.write = true,
            "--yes" | "-y" => o.yes = true,
            "--rails" => o.rails = it.next(),
            "--interval" => o.interval_ms = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| die("--interval needs ms")),
            "--count" => o.count = Some(it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| die("--count needs a number"))),
            "-h" | "--help" => {
                print!("{USAGE}");
                exit(0)
            }
            s if s.starts_with("--") => die(&format!("unknown option {s}")),
            _ => o.args.push(a),
        }
    }
    o
}

fn die(msg: &str) -> ! {
    eprintln!("rgt: {msg}");
    exit(2)
}

fn data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("rgt")
}

fn now() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

fn confirm(prompt: &str) -> bool {
    print!("{prompt} Type yes to continue: ");
    let _ = io::stdout().flush();
    // PAGE is 0 here, so Ctrl-C may simply end the program.
    stop::uninstall();
    let mut line = String::new();
    let ok = io::stdin().lock().read_line(&mut line).is_ok() && line.trim() == "yes";
    stop::install();
    ok
}

fn open_linux(o: &Opts) -> (LinuxBus, i2c::Adapter) {
    let a = i2c::smu_adapter(o.bus).unwrap_or_else(|e| die(&e));
    eprintln!("Using /dev/i2c-{} (GPU {})", a.number, a.pci_slot().unwrap_or_default());
    let bus = LinuxBus::open(a.number).unwrap_or_else(|e| die(&format!("cannot open /dev/i2c-{}: {e}", a.number)));
    if o.write {
        if !cfg!(feature = "live-writes") {
            die("this build cannot write to a real card (needs the live-writes feature)");
        }
        if !a.is_tested_gpu() {
            die("writing is only allowed on the tested GPU (1002:744c rev c8)");
        }
        let others = bus.other_users();
        if !others.is_empty() {
            die(&format!("other programs have this bus open (PIDs {})", others.join(", ")));
        }
    }
    (bus, a)
}

fn open_journal() -> std::fs::File {
    let d = data_dir();
    std::fs::create_dir_all(&d)
        .and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(d.join("write-journal.log")))
        .unwrap_or_else(|e| die(&format!("cannot open the write journal: {e}")))
}

fn connect<B: Bus>(bus: B, policy: Policy) -> Tuner<B> {
    let mut vr = Vr::new(bus, policy);
    if policy == Policy::Live {
        vr = vr.with_journal(open_journal());
    }
    match Tuner::connect(vr) {
        Ok(t) => {
            eprintln!("{} board detected, controller IDs check out.", t.gpu);
            for (addr, page) in &t.pages_fixed {
                eprintln!("WARNING: 0x{addr:02X} was left on page {page} by an earlier program; reset to 0.");
            }
            t
        }
        Err(e) => {
            eprintln!("rgt: could not connect to the voltage controllers: {e}");
            if matches!(&e, TunerError::Vr(rgt::vr::VrError::Bus(b)) if b.errno == i2c::EIO) {
                eprintln!("This is what newer SMU firmware does. See README.md.");
            }
            exit(1)
        }
    }
}

fn print_snapshot(gpu: GpuType, snap: &Snapshot) {
    println!("{:<24} {:>8}  {}", "setting", "register", "value");
    for (s, v) in snap {
        let field = v & s.field_mask();
        println!("{:<24} {:>8}  {}", s.label(), format!("0x{v:04X}"), s.describe(field));
    }
    let _ = gpu;
}

fn run<B: Bus>(o: &Opts, bus: B, card: Option<String>) {
    let cmd = o.args.first().map(String::as_str).unwrap_or("status");
    let max = match cmd { "set" => 4, "backup" | "apply" | "restore" | "stock" => 2, _ => 1 };
    if o.args.len() > max {
        die(&format!("unexpected argument {:?}", o.args[max]));
    }
    let policy = match cmd {
        "set" | "apply" | "restore" => {
            if o.write {
                Policy::Live
            } else {
                Policy::DryRun
            }
        }
        _ => Policy::ReadOnly,
    };
    let mut t = connect(bus, policy);
    let stock_path = card.map(|c| data_dir().join(format!("stock-{c}.json")));
    if let Some(p) = stock_path.as_ref().filter(|p| p.exists()) {
        t.stock = Some(profile::load_snapshot(p, t.gpu).unwrap_or_else(|e| die(&e)));
    }
    match cmd {
        "stock" => {
            if o.args.get(1).map(String::as_str) != Some("save") {
                die("usage: rgt stock save");
            }
            let p = stock_path.unwrap_or_else(|| die("this card has no unique ID, so stock values cannot be tied to it"));
            if p.exists() {
                die(&format!("{} already exists and is never overwritten", p.display()));
            }
            let snap = t.snapshot().unwrap_or_else(|e| die(&e.to_string()));
            if snap.iter().any(|(s, v)| s.kind() == Kind::Vid && v & pmbus::VID_MASK != 0) {
                die("a voltage offset is set, so this is not stock. Power off fully first");
            }
            print_snapshot(t.gpu, &snap);
            if !confirm("\nAre these untouched values, read after a full power-off?") {
                return;
            }
            write_backup(&p, &snap);
        }
        "status" => cmd_status(&mut t),
        "telemetry" => cmd_telemetry(&mut t, o),
        "backup" => {
            let snap = t.snapshot().unwrap_or_else(|e| die(&e.to_string()));
            let path = o.args.get(1).map(PathBuf::from).unwrap_or_else(|| auto_backup_path());
            write_backup(&path, &snap);
        }
        "set" => {
            let [rail, kind, value] = [1, 2, 3].map(|i| o.args.get(i).cloned().unwrap_or_else(|| die("usage: rgt set <rail> <vid|igain|ll> <value>")));
            let rail = Rail::parse(&rail).unwrap_or_else(|| die("rail must be core, soc, usr, mem or ddci"));
            let kind = match kind.as_str() {
                "vid" => Kind::Vid,
                "igain" => Kind::IGain,
                "ll" | "llgain" => Kind::LlGain,
                _ => die("kind must be vid, igain or ll"),
            };
            let value: i64 = gpu::parse_value(&value).unwrap_or_else(|e| die(&e));
            let setting = Setting::new(rail, kind);
            let (field, cautions) = gpu::validate(setting, value, t.stock.as_ref().and_then(|s| s.get(&setting)).map(|v| v & setting.field_mask())).unwrap_or_else(|e| die(&e));
            change(&mut t, o, vec![Change { setting, field }], cautions.into_iter().map(|c| c.0).collect(), vec![]);
        }
        "apply" | "restore" => {
            let path = match (cmd, o.args.get(1)) {
                (_, Some(p)) => PathBuf::from(p),
                ("restore", None) => stock_path.filter(|p| p.exists())
                    .unwrap_or_else(|| die("no stock values saved for this card (rgt stock save)")),
                _ => die("usage: rgt apply <profile.json>"),
            };
            let raw = profile::load_raw(&path).unwrap_or_else(|e| die(&e));
            let live = t.snapshot().unwrap_or_else(|e| die(&e.to_string()));
            let plan = profile::plan(&raw, t.gpu, &live, t.stock.as_ref()).unwrap_or_else(|e| die(&e));
            println!("Profile: {}", path.display());
            change(&mut t, o, plan.changes, plan.cautions.into_iter().map(|c| c.0).collect(), plan.notes);
        }
        other => die(&format!("unknown command {other}. Try --help")),
    }
}

fn cmd_status<B: Bus>(t: &mut Tuner<B>) {
    let snap = t.snapshot().unwrap_or_else(|e| die(&e.to_string()));
    print_snapshot(t.gpu, &snap);
    println!();
    println!("{:<6} {:>9} {:>9} {:>8}", "rail", "mV", "A", "W");
    for &rail in t.gpu.rails() {
        match t.telemetry(rail) {
            Ok(tl) => println!("{:<6} {:>9.1} {:>9.3} {:>8.2}", rail.name(), tl.millivolts, tl.milliamps / 1000.0, tl.watts()),
            Err(e) => println!("{:<6} error: {e}", rail.name()),
        }
    }
}

fn cmd_telemetry<B: Bus>(t: &mut Tuner<B>, o: &Opts) {
    let rails: Vec<Rail> = match &o.rails {
        Some(list) => list.split(',').map(|r| Rail::parse(r).unwrap_or_else(|| die(&format!("unknown rail {r}")))).collect(),
        None => t.gpu.rails().to_vec(),
    };
    let start = Instant::now();
    let mut n = 0u64;
    println!("time_s\trail\tmV\tA\tW");
    loop {
        let tick = Instant::now();
        for &r in &rails {
            match t.telemetry(r) {
                Ok(tl) => println!(
                    "{:.3}\t{}\t{:.1}\t{:.3}\t{:.3}",
                    start.elapsed().as_secs_f64(),
                    r.name(),
                    tl.millivolts,
                    tl.milliamps / 1000.0,
                    tl.watts()
                ),
                Err(e) => {
                    // Never hammer a failing bus. PAGE was reset on the way out.
                    eprintln!("{}: {e}", r.name());
                    if stop::requested() && !t.vr.poisoned() {
                        eprintln!("Stopped. All controllers are on page 0.");
                        return;
                    }
                    exit(1)
                }
            }
        }
        n += 1;
        if o.count.is_some_and(|c| n >= c) {
            break;
        }
        let interval = Duration::from_millis(o.interval_ms.max(50));
        while tick.elapsed() < interval && !stop::requested() {
            sleep(Duration::from_millis(20));
        }
    }
}

fn auto_backup_path() -> PathBuf {
    data_dir().join("backups").join(format!("backup-{}.json", now()))
}

fn write_backup(path: &Path, snap: &Snapshot) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap_or_else(|e| die(&format!("cannot create {}: {e}", dir.display())));
    }
    profile::save_snapshot(path, snap).unwrap_or_else(|e| die(&format!("cannot write backup {}: {e}", path.display())));
    println!("Backup saved to {}", path.display());
}

fn change<B: Bus>(t: &mut Tuner<B>, o: &Opts, changes: Vec<Change>, cautions: Vec<String>, notes: Vec<String>) {
    let live = t.snapshot().unwrap_or_else(|e| die(&e.to_string()));
    println!("{:<24} {:>14} {:>14}", "setting", "now", "new");
    let mut any = false;
    for c in &changes {
        let cur = live[&c.setting];
        let mask = c.setting.field_mask();
        let marker = if cur & mask == c.field & mask { "" } else { any = true; "  *" };
        println!(
            "{:<24} {:>14} {:>14}{marker}",
            c.setting.label(),
            c.setting.describe(cur & mask),
            c.setting.describe(c.field & mask)
        );
    }
    for n in &notes {
        println!("note: {n}");
    }
    if !any {
        println!("Nothing to change.");
        return;
    }
    for c in &cautions {
        println!("warning: {c}");
    }

    if t.policy() == Policy::DryRun {
        let r = t.apply(&changes).unwrap_or_else(|e| die(&e.to_string()));
        let n = r.iter().filter(|a| a.outcome == Outcome::DryRun).count();
        println!("\nDry run: {n} register(s) would change. Nothing was written. Add --write to apply.");
        return;
    }

    // Live: back up first; refuse to continue if the backup can't be saved.
    write_backup(&auto_backup_path(), &live);
    if !o.yes && !confirm("\nThis writes to your GPU's voltage controllers.") {
        println!("Cancelled. Nothing was written.");
        return;
    }
    let result = t.apply(&changes);
    let log = data_dir().join("write-journal.log");
    match result {
        Ok(applied) => {
            for a in applied {
                println!("{}: 0x{:04X} -> 0x{:04X} {:?}", a.setting.label(), a.old_reg, a.new_reg, a.outcome);
            }
            println!("Done. Each value was read back twice.");
        }
        Err(e) => {
            eprintln!("rgt: {e}");
            eprintln!("Write journal: {}", log.display());
            exit(1)
        }
    }
}

extern "C" {
    fn geteuid() -> u32;
}

fn cmd_firmware(o: &Opts) {
    let sys = firmware::Sys::real();
    let exe = std::env::current_exe().unwrap_or_else(|_| "rgt".into());
    let sub = o.args.get(1).map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            let s = sys.status();
            let hex = |v: Option<u32>| v.map_or("unknown".into(), |v| format!("0x{v:08x}"));
            println!("override files: {:?}", s.state);
            println!("loaded SMU {} SOS {} ({})", hex(s.loaded_smu), hex(s.loaded_sos),
                if s.active() { "compatible firmware is running" } else { "not the override" });
            match s.eligible {
                Ok(()) => println!("this system: supported"),
                Err(e) => println!("this system: not supported: {e}"),
            }
        }
        "recovery" => println!("{}", firmware::recovery(&exe)),
        "license" => println!("{}", firmware::LICENSE),
        "install" | "uninstall" => {
            // SAFETY: geteuid takes no arguments and cannot fail.
            if unsafe { geteuid() } != 0 {
                die("this needs root: run it with sudo");
            }
            let install = sub == "install";
            if install {
                println!("{}\n\n{}", firmware::RISKS, firmware::recovery(&exe));
            }
            if !o.yes && !confirm("") {
                println!("Cancelled. Nothing was changed.");
                return;
            }
            let mut rb = firmware::run_rebuild;
            let r = if install { sys.install(&mut rb) } else { sys.uninstall(&mut rb) };
            match r {
                Ok(()) => println!("Done. Reboot to load the {} firmware.", if install { "compatible" } else { "stock" }),
                Err(e) => die(&e),
            }
        }
        _ => die("usage: rgt firmware status|install|uninstall|recovery|license"),
    }
}

fn main() {
    let o = parse_args();
    stop::install();
    if o.args.first().is_some_and(|a| a == "firmware") {
        return cmd_firmware(&o);
    }
    if o.sim {
        eprintln!("Using a SIMULATED RDNA3 card. Nothing touches hardware.");
        run(&o, SimBus::rdna3(), Some("sim".into()));
    } else {
        let (bus, a) = open_linux(&o);
        run(&o, bus, a.card_id());
    }
}
