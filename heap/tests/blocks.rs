//! The heap's books against a model, in memory of the host.

use std::alloc::Layout;
use std::collections::BTreeMap;

use nacre_heap::{Blocks, PAGE, RUN, largest_object};

/// A heap in a block of host memory that stands for the program's addresses.
struct Heap {
    blocks: Blocks,
    base: usize,
    room: usize,
    memory: Layout,
    /// Live blocks: address to layout and the byte written in it.
    live: BTreeMap<usize, (Layout, u8)>,
    held: usize,
}

impl Heap {
    fn new(room: usize) -> Self {
        let memory = Layout::from_size_align(room, PAGE).unwrap();
        // SAFETY: the size is not zero.
        let base = unsafe { std::alloc::alloc(memory) } as usize;
        assert_ne!(base, 0);
        Self { blocks: Blocks::new(base), base, room, memory, live: BTreeMap::new(), held: 0 }
    }

    fn allocate(&mut self, size: usize, align: usize, mark: u8) -> Option<usize> {
        let layout = Layout::from_size_align(size, align).unwrap();
        let limit = self.base + self.room;
        let at = self.blocks.allocate(layout, &mut |blocks, bytes| {
            let bytes = bytes.next_multiple_of(PAGE);
            let fits = blocks.end() + bytes <= limit;
            if fits {
                // SAFETY: inside this heap's own block, not yet given out.
                unsafe { blocks.mapped(bytes) };
            }
            fits
        }) as usize;
        if at == 0 {
            return None;
        }
        assert_eq!(at % align, 0, "{size} bytes at {align}");
        assert!(at >= self.base && at + size <= self.blocks.end(), "outside the heap");
        let before = self.live.range(..=at).next_back();
        assert!(before.is_none_or(|(&from, (l, _))| from + l.size() <= at), "over the block before");
        let after = self.live.range(at..).next();
        assert!(after.is_none_or(|(&from, _)| at + size <= from), "over the block after");
        // SAFETY: the block is at least `size` bytes of this heap's memory.
        unsafe { std::ptr::write_bytes(at as *mut u8, mark, size) };
        self.live.insert(at, (layout, mark));
        self.held += size;
        Some(at)
    }

    fn free(&mut self, at: usize) {
        let (layout, mark) = self.live.remove(&at).unwrap();
        // SAFETY: a live block of this heap, not used after.
        let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, layout.size()) };
        assert!(bytes.iter().all(|&b| b == mark), "something wrote over a block");
        // SAFETY: allocated with this layout and freed once.
        unsafe { self.blocks.free(at as *mut u8, layout) };
        self.held -= layout.size();
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.base as *mut u8, self.memory) };
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[test]
fn random_allocations_keep_apart_and_aligned() {
    for seed in 1..40u64 {
        let mut heap = Heap::new(64 << 20);
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        for n in 0..4000 {
            if heap.live.is_empty() || random.below(5) < 3 {
                let size = match random.below(10) {
                    0..=5 => 1 + random.below(128),
                    6..=8 => 1 + random.below(2048),
                    _ => 1 + random.below(40_000),
                };
                let align = 1 << random.below(13);
                heap.allocate(size, align, n as u8).expect("room");
            } else {
                let at = *heap.live.keys().nth(random.below(heap.live.len())).unwrap();
                heap.free(at);
            }
        }
        for at in heap.live.keys().copied().collect::<Vec<_>>() {
            heap.free(at);
        }
    }
}

#[test]
fn no_byte_is_skipped_for_good() {
    // A small block and then a large one of its class's size, over and over:
    // each pair skipped most of the second's size before the first.
    let mut heap = Heap::new(64 << 20);
    for _ in 0..1000 {
        heap.allocate(16, 8, 1).unwrap();
        heap.allocate(1024, 8, 2).unwrap();
        heap.allocate(5000, 8, 3).unwrap();
    }
    // Every byte below the unused end is in a block or in a free list: take
    // each list to its end and add up.
    let used = heap.blocks.used_to() - heap.base;
    let rounded: usize = heap
        .live
        .values()
        .map(|(l, _)| if l.size() <= 2048 { l.size().next_power_of_two().max(16) } else { l.size().next_multiple_of(PAGE) })
        .sum();
    let mut listed = 0;
    for size in (4..=11).rev().map(|shift| 1 << shift) {
        loop {
            let end = heap.blocks.used_to();
            heap.allocate(size, 8, 4).unwrap();
            if heap.blocks.used_to() != end {
                break;
            }
            listed += size;
        }
    }
    assert_eq!(rounded + listed, used, "bytes that no allocation can have");
}

#[test]
fn a_heap_with_no_more_room_answers_null_and_goes_on() {
    let mut heap = Heap::new(2 * PAGE);
    let first = heap.allocate(16, 8, 1).unwrap();
    assert_eq!(heap.allocate(3 * PAGE, 8, 2), None);
    // Nothing was lost to the refusal.
    let mut small = 0;
    while heap.allocate(16, 8, 3).is_some() {
        small += 1;
    }
    assert_eq!(small + 1, 2 * PAGE / 16);
    heap.free(first);
    assert_eq!(heap.allocate(16, 8, 4), Some(first));
}

#[test]
fn small_blocks_of_every_size_by_turns_leave_nothing_unused() {
    // Each aligned to its own size in turn, which skipped nearly half.
    let mut heap = Heap::new(64 << 20);
    let mut asked = 0;
    for _ in 0..4000 {
        for size in [16, 256, 32, 128, 64, 1024, 2048] {
            heap.allocate(size, 8, 1).unwrap();
            asked += size;
        }
    }
    let used = heap.blocks.used_to() - heap.base;
    assert!(used <= asked + 8 * RUN, "{used} bytes used for {asked}");
}

#[test]
fn a_program_that_holds_little_uses_little() {
    let mut heap = Heap::new(1 << 20);
    for shift in 4..=11 {
        heap.allocate(1 << shift, 8, 1).unwrap();
    }
    // A run for each size it uses, and no page for each.
    let used = heap.blocks.used_to() - heap.base;
    assert!(used <= 8 * RUN + 2048, "{used}");
}

#[test]
fn where_there_is_room_for_a_block_and_not_for_a_run_it_is_given() {
    let mut heap = Heap::new(PAGE);
    // SAFETY: inside this heap's own block; less than a run.
    unsafe { heap.blocks.mapped(RUN - 16) };
    let mut given = 0;
    loop {
        let layout = Layout::from_size_align(16, 8).unwrap();
        if heap.blocks.allocate(layout, &mut |_, _| false).is_null() {
            break;
        }
        given += 1;
    }
    assert_eq!(given, (RUN - 16) / 16);
}

#[test]
fn a_free_large_block_is_not_given_where_it_is_not_aligned() {
    let mut heap = Heap::new(1 << 20);
    // Two neighbours, one of which lies at an odd page, each kept apart from
    // what follows.
    let align = 2 * PAGE;
    let first = heap.allocate(PAGE, PAGE, 1).unwrap();
    let second = heap.allocate(PAGE, PAGE, 2).unwrap();
    heap.allocate(PAGE, PAGE, 3).unwrap();
    let odd = if first.is_multiple_of(align) { second } else { first };
    assert_ne!(odd % align, 0);
    heap.free(odd);
    let at = heap.allocate(PAGE, align, 4).unwrap();
    assert_ne!(at, odd);
}

#[test]
fn free_neighbours_become_one_and_no_page_is_lost() {
    // In every order of release: the three pages serve three pages again.
    for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
        let mut heap = Heap::new(1 << 20);
        let blocks = [1, 2, 3].map(|mark| heap.allocate(PAGE, 8, mark).unwrap());
        heap.allocate(PAGE, 8, 4).unwrap();
        for n in order {
            heap.free(blocks[n]);
        }
        let end = heap.blocks.used_to();
        assert_eq!(heap.allocate(3 * PAGE, 8, 5), Some(blocks[0]), "{order:?}");
        assert_eq!(heap.blocks.used_to(), end);
    }
}

/// A heap grown as `rt/src/heap.rs` grows one, filled a page at a time until
/// its budget of `limit` pages gives no more: the objects it took after the
/// `reserve` pages of the start, and the pages left unmapped.
fn filled_to_the_end(limit: usize, reserve: usize) -> (usize, usize) {
    let (mut left, mut growth, mut objects) = (limit, 16, 0);
    let cost = |pages: usize| pages + pages.div_ceil(512);
    let mut grow = |needed: usize, objects: &mut usize| {
        let taken = largest_object(growth, needed, usize::MAX, |pages| cost(pages) <= left);
        if let Some(pages) = taken {
            left -= cost(pages);
            growth *= 2;
            *objects += 1;
        }
        taken
    };
    let mut mapped = grow(reserve, &mut objects).expect("the start");
    objects = 0;
    let mut used = 0;
    loop {
        if used == mapped {
            match grow(1, &mut objects) {
                Some(pages) => mapped += pages,
                None => return (objects, left),
            }
        }
        used += 1;
    }
}

/// The file service's three budgets, less what is not heap: to the last page or
/// two, in few objects. Mapping only what a request needs, once the doubled
/// size did not fit, took one object and one capability slot a page.
#[test]
fn the_end_of_a_budget_takes_few_objects() {
    for budget in [8192, 12288, 16384] {
        let (objects, left) = filled_to_the_end(budget - 640, 3072);
        assert!(objects <= 17 && left <= 2, "{budget} pages: {objects} objects, {left} pages left");
    }
}

#[test]
fn the_largest_object_that_fits() {
    let mut tried = Vec::new();
    let taken = largest_object(64, 5, 1000, |pages| {
        tried.push(pages);
        pages <= 10
    });
    assert_eq!((taken, tried), (Some(8), vec![64, 32, 16, 8]));
    // Down to what is needed, and no further.
    let mut tried = Vec::new();
    let taken = largest_object(64, 24, 1000, |pages| {
        tried.push(pages);
        false
    });
    assert_eq!((taken, tried), (None, vec![64, 32, 24]));
    // Nothing over the room, and nothing where the need is over it.
    assert_eq!(largest_object(64, 5, 20, |_| true), Some(16));
    assert_eq!(largest_object(64, 21, 20, |_| true), None);
}
