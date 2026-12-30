//! Random addresses for programs (`docs/design-aslr.md`, stage 2): the seed a
//! parent places its children from, and what a program was given at its
//! start.
//!
//! The root task makes its seed from the boot seed (`docs/entropy-and-time.md`). A program it
//! starts that starts programs itself is given a seed of its own, derived
//! from its parent's so that neither can be worked out from the other; every
//! other program is given where its heap starts and nothing to place with.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use loader::Limits;
use loader::place::{self, BLOCK, Block, Place, Seed};
use nacre_sha256::Sha256;

use crate::mapping::{self, Base};
use crate::println;

const PAGE: usize = 4096;

/// The top of the first stack, 0 where it is the one the loader's default
/// gives.
static STACK_TOP: AtomicU64 = AtomicU64::new(0);
/// The seed, in words; `SEEDED` says whether there is one.
static SEED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static SEEDED: AtomicBool = AtomicBool::new(false);
/// Children placed so far: each takes the next, a restarted one among them.
static CHILDREN: AtomicU64 = AtomicU64::new(0);

/// Takes what the parent left at the first stack pointer, and wipes it from
/// there. `program!` calls this before anything else.
///
/// # Safety
///
/// `stack` is the first stack pointer the program's first thread was given.
#[doc(hidden)]
pub unsafe fn adopt(stack: *mut u8) {
    // Nothing is above a pointer at a page's edge: the kernel's programs, and
    // those started at no random place.
    if (stack as usize).is_multiple_of(PAGE) {
        return;
    }
    let mut bytes = [0; BLOCK];
    // SAFETY: a parent that starts a program below its stack's top has put
    // `BLOCK` bytes from the pointer there, mapped with the stack; every frame
    // of this program is below them. Volatile, as they are wiped.
    unsafe {
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = stack.add(i).read_volatile();
        }
    }
    let Some(block) = Block::read(&bytes) else {
        return;
    };
    wipe(&mut bytes);
    // SAFETY: as above.
    unsafe {
        for i in 0..BLOCK {
            stack.add(i).write_volatile(0);
        }
    }
    STACK_TOP.store((stack as usize).next_multiple_of(PAGE) as u64, Relaxed);
    crate::heap::set_base(block.heap as usize);
    mapping::set_base(Base::new(block.windows));
    if let Some(seed) = block.seed {
        keep(&seed);
    }
}

/// Zeroes `secret` where it is. What is wiped with it: the arrays that hold a
/// child's note, the root task's copy of the boot seed. What stays, in a
/// program that holds a seed anyway: copies in dead frames that the compiler,
/// the hash and `loader::place` made on the way.
pub fn wipe<T: Copy + Default>(secret: &mut [T]) {
    for word in secret {
        // SAFETY: a value of ours.
        unsafe { core::ptr::write_volatile(word, T::default()) }
    }
}

fn keep(seed: &Seed) {
    for (word, bytes) in SEED.iter().zip(seed.chunks_exact(8)) {
        let mut eight = [0; 8];
        eight.copy_from_slice(bytes);
        word.store(u64::from_le_bytes(eight), Relaxed);
    }
    SEEDED.store(true, Relaxed);
}

/// The top of this program's first stack, if it was not the default.
pub(crate) fn stack_top() -> Option<u64> {
    Some(STACK_TOP.load(Relaxed)).filter(|&top| top != 0)
}

/// Takes the root task's seed: the 32 bytes of the boot seed, and whether
/// they came from a seeded generator. A machine with no random source it
/// trusts gets weak addresses all the same, and is told so, once.
pub fn root(words: &[u64], seeded: bool) {
    if cfg!(feature = "fixed-layout") {
        println!("root: fixed layout build: programs are at fixed addresses");
        return;
    }
    if !seeded {
        println!("root: no good random number source: programs' addresses are weak and can be guessed");
    }
    let mut seed = [0; 32];
    for (bytes, word) in seed.chunks_exact_mut(8).zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    // Not the boot seed itself, which is for whatever this program keys next.
    let (random, mut own) = place::derive(&seed, 0, hash);
    keep(&own);
    // Its windows are random too; its image, stack and heap are as linked.
    mapping::set_base(Base::new(place::windows(random[3], &Limits::NACRE)));
    wipe(&mut seed);
    wipe(&mut own);
}

fn hash(bytes: &[u8]) -> Seed {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finish()
}

/// Where the next child goes; what it is told is written to `note`, a seed of
/// its own with it if it `starts_programs`. `None` for the addresses it was
/// linked at, with nothing said to it and `note` as it was.
#[doc(hidden)]
pub fn child(starts_programs: bool, span: (u64, u64), stack_pages: u64, note: &mut [u8; BLOCK]) -> Option<Place> {
    if cfg!(feature = "fixed-layout") || !SEEDED.load(Relaxed) {
        return None;
    }
    let mut seed = [0; 32];
    for (bytes, word) in seed.chunks_exact_mut(8).zip(&SEED) {
        bytes.copy_from_slice(&word.load(Relaxed).to_le_bytes());
    }
    let (random, mut given) = place::derive(&seed, CHILDREN.fetch_add(1, Relaxed), hash);
    wipe(&mut seed);
    let place = place::place(random, &Limits::NACRE, span, stack_pages)?;
    let block = Block {
        heap: place.heap,
        windows: place.windows,
        seed: starts_programs.then_some(given),
    };
    *note = block.bytes();
    wipe(&mut given);
    Some(place)
}

/// A place for a shared library of `size` bytes, at random. `None` where this
/// program places nothing.
#[doc(hidden)]
pub fn library(size: u64) -> Option<u64> {
    if cfg!(feature = "fixed-layout") || !SEEDED.load(Relaxed) {
        return None;
    }
    let mut seed = [0; 32];
    for (bytes, word) in seed.chunks_exact_mut(8).zip(&SEED) {
        bytes.copy_from_slice(&word.load(Relaxed).to_le_bytes());
    }
    let (random, mut given) = place::derive(&seed, CHILDREN.fetch_add(1, Relaxed), hash);
    wipe(&mut seed);
    wipe(&mut given);
    place::library(random[0], &Limits::NACRE, size)
}

/// Whether this program places its children at random.
#[doc(hidden)]
pub fn places_children() -> bool {
    !cfg!(feature = "fixed-layout") && SEEDED.load(Relaxed)
}

/// Why a program is where it was linked.
#[doc(hidden)]
pub fn fixed_because() -> &'static str {
    if cfg!(feature = "fixed-layout") {
        "fixed layout build"
    } else {
        "no seed"
    }
}
