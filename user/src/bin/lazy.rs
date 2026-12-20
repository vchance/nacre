//! A program whose parent gives it memory when it first touches it (root's
//! check of fault handlers, docs/faults.md): the first write finds nothing
//! there, and goes through once the parent has mapped a page and resumed it.
//! Between supervisor faults a pager supplies another page.
//! Its second supervisor fault the parent does not mend, and ends it.
#![no_std]
#![no_main]

use user::link::lazy::{NOWHERE, PAGE_AT};
use user::println;

user::program!(main);

fn main(_: usize) {
    let page = PAGE_AT as *mut u64;
    // SAFETY: nothing of this program's is mapped there: the write faults, and
    // runs again only when its parent has mapped writable memory there, which
    // nothing else refers to.
    let value = unsafe {
        core::ptr::write_volatile(page, 42);
        core::ptr::read_volatile(page)
    };
    println!("lazy: the page is here, and holds {value}");
    let demand = user::link::lazy::REGION_AT as *mut u64;
    // SAFETY: the parent reserves this page before retrying PAGE_AT.
    // The pager supplies a private writable frame on the first store.
    let value = unsafe {
        core::ptr::write_volatile(demand, 73);
        core::ptr::read_volatile(demand)
    };
    println!("lazy: demand page holds {value}");
    // SAFETY: none; nothing is ever mapped there, so this faults and touches
    // nothing.
    unsafe { core::ptr::write_volatile(NOWHERE as *mut u64, 1) };
    println!("lazy: WRONG, the second write went through");
}
