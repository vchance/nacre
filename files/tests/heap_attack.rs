//! What the heap maps for the file service when programs fill their
//! transactions with names of one length after another: the allocations the
//! service makes, run through the heap's own books (`heap/`). A small block
//! serves only its own size from then on, so each length leaves its blocks
//! behind; the count of what transactions hold does not see that. A binary of
//! its own, for its allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use nacre_files::proto::{self, BUFFER, ROOT_HANDLE, op, status};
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

#[test]
fn transactions_of_every_length_of_name_leave_the_heap_within_the_budget() {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(4096), options).unwrap();
    ON.store(true, SeqCst);
    let mut s = Service::new(fs, Config { txn_age: u64::MAX, txn_kept: u64::MAX, idle: u64::MAX, ..Config::F3 });
    let mut buf = vec![0u8; BUFFER];
    let mut now = 1u64;
    let mut call = |s: &mut Service<MemDevice>, slot: usize, label, w: [u64; 4], input: &[u8]| {
        now += 1000;
        buf[..input.len()].copy_from_slice(input);
        let clock = Clock { monotonic: now, wall: WallClock::Unconfirmed, stamp: Stamp { boot: [7; 16], monotonic: now, wall: None } };
        let r = s.request(slot, label, w, &mut buf, &clock);
        (r.status, r.words)
    };
    let slots: Vec<usize> = (0..7).map(|_| s.open(0x1_0000 | u64::from(Rights::LIST.0), proto::VERSION, 1).unwrap().slot).collect();
    // Seven sessions that may only list, two transactions each, and
    // lengths of name by turns, twice over.
    for len in [5usize, 20, 50, 110, 240, 5, 20, 50, 110, 240] {
        let name = |n: usize| format!("{n:0len$}");
        let mut open = Vec::new();
        for &slot in &slots {
            for _ in 0..2 {
                // How many this transaction takes, then nearly as many again.
                let mut fill = |s: &mut Service<MemDevice>, most: usize| {
                    let (st, w) = call(s, slot, op::BEGIN, [0; 4], &[]);
                    assert_eq!(st, status::OK);
                    for n in 0..most {
                        let after = name(n);
                        if call(s, slot, op::LIST, [ROOT_HANDLE, w[0], len as u64, 0], after.as_bytes()).0 != status::OK {
                            return (w[0], n);
                        }
                    }
                    (w[0], most)
                };
                let (_, fit) = fill(&mut s, 100_000);
                let (txn, _) = fill(&mut s, fit);
                open.push((slot, txn));
            }
        }
        for (slot, txn) in open {
            call(&mut s, slot, op::ABORT, [txn, 0, 0, 0], &[]);
        }
    }
    ON.store(false, SeqCst);
    let trace = std::mem::take(&mut *TRACE.lock().unwrap());
    let taken = taken(&trace);
    // 17.2 MiB; 21.2 when each block was aligned as it was taken. The
    // service's budget is 24 MiB, its other memory included.
    assert!(taken < 18 << 20, "{taken} bytes of heap");
}
