//! Starts with only a way to receive, is handed a shared ring, and reads from
//! it until its access is revoked.
#![no_std]
#![no_main]

use user::channel::{Consumer, MESSAGE};
use user::{RING, map, println, receive, signal};

// The one capability slot the kernel fills in; it must match `kmain.rs`.
const CHANNEL: u64 = 0;

user::program!(main);

fn take_capability() -> u64 {
    let (_, slot) = receive(CHANNEL).expect("receive");
    slot.expect("no capability came with the message")
}

fn main(_: usize) {
    println!("consumer: started");
    let memory = take_capability();
    let ready = take_capability();
    let space = take_capability();
    println!("consumer: was handed capabilities in slots {memory}, {ready} and {space}");
    // `ready` came with the wait right only, so this must be refused.
    println!(
        "consumer: signal with a wait-only capability: {:?}",
        signal(ready)
    );

    map(memory, RING).expect("map");
    // SAFETY: RING is the shared page just mapped, zeroed when it was created.
    let mut channel = unsafe { Consumer::new(RING, ready, space) };
    let mut buffer = [0; MESSAGE];
    let mut last = [0; MESSAGE];
    let mut last_length = 0;
    let mut count = 0;
    loop {
        let length = channel.receive(&mut buffer).expect("receive");
        if length == 0 {
            break;
        }
        count += 1;
        last = buffer;
        last_length = length;
    }
    let last = core::str::from_utf8(&last[..last_length]).unwrap_or("?");
    println!("consumer: received {count} messages through the ring, the last \"{last}\"");

    // Keep reading in a loop, possibly on another core while the producer
    // revokes access: the kernel has to stop this core too.
    println!("consumer: polling the shared page until access is revoked");
    loop {
        // SAFETY: none once access is revoked; that is the point.
        unsafe { (RING as *const u32).read_volatile() };
    }
}
