//! Where children go: in their ranges, apart from each other and from
//! `NOWHERE`, at the largest sizes; and what a child is told.

mod common;

use loader::place::*;
use loader::{Limits, PAGE};
use proptest::prelude::*;

const L: Limits = Limits::NACRE;
const BASE: u64 = L.user_base;
const GIB: u64 = 1 << 30;

fn hash(bytes: &[u8]) -> Seed {
    let mut hasher = nacre_nvme::report::Sha256::new();
    hasher.update(bytes);
    hasher.finish()
}

fn check(random: [u64; 4], image: u64, stack_pages: u64) {
    let span = (BASE, BASE + image);
    let Some(at) = place(random, &L, span, stack_pages) else {
        assert!(image >= IMAGES.1 - IMAGES.0 || stack_pages >= (STACKS.1 - STACKS.0) / PAGE);
        return;
    };
    let image_at = (BASE + at.slide, BASE + at.slide + image);
    let stack = (at.stack_top - stack_pages * PAGE, at.stack_top);
    let heap = (at.heap, at.heap + HEAP_MOST);
    for x in [at.slide, at.stack_top, at.heap] {
        assert_eq!(x % PAGE, 0);
    }
    assert!(image_at.0 >= BASE + IMAGES.0 && image_at.1 <= BASE + IMAGES.1);
    assert!(stack.0 >= BASE + STACKS.0 && stack.1 <= BASE + STACKS.1);
    assert!(heap.0 >= BASE + HEAPS.0 && heap.0 < BASE + HEAPS.1 && heap.1 <= BASE + WINDOWS.0);
    // A page at least is left between one and the next.
    assert!(image_at.1 < stack.0 && stack.1 < heap.0 && heap.1 < at.windows);
    assert_eq!(at.windows % PAGE, 0);
    assert!(at.windows >= BASE + WINDOWS.0 && at.windows < BASE + WINDOWS.1);
    assert!(heap.1 <= at.windows && at.windows + WINDOWS_SPAN <= BASE + 512 * GIB);
    // The addresses the tests expect nothing at.
    for nowhere in [0x4000_bad0_0000, 0x4000_dead_0000] {
        assert!(nowhere < image_at.0);
    }
}

#[test]
fn the_ends_of_the_ranges_and_the_largest_sizes() {
    let whole = IMAGES.1 - IMAGES.0;
    for random in [[0; 4], [u64::MAX; 4]] {
        for image in [PAGE, GIB, whole, whole + PAGE] {
            for stack in [1, 4, 16, (STACKS.1 - STACKS.0) / PAGE, (STACKS.1 - STACKS.0) / PAGE + 1] {
                check(random, image, stack);
            }
        }
    }
}

#[test]
fn a_seed_says_where_each_child_goes_and_gives_each_another() {
    let seed = [7; 32];
    let children: Vec<_> = (0..64).map(|n| derive(&seed, n, hash)).collect();
    for (i, (words, given)) in children.iter().enumerate() {
        assert_ne!(*given, seed);
        // What a child is given says nothing of where it was put.
        assert!(!given.chunks_exact(8).zip(words).any(|(a, b)| a == b.to_le_bytes()));
        for (other_words, other) in &children[i + 1..] {
            assert_ne!(words, other_words);
            assert_ne!(given, other);
        }
    }
    assert_eq!(derive(&seed, 3, hash), children[3]);
    assert_ne!(derive(&[8; 32], 3, hash), children[3]);
}

#[test]
fn a_block_is_read_as_it_was_written() {
    for seed in [None, Some([9; 32])] {
        let block = Block { heap: BASE + HEAPS.0, windows: BASE + WINDOWS.0, seed };
        assert_eq!(Block::read(&block.bytes()), Some(block));
    }
    // Without a seed there is none of one in the bytes.
    assert!(Block { heap: 0, windows: 0, seed: None }.bytes()[16..].iter().all(|&b| b == 0));
    assert_eq!(Block::read(&[0; BLOCK]), None);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn children_go_where_they_may(
        random in any::<[u64; 4]>(),
        pages in prop_oneof![1..1000u64, 1..(1u64 << 25)],
        stack in prop_oneof![1..64u64, 1..(1u64 << 25)],
    ) {
        check(random, pages * PAGE, stack);
    }
}

#[test]
fn a_note_is_at_the_top_of_the_stack_and_above_its_pointer() {
    let image = common::image(BASE, &[common::seg(common::R | common::X, BASE, 8, 8)], &[0; 8]);
    let image = loader::parse(&image, loader::machine::AARCH64, &L).unwrap();
    let stack = loader::Stack::at_default(&L, 2);
    let note = [5; BLOCK];
    let plan = loader::Plan::new(&image, stack, &L).unwrap().with_note(&note).unwrap();
    assert_eq!(plan.stack_top(), stack.top - BLOCK as u64);
    let step = plan.steps().last().unwrap();
    assert_eq!(step.data, note);
    assert_eq!(step.address + step.offset, plan.stack_top());
    for wrong in [&[0; 8][..], &[0; 2 * PAGE as usize]] {
        assert!(loader::Plan::new(&image, stack, &L).unwrap().with_note(wrong).is_err());
    }
}

/// The tables a mapping needs beyond those of its first page, counted one
/// page at a time.
fn counted(at: u64, pages: u64) -> u64 {
    let of = |shift: u32| (0..pages).map(|i| (at + i * PAGE) >> shift).collect::<std::collections::BTreeSet<_>>().len() as u64;
    (of(21) - 1) + (of(30) - 1)
}

#[test]
fn a_mapping_needs_the_tables_that_were_counted_wherever_it_starts() {
    // The image of `large` among them, 769 pages, at every page of a table,
    // and about a table of tables' edge.
    for pages in [1, 2, 511, 512, 513, 769, 1024, 1025] {
        for offset in 0..512 {
            for from in [BASE, BASE + GIB - 512 * PAGE, BASE + GIB - 1536 * PAGE] {
                let at = from + offset * PAGE;
                assert_eq!(new_tables(at, pages), counted(at, pages), "{at:#x} {pages}");
            }
        }
    }
    // From a table's start it is one more; from most pages it is two.
    assert_eq!(new_tables(BASE, 769), 1);
    assert_eq!(new_tables(BASE + 300 * PAGE, 769), 2);
}
