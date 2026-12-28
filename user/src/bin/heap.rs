//! Uses the heap: vectors, strings, a map, a large block, reuse after freeing,
//! and a request over its memory limit that must fail cleanly.
#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Addr;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use user::{
    BUDGET, Error, allocate, allocate_from, create_endpoint, create_notification, delete, derive,
    destroy, domain_create, domain_end, heap, map, map_into, println, split,
};

user::program!(main);

/// A domain whose address space has a page mapped in each of twenty
/// gigabytes, so 41 page tables: more than one hold of the kernel's lock
/// walks, so its end is finished in steps, by a thread the kernel makes for
/// it or by the `DESTROY` of its budget (`docs/limits.md` 4.3). The domain's
/// capability and the page's.
fn wide(budget: u64) -> (u64, u64) {
    const GIB: u64 = 1 << 30;
    let child = domain_create(budget, "wide").expect("a domain");
    let page = allocate_from(budget, 1).expect("a page");
    for k in 0..20 {
        let at = 0x4000_0000_0000 + (k + 8) * GIB;
        map_into(child, page, Addr::fixed(at as usize), abi::access::READ_ONLY).expect("map into the domain");
    }
    (child, page)
}

fn wide_domains() {
    // Ended, and left to free itself: its budget has every table's page back
    // once it has, and not before.
    let budget = split(BUDGET, 120).expect("split");
    let (child, _) = wide(budget);
    assert_eq!(allocate_from(budget, 100), Err(Error::OutOfMemory));
    domain_end(child).expect("end the domain");
    let mut tries = 0u64;
    let large = loop {
        match allocate_from(budget, 100) {
            Ok(large) => break large,
            Err(Error::OutOfMemory) => tries += 1,
            Err(other) => panic!("allocate: {other:?}"),
        }
        assert!(tries < 50_000_000, "the domain's page tables never came back");
    };
    delete(large).expect("delete");
    destroy(budget).expect("destroy");
    // Ended, and its budget destroyed at once: the `DESTROY` takes the steps.
    let before = split(BUDGET, 0).and_then(delete);
    assert_eq!(before, Ok(()));
    let budget = split(BUDGET, 120).expect("split");
    let (child, _) = wide(budget);
    domain_end(child).expect("end the domain");
    destroy(budget).expect("destroy");
    // All 120 pages are ours again: they can be split off once more.
    let again = split(BUDGET, 120).expect("the pages came back");
    destroy(again).expect("destroy");
    println!("heap: two domains of 41 page tables each ended and freed in steps");
}

/// Mappings without a limit (`docs/limits.md` 4.2): a domain is mapped into
/// until its budget cannot pay for another page of records, and ended with
/// all of them; and a capability mapped 300 times here is deleted, which the
/// kernel does sixteen mappings a hold.
fn many_mappings() {
    const PAGE: u64 = 4096;
    const GIB: u64 = 1 << 30;
    let budget = split(BUDGET, 40).expect("split");
    let child = domain_create(budget, "many").expect("a domain");
    let page = allocate(1).expect("a page");
    let mut mapped = 0u64;
    let edge = loop {
        let at = 0x4000_0000_0000 + GIB + mapped * PAGE;
        match map_into(child, page, Addr::fixed(at as usize), abi::access::READ_ONLY) {
            Ok(()) => mapped += 1,
            Err(error) => break error,
        }
        assert!(mapped < 100_000, "a budget of 40 pages paid for 100 000 mappings");
    };
    assert_eq!(edge, Error::OutOfMemory);
    assert!(mapped > 1_000, "only {mapped} mappings for 40 pages");
    // The budget is at its edge: nothing more comes from it.
    assert_eq!(allocate_from(budget, 1), Err(Error::OutOfMemory));
    domain_end(child).expect("end the domain");
    destroy(budget).expect("destroy");
    let again = split(BUDGET, 40).expect("the pages came back");
    destroy(again).expect("destroy");

    let through = derive(page, abi::rights::ALL, 0).expect("derive");
    let base = 0x4000_0000_0000 + 40 * GIB;
    for k in 0..300 {
        map(through, Addr::fixed((base + k * PAGE) as usize)).expect("map");
    }
    // One page, 300 times.
    // SAFETY: both addresses were mapped just above, writable, to one page
    // nothing else uses.
    unsafe {
        ((base + 7 * PAGE) as *mut u64).write_volatile(0x6e61_6372_65);
        assert_eq!(((base + 299 * PAGE) as *const u64).read_volatile(), 0x6e61_6372_65);
    }
    delete(through).expect("delete");
    // Every place is free again, and the page is still ours.
    for k in [0, 150, 299] {
        map(page, Addr::fixed((base + k * PAGE) as usize)).expect("map where it was");
    }
    // SAFETY: mapped just above; the page is as it was left.
    assert_eq!(unsafe { (base as *const u64).read_volatile() }, 0x6e61_6372_65);
    delete(page).expect("delete");
    println!(
        "heap: a domain mapped into to its budget's edge ({mapped} mappings) and ended; \
         a capability mapped 300 times deleted"
    );
}

/// How many slots of this program's table hold nothing: found by deriving
/// the budget into every one that will take it, and deleting those again.
fn free_slots() -> usize {
    let mut made = [0u64; abi::SLOTS];
    let mut count = 0;
    while let Ok(slot) = derive(BUDGET, abi::rights::ALL, 0) {
        made[count] = slot;
        count += 1;
    }
    for &slot in &made[..count] {
        delete(slot).expect("delete");
    }
    count
}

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

    // A budget of 100 pages split from ours: a 50-page object costs 51, and
    // the first object a page more, for the chunk it is kept in. That leaves
    // 48, room for one of 47 pages and nothing more.
    let child = split(BUDGET, 100).expect("split");
    allocate_from(child, 50).expect("allocate from the split budget");
    assert_eq!(allocate_from(child, 60), Err(Error::OutOfMemory));
    assert_eq!(allocate_from(child, 48), Err(Error::OutOfMemory));
    allocate_from(child, 47).expect("allocate the rest");
    assert_eq!(allocate_from(child, 1), Err(Error::OutOfMemory));

    // Endpoints and notifications are paid for too: a budget of nothing can
    // make none; one page holds a chunk of them, and deleting them all gives
    // the page back for the next ones.
    let empty = split(BUDGET, 0).expect("split nothing");
    assert_eq!(create_endpoint(empty), Err(Error::OutOfMemory));
    let small = split(BUDGET, 1).expect("split a page");
    for _ in 0..2 {
        let made: Vec<u64> = (0..20)
            .map(|k| {
                if k % 2 == 0 {
                    create_endpoint(small)
                } else {
                    create_notification(small)
                }
                .expect("create within the page")
            })
            .collect();
        for slot in made {
            delete(slot).expect("delete");
        }
    }
    assert_eq!(delete(small), Ok(()));
    assert_eq!(delete(small), Err(Error::NoCapability));

    wide_domains();
    many_mappings();

    // A block larger than 2 MiB, which was the most one memory object held
    // and so the most the heap grew by at once: one object now.
    let slots = free_slots();
    let block = alloc::vec![3u8; 700 * 4096];
    assert!(block.iter().step_by(4096).all(|&x| x == 3) && block[block.len() - 1] == 3);
    assert_eq!(slots - free_slots(), 1, "the block took more than one memory object");
    drop(block);

    let mut huge: Vec<u8> = Vec::new();
    let refused = huge.try_reserve_exact(8 << 20).is_err();
    println!(
        "heap: vectors, strings, a map and a 512 KiB block all fine; {} KiB mapped, \
         reused after freeing; a block of 2800 KiB in one object; split budget enforced; \
         objects paid for and given back; 8 MiB over the limit {}",
        before / 1024,
        if refused { "refused" } else { "GRANTED" },
    );
}
