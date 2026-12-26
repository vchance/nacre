//! Stopping the other cores for good, for a crash (`super::crash`).
//!
//! Not with INIT: core 0, the boot processor, does not wait after one but
//! starts at the reset vector, so a panic on another core would let the
//! firmware start again. Each core instead gets an NMI, whose handler halts
//! and never returns. Only a core that has this kernel's tables is sent one:
//! one not yet started, or parked without them, is left alone, as an NMI would
//! wake it with nowhere to go.

use core::arch::x86_64::{__cpuid, __cpuid_count};
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::{halt, local, timer};

const NOBODY: u64 = u64::MAX;
/// The core that reports the crash, by `identity`.
static REPORTER: AtomicU64 = AtomicU64::new(NOBODY);

/// What tells this core from the others, from the first instruction on: its
/// APIC ID as CPUID gives it.
fn identity() -> u64 {
    if __cpuid(0).eax >= 0xb {
        let topology = __cpuid_count(0xb, 0);
        if topology.ebx != 0 {
            return u64::from(topology.edx);
        }
    }
    u64::from(__cpuid(1).ebx >> 24)
}

/// Makes this core the one that reports the crash. True the first time; false
/// if it already is, after a fault while reporting, which is reported too. A
/// core that is second to another stops here: the first report is the one
/// that stays whole.
pub fn claim() -> bool {
    let me = identity();
    match REPORTER.compare_exchange(NOBODY, me, SeqCst, SeqCst) {
        Ok(_) => true,
        Err(reporter) if reporter == me => false,
        Err(_) => park(),
    }
}

/// An NMI arrived. False if no core has crashed: it is then a fault of the
/// machine's, and fatal. After a crash it is the order to stop, which this
/// does not return from, or, on the reporting core, something to let pass so
/// that the report is finished.
pub fn nmi() -> bool {
    match REPORTER.load(SeqCst) {
        NOBODY => false,
        reporter if reporter == identity() => true,
        _ => park(),
    }
}

/// `core`, which this runs on, has its tables and its APIC ID: from now an
/// NMI can stop it. A crash before this did not count it, so it looks.
pub fn ready(core: usize) {
    local::of(core).stoppable.store(true, SeqCst);
    if REPORTER.load(SeqCst) != NOBODY {
        nmi();
    }
}

/// Halts this core, saying so. NMIs stay blocked on one that got here by NMI.
fn park() -> ! {
    // A core that crashed before its tables were loaded has no number; only
    // core 0 runs then, and it is nobody's second.
    local::of(timer::core_id()).stopped.store(true, SeqCst);
    halt()
}
