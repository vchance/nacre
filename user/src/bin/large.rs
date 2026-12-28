//! A memory object of a large part of the machine's memory (root's check of
//! `docs/limits.md` 4.4 step 3; its argument is how many pages). It makes
//! the object, maps and writes it, shares it with a child domain, unmaps it,
//! ends the child that holds it and waits for the pages to come back, frees
//! another in steps while a second thread counts, runs its budget to its
//! edge, tells its parent, and then computes for ever with a third object
//! mapped: the destruction of its budget ends it.
//!
//! It does not use the heap, whose lock a thread preempted inside would keep.
#![no_std]
#![no_main]

use user::mapping::Spot;
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use user::link::large::{READY, REPORT};
use user::{
    BUDGET, Error, Message, NEVER, allocate, clock, create_notification, delete, domain_create,
    domain_end, domain_give, map, map_into, println, send, thread_create, thread_start,
    wait_until,
};

const PAGE: usize = 4096;
/// Where the object is mapped, here and in the child, with 4 GiB set aside
/// (it is 1.14 GiB at most: `root`'s `LARGE_MOST`); and the second thread's
/// stack.
const AT: Spot = user::spot!(0x7_0000_0000, 4 << 30);
const STACK: Spot = user::spot!(0xc_8000_0000, STACK_PAGES * PAGE);
const STACK_PAGES: usize = 4;
const MAGIC: u64 = 0x6e61_6372_6500_0000;

/// What the second thread counts to while the first is in the kernel.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 3 MiB of zeroes: a segment of this program's image larger than the 2 MiB
/// a memory object held, which whoever starts the program loads as one
/// object (`loader`, `docs/limits.md` 4.4 step 4).
const BLOCK_WORDS: usize = (3 << 20) / 8;
static BLOCK: [AtomicU64; BLOCK_WORDS] = [const { AtomicU64::new(0) }; BLOCK_WORDS];

extern "C" fn counter(_: usize) -> ! {
    loop {
        COUNTER.fetch_add(1, Relaxed);
        core::hint::spin_loop();
    }
}

/// The pages a check touches: about 4 000 of them, evenly, and the last,
/// each once.
fn touched(pages: usize) -> impl Iterator<Item = usize> {
    let stride = (pages / 4096).max(1);
    let last = (!(pages - 1).is_multiple_of(stride)).then_some(pages - 1);
    (0..pages).step_by(stride).chain(last)
}

fn milliseconds(from: u64) -> u64 {
    (clock() - from) / 1_000_000
}

fn run(pages: usize) -> Result<(), Error> {
    // Its own image first: every word of the block is there, zero, and holds
    // what is written to it.
    assert!(BLOCK.iter().all(|word| word.load(Relaxed) == 0));
    for (i, word) in BLOCK.iter().enumerate().step_by(511) {
        word.store(MAGIC | i as u64, Relaxed);
    }
    for (i, word) in BLOCK.iter().enumerate().step_by(511) {
        assert_eq!(word.load(Relaxed), MAGIC | i as u64);
    }
    println!("large: started from an image with a segment of 3 MiB, all of it here");
    let megabytes = pages / 256;
    // Made: the pages are taken and cleared 512 a hold of the kernel's lock.
    let from = clock();
    let memory = allocate(pages)?;
    let made = milliseconds(from);
    let from = clock();
    map(memory, AT.at(pages * PAGE))?;
    let mapped = milliseconds(from);
    for page in touched(pages) {
        let at = (AT.here() + page * PAGE) as *mut u64;
        // SAFETY: mapped just above, writable, `pages` pages from `AT`;
        // nothing else is there.
        unsafe {
            assert_eq!(at.read_volatile(), 0, "page {page} was not cleared");
            at.write_volatile(MAGIC | page as u64);
        }
    }
    for page in touched(pages) {
        // SAFETY: as above.
        let found = unsafe { ((AT.here() + page * PAGE) as *const u64).read_volatile() };
        assert_eq!(found, MAGIC | page as u64, "page {page} is another page");
    }
    println!(
        "large: {pages} pages ({megabytes} MiB) in one object: made in {made} ms, mapped in \
         {mapped} ms, each page its own"
    );

    // A second thread, which counts while this one is in the kernel.
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * PAGE))?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, counter, STACK.here() + STACK_PAGES * PAGE, 0)?;
    let never = create_notification(BUDGET)?;
    while COUNTER.load(Relaxed) == 0 {
        let _ = wait_until(never, 0, clock() + 1_000_000);
    }

    // Shared with a child domain, which is given a capability of its own.
    let child = domain_create(BUDGET, "sharer")?;
    domain_give(child, memory, 0, abi::rights::ALL, 0)?;
    map_into(child, memory, AT.at(pages * PAGE), abi::access::READ_ONLY)?;
    // Unmapped here, in steps; the child still holds the object, and the
    // budget its pages.
    let (from, count) = (clock(), COUNTER.load(Relaxed));
    delete(memory)?;
    let unmapped = milliseconds(from);
    let counted = COUNTER.load(Relaxed) - count;
    assert_eq!(allocate(pages), Err(Error::OutOfMemory), "the child holds the pages");
    println!(
        "large: shared with a child domain; unmapped here in {unmapped} ms while another \
         thread counted to {counted}"
    );

    // The child is ended while it holds the object, mapped: its pages come
    // back as the kernel frees them, in steps, after `domain_end` answers.
    let from = clock();
    domain_end(child)?;
    let mut tries = 0u64;
    let memory = loop {
        match allocate(pages) {
            Ok(memory) => break memory,
            Err(Error::OutOfMemory) => tries += 1,
            Err(other) => return Err(other),
        }
        assert!(tries < 500_000_000, "the pages of the child's object never came back");
    };
    let back = milliseconds(from);
    delete(child)?;
    println!(
        "large: the child ended holding it; all {pages} pages back and made into a new object \
         {back} ms later"
    );

    // Freed in steps by the `DELETE` of the last capability, which returns
    // when every page is free: the same again fits at once.
    let (from, count) = (clock(), COUNTER.load(Relaxed));
    delete(memory)?;
    let freed = milliseconds(from);
    let counted = COUNTER.load(Relaxed) - count;
    let memory = allocate(pages)?;
    map(memory, AT.at(pages * PAGE))?;
    for page in touched(pages) {
        // SAFETY: mapped just above, `pages` pages from `AT`.
        let found = unsafe { ((AT.here() + page * PAGE) as *const u64).read_volatile() };
        assert_eq!(found, 0, "page {page} of a new object holds what an old one did");
    }
    println!(
        "large: freed in steps in {freed} ms while another thread counted to {counted}; made \
         and mapped again, every page cleared"
    );

    // The budget to its edge: it cannot pay for the same again, and pays for
    // smaller and smaller objects until it cannot pay for one page. (Not
    // page by page: a table holds 64 capabilities.)
    assert_eq!(allocate(pages), Err(Error::OutOfMemory));
    let (mut more, mut size) = (0, 8192);
    while size > 0 {
        match allocate(size) {
            Ok(_) => more += size,
            Err(Error::OutOfMemory) => size /= 2,
            Err(other) => return Err(other),
        }
    }
    assert_eq!(allocate(1), Err(Error::OutOfMemory));
    println!("large: the budget run to its edge: {more} more pages, then not one");
    Ok(())
}

user::program!(main);

fn main(pages: usize) {
    if let Err(error) = run(pages) {
        println!("large: WRONG, {error:?}");
    }
    if send(REPORT, &Message::new(READY, [0; 4]), NEVER).is_err() {
        println!("large: WRONG, could not say it was ready");
    }
    loop {
        core::hint::spin_loop();
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[AT, STACK],
]));
