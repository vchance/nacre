//! The arithmetic of the x86 kernel's calibration of its clocks (`kernel/src/arch/x86_64/timer.rs`): the rates of the time stamp counter and of
//! the APIC timer, from windows of the legacy interval timer (1,193,182 Hz) that were measured with both.
//!
//! A window's ends carry costs that are not the window's: the port accesses that start it, the late look at the end. They are the same for
//! a short window and for a long one, so the rate is taken from the *difference* of the two: the fixed costs cancel and what is left is the
//! ticks that were really programmed. One pass is a short and a long window. A window can be disturbed (a system management interrupt, a
//! hypervisor that does not run the processor for a while); so a pass is taken again, and two that agree are believed.
//!
//! Nothing here reads a clock, and nothing can overflow or divide by zero: a pass that cannot give a rate gives none.
#![forbid(unsafe_code)]

/// The interval timer's clock, in hertz.
pub const PIT_HZ: u64 = 1_193_182;

/// One measured window: the interval timer ticks that were programmed (and ran), and what the counter and the APIC timer counted from the
/// start that was stamped to the end that was seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub pit_ticks: u32,
    pub counter: u64,
    pub apic: u64,
}

/// The two rates of a pass, in hertz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rates {
    pub counter_hz: u64,
    pub apic_hz: u64,
}

/// `delta` counts in `ticks` interval-timer ticks, as counts a second; `None` for no counts, no ticks, or more than a `u64`.
fn per_second(delta: u64, ticks: u64) -> Option<u64> {
    if delta == 0 || ticks == 0 {
        return None;
    }
    let hz = u128::from(delta) * u128::from(PIT_HZ) / u128::from(ticks);
    u64::try_from(hz).ok().filter(|&hz| hz != 0)
}

/// The rates from a short window and a long one. `None` if the long window was not longer in ticks, or either count did not grow (zero or
/// backward: a counter that was read wrongly, or wrapped), or a rate does not fit.
pub fn rates(short: Window, long: Window) -> Option<Rates> {
    let ticks = u64::from(long.pit_ticks.checked_sub(short.pit_ticks)?);
    Some(Rates {
        counter_hz: per_second(long.counter.checked_sub(short.counter)?, ticks)?,
        apic_hz: per_second(long.apic.checked_sub(short.apic)?, ticks)?,
    })
}

/// How far apart two rates are, in parts per million of the larger.
pub fn apart_ppm(a: u64, b: u64) -> u64 {
    let (low, high) = (a.min(b), a.max(b));
    if high == 0 {
        return 0;
    }
    u64::try_from(u128::from(high - low) * 1_000_000 / u128::from(high)).unwrap_or(u64::MAX)
}

/// What the passes came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Two passes agreed within the bound, both rates: the rates are their means. `passes` were taken, and the two differ by `ppm` at the most.
    Agreed { rates: Rates, passes: usize, ppm: u64 },
    /// No two agreed; the rates are those of the pass with the middle counter rate (the lower of two), a defined choice that is said so.
    Disagreed { rates: Rates, valid: usize, passes: usize },
    /// No pass gave a rate.
    Unmeasured,
}

/// The mean of two numbers without overflow.
fn mean(a: u64, b: u64) -> u64 {
    a / 2 + b / 2 + (a & b & 1)
}

/// Decides from the passes, in the order they were taken (`None` for one that gave no rate): the first pair of which both rates agree within
/// `bound_ppm`, else the middle one.
pub fn choose(passes: &[Option<Rates>], bound_ppm: u64) -> Verdict {
    for second in 0..passes.len() {
        for first in 0..second {
            let (Some(a), Some(b)) = (passes[first], passes[second]) else { continue };
            let (counter, apic) = (apart_ppm(a.counter_hz, b.counter_hz), apart_ppm(a.apic_hz, b.apic_hz));
            if counter <= bound_ppm && apic <= bound_ppm {
                let rates = Rates { counter_hz: mean(a.counter_hz, b.counter_hz), apic_hz: mean(a.apic_hz, b.apic_hz) };
                return Verdict::Agreed { rates, passes: passes.len(), ppm: counter.max(apic) };
            }
        }
    }
    let mut valid: [Option<Rates>; 8] = [None; 8];
    let mut count = 0;
    for rates in passes.iter().flatten().take(valid.len()) {
        valid[count] = Some(*rates);
        count += 1;
    }
    if count == 0 {
        return Verdict::Unmeasured;
    }
    // A sort of at most eight, by the counter's rate.
    let valid = &mut valid[..count];
    valid.sort_unstable_by_key(|rates| rates.map(|r| r.counter_hz));
    let middle = valid[(count - 1) / 2].unwrap_or(Rates { counter_hz: 1, apic_hz: 1 });
    Verdict::Disagreed { rates: middle, valid: count, passes: passes.len() }
}
