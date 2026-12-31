//! What the system's own programs need to run on Nacre. The entry point, the system calls, the heap,
//! printing and the network client are in `nacre-rt` (so that the `tls` program, which is built
//! with a compiler and a set of crates of its own, takes them without the drivers); they are
//! re-exported here, so `user::map`, `user::net` and `user::println!` are what they were.
#![no_std]

extern crate alloc;

pub use nacre_rt::*;

#[doc(hidden)]
pub use nacre_rt as __rt;

/// The entry point, as `nacre_rt::program!`, with what a program that holds no
/// print capability needs to say anything: the console its parent lent it
/// (`link::shell::LENT_CONSOLE`), which is what the shell does for the programs
/// it starts, and a code for its parent if its version check fails. A program
/// that has a capability is not changed.
#[macro_export]
macro_rules! program {
    ($main:path) => {
        $crate::__rt::program!($main, $crate::early);
    };
}

/// The argument of the program, for what ends it if its version check fails.
static ARGUMENT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Run by `program!` before the version check.
pub fn early(argument: usize) {
    fn out(bytes: &[u8]) -> bool {
        // A console that was taken back has nobody to tell: the text is lost.
        terminal::Client { endpoint: link::shell::LENT_CONSOLE }.write(bytes).is_ok()
    }
    fn mismatch() -> ! {
        let argument = ARGUMENT.load(core::sync::atomic::Ordering::Relaxed);
        // SAFETY: `argument` is what the program was started with, which
        // `adopt` takes: 0 or the block of a parent that prepared one.
        if let Some(start) = unsafe { start::adopt(argument) } {
            // SAFETY: `start` is this program's own.
            unsafe { start::exit(&start, start::VERSION_MISMATCH) }
        }
        exit()
    }
    ARGUMENT.store(argument, core::sync::atomic::Ordering::Relaxed);
    set_sink(out);
    set_mismatch(mismatch);
}

#[cfg(all(feature = "net-crash-test", any(feature = "nvme-write", feature = "nvme-zero")))]
compile_error!("net-crash-test is never in a build that writes a drive");
pub mod blockserve;
pub mod boot;
#[cfg(feature = "net-crash-test")]
pub mod crashtest;
pub mod deadline;
pub mod files;
pub mod latency;
pub mod link;
pub mod netserve;
pub mod pager;
pub mod printwait;
pub mod priority;
pub mod reserve;
pub mod donation;
pub mod spawn;
pub mod start;
pub mod stick;
pub mod storetime;
pub mod stream;
pub mod terminal;
pub mod window;

/// Waits until the contexts this program has deleted are off their cores and
/// off its share: what a context had ahead of its rate stays counted until
/// its zero-lag time or, gathered with others, up to two of the longest
/// periods (`docs/realtime.md` 7c).
pub fn let_contexts_go(period: u64) -> Result<(), Error> {
    let never = create_notification(BUDGET)?;
    let waited = wait_until(never, u64::MAX, clock() + 2 * period + 1_000_000);
    delete(never)?;
    match waited {
        Err(Error::TimedOut) => Ok(()),
        other => other.map(drop),
    }
}
#[cfg(target_arch = "x86_64")]
pub mod simd;
pub mod userreg;
