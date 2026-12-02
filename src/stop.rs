//! Ctrl-C / SIGTERM / SIGHUP set a flag. Accesses in progress finish and put
//! PAGE back to 0; the next one is refused. SIGKILL and power loss cannot be
//! caught, which is why connecting checks PAGE first.

use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

extern "C" fn on_signal(_: i32) {
    STOP.store(true, Ordering::SeqCst); // async-signal-safe
}

const SIGNALS: [i32; 3] = [1, 2, 15];

pub fn install() {
    for s in SIGNALS {
        // SAFETY: the handler only stores to an atomic.
        unsafe { signal(s, on_signal as extern "C" fn(i32) as usize) };
    }
}

/// Default behaviour again, e.g. while waiting at a prompt with PAGE at 0.
pub fn uninstall() {
    for s in SIGNALS {
        // SAFETY: 0 is SIG_DFL.
        unsafe { signal(s, 0) };
    }
}

#[cfg(test)]
thread_local!(static TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

pub fn requested() -> bool {
    #[cfg(test)]
    if TEST.get() {
        return true;
    }
    STOP.load(Ordering::SeqCst)
}

/// Simulator hook. Per thread in tests, so they cannot disturb each other.
pub(crate) fn set_for_test(v: bool) {
    #[cfg(test)]
    TEST.set(v);
    #[cfg(not(test))]
    STOP.store(v, Ordering::SeqCst);
}
