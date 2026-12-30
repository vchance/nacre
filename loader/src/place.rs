//! Where a child's image, first stack and heap go, and what it is told at its
//! start (`docs/design-aslr.md`, stage 2). Plain arithmetic on random bytes a
//! parent gives it; the hash that makes them is the parent's too.

use crate::PAGE;
use crate::elf::Limits;

const GIB: u64 = 1 << 30;

/// Each of image, stack, heap and mapping windows has a range of its own, as
/// offsets from the start of program memory. Below 64 GiB nothing is placed:
/// the `NOWHERE` addresses, which stay unmapped, are there.
pub const IMAGES: (u64, u64) = (64 * GIB, 128 * GIB);
pub const STACKS: (u64, u64) = (128 * GIB, 192 * GIB);
/// Where a heap may **start**. It grows up from there, by at most
/// [`HEAP_MOST`].
pub const HEAPS: (u64, u64) = (192 * GIB, 256 * GIB);
pub const HEAP_MOST: u64 = 128 * GIB;
/// Where a program's mapping windows may **start**: everything it maps by
/// choice of its own is at a fixed offset from there, within
/// [`WINDOWS_SPAN`] (`rt/src/mapping.rs`).
pub const WINDOWS: (u64, u64) = (384 * GIB, 448 * GIB);
pub const WINDOWS_SPAN: u64 = 64 * GIB;
const _: () = assert!(HEAPS.1 + HEAP_MOST <= WINDOWS.0);
/// Program memory is 512 GiB.
const _: () = assert!(WINDOWS.1 + WINDOWS_SPAN <= 512 * GIB);

/// Where a child goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// Added to the image's addresses.
    pub slide: u64,
    /// The top of its first stack.
    pub stack_top: u64,
    /// Where its heap starts.
    pub heap: u64,
    /// Where its mapping windows start.
    pub windows: u64,
}

/// One of `count` places, each as likely as the next to within one part in
/// 2^40 for any count here.
fn pick(random: u64, count: u64) -> u64 {
    ((u128::from(random) * u128::from(count)) >> 64) as u64
}

/// The start of `size` bytes somewhere in `range`, at a page.
fn within(random: u64, range: (u64, u64), size: u64) -> Option<u64> {
    let room = (range.1 - range.0).checked_sub(size)?;
    Some(range.0 + pick(random, room / PAGE + 1) * PAGE)
}

/// Where a shared library of `size` bytes goes, from a random word: in the
/// range of the images, where the caller sees to it that it lies on none
/// (`docs/design-shared-libraries.md` 6).
pub fn library(random: u64, limits: &Limits, size: u64) -> Option<u64> {
    within(random, (IMAGES.0, IMAGES.1 - PAGE), size).map(|at| limits.user_base + at)
}

/// Where mapping windows start, from a random word.
pub fn windows(random: u64, limits: &Limits) -> u64 {
    limits.user_base + WINDOWS.0 + pick(random, (WINDOWS.1 - WINDOWS.0) / PAGE) * PAGE
}

/// The bytes a table of pages maps, and a table of those: 4 KiB pages, 512
/// entries, on both machines.
const TABLE: u64 = 512 * PAGE;

/// The most page tables that mapping `pages` pages at `at` can add to a domain
/// that has mapped the page at `at` before, or one beside it in the same
/// tables: those the range needs beyond that page's own.
pub fn new_tables(at: u64, pages: u64) -> u64 {
    let last = at + pages.max(1) * PAGE - 1;
    (last / TABLE - at / TABLE) + (last / (512 * TABLE) - at / (512 * TABLE))
}

/// Whether [`place`] finds a place for this image and stack whatever the
/// random words are. An image for which it does not must not be started
/// where it was linked in place of at random: that would let the file choose.
pub fn placeable(limits: &Limits, span: (u64, u64), stack_pages: u64) -> bool {
    // The lowest place the image can be put, and the longest the image can be.
    let lowest = limits.user_base.saturating_add(IMAGES.0);
    let room = |range: (u64, u64)| range.1 - PAGE - range.0;
    span.0 <= lowest
        && span.1.checked_sub(span.0).is_some_and(|size| size <= room(IMAGES))
        && stack_pages.checked_mul(PAGE).is_some_and(|size| size <= room(STACKS))
}

/// Chooses, from four random words, where an image whose pages are
/// `span` as linked, with a first stack of `stack_pages`, goes. `None` if
/// either is too large for its range.
pub fn place(random: [u64; 4], limits: &Limits, span: (u64, u64), stack_pages: u64) -> Option<Place> {
    // Each of image and stack leaves the page at its range's end alone, so
    // that nothing of one range ever lies against the next. A heap has that
    // already: it starts below its range's end and grows a page short of the
    // windows at most.
    let below = |range: (u64, u64)| (range.0, range.1 - PAGE);
    let image = within(random[0], below(IMAGES), span.1.checked_sub(span.0)?)?;
    let stack_size = stack_pages.checked_mul(PAGE)?;
    let stack = within(random[1], below(STACKS), stack_size)?;
    let heap = HEAPS.0 + pick(random[2], (HEAPS.1 - HEAPS.0) / PAGE) * PAGE;
    Some(Place {
        slide: limits.user_base.checked_add(image)?.checked_sub(span.0)?,
        stack_top: limits.user_base + stack + stack_size,
        heap: limits.user_base + heap,
        windows: windows(random[3], limits),
    })
}

/// What a parent keeps to place its children from, and a child is given if it
/// will place its own.
pub type Seed = [u8; 32];

/// The random words for the parent's child number `count`, and the seed that
/// child is given if it starts programs. Both come from the parent's seed
/// through `hash`, under different names: a child that knows its own seed
/// cannot work out its parent's, a sibling's, or where either was put.
pub fn derive(seed: &Seed, count: u64, hash: fn(&[u8]) -> Seed) -> ([u64; 4], Seed) {
    let of = |label: u8| {
        let mut input = [0; 41];
        input[..32].copy_from_slice(seed);
        input[32..40].copy_from_slice(&count.to_le_bytes());
        input[40] = label;
        hash(&input)
    };
    let places = of(b'p');
    let mut words = [0; 4];
    for (word, bytes) in words.iter_mut().zip(places.chunks_exact(8)) {
        let mut eight = [0; 8];
        eight.copy_from_slice(bytes);
        *word = u64::from_le_bytes(eight);
    }
    (words, of(b's'))
}

/// The bytes a parent leaves at the top of a child's first stack. The child's
/// stack pointer starts at the first of them, which is how it finds them: a
/// stack pointer at a page's edge has none above it.
pub const BLOCK: usize = 64;
const MAGIC: u64 = u64::from_le_bytes(*b"nacreAS1");

/// What the bytes say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub heap: u64,
    pub windows: u64,
    /// Only for a program that starts programs.
    pub seed: Option<Seed>,
}

impl Block {
    pub fn bytes(&self) -> [u8; BLOCK] {
        let mut bytes = [0; BLOCK];
        bytes[..8].copy_from_slice(&MAGIC.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.heap.to_le_bytes());
        bytes[16..24].copy_from_slice(&u64::from(self.seed.is_some()).to_le_bytes());
        bytes[24..32].copy_from_slice(&self.windows.to_le_bytes());
        if let Some(seed) = self.seed {
            bytes[32..].copy_from_slice(&seed);
        }
        bytes
    }

    pub fn read(bytes: &[u8; BLOCK]) -> Option<Block> {
        let word = |at: usize| {
            let mut eight = [0; 8];
            eight.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(eight)
        };
        let mut seed = [0; 32];
        seed.copy_from_slice(&bytes[32..]);
        (word(0) == MAGIC).then(|| Block {
            heap: word(8),
            windows: word(24),
            seed: (word(16) != 0).then_some(seed),
        })
    }
}
