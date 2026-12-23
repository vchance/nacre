//! What the file service on a partition spends on the disk, counted where it
//! calls the disk and printed when a session closes (`docs/storage-bench.md`).
//!
//! Times are the monotonic clock's, in nanoseconds, printed in microseconds.
//! The service is one thread; the counters are atomics only so that they can
//! be statics.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use nacre_files::bench::spread;

use crate::println;

/// Durable requests whose times are kept between two reports.
const KEPT: usize = 256;

struct Kind {
    requests: AtomicU64,
    blocks: AtomicU64,
    nanoseconds: AtomicU64,
}

impl Kind {
    const fn new() -> Self {
        Self { requests: AtomicU64::new(0), blocks: AtomicU64::new(0), nanoseconds: AtomicU64::new(0) }
    }

    fn add(&self, blocks: u64, nanoseconds: u64) {
        self.requests.fetch_add(1, Relaxed);
        self.blocks.fetch_add(blocks, Relaxed);
        self.nanoseconds.fetch_add(nanoseconds, Relaxed);
    }

    /// The counts, which are then zero.
    fn take(&self) -> [u64; 3] {
        [self.requests.swap(0, Relaxed), self.blocks.swap(0, Relaxed), self.nanoseconds.swap(0, Relaxed)]
    }
}

static READS: Kind = Kind::new();
static WRITES: Kind = Kind::new();
static FLUSHES: Kind = Kind::new();
static DURABLE: [AtomicU64; KEPT] = [const { AtomicU64::new(0) }; KEPT];
static DURABLE_COUNT: AtomicU64 = AtomicU64::new(0);
/// When the first write of this start was asked for; 0 before there is one.
static FIRST_WRITE: AtomicU64 = AtomicU64::new(0);

/// One call to the disk: `label` is `nacre_blk::op`, `blocks` the request's
/// count in the device's blocks, `started` when it was made.
pub fn disk(label: u32, blocks: u64, started: u64, ended: u64) {
    let nanoseconds = ended.saturating_sub(started);
    match label {
        nacre_blk::op::READ | nacre_blk::op::READV => READS.add(blocks, nanoseconds),
        nacre_blk::op::WRITE | nacre_blk::op::WRITEV => {
            let _ = FIRST_WRITE.compare_exchange(0, started.max(1), Relaxed, Relaxed);
            WRITES.add(blocks, nanoseconds);
        }
        nacre_blk::op::FLUSH => FLUSHES.add(0, nanoseconds),
        _ => {}
    }
}

/// One request that makes a checkpoint, from the engine's start of it to its
/// end: not the wait the service puts before it (`Service::delay`).
pub fn durable(nanoseconds: u64) {
    let n = DURABLE_COUNT.fetch_add(1, Relaxed) as usize;
    if n < KEPT {
        DURABLE[n].store(nanoseconds, Relaxed);
    }
}

/// The pool is open: `began` is when the open was started.
pub fn opened(began: u64, ended: u64, formatted: bool) {
    let total = ended.saturating_sub(began) / 1000;
    let first = FIRST_WRITE.load(Relaxed);
    if formatted && first != 0 {
        println!(
            "files: timing: open: formatted a blank partition in {total} us (probe and may_format {} us, format {} us)",
            first.saturating_sub(began) / 1000,
            ended.saturating_sub(first) / 1000
        );
    } else {
        println!("files: timing: open: opened an existing pool in {total} us (no format)");
    }
    // What the open did to the disk is not part of any session's.
    let _ = (READS.take(), WRITES.take(), FLUSHES.take());
}

/// Prints what the disk was asked since the last report, and starts again.
pub fn report() {
    let [reads, read_blocks, read_ns] = READS.take();
    let [writes, write_blocks, write_ns] = WRITES.take();
    let [flushes, _, flush_ns] = FLUSHES.take();
    let count = (DURABLE_COUNT.swap(0, Relaxed) as usize).min(KEPT);
    let mut times = [0u64; KEPT];
    for (time, kept) in times.iter_mut().zip(&DURABLE[..count]) {
        *time = kept.load(Relaxed);
    }
    if reads + writes + flushes + count as u64 == 0 {
        return;
    }
    println!(
        "files: timing: window: reads {reads} ({read_blocks} blocks, {} us), writes {writes} ({write_blocks} blocks, {} us), flushes {flushes} ({} us)",
        read_ns / 1000,
        write_ns / 1000,
        flush_ns / 1000
    );
    if let Some(s) = spread(&mut times[..count]) {
        println!(
            "files: timing: durable requests {}: median {} us, p90 {} us, max {} us (the service's own time, not the wait before it)",
            s.count,
            s.median / 1000,
            s.p90 / 1000,
            s.max / 1000
        );
    }
}
