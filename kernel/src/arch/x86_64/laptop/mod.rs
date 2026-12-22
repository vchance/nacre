//! What only a kernel built to measure a PC has (`bench`,
//! `docs/laptop-measurements.md`): one thread a physical core, the `invlpg`
//! microbenchmark, the report of what was measured, and getting it off a
//! machine with no serial port.
//!
//! **What it writes.** No disk driver is in this build: the only program it
//! runs is `scale`. The report goes into the firmware's variables (its flash,
//! not a disk), and at the next boot, while the firmware still runs the
//! machine, into one file on the volume this kernel was loaded from, and only
//! if that volume is reached over USB (`store`).

mod m4;
mod probe;
mod report;
mod store;

use core::arch::asm;
use core::arch::x86_64::{__cpuid, __cpuid_count};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

use nacre_core::metrics::{CoreMetrics, LOCK_KINDS, Metrics, lock_kind_name};
use nacre_core::scheduler::WORDS;

use super::{acpi, screen, serial, timer};
use crate::raw_cell::RawCell;

pub use probe::{entering_program, left_program};
pub(super) use store::at_boot;

/// The revision measured, as the build script names it.
const REV: &str = match option_env!("NACRE_BENCH_REV") {
    Some(rev) => rev,
    None => "unknown",
};

// The report is a block of words, which is what is saved, so that the next
// boot prints it the same way.
pub const MAGIC: u32 = 0x3152_424e;
pub const LENGTH: usize = 1;
pub const FLAGS: usize = 2;
pub const SIGNATURE: usize = 3;
pub const LOGICAL: usize = 4;
pub const THREADS: usize = 5;
pub const CORES: usize = 6;
pub const TSC_MHZ: usize = 7;
pub const HWP: usize = 8;
pub const RECORDS_MADE: usize = 9;
/// 48 bytes of the processor's name, then 16 of the revision's.
pub const BRAND: usize = 10;
pub const REVISION: usize = 22;
pub const M4: usize = 26;
pub const PROBE: usize = M4 + m4::WORDS;
pub const RECORDS: usize = PROBE + probe::WORDS;
pub const RECORD: usize = 12;
pub const MOST_RECORDS: usize = 256;
pub const SIZE: usize = RECORDS + MOST_RECORDS * RECORD;

pub const HYPERVISOR: u32 = 1;
pub const COMPLETE: u32 = 2;
/// Results dropped because the report was full.
pub const FULL: u32 = 4;

/// Written by core 0 before programs run and after they end, and by `record`
/// and `done`, which a program calls with the world lock held or one at a time
/// (the measuring program's one parent).
static BLOCK: RawCell<[u32; SIZE]> = RawCell::new([0; SIZE]);

/// Totals at the last two marks: shootdowns sent, their wait, then exclusive,
/// paging and shared hold time, APERF and MPERF, and the shootdowns' time
/// spent sending their interrupts.
const TOTALS: usize = 8;
static MARKS: [[AtomicU64; TOTALS]; 2] = [const { [const { AtomicU64::new(0) }; TOTALS] }; 2];
static THREADS_A_CORE: AtomicU32 = AtomicU32::new(1);

/// Gives `f` the block. The borrow ends with `f`; no caller of this calls it
/// again from inside one.
fn with_block<R>(f: impl FnOnce(&mut [u32; SIZE]) -> R) -> R {
    // SAFETY: see `BLOCK`: one writer at a time, and the reference cannot
    // outlive `f`.
    f(unsafe { &mut *BLOCK.get() })
}

/// Bits of an APIC ID that number the threads of one physical core, by CPUID
/// leaf 0xB.
fn smt_shift() -> u32 {
    if __cpuid(0).eax < 0xb {
        return 0;
    }
    let leaf = __cpuid_count(0xb, 0);
    if leaf.ecx >> 8 & 0xff == 1 {
        leaf.eax & 0x1f
    } else {
        0
    }
}

static KEPT: RawCell<[u32; 512]> = RawCell::new([0; 512]);

/// Splits the other processors' APIC IDs `ids` into one for each physical core
/// but `boot`'s, and the rest, which are its siblings.
///
/// Core 0 only, once, while it starts the others.
pub fn one_thread_a_core(ids: &[u32], boot: u32) -> (&'static [u32], &'static [u32]) {
    let shift = smt_shift();
    THREADS_A_CORE.store(1 << shift, Relaxed);
    // SAFETY: called once, by the one core that runs, and only read after.
    let kept = unsafe { &mut *KEPT.get() };
    let ids = &ids[..ids.len().min(kept.len())];
    let mut used = 0;
    for &id in ids {
        let core = id >> shift;
        if core != boot >> shift && !kept[..used].iter().any(|&k| k >> shift == core) {
            kept[used] = id;
            used += 1;
        }
    }
    let mut next = used;
    for &id in ids {
        if !kept[..used].contains(&id) {
            kept[next] = id;
            next += 1;
        }
    }
    let kept: &'static [u32] = &kept[..next];
    kept.split_at(used)
}

fn msr(number: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: only MSRs that CPUID says are there are read.
    unsafe {
        asm!("rdmsr", in("ecx") number, out("eax") low, out("edx") high, options(nomem, nostack))
    };
    u64::from(high) << 32 | u64::from(low)
}

/// Whether APERF and MPERF are there.
fn effective_frequency() -> bool {
    __cpuid(0).eax >= 6 && __cpuid(6).ecx & 1 != 0
}

fn bytes_into(words: &mut [u32], bytes: &[u8]) {
    for (i, &byte) in bytes.iter().take(words.len() * 4).enumerate() {
        words[i / 4] |= u32::from(byte) << (8 * (i % 4));
    }
}

/// Core 0, once, before any program runs: says what the machine is, and runs
/// the microbenchmark.
pub fn before(cores: usize) {
    with_block(|block| describe(block, cores));
}

fn describe(block: &mut [u32; SIZE], cores: usize) {
    block[0] = MAGIC;
    block[FLAGS] = if __cpuid(1).ecx & 1 << 31 != 0 { HYPERVISOR } else { 0 };
    block[SIGNATURE] = __cpuid(1).eax;
    block[LOGICAL] = acpi::processor_count() as u32;
    block[THREADS] = THREADS_A_CORE.load(Relaxed);
    block[CORES] = cores as u32;
    block[TSC_MHZ] = (1_000_000_000 / timer::ns_of_cycles(1_000_000).max(1)) as u32;
    // Hardware-managed frequencies, if the firmware turned them on.
    block[HWP] = u32::from(__cpuid(0).eax >= 6 && __cpuid(6).eax & 1 << 7 != 0 && msr(0x770) & 1 != 0);
    if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
        for n in 0..3 {
            let leaf = __cpuid(0x8000_0002 + n);
            let at = BRAND + n as usize * 4;
            block[at..at + 4].copy_from_slice(&[leaf.eax, leaf.ebx, leaf.ecx, leaf.edx]);
        }
    }
    bytes_into(&mut block[REVISION..M4], REV.as_bytes());
    block[LENGTH] = RECORDS as u32;
    m4::run(&mut block[M4..PROBE]);
    probe::run(&mut block[PROBE..RECORDS]);
}

/// The totals at a mark (`bench::mark`), kept so that `record` can take the
/// difference between the two around a run.
pub fn snapshot(metrics: &Metrics, cores: &CoreMetrics<'_>) {
    let mut totals = [0u64; TOTALS];
    totals[0] = cores.total().shootdowns_sent;
    totals[1] = cores.shootdown_totals().wait_ns;
    for kind in 0..LOCK_KINDS {
        let held = metrics.global_lock_totals(kind).hold_ns;
        totals[2] += held;
        let paging = ["fault", "region_map", "region_unmap", "pager_reply"];
        let name = lock_kind_name(kind).as_bytes();
        if paging.iter().any(|p| {
            p.len() == name.len()
                && p.bytes().zip(name).all(|(a, &b)| a == b || a == b'_' && b == b' ')
        }) {
            totals[3] += held;
        }
        totals[4] += metrics.shared_lock_totals(kind).hold_ns;
    }
    // Of core 0, where the marks are made from: how fast it ran in between.
    if effective_frequency() {
        totals[5] = msr(0xe8);
        totals[6] = msr(0xe7);
    }
    totals[7] = crate::bench::send_ns();
    for (n, total) in totals.into_iter().enumerate() {
        MARKS[0][n].store(MARKS[1][n].load(Relaxed), Relaxed);
        MARKS[1][n].store(total, Relaxed);
    }
}

fn word(value: u64) -> u32 {
    value.min(u32::MAX.into()) as u32
}

/// Keeps what one run measured (`abi::bench::RECORD`).
pub fn record(args: [u64; WORDS]) {
    with_block(|block| append(block, args));
}

fn append(block: &mut [u32; SIZE], args: [u64; WORDS]) {
    let made = block[RECORDS_MADE] as usize;
    if made >= MOST_RECORDS {
        block[FLAGS] |= FULL;
        return;
    }
    let [_, id, rate, p50, p99, _late, worst, _trip] = args;
    let delta = |n: usize| {
        MARKS[1][n]
            .load(Relaxed)
            .wrapping_sub(MARKS[0][n].load(Relaxed))
    };
    let (aperf, mperf) = (delta(5), delta(6));
    let mhz = (u64::from(block[TSC_MHZ]) * aperf).checked_div(mperf).unwrap_or(0);
    let at = RECORDS + made * RECORD;
    block[at..at + RECORD].copy_from_slice(&[
        word(id),
        word(rate),
        word(p50),
        word(p99),
        word(worst),
        word(delta(0)),
        word(delta(1) / 1000),
        word(delta(2) / 1000),
        word(delta(3) / 1000),
        word(delta(4) / 1000),
        word(mhz),
        word(delta(7) / 1000),
    ]);
    block[RECORDS_MADE] = made as u32 + 1;
    block[LENGTH] = (at + RECORD) as u32;
}

/// Every case ran (`abi::bench::DONE`).
pub fn done() {
    with_block(|block| {
        block[FLAGS] |= COMPLETE;
        probe::done(&mut block[PROBE..RECORDS]);
    });
}

/// A figure the measuring program probed (`abi::bench::PROBE`).
pub fn probed(args: [u64; WORDS]) {
    with_block(|block| probe::given(&mut block[PROBE..RECORDS], args[1] as usize, args[2]));
}

/// Once every program has ended and every other core has halted: saves the
/// report in the firmware's variables, shows it until the person asks for a
/// restart, and restarts.
pub fn finish() {
    with_block(|block| report_and_restart(block));
}

fn report_and_restart(block: &mut [u32; SIZE]) {
    let length = (block[LENGTH] as usize).min(SIZE);
    let report = &block[..length];
    let saved = store::save(report);
    // The whole report once on the serial port, for a machine that has one.
    let mut all = report::Lines::new(true);
    report::write(&mut all, report);
    for line in all.lines() {
        line.iter().for_each(|&b| serial::put(b));
        serial::put(b'\n');
    }
    pages(report, saved);
    store::restart()
}

/// A key pressed on a PS/2 keyboard since the last look: its scan code.
fn key() -> Option<u8> {
    let (status, data): (u8, u8);
    // SAFETY: the keyboard controller's status and data ports; no program runs
    // that drives it.
    unsafe {
        asm!("in al, 0x64", out("al") status, options(nomem, nostack));
        // All ones: no controller.
        if status == 0xff || status & 1 == 0 {
            return None;
        }
        asm!("in al, 0x60", out("al") data, options(nomem, nostack));
    }
    // Not the mouse's, and a press, not a release or a prefix.
    (status & 0x20 == 0 && data < 0x80).then_some(data)
}

const ENTER: u8 = 0x1c;
/// How long a page stays while no key has been pressed.
const PAGE_NS: u64 = 20_000_000_000;

/// Shows the report a screenful at a time, in turn, until a key is pressed;
/// then as keys ask. Returns when Enter is pressed.
fn pages(report: &[u32], saved: Result<(), &'static str>) {
    let mut lines = report::Lines::new(false);
    report::write(&mut lines, report);
    let (_, rows) = screen::cells();
    let each = rows.saturating_sub(5).max(10);
    let count = lines.lines().count().div_ceil(each).max(1);
    let say = |text: &str| {
        text.bytes().for_each(|b| {
            screen::put(b);
            serial::put(b);
        });
    };
    while key().is_some() {}
    let (mut page, mut turning) = (0, true);
    loop {
        screen::clear();
        for line in lines.lines().skip(page * each).take(each) {
            line.iter().for_each(|&b| screen::put(b));
            screen::put(b'\n');
        }
        let mut number = [0u8; 2];
        number[0] = b'0' + (page as u8 + 1) % 10;
        number[1] = b'0' + (count as u8) % 10;
        say("\npage ");
        say(core::str::from_utf8(&number[..1]).unwrap_or("?"));
        say(" of ");
        say(core::str::from_utf8(&number[1..]).unwrap_or("?"));
        match saved {
            Ok(()) => say(
                "  SAVED in firmware memory. ENTER restarts: then boot this stick again,\n\
                 and it writes the file. Space: next page.\n",
            ),
            Err(why) => {
                say("  NOT SAVED (");
                say(why);
                say("): photograph every page.\nSpace: next page. ENTER restarts.\n");
            }
        }
        let from = timer::now_ns();
        loop {
            match key() {
                Some(ENTER) => return,
                Some(_) => {
                    turning = false;
                    break;
                }
                None if turning && timer::now_ns() - from > PAGE_NS => break,
                None => core::hint::spin_loop(),
            }
        }
        page = (page + 1) % count;
    }
}
