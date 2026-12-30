//! What the heap takes for the file service when programs fill their
//! transactions with one kind of thing after another and end them: the
//! allocations the service makes, run through the heap's own books
//! (`rt/src/blocks.rs`), in host memory. A freed small block serves only its
//! own size from then on, so each kind leaves its blocks behind, and the count
//! of what transactions hold does not see that.
//!
//! **This is an open hole.** The plans below take more than the service's
//! heap can have, and an allocation that fails ends the service
//! (`docs/filesystem-service.md`, section 8). The numbers here keep it in
//! sight; they are no promise that the service stays within its budget.
//! A binary of its own, for its allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use nacre_files::proto::{self, BUFFER, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{FormatOptions, Fs, MemDevice, Retention, Rights, Stamp, WallClock};
use nacre_heap::Blocks;

static ON: AtomicBool = AtomicBool::new(false);
/// Each allocation and release: where, how long, and the alignment, which is
/// zero for a release.
static TRACE: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());
thread_local!(static IN: Cell<bool> = const { Cell::new(false) });

struct Tracer;

fn note(ptr: usize, size: usize, align: usize) {
    // The trace's own growth is not noted.
    if ON.load(SeqCst) && !IN.with(|i| i.replace(true)) {
        TRACE.lock().unwrap().push((ptr, size, align));
        IN.with(|i| i.set(false));
    }
}

// SAFETY: the system's allocator, and a note of what it was asked.
unsafe impl GlobalAlloc for Tracer {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's.
        let p = unsafe { System.alloc(layout) };
        note(p as usize, layout.size(), layout.align());
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        note(p as usize, layout.size(), 0);
        // SAFETY: the caller's.
        unsafe { System.dealloc(p, layout) }
    }
}

#[global_allocator]
static TRACER: Tracer = Tracer;

/// The bytes of heap the traced allocations take in all.
fn taken(trace: &[(usize, usize, usize)]) -> usize {
    let room = 256 << 20;
    let memory = Layout::from_size_align(room, 4096).unwrap();
    // SAFETY: the size is not zero.
    let base = unsafe { System.alloc(memory) } as usize;
    assert_ne!(base, 0);
    let mut blocks = Blocks::new(base);
    let mut live = HashMap::new();
    for &(ptr, size, align) in trace {
        if align != 0 {
            let layout = Layout::from_size_align(size, align).unwrap();
            let at = blocks.allocate(layout, &mut |blocks, bytes| {
                let bytes = bytes.next_multiple_of(4096);
                // SAFETY: inside the block taken above.
                unsafe { blocks.mapped(bytes) };
                blocks.end() <= base + room
            });
            assert!(!at.is_null());
            live.insert(ptr, (at as usize, layout));
        } else if let Some((at, layout)) = live.remove(&ptr) {
            // SAFETY: allocated above with this layout, freed once.
            unsafe { blocks.free(at as *mut u8, layout) };
        }
    }
    let taken = blocks.used_to() - base;
    // SAFETY: allocated above with this layout.
    unsafe { System.dealloc(base as *mut u8, memory) };
    taken
}

/// What a transaction is filled with, one request's worth at a time.
#[derive(Clone, Copy)]
enum Fill {
    /// Lists that start after names of this length, which need no right but
    /// to list.
    Listed(usize),
    /// New files with this many bytes in them.
    Written(usize),
}

/// Fills a transaction of `slot` with up to `most` of `fill`: the transaction,
/// and how many it took before one was refused.
fn filled(rig: &mut Rig, slot: usize, fill: Fill, most: usize) -> (u64, usize) {
    let txn = rig.call(slot, op::BEGIN, [0; 4], &[]).expect("begin")[0];
    for n in 0..most {
        let fits = match fill {
            Fill::Listed(len) => {
                let after = format!("{n:0len$}");
                rig.call(slot, op::LIST, [ROOT_HANDLE, txn, len as u64, 0], after.as_bytes()).is_some()
            }
            Fill::Written(bytes) => {
                let name = format!("{n}");
                let made = rig.call(slot, op::CREATE, [ROOT_HANDLE, txn, name.len() as u64, kind::FILE], name.as_bytes());
                made.is_some_and(|file| {
                    let written = rig.call(slot, op::WRITE, [file[0], txn, 0, bytes as u64], &vec![7; bytes]).is_some();
                    // A refusal ends the transaction, not the handle.
                    rig.call(slot, op::RELEASE, [file[0], 0, 0, 0], &[]).expect("release");
                    written
                })
            }
        };
        if !fits {
            return (txn, n);
        }
    }
    (txn, most)
}

struct Rig {
    service: Service<MemDevice>,
    buffer: Vec<u8>,
    now: u64,
}

impl Rig {
    /// The answer's words, or `None` for a request that was refused.
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> Option<[u64; 4]> {
        self.now += 1000;
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = Clock {
            monotonic: self.now,
            wall: WallClock::Unconfirmed,
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: None },
        };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status == status::OK).then_some(reply.words)
    }
}

/// The bytes of heap taken when `sessions` sessions with `rights` hold two
/// full transactions each of one fill, end them, and go on to the next.
fn plan(sessions: usize, rights: Rights, fills: &[Fill]) -> usize {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(4096), options).unwrap();
    ON.store(true, SeqCst);
    let config = Config { txn_age: u64::MAX, txn_kept: u64::MAX, idle: u64::MAX, ..Config::F3 };
    let mut rig = Rig { service: Service::new(fs, config), buffer: vec![0; BUFFER], now: 1 };
    let slots: Vec<usize> = (0..sessions)
        .map(|_| rig.service.open(0x1_0000 | u64::from(rights.0), proto::VERSION, 1).unwrap().slot)
        .collect();
    for &fill in fills.iter().chain(fills) {
        let mut open = Vec::new();
        for &slot in &slots {
            for _ in 0..2 {
                // How many one takes, then as many again in another: none,
                // where others hold all that is shared.
                let (probe, fit) = filled(&mut rig, slot, fill, 100_000);
                // Not every refusal ends the transaction.
                rig.call(slot, op::ABORT, [probe, 0, 0, 0], &[]);
                open.push((slot, filled(&mut rig, slot, fill, fit).0));
            }
        }
        for (slot, txn) in open {
            rig.call(slot, op::ABORT, [txn, 0, 0, 0], &[]);
        }
    }
    drop(rig);
    ON.store(false, SeqCst);
    taken(&std::mem::take(&mut *TRACE.lock().unwrap()))
}

#[test]
fn transactions_that_end_leave_their_blocks_behind() {
    use Fill::{Listed, Written};
    let listed = [Listed(5), Listed(20), Listed(50), Listed(110), Listed(240)];
    let longer = [listed.as_slice(), &[Listed(255)]].concat();
    let written = [longer.as_slice(), &[Written(500), Written(1000), Written(2000), Written(60_000)]].concat();
    let all = Rights(Rights::LIST.0 | Rights::LOOKUP.0 | Rights::CREATE.0 | Rights::WRITE.0);
    // What each takes, in MiB, and no more than which it must stay below:
    // a change that helps lowers these. The service's budget is 24 MiB, its
    // other memory included.
    for (what, sessions, rights, fills, limit) in [
        ("seven list, five lengths", 7, Rights::LIST, listed.as_slice(), 18), // 17.2
        ("seven list, 255 too", 7, Rights::LIST, &longer, 24),                // 22.8
        ("seven write", 7, all, &written, 37),                               // 36.2
        ("one writes", 1, all, &written, 20),                                // 18.8
    ] {
        let taken = plan(sessions, rights, fills);
        println!("{what}: {:.1} MiB", taken as f64 / f64::from(1 << 20));
        assert!(taken < limit << 20, "{what}: {taken} bytes of heap");
    }
}
