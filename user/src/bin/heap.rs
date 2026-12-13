//! Uses the heap: vectors, strings, a map, a large block, reuse after freeing,
//! and a request over its memory limit that must fail cleanly.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use user::{BUDGET, Error, allocate_from, heap, println, split};

user::program!(main);

fn main(_: usize) {
    let numbers: Vec<u64> = (0..50_000).collect();
    assert_eq!(numbers.iter().sum::<u64>(), 50_000 * 49_999 / 2);

    let mut map = BTreeMap::new();
    for i in 0..2_000 {
        map.insert(i, format!("value {i}"));
    }
    map.retain(|k, _| k % 2 == 0);
    assert_eq!(map.len(), 1_000);
    assert_eq!(map[&1234], "value 1234");

    let boxes: Vec<Box<[u8; 100]>> = (0..500).map(|i| Box::new([i as u8; 100])).collect();
    assert!(
        boxes
            .iter()
            .enumerate()
            .all(|(i, b)| b.iter().all(|&x| x == i as u8))
    );

    let mut text = String::new();
    for word in ["capabilities", "all", "the", "way", "down"] {
        text.push_str(word);
        text.push(' ');
    }
    assert_eq!(text.trim_end(), "capabilities all the way down");

    let large = alloc::vec![7u8; 512 * 1024];
    assert!(large.iter().all(|&x| x == 7));
    drop((numbers, map, boxes, large));
    let before = heap::mapped();
    // Everything freed is reused: this must not map more.
    let again = alloc::vec![9u8; 512 * 1024];
    let small: Vec<String> = (0..1_000).map(|i| format!("{i}")).collect();
    assert_eq!(heap::mapped(), before);
    drop((again, small));

    // A budget of 100 pages split from ours: a 50-page object costs 51.
    let child = split(BUDGET, 100).expect("split");
    allocate_from(child, 50).expect("allocate from the split budget");
    assert_eq!(allocate_from(child, 60), Err(Error::OutOfMemory));
    allocate_from(child, 48).expect("allocate the rest");

    let mut huge: Vec<u8> = Vec::new();
    let refused = huge.try_reserve_exact(8 << 20).is_err();
    println!(
        "heap: vectors, strings, a map and a 512 KiB block all fine; {} KiB mapped, \
         reused after freeing; split budget enforced; 8 MiB over the limit {}",
        before / 1024,
        if refused { "refused" } else { "GRANTED" },
    );
}
