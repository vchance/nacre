//! Test build only (`net-crash-test`, `docs/design-net-supervisor.md` section
//! 7): a fault that was asked for, some seconds after the asking.

use crate::{clock, println};

/// Nothing is mapped here.
const NOWHERE: usize = 0x4000_dead_0000;

/// When this program is to fault, if it was asked.
#[derive(Default)]
pub struct Alarm(Option<u64>);

impl Alarm {
    /// Faults `seconds` from now.
    pub fn set(&mut self, who: &str, seconds: u64) {
        // Written out: the matrix looks for these in the images, to be sure
        // that only the test build has them.
        let name = if who == "net" { "crash-net-" } else { "crash-vnet-" };
        println!("{who}: TEST BUILD: {name}{seconds}.test was asked for");
        self.0 = Some(clock().saturating_add(seconds.saturating_mul(1_000_000_000)));
    }

    /// Faults if the time has come; the program's loop calls this each pass.
    pub fn check(&self, who: &str) {
        if self.0.is_some_and(|at| clock() >= at) {
            println!("{who}: TEST BUILD: faulting now");
            // SAFETY: none; this is the fault. Nothing is mapped there, so
            // the write ends the program before anything is changed.
            unsafe { core::ptr::write_volatile(NOWHERE as *mut u64, 1) };
        }
    }
}
