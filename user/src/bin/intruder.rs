//! Tries to read the kernel address it is given, which must get it killed.
#![no_std]
#![no_main]

use user::println;

user::program!(main);

fn main(address: usize) {
    println!("intruder: reading kernel memory at {address:#x}");
    // SAFETY: none; this is the attack.
    let value = unsafe { core::ptr::read_volatile(address as *const u8) };
    println!("intruder: read {value}, which should be impossible");
}
