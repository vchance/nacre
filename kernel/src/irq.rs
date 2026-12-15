//! Device interrupts a core has taken and not yet delivered. A handler only
//! masks the line, acknowledges the controller and notes the line here; the
//! run loop delivers it (`Scheduler::interrupt`) holding no lock, which is why
//! an interrupt can never wait for a lock its own core holds (see
//! `nacre_core::scheduler`, devices).
#![forbid(unsafe_code)]

use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use nacre_core::cores::BootCell;

/// Lines below this can be noted: every GIC interrupt number, and every global
/// system interrupt the x86 kernel has a vector for.
const LINES: usize = 1024;

type Lines = [AtomicU64; LINES / 64];

/// Per core, a bit per line. Only the core itself touches its own.
static PENDING: BootCell<&'static [Lines]> = BootCell::new();

/// Makes each of `cores` cores' bits, before interrupts arrive.
pub fn init(cores: usize) {
    PENDING.set(crate::percore::slice(cores, |_| {
        [const { AtomicU64::new(0) }; LINES / 64]
    }));
}

fn pending(core: usize) -> &'static Lines {
    &PENDING.get().expect("interrupts before boot is done")[core]
}

/// Core `core`, which this runs on, took interrupt `line`.
pub fn fired(core: usize, line: u32) {
    let line = line as usize % LINES;
    pending(core)[line / 64].fetch_or(1 << (line % 64), Relaxed);
}

/// Takes one of core `core`'s undelivered lines.
pub fn take(core: usize) -> Option<u32> {
    pending(core).iter().enumerate().find_map(|(word, bits)| {
        let set = bits.load(Relaxed);
        (set != 0).then(|| {
            let bit = set.trailing_zeros();
            bits.fetch_and(!(1 << bit), Relaxed);
            (word * 64) as u32 + bit
        })
    })
}
