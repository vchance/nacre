//! The trace a `usb-report` run leaves in the firmware's variables as it goes
//! (`docs/design-usb.md` 10.5): before each stage that could stop the machine,
//! one variable that names it and what became known since the last. A run that
//! ends saves its report and removes them. The next boot that finds them
//! without a report writes them to the stick and runs nothing.
//!
//! A line of the console's asks for a record (`reporttext::Trace`), and the
//! record is stored before [`line`] returns: before the program that printed
//! the line, or the claim that logged it, goes on. The firmware is called with
//! interrupts off and the console's lock held by the caller, so the other
//! cores wait if they print; [`BUSY`] keeps it to one caller. The other users
//! of `varstore` run before the programs or after them.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Relaxed, Release}};

use super::reporttext::{self, RECORD_MOST, RECORDS, TRACE_MOST, Trace};
use super::{timer, varstore};
use crate::arch::Console;
use crate::raw_cell::RawCell;

/// The variables, `NacreTraceA` and on.
const PREFIX: &[u8] = b"NacreTrace";
/// A test's build: the machine stops at the first line that holds this, as if
/// what printed it had frozen; with `panic:` before it, the kernel panics
/// there.
const STOP: Option<&str> = option_env!("NACRE_TEST_USB_STOP");

struct State {
    trace: Trace,
    record: [u8; RECORD_MOST],
    count: usize,
    used: usize,
    /// Nothing more is stored.
    full: bool,
}

static STATE: RawCell<State> =
    RawCell::new(State { trace: Trace::new(), record: [0; RECORD_MOST], count: 0, used: 0, full: false });
static BUSY: AtomicBool = AtomicBool::new(false);
/// The run is on: from the entry point to the report.
static ON: AtomicBool = AtomicBool::new(false);
/// The trace of a stopped run, and the file made of it.
static FOUND: RawCell<[u8; 2 * TRACE_MOST]> = RawCell::new([0; 2 * TRACE_MOST]);

/// Records are stored from here on.
pub fn start() {
    ON.store(true, Relaxed);
}

/// No more are: the programs have ended.
pub fn stop() {
    ON.store(false, Relaxed);
}

/// Every whole line the console writes.
pub fn line(line: &[u8]) {
    let Ok(line) = core::str::from_utf8(line) else {
        return;
    };
    if !ON.load(Relaxed) || BUSY.swap(true, Acquire) {
        return;
    }
    // SAFETY: `BUSY` is held.
    let state = unsafe { &mut *STATE.get() };
    let first = state.count == 0;
    if let Some(length) = state.trace.line(line, super::nvmereport::REV, first, &mut state.record)
        && !state.full
    {
        store(state, length);
    }
    BUSY.store(false, Release);
    // After the record the line may have asked for: the machine stops in what
    // the line announced.
    if let Some(stop) = STOP
        && ON.load(Relaxed)
        && line.contains(panic_wanted(stop).map_or(stop, |(_, at)| at))
    {
        if panic_wanted(stop).is_some() {
            ask_for_the_panic();
            return;
        }
        let _ = writeln!(Console, "\nNACRE TEST: the machine is stopped here");
        super::crash();
        crate::arch::halt();
    }
}

/// The panic a test asks for.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
    /// On core 0, on its ordinary stack.
    Core0,
    /// On another core.
    Other,
    /// On core 0, in the handler of a page fault, on its own stack.
    Fault,
}

/// The kind `stop` asks for, and the line it is asked at.
fn panic_wanted(stop: &'static str) -> Option<(Wanted, &'static str)> {
    [("panic:", Wanted::Core0), ("panic-ap:", Wanted::Other), ("panic-fault:", Wanted::Fault)]
        .into_iter()
        .find_map(|(prefix, wanted)| Some((wanted, stop.strip_prefix(prefix)?)))
}

/// A test's panic is asked for and no core has made it yet.
static ASKED: AtomicBool = AtomicBool::new(false);

/// Has the core the test names panic: this one now, or another when it next
/// wakes, which is given time to.
fn ask_for_the_panic() {
    ASKED.store(true, Release);
    test_panic();
    for core in 0..super::smp::admitted() {
        if core != timer::core_id() {
            timer::interrupt_core(core);
        }
    }
    timer::delay_us(500_000);
}

/// Panics if a test asked for it of this core. Called where a core wakes, too.
pub fn test_panic() {
    let Some((wanted, _)) = STOP.and_then(panic_wanted) else {
        return;
    };
    if (timer::core_id() != 0) != (wanted == Wanted::Other) || !ASKED.swap(false, Acquire) {
        return;
    }
    if wanted == Wanted::Fault {
        // SAFETY: the guard page is never mapped: the read faults, and the
        // kernel panics in the handler.
        unsafe { core::ptr::read_volatile(super::efi::guard_page() as *const u8) };
    }
    panic!("a test's panic");
}

/// Stores the record, if there is room for it; says so if it is not.
fn store(state: &mut State, length: usize) {
    let began = timer::now_ns();
    let room = varstore::space()
        .is_some_and(|(free, _)| reporttext::may_store(free, varstore::SPARE, length, state.used, state.count));
    if !room {
        state.full = true;
        no_more(state);
        let _ = writeln!(Console, "usbr: progress is no longer stored: too little variable storage may be used");
        return;
    }
    if !varstore::put(PREFIX, state.count, &state.record[..length]) {
        state.full = true;
        let _ = writeln!(Console, "usbr: progress is no longer stored: SetVariable failed; the run goes on");
        return;
    }
    state.count += 1;
    state.used += length;
    let ms = (timer::now_ns() - began) / 1_000_000;
    let _ = writeln!(Console, "progress: record {} stored, {length} bytes, {} in all, {ms} ms", state.count, state.used);
}

/// Says in the trace that it ends early, where even that may be stored.
fn no_more(state: &mut State) {
    let note = reporttext::NO_MORE.as_bytes();
    let may = state.count < RECORDS
        && varstore::space().is_some_and(|(free, _)| free >= varstore::SPARE + reporttext::REPORT_ROOM);
    if may && varstore::put(PREFIX, state.count, note) {
        state.count += 1;
    }
}

/// The kernel is panicking and has shown it: the trace keeps what it said.
/// On whichever core panicked (`reporttext::may_store_panic`): every record of
/// a run is stored from whatever core printed the line, and a panic's needs no
/// other. Only on a core's ordinary stack: those of exceptions and traps are
/// too small for a call into the firmware. Not from inside a firmware call, or
/// a record being stored, on any core; nothing here is waited for. The other
/// cores have been sent their NMI and had their short time (`crash`). Should
/// the call not come back, the panic is on the screen already.
pub fn panicked(said: &core::panic::PanicInfo) {
    // The stack first: before it is a kernel's, there is no core number.
    if !ON.swap(false, Relaxed) || !super::smp::on_core_stack() {
        return;
    }
    let at = reporttext::Panicking {
        core_stack: true,
        core: timer::core_id(),
        others_halted: timer::others_halted(),
        in_firmware: varstore::in_firmware(),
    };
    if !reporttext::may_store_panic(at) || BUSY.swap(true, Acquire) {
        return;
    }
    let _ = writeln!(Console, "progress: storing the panic");
    let mut text = [0; 256];
    let mut out = reporttext::Text { bytes: &mut text, length: 0, cut: false };
    let _ = write!(out, "{said}");
    let length = out.length;
    // A cut may split a character.
    let said = match core::str::from_utf8(&text[..length]) {
        Ok(said) => said,
        Err(error) => core::str::from_utf8(&text[..error.valid_up_to()]).unwrap_or(""),
    };
    // SAFETY: `BUSY` is held.
    let state = unsafe { &mut *STATE.get() };
    let length = reporttext::panicked(said, &mut state.record);
    let room = varstore::space()
        .is_some_and(|(free, _)| reporttext::may_store(free, varstore::SPARE, length, state.used, state.count));
    if room && varstore::put(PREFIX, state.count, &state.record[..length]) {
        state.count += 1;
        let _ = writeln!(Console, "progress: the panic is stored");
    }
    BUSY.store(false, Release);
}

/// The run ended and its report could not be saved: one more record says so.
pub fn not_saved() {
    // SAFETY: the programs have ended; one core.
    let state = unsafe { &mut *STATE.get() };
    if let Some(length) = state.trace.not_saved(super::nvmereport::REV, state.count == 0, &mut state.record)
        && !state.full
    {
        store(state, length);
    }
}

/// Removes this run's records.
pub fn forget() {
    // SAFETY: as in `not_saved`.
    let count = unsafe { &*STATE.get() }.count;
    for n in (0..count).rev() {
        varstore::put(PREFIX, n, &[]);
    }
}

/// Removes every record there may be, the last first: what is left if the
/// power goes is still a trace from its start.
pub fn forget_all() {
    for n in (0..RECORDS).rev() {
        varstore::put(PREFIX, n, &[]);
    }
}

/// The file to write for a stopped run, if an earlier boot left a trace.
/// `scratch` holds it.
pub fn left_behind(scratch: &mut [u8]) -> Option<&[u8]> {
    // SAFETY: before the programs; one core, and only here.
    let found = unsafe { &mut *FOUND.get() };
    let mut length = 0;
    for n in 0..RECORDS {
        let Some(record) = varstore::get(PREFIX, Some(n), &mut found[length..]) else {
            break;
        };
        length += record;
    }
    if length == 0 {
        return None;
    }
    let records = core::str::from_utf8(&found[..length]).unwrap_or("stage: (the trace is not text)\n");
    Some(reporttext::stopped(records, scratch))
}
