//! What a number of the input does, in one place, and which of it a run has
//! done. Once the numbers were divided among several `if`s and a `match` behind
//! them, and eleven calls and the faults could not happen for months without a
//! word. So here one function answers for every number (`of`), `check` fails if
//! a call of the ABI is in none of its answers, and `Reached` says in the log
//! what was done: `scripts/fuzz-floor.py` fails a nightly run that left out any.

use nacre_core::scheduler::{call, status};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    /// A process makes this call.
    Call(u64),
    /// A process makes a call that does not exist.
    NoCall(u64),
    /// A process faults.
    Fault,
    /// `Driver::meet`.
    Meet,
    /// `Driver::chain`.
    Chain,
    /// A device asks for memory.
    Access,
    /// A device interrupts.
    Interrupt,
}

/// The ABI's highest call number.
pub const LAST: u64 = call::TIME_SET_FROM;

/// The calls that came after the first 45. A new call of the ABI goes in here
/// or in `of`, and is `LAST`: `scripts/fuzz-floor.py --whole` fails its pull
/// request until then.
const LATER: [u64; 19] = [
    call::PCI_INFO,
    call::PCI_CLAIM,
    call::DMA_CREATE,
    call::DMA_ATTACH,
    call::DMA_MAP,
    call::DMA_UNMAP,
    call::DMA_INFO,
    call::DMA_PHYSICAL,
    call::RANGE_CREATE,
    call::RANGE_DERIVE,
    call::RANGE_INFO,
    call::MESSAGE,
    call::REGION_CREATE,
    call::REGION_ATTACH,
    call::REGION_MAP,
    call::REGION_UNMAP,
    call::PRINT,
    call::LIMITS,
    call::TIME_SET_FROM,
];

/// What `number` does.
pub fn of(number: u8) -> Action {
    let n = u64::from(number);
    match number {
        // The first 39 calls, the retired ones among them.
        0..=155 | 194..=200 => Action::Call(n % 39),
        156..=193 => Action::Call(LATER[(n as usize - 156) % LATER.len()]),
        // `ENTROPY_READ` to `TIME_SET`, and the two on a context's budget.
        201..=220 => Action::Call(39 + (n - 201) % 4),
        221..=228 => Action::Call(43 + (n - 221) % 2),
        229..=232 => Action::Call(call::RECOVER),
        233..=234 => Action::Call(call::REPLY_INFO),
        235..=236 => Action::Chain,
        237..=238 => Action::NoCall(1000 + n),
        239 => Action::NoCall(u64::MAX),
        240..=242 => Action::Access,
        243 => Action::Fault,
        244..=245 => Action::Call(call::DOMAIN_NOTIFY),
        246 => Action::Call(call::CONSOLE_WRITE),
        247..=249 => Action::Meet,
        250..=255 => Action::Interrupt,
    }
}

/// A call another core makes meanwhile, chosen by `seed`.
pub fn other_call(seed: u64) -> u64 {
    match seed % (39 + LATER.len() as u64) {
        n @ 0..39 => n,
        n => LATER[n as usize - 39],
    }
}

/// The action a process does that makes call `number`.
pub fn made(number: u64) -> Action {
    if number <= LAST { Action::Call(number) } else { Action::NoCall(number) }
}

/// The numbers made that are no call.
pub fn no_calls() -> impl Iterator<Item = u64> {
    all().into_iter().filter_map(|action| match action {
        Action::NoCall(number) => Some(number),
        _ => None,
    })
}

/// The calls of the ABI: 45 to 47 are none, and the retired ones are refused.
fn calls() -> impl Iterator<Item = u64> {
    (0..=LAST).filter(|n| !(45..=47).contains(n) && !call::RETIRED.contains(n))
}

/// Everything there is to do.
fn all() -> BTreeSet<Action> {
    (0..=255).map(of).collect()
}

/// Panics if a call of the ABI is the action of no number.
pub fn check() {
    let all = all();
    for number in calls() {
        assert!(all.contains(&Action::Call(number)), "call {number} is never made");
    }
}

/// What the runs of this process have done so far.
#[derive(Default)]
pub struct Reached {
    /// Each action done, and whether it ever succeeded.
    done: BTreeMap<Action, bool>,
}

impl Reached {
    /// `action` was done and answered `answer`, or nothing yet: the caller
    /// waits, has gone, or has more steps to take. That is no success: the
    /// answer is noted when it comes. Says what is left whenever that changes,
    /// so that the last such line of a log is how it ended.
    pub fn note(&mut self, action: Action, answer: Option<u64>) {
        let well = answer == Some(status::OK);
        let before = self.done.get(&action).copied();
        if before == Some(true) || before == Some(well) {
            return;
        }
        self.done.insert(action, well);
        let all = all();
        let names = |left: Vec<&Action>| match left.as_slice() {
            [] => String::from("none"),
            left => left.iter().map(|action| format!("{action:?}")).collect::<Vec<_>>().join(" "),
        };
        let never = all.iter().filter(|action| !self.done.contains_key(action)).collect();
        // What the kernel has to refuse, and what the fake machine has not.
        let may_fail = |action: &Action| match action {
            Action::NoCall(_) => true,
            Action::Call(number) => call::RETIRED.contains(number) || *number == call::MESSAGE,
            _ => false,
        };
        let failed = self.done.iter().filter(|(action, well)| !**well && !may_fail(action));
        eprintln!(
            "actions: {} of {} done; never done: {}; never with success: {}",
            self.done.len(),
            all.len(),
            names(never),
            names(failed.map(|(action, _)| action).collect())
        );
    }
}
