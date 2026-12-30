//! What the system's own programs need to run on Nacre. The entry point, the system calls, the heap,
//! printing and the network client are in `nacre-rt` (so that the `tls` program, which is built
//! with a compiler and a set of crates of its own, takes them without the drivers); they are
//! re-exported here, so `user::map`, `user::net` and `user::println!` are what they were.
#![no_std]

extern crate alloc;

pub use nacre_rt::*;

#[cfg(all(feature = "net-crash-test", any(feature = "nvme-write", feature = "nvme-zero")))]
compile_error!("net-crash-test is never in a build that writes a drive");
pub mod blockserve;
pub mod boot;
#[cfg(feature = "net-crash-test")]
pub mod crashtest;
pub mod deadline;
pub mod fileflood;
pub mod files;
pub mod latency;
pub mod link;
pub mod netserve;
pub mod pager;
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
