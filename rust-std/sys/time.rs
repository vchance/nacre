//! Time: `Instant` is the kernel's monotonic clock, which asks for no
//! capability. There is no time of day: `SystemTime` stays that of a system
//! without one (`sys/time/unsupported.rs`), whose `now` panics.

use crate::sys::pal::abi;
use crate::sys::pal::sys::syscall;
use crate::time::Duration;

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Instant(Duration);

impl Instant {
    pub fn now() -> Instant {
        // SAFETY: the call reads the clock and changes nothing.
        let [status, nanoseconds, ..] = unsafe { syscall(abi::call::CLOCK, [0; 8]) };
        // The kernel does not refuse it. A time made up would be worse than the end.
        assert!(status == abi::status::OK, "the clock could not be read");
        Instant(Duration::from_nanos(nanoseconds))
    }

    pub fn checked_sub_instant(&self, other: &Instant) -> Option<Duration> {
        self.0.checked_sub(other.0)
    }

    pub fn checked_add_duration(&self, other: &Duration) -> Option<Instant> {
        Some(Instant(self.0.checked_add(*other)?))
    }

    pub fn checked_sub_duration(&self, other: &Duration) -> Option<Instant> {
        Some(Instant(self.0.checked_sub(*other)?))
    }
}
