//! What only a kernel built to measure has (the `bench` feature): the answer
//! to `abi::bench::CALL`, which prints the counters between a measurement's
//! runs, switches the entry accounting off, and times TLB invalidations.

use core::fmt::Write;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicU64};

use nacre_core::metrics::{LOCK_KINDS, LockTotals, lock_kind_name};
use nacre_core::scheduler::WORDS;

use crate::arch;
use crate::process::{Scheduler, core_metrics};

static ENTER_OFF: AtomicBool = AtomicBool::new(false);

/// Of the shootdowns' time, what went in sending the interrupts: from the start
/// to the last one sent, before any core is waited for. All cores together.
static SEND_NS: AtomicU64 = AtomicU64::new(0);

/// A shootdown spent `ns` sending its interrupts.
pub fn sent(ns: u64) {
    SEND_NS.fetch_add(ns, Relaxed);
}

/// What `sent` has added up to.
pub fn send_ns() -> u64 {
    SEND_NS.load(Relaxed)
}

pub fn enter_off() -> bool {
    ENTER_OFF.load(Acquire)
}

/// Does what a bench call asks and turns it into a `CLOCK`, which answers it;
/// any other call is left as it is.
pub fn call(scheduler: &Scheduler, number: u64, args: [u64; WORDS]) -> (u64, [u64; WORDS]) {
    if number != abi::bench::CALL {
        return (number, args);
    }
    match args[0] {
        abi::bench::MARK => mark(scheduler),
        abi::bench::ENTER_OFF => ENTER_OFF.store(args[1] != 0, Release),
        abi::bench::TLBI => tlbi(args[1].clamp(1, 64)),
        #[cfg(target_arch = "x86_64")]
        abi::bench::RECORD => arch::laptop::record(args),
        #[cfg(target_arch = "x86_64")]
        abi::bench::DONE => arch::laptop::done(),
        #[cfg(target_arch = "x86_64")]
        abi::bench::PROBE => arch::laptop::probed(args),
        _ => {}
    }
    (abi::call::CLOCK, args)
}

struct List<'a>(&'a [u64]);

impl core::fmt::Display for List<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (n, value) in self.0.iter().enumerate() {
            write!(f, "{}{value}", if n == 0 { "" } else { "," })?;
        }
        Ok(())
    }
}

/// The totals so far, raw, so that a reader takes differences.
fn mark(scheduler: &Scheduler) {
    let metrics = scheduler.metrics();
    // On a PC the report says what was marked, and nothing is printed: with no
    // one to read them the lines would only lengthen the hold they are in.
    #[cfg(target_arch = "x86_64")]
    arch::laptop::snapshot(metrics, core_metrics());
    if cfg!(target_arch = "x86_64") {
        return;
    }
    let mut console = arch::Console;
    let mut line = |mode: &str, kind: usize, t: LockTotals| {
        if t.acquisitions != 0 {
            let _ = writeln!(
                console,
                "mark lock {mode} {} holds={} hold_ns={} wait_ns={} hold={}",
                Word(lock_kind_name(kind)),
                t.acquisitions,
                t.hold_ns,
                t.wait_ns,
                List(&t.hold)
            );
        }
    };
    for kind in 0..LOCK_KINDS {
        line("exclusive", kind, metrics.global_lock_totals(kind));
        line("shared", kind, metrics.shared_lock_totals(kind));
    }
    let shoot = core_metrics().shootdown_totals();
    let _ = writeln!(
        arch::Console,
        "mark shoot sent={} wait_ns={} send_ns={} wait={} cores={} pages={}",
        core_metrics().total().shootdowns_sent,
        shoot.wait_ns,
        send_ns(),
        List(&shoot.wait),
        List(&shoot.cores),
        List(&shoot.pages)
    );
    let _ = writeln!(arch::Console, "mark end");
}

/// A kind's name as one word.
struct Word(&'static str);

impl core::fmt::Display for Word {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for c in self.0.chars() {
            f.write_char(if c == ' ' { '_' } else { c })?;
        }
        Ok(())
    }
}

/// Times `pages` invalidations of one page each, then a barrier: of this core
/// alone, and broadcast to all (`docs/design-shootdown.md` M6). The address
/// space named is one no domain has.
#[cfg(target_arch = "aarch64")]
fn tlbi(pages: u64) {
    const ROUNDS: u64 = 2000;
    // ASID 200, and an address in the lower half: nothing is tagged so.
    let first: u64 = 200 << 48 | 0x5000_0000_0000 >> 12;
    let time = |broadcast: bool| {
        let from = arch::now_ns();
        for _ in 0..ROUNDS {
            // SAFETY: a barrier changes no memory and no register.
            unsafe { core::arch::asm!("dsb ishst", options(nostack, preserves_flags)) };
            for page in first..first + pages {
                if broadcast {
                    // SAFETY: invalidating translations is always sound: they
                    // are read again from the tables, which do not change.
                    unsafe {
                        core::arch::asm!("tlbi vale1is, {}", in(reg) page, options(nostack, preserves_flags))
                    };
                } else {
                    // SAFETY: as above.
                    unsafe {
                        core::arch::asm!("tlbi vale1, {}", in(reg) page, options(nostack, preserves_flags))
                    };
                }
            }
            if broadcast {
                // SAFETY: barriers change no memory and no register.
                unsafe { core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags)) };
            } else {
                // SAFETY: as above.
                unsafe { core::arch::asm!("dsb nsh", "isb", options(nostack, preserves_flags)) };
            }
        }
        (arch::now_ns() - from) / ROUNDS
    };
    let (local, broadcast) = (time(false), time(true));
    let _ = writeln!(
        arch::Console,
        "mark tlbi pages={pages} local_ns={local} broadcast_ns={broadcast}"
    );
}

#[cfg(not(target_arch = "aarch64"))]
fn tlbi(_: u64) {}
