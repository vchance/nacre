//! The file service on the programs' own heap (`heap/`) given no more than
//! it has of its budget (32 MiB, unless the test says more): an allocation that fails ends the test, as it ends
//! the service. No test harness for who uses this: the heap is the whole
//! process's.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};

use nacre_files::proto::{self, BUFFER, SESSIONS, status};
use nacre_files::service::{Clock, Config, Service, group};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::{FormatOptions, Fs, Retention, Rights, Stamp, WallClock};
use nacre_heap::{Blocks, PAGE, largest_object};
use nacre_files::proto::op;

/// A budget the test chose, or none.
static CHOSEN: AtomicUsize = AtomicUsize::new(0);

/// A number of the root task's source.
fn of_root(name: &str) -> usize {
    let root = include_str!("../../../user/src/bin/root.rs");
    let start = format!("const {name}: usize = ");
    let line = root.lines().find_map(|l| l.strip_prefix(start.as_str())).expect("the root task's budget");
    line.trim_end_matches(';').parse().expect("a number")
}

/// The budget the root task gives the service: on a small machine, unless the
/// test chose a larger one's.
pub fn budget_pages() -> usize {
    match CHOSEN.load(Relaxed) {
        0 => of_root("FILES_PAGES"),
        chosen => chosen,
    }
}

/// From here the budget is that of a step above the small machines':
/// `FILES_PAGES_MIDDLE` or `FILES_PAGES_MOST`. Before [`bound`], which every
/// start calls.
pub fn on_a_larger_machine(step: &str) {
    CHOSEN.store(of_root(step), Relaxed);
}

/// What of it is not heap: the image, the stack, the sessions' buffers and the
/// disk's, and the page tables. In a boot it was 600 pages at the opening of a
/// pool on a partition: 8192 less the 4520 left and the 3072 of the reserve.
/// Not counted: the mappings of versions a session may hold
/// (`Shared::snapshot`), up to 16 pages a session, 128 in all. 40 of them fit
/// between the 600 measured and these; the other 88 (352 KiB) come out of the
/// 2 to 4 MiB the tests keep spare.
pub const NOT_HEAP_PAGES: usize = 640;
/// What the program takes at its start (`HEAP_BYTES`).
pub const RESERVED: usize = 12 << 20;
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
    /// Objects mapped after the one the program takes at its start.
    objects: usize,
}

struct Heap {
    locked: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: `locked` gives one caller at a time the state.
unsafe impl Sync for Heap {}

#[global_allocator]
static HEAP: Heap =
    Heap { locked: AtomicBool::new(false), state: UnsafeCell::new(State { blocks: Blocks::new(0), growth: 16, used: 0, mapped: 0, objects: 0 }) };
static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Where the heap's room is, once taken. Until [`bound`], and for what a test
/// does to set itself up, memory comes from the host.
static BASE: AtomicUsize = AtomicUsize::new(0);
static BOUND: AtomicBool = AtomicBool::new(false);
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

/// Objects the heap may be mapped as after the start: the capability slots
/// the service has left for it at the worst. A boot of the service on a
/// partition says "45 slots are free for sessions and the reply objects of
/// calls kept", one less where its build takes one more; of those each session
/// takes a token and may hold the mapping of a version, an `OPEN` takes three,
/// and the calls kept a reply object each.
const MOST_OBJECTS: usize = 44 - 2 * SESSIONS - group::OPEN_SLOTS - (group::REPLY_OBJECTS - 1);

fn grow(growth: &mut usize, used: &mut usize, mapped: &mut usize, objects: &mut usize, blocks: &mut Blocks, bytes: usize) -> bool {
    let needed = bytes.div_ceil(PAGE);
    let cost = |pages: usize| pages.saturating_add(pages.div_ceil(512));
    let left = LIMIT.load(Relaxed).saturating_sub(*used);
    let may = *objects < MOST_OBJECTS;
    let taken = largest_object(*growth, needed, usize::MAX, |pages| may && cost(pages) <= left);
    let Some(pages) = taken else { return false };
    *used += cost(pages);
    // SAFETY: the next part of the room taken for the heap.
    unsafe { blocks.mapped(pages * PAGE) };
    *mapped += pages * PAGE;
    *objects += 1;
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
            let base = outside(ROOM);
            BASE.store(base, Relaxed);
            state.blocks = Blocks::new(base);
        }
        let out = f(state);
        self.locked.store(false, Release);
        out
    }
}

// SAFETY: `Blocks` gives mapped, aligned blocks, each once until freed.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !BOUND.load(Relaxed) {
            // SAFETY: the caller's.
            return unsafe { System.alloc(layout) };
        }
        LIVE.fetch_add(rounded(layout), Relaxed);
        self.with(|State { blocks, growth, used, mapped, objects }| {
            blocks.allocate(layout, &mut |blocks, bytes| grow(growth, used, mapped, objects, blocks, bytes))
        })
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let base = BASE.load(Relaxed);
        if base == 0 || !(base..base + ROOM).contains(&(block as usize)) {
            // SAFETY: the host gave it.
            return unsafe { System.dealloc(block, layout) };
        }
        LIVE.fetch_sub(rounded(layout), Relaxed);
        // SAFETY: the caller's.
        self.with(|state| unsafe { state.blocks.free(block, layout) });
    }
}

pub fn used() -> usize {
    HEAP.with(|state| state.used)
}

/// A drive outside the heap.
#[derive(Clone, Copy)]
pub struct Drive(pub usize, pub u64);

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

pub struct Rig {
    pub service: Service<Drive>,
    pub buffer: Vec<u8>,
    pub now: u64,
    /// Nobody vouches for the time: nothing is dropped by age.
    pub unconfirmed: bool,
}

impl Rig {
    pub fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4]) {
        // Little time goes by, so that transactions stay open.
        self.now += 100_000;
        self.buffer[..input.len()].copy_from_slice(input);
        let seconds = 1_800_000_000 + (self.now / 1_000_000_000) as i64;
        let clock = Clock {
            time: nacre_fs::format::TimeKind::Unknown,
            monotonic: self.now,
            wall: if self.unconfirmed { WallClock::Unconfirmed } else { WallClock::Confirmed(seconds) },
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: Some(seconds) },
        };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words)
    }

    pub fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> [u64; 4] {
        let (status, words) = self.call(slot, label, words, input);
        assert_eq!(status, status::OK, "operation {label:#x} of session {slot}");
        words
    }

    pub fn create(&mut self, slot: usize, dir: u64, txn: u64, name: &str, what: u64) -> u64 {
        self.ok(slot, op::CREATE, [dir, txn, name.len() as u64, what], name.as_bytes())[0]
    }
}

/// From here the heap is what the service has: the pages its budget pays
/// for, with what the program takes at its start.
pub fn bound() {
    BOUND.store(true, Relaxed);
    LIMIT.store(used() + budget_pages() - NOT_HEAP_PAGES, Relaxed);
    HEAP.with(|State { blocks, growth, used, mapped, objects }| {
        assert!(grow(growth, used, mapped, objects, blocks, RESERVED), "reserve");
        // Taken before the service counts its free slots.
        *objects = 0;
    });
}

/// For what is the host tool's and not the service's.
pub fn unbound() {
    LIMIT.store(usize::MAX, Relaxed);
}

/// Bytes of the heap ever used, and how many there are.
pub fn ever() -> (usize, usize) {
    let ever = HEAP.with(|state| state.blocks.used_to() - (state.blocks.end() - state.mapped));
    (ever, (budget_pages() - NOT_HEAP_PAGES) * PAGE)
}

/// Bytes allocated and not freed.
pub fn live() -> usize {
    LIVE.load(Relaxed)
}

/// Kept free of the budget.
pub const SPARE: usize = 2 << 20;

/// A drive of `blocks` blocks, formatted.
pub fn drive(blocks: u64, pool: [u8; 16]) -> Drive {
    let bytes = blocks as usize * BLOCK;
    // SAFETY: the size is not zero.
    let at = unsafe { System.alloc_zeroed(Layout::from_size_align(bytes, PAGE).unwrap()) } as usize;
    assert_ne!(at, 0, "the host has no memory");
    let drive = Drive(at, blocks);
    let options = FormatOptions { pool, retention: Retention::DEFAULT, ..FormatOptions::default() };
    drop(Fs::format(drive, options).unwrap());
    drive
}

impl Drive {
    /// Puts `image` on the drive.
    pub fn load(&self, image: &[u8]) {
        for (block, data) in image.chunks(BLOCK).enumerate() {
            let to = self.at(block as u64, data.len());
            if to != data {
                to.copy_from_slice(data);
            }
        }
    }
}

pub fn said(what: &str) {
    let objects = HEAP.with(|state| state.objects);
    println!("{what}: {} KiB live, {} KiB of heap ever used, {} KiB of {} KiB mapped, in {objects} objects since the start", live() >> 10, ever().0 >> 10, used() * 4, ever().1 >> 10);
}

/// The service on `drive`, with every session open.
pub fn start(drive: Drive) -> Rig {
    start_with(drive, Config::F3)
}

/// [`start`], with the service set as `config` says.
pub fn start_with(drive: Drive, config: Config) -> Rig {
    bound();
    let (fs, _) = nacre_files::open::open_pool(drive, None).unwrap_or_else(|_| panic!("the pool does not open"));
    let mut rig = Rig { service: Service::new(fs, config), buffer: vec![0; BUFFER], now: 1_000_000_000, unconfirmed: false };
    for n in 0..SESSIONS {
        let grant = (n as u64 + 1) << 16 | u64::from(Rights::ALL.0);
        assert_eq!(rig.service.open(grant, proto::VERSION, rig.now).unwrap().slot, n);
    }
    rig
}
