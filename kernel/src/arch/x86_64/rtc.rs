//! The PC's battery-backed clock (MC146818, "CMOS"), read once at boot,
//! whether or not the firmware gave a time (`docs/entropy-and-time.md`: the
//! two are compared, and this is the fresher). Ports 0x70 and 0x71, which no
//! program is given (`devices.rs`).
//!
//! The clock holds a date and time of day with no time zone. It is taken to
//! be UTC. A machine that also runs Windows usually keeps local time in it,
//! and then the kernel's clock is wrong by the zone's offset until a time
//! service sets it. The year has two digits: 20xx is assumed.

use core::arch::asm;

use nacre_core::wallclock::Civil;

use super::timer;

fn register(index: u8) -> u8 {
    let value: u8;
    // SAFETY: the clock's index and data ports; reading a register of the
    // clock changes nothing. Bit 7 of the index, which masks NMIs, is left
    // clear, as the firmware leaves it.
    unsafe {
        asm!("out 0x70, al", in("al") index & 0x7f, options(nomem, nostack));
        asm!("in al, 0x71", out("al") value, options(nomem, nostack));
    }
    value
}

/// Status D: read only, and reading it changes nothing.
const STATUS_D: u8 = 0x0d;
/// How long an update in progress is waited for: five times the 2 ms one may
/// last. A clock whose bit sticks is no clock, and is not worth seconds of
/// boot under a hypervisor, where each port read is a trap.
const UPDATE_WAIT_NS: u64 = 10_000_000;

/// The registers of the time, read while the clock is not updating them.
fn sample() -> Option<[u8; 7]> {
    // Status A bit 7: an update is in progress, for at most 2 ms. Waited for
    // by the clock; the count is for a machine whose clock does not move.
    let started = timer::now_ns();
    let mut waited = 0;
    while register(0x0a) & 0x80 != 0 {
        waited += 1;
        if waited > 1_000_000 || timer::now_ns().saturating_sub(started) > UPDATE_WAIT_NS {
            return None;
        }
        core::hint::spin_loop();
    }
    // Seconds, minutes, hours, day, month, year, and status B.
    Some([0x00, 0x02, 0x04, 0x07, 0x08, 0x09, 0x0b].map(register))
}

/// The date and time the clock shows, or `None` if it has no clock that
/// answers sensibly. The index register is left naming status D, not the
/// last register read (status B, which is writable): whatever touches the
/// data port next by mistake then changes nothing.
pub fn read() -> Option<Civil> {
    let civil = read_registers();
    register(STATUS_D);
    civil
}

fn read_registers() -> Option<Civil> {
    // Twice the same, so that no update came between the registers.
    let mut last = sample()?;
    let mut settled = false;
    for _ in 0..8 {
        let next = sample()?;
        if next == last {
            settled = true;
            break;
        }
        last = next;
    }
    if !settled {
        return None;
    }
    let [second, minute, hour, day, month, year, status] = last;
    // A machine without the clock reads all ones.
    if status == 0xff {
        return None;
    }
    let binary = status & 0x04 != 0;
    let value = |raw: u8| -> Option<u32> {
        if binary {
            Some(u32::from(raw))
        } else {
            (raw & 0x0f <= 9 && raw >> 4 <= 9).then(|| u32::from(raw >> 4) * 10 + u32::from(raw & 0x0f))
        }
    };
    // Status B bit 1: 24 hours. Otherwise bit 7 of the hour is "afternoon".
    let hour = if status & 0x02 != 0 {
        value(hour)?
    } else {
        let twelve = value(hour & 0x7f)?;
        if !(1..=12).contains(&twelve) {
            return None;
        }
        twelve % 12 + if hour & 0x80 != 0 { 12 } else { 0 }
    };
    Some(Civil {
        year: 2000 + value(year)?,
        month: value(month)?,
        day: value(day)?,
        hour,
        minute: value(minute)?,
        second: value(second)?,
    })
}
