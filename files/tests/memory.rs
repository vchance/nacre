//! All that the file service holds at once, each part filled as far as a
//! client can fill it, on the programs' own heap (`heap/`) given no
//! more than the service has of its 32 MiB. An allocation that fails ends
//! this test, as it ends the service.
//!
//! No test harness: the heap is the whole process's.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};

use nacre_files::service::{Clock, Config, Service};
use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, TXNS, kind, op, status};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_heap::{Blocks, PAGE};
use nacre_files::service::MAPPED_BYTES;
use nacre_fs::{CACHE_BYTES, CHANGED_LIMIT, DIRTY_LIMIT, LOG_BYTES, STREAM_BYTES_MOST, FormatOptions, Fs, Retention, Rights, Stamp, WallClock};

/// The budget the root task gives the service.
fn budget_pages() -> usize {
    let root = include_str!("../../user/src/bin/root.rs");
    let line = root.lines().find_map(|l| l.strip_prefix("const FILES_PAGES: usize = ")).expect("FILES_PAGES");
    line.trim_end_matches(';').parse().expect("a number")
}

/// What of it is not heap: the image, the stack, the sessions' buffers and the
/// disk's, and the page tables. In a boot it was 600 pages at the opening of a
/// pool on a partition: 8192 less the 4520 left and the 3072 of the reserve.
const NOT_HEAP_PAGES: usize = 640;
/// What the program takes at its start (`HEAP_BYTES`).
const RESERVED: usize = 12 << 20;
/// Addresses for the heap, taken from the host at once.
const ROOM: usize = 1 << 30;

/// The books of a program's heap (`heap/`), grown as `rt/src/heap.rs` grows
/// it, within as many pages as the budget would pay for.
struct State {
    blocks: Blocks,
    growth: usize,
    used: usize,
    /// Bytes mapped.
    mapped: usize,
}

struct Heap {
    locked: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: `locked` gives one caller at a time the state.
unsafe impl Sync for Heap {}

#[global_allocator]
static HEAP: Heap =
    Heap { locked: AtomicBool::new(false), state: UnsafeCell::new(State { blocks: Blocks::new(0), growth: 16, used: 0, mapped: 0 }) };
static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Bytes allocated and not freed, as the heap rounds them.
static LIVE: AtomicUsize = AtomicUsize::new(0);

fn rounded(layout: Layout) -> usize {
    let size = layout.size().max(layout.align()).max(16);
    if size <= 2048 { size.next_power_of_two() } else { size.next_multiple_of(PAGE) }
}

/// Memory beside the heap, from the host.
fn outside(bytes: usize) -> usize {
    // SAFETY: the size is not zero.
    let at = unsafe { System.alloc(Layout::from_size_align(bytes, PAGE).unwrap()) } as usize;
    assert_ne!(at, 0, "the host has no memory");
    at
}

fn grow(growth: &mut usize, used: &mut usize, mapped: &mut usize, blocks: &mut Blocks, bytes: usize) -> bool {
    let needed = bytes.div_ceil(PAGE);
    let fits = |pages: usize| pages.saturating_add(pages.div_ceil(512)) <= LIMIT.load(Relaxed).saturating_sub(*used);
    let mut pages = (*growth).max(needed);
    if !fits(pages) {
        pages = needed;
    }
    if !fits(pages) {
        return false;
    }
    *used += pages + pages.div_ceil(512);
    // SAFETY: the next part of the room taken for the heap.
    unsafe { blocks.mapped(pages * PAGE) };
    *mapped += pages * PAGE;
    *growth = growth.saturating_mul(2);
    true
}

impl Heap {
    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        while self.locked.compare_exchange_weak(false, true, Acquire, Relaxed).is_err() {
            std::hint::spin_loop();
        }
        // SAFETY: the lock is held.
        let state = unsafe { &mut *self.state.get() };
        if state.blocks.end() == 0 {
            state.blocks = Blocks::new(outside(ROOM));
        }
        let out = f(state);
        self.locked.store(false, Release);
        out
    }
}

// SAFETY: `Blocks` gives mapped, aligned blocks, each once until freed.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(rounded(layout), Relaxed);
        self.with(|State { blocks, growth, used, mapped }| {
            blocks.allocate(layout, &mut |blocks, bytes| grow(growth, used, mapped, blocks, bytes))
        })
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        LIVE.fetch_sub(rounded(layout), Relaxed);
        // SAFETY: the caller's.
        self.with(|state| unsafe { state.blocks.free(block, layout) });
    }
}

fn used() -> usize {
    HEAP.with(|state| state.used)
}

/// A drive outside the heap.
#[derive(Clone, Copy)]
struct Drive(usize, u64);

impl Drive {
    fn at(&self, block: u64, bytes: usize) -> &'static mut [u8] {
        assert!(block * BLOCK as u64 + bytes as u64 <= self.1 * BLOCK as u64);
        // SAFETY: within the memory taken for the drive, which lasts, and one
        // request at a time.
        unsafe { std::slice::from_raw_parts_mut((self.0 + block as usize * BLOCK) as *mut u8, bytes) }
    }
}

impl BlockDevice for Drive {
    fn info(&self) -> DeviceInfo {
        DeviceInfo { blocks: self.1, atomic_bytes: 512, volatile_cache: true, flush: true, fua: true, read_only: false }
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        buffer.copy_from_slice(self.at(block, buffer.len()));
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8], _: bool) -> Result<(), DeviceError> {
        // Only what differs: the large files are zeros, and the host gives
        // memory to what is written.
        let to = self.at(block, data.len());
        if to != data {
            to.copy_from_slice(data);
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

struct Rig {
    service: Service<Drive>,
    buffer: Vec<u8>,
    now: u64,
}

impl Rig {
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4]) {
        // Little time goes by, so that transactions stay open.
        self.now += 100_000;
        self.buffer[..input.len()].copy_from_slice(input);
        let seconds = 1_800_000_000 + (self.now / 1_000_000_000) as i64;
        let clock = Clock {
            monotonic: self.now,
            wall: WallClock::Confirmed(seconds),
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: Some(seconds) },
        };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words)
    }

    fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> [u64; 4] {
        let (status, words) = self.call(slot, label, words, input);
        assert_eq!(status, status::OK, "operation {label:#x} of session {slot}");
        words
    }

    fn create(&mut self, slot: usize, dir: u64, txn: u64, name: &str, what: u64) -> u64 {
        self.ok(slot, op::CREATE, [dir, txn, name.len() as u64, what], name.as_bytes())[0]
    }
}

/// The bounds there are (`docs/filesystem-service.md`, "Who holds how much"),
/// with the drive's queue, the image, stack and buffers: with 2 MiB to spare
/// they are within the budget. What fills them below says what they take.
const PARTS: usize = proto::TXN_SHARE as usize * SESSIONS
    + proto::TXN_SHARED as usize
    + MAPPED_BYTES * SESSIONS
    + DIRTY_LIMIT as usize
    + CHANGED_LIMIT
    + CACHE_BYTES
    + LOG_BYTES
    + STREAM_BYTES_MOST
    + (512 << 10)
    + NOT_HEAP_PAGES * PAGE;
const SPARE: usize = 2 << 20;

/// What a transaction is filled with, one request's worth at a time.
#[derive(Clone, Copy)]
enum Fill {
    /// Lists that start after names of this length.
    Listed(usize),
    /// New files with this many bytes in them.
    Written(usize),
}

impl Rig {
    /// Fills a transaction of `slot` with up to `most` of `fill`: the
    /// transaction, and how many it took before one was refused.
    fn filled(&mut self, slot: usize, fill: Fill, most: usize) -> (u64, usize) {
        let txn = self.ok(slot, op::BEGIN, [0; 4], &[])[0];
        for n in 0..most {
            let fits = match fill {
                Fill::Listed(len) => {
                    let after = format!("{n:0len$}");
                    self.call(slot, op::LIST, [ROOT_HANDLE, txn, len as u64, 0], after.as_bytes()).0 == status::OK
                }
                Fill::Written(bytes) => {
                    let name = format!("w{n}");
                    let words = [ROOT_HANDLE, txn, name.len() as u64, kind::FILE];
                    let (made, file) = self.call(slot, op::CREATE, words, name.as_bytes());
                    made == status::OK && {
                        let data = vec![7; bytes];
                        let written = self.call(slot, op::WRITE, [file[0], txn, 0, bytes as u64], &data).0;
                        // A refusal ends the transaction, not the handle.
                        self.ok(slot, op::RELEASE, [file[0], 0, 0, 0], &[]);
                        written == status::OK
                    }
                }
            };
            if !fits {
                return (txn, n);
            }
        }
        (txn, most)
    }
}

fn said(what: &str) {
    let used_to = HEAP.with(|state| state.blocks.used_to() - (state.blocks.end() - state.mapped));
    println!(
        "{what}: {} KiB live, {} KiB of heap ever used, {} KiB of {} KiB mapped",
        LIVE.load(Relaxed) >> 10,
        used_to >> 10,
        used() * 4,
        (budget_pages() - NOT_HEAP_PAGES) * 4
    );
}

fn main() {
    assert!(PARTS + SPARE <= budget_pages() * PAGE, "the parts take {} KiB of {} pages", PARTS >> 10, budget_pages());
    // Room enough that no history is given up for space in this test: that
    // holds much that nothing bounds yet (`docs/filesystem-service.md`).
    const BLOCKS: u64 = 768 << 10;
    let bytes = BLOCKS as usize * BLOCK;
    // SAFETY: the size is not zero.
    let at = unsafe { System.alloc_zeroed(Layout::from_size_align(bytes, PAGE).unwrap()) } as usize;
    assert_ne!(at, 0, "the host has no memory");
    let drive = Drive(at, BLOCKS);
    let options = FormatOptions { pool: *b"file memory pl!!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    drop(Fs::format(drive, options).unwrap());
    LIMIT.store(used() + budget_pages() - NOT_HEAP_PAGES, Relaxed);
    HEAP.with(|State { blocks, growth, used, mapped }| assert!(grow(growth, used, mapped, blocks, RESERVED), "reserve"));
    let fs = Fs::open(drive, Default::default()).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 1_000_000_000 };
    for n in 0..SESSIONS {
        let grant = (n as u64 + 1) << 16 | u64::from(Rights::ALL.0);
        assert_eq!(rig.service.open(grant, proto::VERSION, rig.now).unwrap().slot, n);
    }
    said("opened");

    // History: many commits, each kept, and free space in small pieces.
    for n in 0..3000u64 {
        let name = format!("h{n}");
        let file = rig.create(0, ROOT_HANDLE, 0, &name, kind::FILE);
        rig.ok(0, op::WRITE, [file, 0, 0, 5000], &[7; 5000]);
        rig.ok(0, op::RELEASE, [file, 0, 0, 0], &[]);
        rig.ok(0, op::SYNC, [0; 4], &[]);
        if n % 2 == 1 {
            rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
        }
    }
    // Past the retention pass's time: it looks at all of them.
    rig.now += 120_000_000_000;
    rig.ok(0, op::INFO, [0; 4], &[]);
    said("3000 commits and a retention pass");
    // Grants that come and go, each with its changes in the log.
    for n in 0..2000u64 {
        rig.service.close(7);
        let grant = (100 + n) << 16 | u64::from(Rights::ALL.0);
        assert_eq!(rig.service.open(grant, proto::VERSION, rig.now).unwrap().slot, 7);
        let file = rig.create(7, ROOT_HANDLE, 0, &format!("g{n}"), kind::FILE);
        rig.ok(7, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    said("2000 grants");
    // Every handle of every session.
    for s in 0..SESSIONS {
        while rig.call(s, op::LOOKUP, [ROOT_HANDLE, 0, 2, 0], b"g1").0 == status::OK {}
    }
    for s in 0..SESSIONS {
        for handle in 1..=proto::HANDLES as u64 {
            rig.call(s, op::RELEASE, [handle, 0, 0, 0], &[]);
        }
    }
    said("handles");
    // A listing of a folder of thousands of names.
    let (status, _) = rig.call(0, op::LIST, [ROOT_HANDLE, 0, 0, 0], &[]);
    assert_eq!(status, status::OK);
    said("a listing");

    // Names as long as they may be, from every grant: the conflict log, the
    // nodes read and the nodes not yet written.
    let mut folders = [0; SESSIONS];
    for (s, folder) in folders.iter_mut().enumerate() {
        *folder = rig.create(s, ROOT_HANDLE, 0, &format!("folder{s}"), kind::DIR);
    }
    for n in 0..1500 {
        for s in 0..SESSIONS {
            let name = format!("{n:0>240}");
            let file = rig.create(s, folders[s], 0, &name, kind::FILE);
            rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
        }
    }
    said("long names");

    // A large file of small chunks, and a copy that is not durable.
    let small = rig.create(0, ROOT_HANDLE, 0, "small chunks", kind::FILE | 12 << 16);
    let copy = rig.create(0, ROOT_HANDLE, 0, "copy", kind::FILE);
    let piece = vec![5; BUFFER];
    for file in [small, copy] {
        for n in 0..640 {
            rig.ok(0, op::WRITE, [file, 0, n * BUFFER as u64, BUFFER as u64], &piece);
        }
    }
    said("a copy of 40 MiB");

    // Many small files, each in a commit that is not durable: what a program
    // that writes, or a folder being copied, leaves. Their content is in the
    // trees' changed nodes.
    for n in 0..6000 {
        let s = n % SESSIONS;
        let file = rig.create(s, folders[s], 0, &format!("small{n:0>200}"), kind::FILE);
        rig.ok(s, op::WRITE, [file, 0, 0, 2000], &piece[..2000]);
        rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    said("6000 small files");

    // Every session's mappings, filled with what is not written back.
    for s in 0..SESSIONS {
        let file = rig.create(s, ROOT_HANDLE, 0, &format!("mapped{s}"), kind::FILE);
        rig.ok(s, op::TRUNCATE, [file, 0, 1 << 20, 0], &[]);
        let map = rig.ok(s, op::MAP, [file, 1, 0, 1 << 20], &[])[0];
        for at in (0..1 << 20).step_by(128 << 10) {
            let (status, _) = rig.call(s, op::MAP_STORE, [map, 0, at, 1], b"x");
            assert!(status == status::OK || status == status::FULL, "{status}");
        }
    }
    said("mappings");

    // Every transaction there can be, and together nearly all they may hold:
    // 1 MiB a session, 8 MiB of the 8.5.
    let mut held = Vec::new();
    for s in 0..SESSIONS {
        for t in 0..TXNS {
            let txn = rig.ok(s, op::BEGIN, [0; 4], &[])[0];
            held.push((s, txn));
            let file = rig.create(s, ROOT_HANDLE, txn, &format!("held{s}.{t}"), kind::FILE);
            for n in 0..8 {
                rig.ok(s, op::WRITE, [file, txn, n * BUFFER as u64, BUFFER as u64], &piece);
            }
        }
    }
    said("transactions");

    // With all that held: more changes, a durable one, and the large file of
    // small chunks goes.
    // The transactions are by now too old to be kept from anything, so that
    // the log refuses nobody for them.
    rig.now += 11_000_000_000;
    for n in 0..300 {
        for s in 0..SESSIONS {
            let name = format!("more{n:0>236}");
            let file = rig.create(s, folders[s], 0, &name, kind::FILE);
            rig.ok(s, op::WRITE, [file, 0, 0, BUFFER as u64], &piece);
            rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
        }
    }
    said("more changes");
    rig.ok(0, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 12, 0], b"small chunks");
    said("the large file removed");

    // Transactions filled with one kind of thing after another, and ended, as
    // in `heap_attack.rs`, but on top of all that is held by now.
    for (s, txn) in held {
        rig.call(s, op::ABORT, [txn, 0, 0, 0], &[]);
    }
    let listed = [5, 20, 50, 110, 240, 255].map(Fill::Listed);
    let written = [500, 1000, 2000, 60_000].map(Fill::Written);
    // On a pull request (`NACRE_SHORT`) the two ends of each: the kinds of
    // very short items take most of the time and hold no more than these.
    let short = std::env::var_os("NACRE_SHORT").is_some_and(|v| !v.is_empty());
    let kinds: Vec<Fill> = listed.into_iter().chain(written).collect();
    let kinds = if short { vec![kinds[2], kinds[5], kinds[6], kinds[9]] } else { kinds };
    for fill in kinds {
        let mut open = Vec::new();
        for s in 0..SESSIONS - 1 {
            for _ in 0..TXNS {
                let (probe, fit) = rig.filled(s, fill, 100_000);
                rig.call(s, op::ABORT, [probe, 0, 0, 0], &[]);
                open.push((s, rig.filled(s, fill, fit).0));
            }
        }
        for (s, txn) in open {
            rig.call(s, op::ABORT, [txn, 0, 0, 0], &[]);
        }
    }
    said("transactions of every kind");

    // Every block a commit stops using is an entry in the pool's own tree,
    // whose changed nodes are held like any other's: many files one after
    // another, and one larger than anything above, of the smallest chunks.
    let zeros = vec![0; BUFFER];
    let chunked = |rig: &mut Rig, name: &str, pieces: u64| {
        let file = rig.create(0, ROOT_HANDLE, 0, name, kind::FILE | 12 << 16);
        for n in 0..pieces {
            rig.ok(0, op::WRITE, [file, 0, n * BUFFER as u64, BUFFER as u64], &zeros);
        }
        file
    };
    for n in 0..600 {
        let file = chunked(&mut rig, &format!("mib{n}"), 16);
        rig.ok(0, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    for n in 0..600 {
        let name = format!("mib{n}");
        rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
    }
    said("600 files of 1 MiB removed");
    let file = chunked(&mut rig, "700 MiB", 700 * 16);
    rig.ok(0, op::TRUNCATE, [file, 0, 0, 0], &[]);
    said("a file of 700 MiB cut to nothing");
    let fs = rig.service.fs().unwrap();
    fs.checkpoint().unwrap();
    let ever = HEAP.with(|state| state.blocks.used_to() - (state.blocks.end() - state.mapped));
    let heap = (budget_pages() - NOT_HEAP_PAGES) * PAGE;
    assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
    // The check is the host tool's, not the service's.
    LIMIT.store(usize::MAX, Relaxed);
    assert!(fs.check().unwrap().ok());
    said("checked");
}
