//! M4 of `docs/design-shootdown.md`: n `invlpg` against a CR3 reload that
//! flushes, each followed by a pass over W pages, timed in cycles of the time
//! stamp counter. Interrupts are off and no program runs.
//!
//! The pages are mapped in tables of this module's own, 4 KiB each, supervisor
//! and not global, on distinct frames, one line read in each at a different
//! offset so that the lines do not fight for one cache set. The pass is the
//! kernel's rather than a program's: the misses and walks it pays are the same.

use core::arch::asm;
use core::fmt::Write;

use crate::arch::paging;
use crate::arch::DIRECT;
use crate::frames;
use crate::machine::Hw;
use crate::raw_cell::RawCell;

use super::report::Lines;

const W: [usize; 3] = [16, 256, 1024];
const N: [usize; 10] = [1, 2, 4, 8, 16, 24, 32, 33, 48, 64];
/// For each W: the warm pass, the reload, the pass after it, then for each n
/// the invalidations and the pass after them.
const EACH: usize = 3 + 2 * N.len();
/// The above, and the cost of an empty timing.
pub const WORDS: usize = W.len() * EACH + 1;
const REPEATS: usize = 201;
const PAGES: usize = 1024;
/// Where the pages are mapped: the second 512 GiB of the lower half.
const BASE: usize = 1 << 39;
const PRESENT_WRITABLE: u64 = 0b11;
const NO_EXECUTE: u64 = 1 << 63;

#[repr(C, align(4096))]
struct Table([u64; 512]);

/// The root, the two levels below it, and two tables of pages.
static TABLES: RawCell<[Table; 5]> = RawCell::new([const { Table([0; 512]) }; 5]);
static FRAMES: RawCell<[Option<nacre_core::frames::Frame>; PAGES]> = RawCell::new([const { None }; PAGES]);
static SAMPLES: RawCell<[[u64; REPEATS]; 2]> = RawCell::new([[0; REPEATS]; 2]);

fn cycles() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: reads the time stamp counter, after and before what surrounds it.
    unsafe {
        asm!("lfence", "rdtsc", "lfence", out("eax") low, out("edx") high, options(nostack))
    };
    u64::from(high) << 32 | u64::from(low)
}

fn page(n: usize) -> usize {
    BASE + n * 4096 + (n % 64) * 64
}

/// Reads one word of each of the first `count` pages.
fn pass(count: usize) {
    for n in 0..count {
        // SAFETY: the page is mapped readable while this module's tables are
        // loaded, which is when this runs.
        unsafe { (page(n) as *const u64).read_volatile() };
    }
}

fn median(samples: &mut [u64]) -> u32 {
    samples.sort_unstable();
    samples[samples.len() / 2].min(u32::MAX.into()) as u32
}

/// The medians of the time `op` takes and of the pass over `w` pages after it.
fn time(w: usize, op: impl Fn()) -> (u32, u32) {
    // SAFETY: core 0 alone, before programs run.
    let samples = unsafe { &mut *SAMPLES.get() };
    let (ops, passes) = samples.split_at_mut(1);
    for (a, b) in ops[0].iter_mut().zip(passes[0].iter_mut()) {
        pass(w);
        pass(w);
        let from = cycles();
        op();
        let between = cycles();
        pass(w);
        let to = cycles();
        (*a, *b) = (between - from, to - between);
    }
    (median(&mut ops[0]), median(&mut passes[0]))
}

fn load(root: usize) {
    // SAFETY: the caller's root maps the kernel as the one before it did.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack)) };
}

pub fn run(out: &mut [u32]) {
    // SAFETY: core 0 alone, before programs run; the statics are this
    // function's.
    let (tables, kept) = unsafe { (&mut *TABLES.get(), &mut *FRAMES.get()) };
    let physical = |table: &Table| table as *const Table as usize - DIRECT;
    let at: [usize; 5] = core::array::from_fn(|n| physical(&tables[n]));
    // SAFETY: the kernel's root, a page the linear layout maps.
    let kernel = unsafe { &*((DIRECT + paging::kernel_root()) as *const [u64; 512]) };
    tables[0].0[256..].copy_from_slice(&kernel[256..]);
    tables[0].0[1] = at[1] as u64 | PRESENT_WRITABLE;
    tables[1].0[0] = at[2] as u64 | PRESENT_WRITABLE;
    tables[2].0[0] = at[3] as u64 | PRESENT_WRITABLE;
    tables[2].0[1] = at[4] as u64 | PRESENT_WRITABLE;
    for (n, slot) in kept.iter_mut().enumerate() {
        let frame = frames::ALLOCATOR.allocate::<Hw>().expect("out of memory for M4");
        tables[3 + n / 512].0[n % 512] = frame.address() as u64 | PRESENT_WRITABLE | NO_EXECUTE;
        *slot = Some(frame);
    }
    let old: usize;
    // SAFETY: reading CR3.
    unsafe { asm!("mov {}, cr3", out(reg) old, options(nomem, nostack)) };
    let root = at[0];
    load(root);
    // Frames hold whatever was last in them; only their lines are read.
    out[WORDS - 1] = time(16, || {}).0;
    for (i, &w) in W.iter().enumerate() {
        let to = &mut out[i * EACH..(i + 1) * EACH];
        to[0] = time(w, || {}).1;
        let (op, after) = time(w, || load(root));
        (to[1], to[2]) = (op, after);
        for (j, &n) in N.iter().enumerate() {
            let (op, after) = time(w, || {
                for k in 0..n {
                    // SAFETY: invalidating a translation is always sound.
                    unsafe { asm!("invlpg [{}]", in(reg) page(k), options(nostack)) };
                }
            });
            (to[3 + 2 * j], to[4 + 2 * j]) = (op, after);
        }
    }
    load(old);
    // Their only mapping was in tables no longer loaded.
    kept.iter_mut()
        .filter_map(Option::take)
        .for_each(|frame| frames::ALLOCATOR.free(frame));
}

pub fn write(out: &mut Lines, words: &[u32]) {
    let _ = writeln!(
        out,
        "\nM4: cycles of the TSC, median of {REPEATS}; an empty timing {}",
        words[WORDS - 1]
    );
    let _ = writeln!(out, "op + pass over W pages = total, for W = 16, 256, 1024");
    let _ = write!(out, "{:<10}", "flush");
    for w in W {
        let _ = write!(out, " {:>24}", w);
    }
    let _ = writeln!(out);
    let _ = write!(out, "{:<10}", "none");
    for i in 0..W.len() {
        let _ = write!(out, " {:>24}", words[i * EACH]);
    }
    let _ = writeln!(out);
    let row = |out: &mut Lines, label: u32, at: usize| {
        if label == 0 {
            let _ = write!(out, "{:<10}", "CR3 reload");
        } else {
            let _ = write!(out, "invlpg {label:<3}");
        }
        for i in 0..W.len() {
            let (op, pass) = (words[i * EACH + at], words[i * EACH + at + 1]);
            let _ = write!(out, " {op:>7} + {pass:>6} = {:>6}", u64::from(op) + u64::from(pass));
        }
        let _ = writeln!(out);
    };
    row(out, 0, 1);
    for (j, &n) in N.iter().enumerate() {
        row(out, n as u32, 3 + 2 * j);
    }
    let _ = write!(out, "least n costing as much as a reload:");
    for (i, w) in W.iter().enumerate() {
        let each = &words[i * EACH..(i + 1) * EACH];
        let reload = u64::from(each[1]) + u64::from(each[2]);
        let found = N
            .iter()
            .enumerate()
            .find(|&(j, _)| u64::from(each[3 + 2 * j]) + u64::from(each[4 + 2 * j]) >= reload);
        match found {
            Some((_, n)) => {
                let _ = write!(out, " W={w}: {n};");
            }
            None => {
                let _ = write!(out, " W={w}: over 64;");
            }
        }
    }
    let _ = writeln!(out);
}
