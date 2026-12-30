//! Time. The program is given no clock of the day, so `time` and its relatives
//! say that they cannot tell, and no date is made up from that answer. There is
//! no measure of the processor time it has had either: `clock` is the time that
//! has passed since the program started. The calendar works, in UTC.

use core::ffi::{CStr, c_char, c_int};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_posix::time::{Tm, format, join, split};

use crate::{error, fail};

/// C's `struct tm`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CTm {
    sec: c_int,
    min: c_int,
    hour: c_int,
    mday: c_int,
    mon: c_int,
    year: c_int,
    wday: c_int,
    yday: c_int,
    isdst: c_int,
}

impl CTm {
    const fn new(tm: Tm) -> CTm {
        let Tm { sec, min, hour, mday, mon, year, wday, yday } = tm;
        CTm { sec, min, hour, mday, mon, year, wday, yday, isdst: 0 }
    }

    fn tm(&self) -> Tm {
        let CTm { sec, min, hour, mday, mon, year, wday, yday, isdst: _ } = *self;
        Tm { sec, min, hour, mday, mon, year, wday, yday }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn time(out: *mut i64) -> i64 {
    // SAFETY: C's promise: null or a `time_t`.
    if let Some(out) = unsafe { out.as_mut() } {
        *out = -1;
    }
    fail(error::ENOSYS)
}

/// The kernel's monotonic clock, in nanoseconds, when C started.
static STARTED: AtomicU64 = AtomicU64::new(0);

/// Before C runs.
pub fn start() {
    STARTED.store(user::clock(), Relaxed);
}

/// Elapsed time since the start, not processor time, in `CLOCKS_PER_SEC`:
/// a million to the second.
#[unsafe(no_mangle)]
pub extern "C" fn clock() -> i64 {
    (user::clock().saturating_sub(STARTED.load(Relaxed)) / 1000) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn gettimeofday(_time: *mut u8, _zone: *mut u8) -> c_int {
    fail(error::ENOSYS)
}

#[unsafe(no_mangle)]
pub extern "C" fn times(_out: *mut u8) -> i64 {
    fail(error::ENOSYS)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gmtime_r(seconds: *const i64, out: *mut CTm) -> *mut CTm {
    // SAFETY: C's promises for both.
    let (seconds, out) = unsafe { (*seconds, &mut *out) };
    // Far enough for any year an `int` holds, and no arithmetic overflows. -1
    // is what `time` answers when it cannot tell: it is no date, so that a
    // program that did not look gets none (Lua's `os.date()` raises an error).
    let tm = (-(1 << 56)..1 << 56).contains(&seconds) && seconds != -1;
    let tm = tm.then(|| split(seconds)).flatten();
    match tm {
        Some(tm) => {
            *out = CTm::new(tm);
            out
        }
        None => {
            // SAFETY: C's `errno`, and one thread.
            unsafe { *crate::__errno_location() = error::EOVERFLOW };
            core::ptr::null_mut()
        }
    }
}

static mut SHARED: CTm = CTm::new(Tm { sec: 0, min: 0, hour: 0, mday: 1, mon: 0, year: 70, wday: 4, yday: 0 });

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gmtime(seconds: *const i64) -> *mut CTm {
    // SAFETY: C's promise for `gmtime`: one result, one thread.
    unsafe { gmtime_r(seconds, &raw mut SHARED) }
}

/// There is no time zone: local time is UTC.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn localtime_r(seconds: *const i64, out: *mut CTm) -> *mut CTm {
    // SAFETY: as `gmtime_r`.
    unsafe { gmtime_r(seconds, out) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn localtime(seconds: *const i64) -> *mut CTm {
    // SAFETY: as `gmtime`.
    unsafe { gmtime(seconds) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mktime(tm: *mut CTm) -> i64 {
    // SAFETY: C's promise for a `struct tm`.
    let tm = unsafe { &mut *tm };
    let seconds = join(&tm.tm());
    match split(seconds) {
        Some(normal) => {
            *tm = CTm::new(normal);
            seconds
        }
        None => fail(error::EOVERFLOW),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strftime(into: *mut u8, most: usize, text: *const c_char, tm: *const CTm) -> usize {
    if most == 0 {
        return 0;
    }
    // SAFETY: C's promises for a buffer of `most`, a string and a `struct tm`.
    let (into, text, tm) =
        unsafe { (core::slice::from_raw_parts_mut(into, most.min(isize::MAX as usize)), CStr::from_ptr(text), &*tm) };
    format(into, text.to_bytes(), &tm.tm()).unwrap_or(0)
}
