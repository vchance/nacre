//! Giving up a commit that alone holds a large file of small chunks takes
//! little memory: the file service has a bounded heap, and a program that
//! fills the pool makes it give up history. A binary of its own, for its
//! allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use nacre_fs::{Durability, FormatOptions, Fs, MemDevice};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: the system's allocator, counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        PEAK.fetch_max(LIVE.fetch_add(layout.size(), SeqCst) + layout.size(), SeqCst);
        // SAFETY: the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), SeqCst);
        // SAFETY: the caller's.
        unsafe { System.dealloc(block, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

#[test]
fn giving_up_a_large_file_takes_little_memory() {
    // 600 MiB in chunks of 4 KiB.
    const CHUNKS: u64 = 150 << 10;
    let mut fs = Fs::format(MemDevice::new(512 << 10), FormatOptions::default()).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
    fs.commit(txn, Durability::Atomic).unwrap();
    let chunk = vec![1; 4096];
    for part in 0..CHUNKS / 256 {
        let mut txn = fs.begin();
        for n in 0..256 {
            fs.write(&mut txn, &file, (part * 256 + n) * 4096, &chunk).unwrap();
        }
        fs.commit(txn, Durability::Atomic).unwrap();
    }
    fs.checkpoint().unwrap();
    let held = fs.head();
    let mut txn = fs.begin();
    fs.remove(&mut txn, &root, "f").unwrap();
    fs.commit(txn, Durability::Durable).unwrap();
    // The checkpoints made while the file was written go first, so that
    // `held` alone holds all of it.
    let older: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).filter(|&c| c < held).collect();
    for commit in older {
        fs.drop_commit(commit).unwrap();
    }
    fs.checkpoint().unwrap();

    let before = LIVE.load(SeqCst);
    PEAK.store(before, SeqCst);
    let freed = fs.drop_commit(held).unwrap();
    fs.checkpoint().unwrap();
    let most = PEAK.load(SeqCst) - before;
    assert!(freed >= CHUNKS, "{freed}");
    // Nodes read are kept, a few MiB of them; the dead list is not collected.
    assert!(most < 8 << 20, "{} KiB", most >> 10);
    assert!(fs.check().unwrap().ok());
}
