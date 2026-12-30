//! All that the file service holds at once, each part filled as far as a
//! client can fill it, on the programs' own heap (`rt/src/heap.rs`) given no
//! more than the service has of its 24 MiB. An allocation that fails ends
//! this test, as it ends the service.
//!
//! No test harness: the heap is the whole process's.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use nacre_files::service::{Clock, Config, Service};
use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, TXNS, kind, op, status};
use nacre_fs::device::{BLOCK, BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::{FormatOptions, Fs, Retention, Rights, Stamp, WallClock};

#[allow(dead_code)]
#[path = "../../rt/src/heap.rs"]
mod heap;

mod mapping {
    pub struct Addr(pub usize);
    impl Addr {
        pub fn fixed(at: usize) -> Self {
            Self(at)
        }
    }
}

/// The service's budget is 6144 pages (`FILES_PAGES`); of it go the image, the
/// stack, the sessions' buffers and the disk's, and the page tables.
const HEAP_PAGES: usize = 6144 - 640 + 4096;
/// What the program takes at its start (`HEAP_BYTES`).
const RESERVED: usize = 12 << 20;

static USED: AtomicUsize = AtomicUsize::new(0);
static LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

unsafe extern "C" {
    fn mmap(at: usize, bytes: usize, protection: i32, flags: i32, file: i32, offset: i64) -> usize;
}

/// Read and write; private, anonymous and, if `fixed`, at `at`.
fn pages_at(at: usize, bytes: usize, fixed: bool) -> usize {
    let anonymous = if cfg!(target_os = "linux") { 0x20 } else { 0x1000 };
    // SAFETY: a new anonymous mapping; a fixed one is where only the heap,
    // which asks for each part once, puts anything.
    unsafe { mmap(at, bytes, 3, 2 | anonymous | if fixed { 0x10 } else { 0 }, -1, 0) }
}

// What the heap asks of the kernel: a slot is the pages it holds.
fn allocate(pages: usize) -> Result<usize, ()> {
    let takes = pages + pages.div_ceil(512);
    if USED.load(Relaxed) + takes > LIMIT.load(Relaxed) {
        return Err(());
    }
    USED.fetch_add(takes, Relaxed);
    Ok(pages)
}

/// Up to where the heap's addresses are mapped.
static MAPPED: AtomicUsize = AtomicUsize::new(0);

fn map(pages: usize, at: mapping::Addr) -> Result<(), ()> {
    // The host's pages may be larger than the program's: what is mapped
    // already stays as it is.
    let from = MAPPED.load(Relaxed).max(at.0);
    let to = (at.0 + pages * 4096).next_multiple_of(1 << 16);
    if to > from {
        if pages_at(from, to - from, true) != from {
            return Err(());
        }
        MAPPED.store(to, Relaxed);
    }
    Ok(())
}

fn delete(pages: usize) -> Result<(), ()> {
    USED.fetch_sub(pages + pages.div_ceil(512), Relaxed);
    Ok(())
}

/// A drive outside the heap.
#[derive(Clone, Copy)]
struct Drive(usize, u64);

impl Drive {
    fn at(&self, block: u64, bytes: usize) -> &'static mut [u8] {
        assert!(block * BLOCK as u64 + bytes as u64 <= self.1 * BLOCK as u64);
        // SAFETY: within the mapping, which lasts, and one request at a time.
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
        self.at(block, data.len()).copy_from_slice(data);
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

fn said(what: &str) {
    println!("{what}: {} KiB of {} KiB taken", USED.load(Relaxed) * 4, HEAP_PAGES * 4);
}

fn main() {
    const BLOCKS: u64 = 128 << 10;
    let at = pages_at(0, BLOCKS as usize * BLOCK, false);
    assert_ne!(at, usize::MAX, "no room for the drive");
    let drive = Drive(at, BLOCKS);
    let options = FormatOptions { pool: *b"file memory pl!!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    drop(Fs::format(drive, options).unwrap());
    let before = USED.load(Relaxed);
    LIMIT.store(before + HEAP_PAGES, Relaxed);
    assert!(heap::reserve(RESERVED), "reserve");
    let fs = Fs::open(drive, Default::default()).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 1_000_000_000 };
    for n in 0..SESSIONS {
        let grant = (n as u64 + 1) << 16 | u64::from(Rights::ALL.0);
        assert_eq!(rig.service.open(grant, proto::VERSION, rig.now).unwrap().slot, n);
    }
    said("opened");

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
    for s in 0..SESSIONS {
        for t in 0..TXNS {
            let txn = rig.ok(s, op::BEGIN, [0; 4], &[])[0];
            let file = rig.create(s, ROOT_HANDLE, txn, &format!("held{s}.{t}"), kind::FILE);
            for n in 0..8 {
                rig.ok(s, op::WRITE, [file, txn, n * BUFFER as u64, BUFFER as u64], &piece);
            }
        }
    }
    said("transactions");

    // With all that held: more changes, a durable one, and the large file of
    // small chunks goes.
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
    let fs = rig.service.fs().unwrap();
    fs.checkpoint().unwrap();
    // The check is the host tool's, not the service's.
    LIMIT.store(usize::MAX, Relaxed);
    assert!(fs.check().unwrap().ok());
    said("checked");
}
