//! Starts with only a way to receive, is handed a shared ring, and reads from
//! it until its access is revoked.
#![no_std]
#![no_main]

use ring::{Descriptor, Server};
use user::link::{self, Doorbell, MESSAGE, OP_END, OP_MESSAGE};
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
    // SAFETY: RING is the shared page just mapped; the producer wrote the
    // header before it handed over the capability.
    let (page, pool) = unsafe { (link::page(), link::pool()) };
    let bell = Doorbell {
        wait: ready,
        signal: space,
    };
    let mut link = Server::attach(page, bell, link::poll()).expect("attach");
    let mut buffer = [0; MESSAGE];
    let mut last = [0; MESSAGE];
    let mut last_length = 0;
    let mut count = 0;
    loop {
        let descriptor = link.receive().expect("receive");
        let mut length = 0;
        if descriptor.opcode == OP_MESSAGE {
            // The text is printed, not acted on, but copying is cheap here
            // and the producer may be changing the buffer.
            length = pool.copy_out(&descriptor, &mut buffer).expect("copy");
            count += 1;
            last = buffer;
            last_length = length;
        }
        // Completing hands the buffer back to the producer.
        let done = Descriptor {
            length: length as u32,
            ..descriptor
        };
        link.post(&done).expect("post");
        if descriptor.opcode == OP_END {
            break;
        }
    }
    let last = core::str::from_utf8(&last[..last_length]).unwrap_or("?");
    println!("consumer: received {count} messages through the ring, the last \"{last}\"");
    println!(
        "consumer: {count} messages, {} doorbells",
        link.stats().waits
    );

    // Keep reading in a loop, possibly on another core while the producer
    // revokes access: the kernel has to stop this core too.
    println!("consumer: polling the shared page until access is revoked");
    loop {
        // SAFETY: none once access is revoked; that is the point.
        unsafe { (RING as *const u32).read_volatile() };
    }
}
