//! Hands the consumer a shared ring, sends messages through it, then revokes
//! the consumer's access.
#![no_std]
#![no_main]

use core::fmt::Write;

use user::channel::Producer;
use user::rights::{READ, SIGNAL, WAIT, WRITE};
use user::{Line, RING, map, println, revoke, send, send_capability};

// Capability slots the kernel fills in; they must match `kmain.rs`.
const CHANNEL: u64 = 0;
const MEMORY: u64 = 1;
const READY: u64 = 2;
const SPACE: u64 = 3;

/// More than the ring holds, so it has to wait for the consumer.
const MESSAGES: u32 = 12;

user::program!(main);

fn main(_: usize) {
    println!("producer: started");
    map(MEMORY, RING).expect("map");
    // The consumer gets only the rights listed: it can wait on `ready` but not
    // signal it, and signal `space` but not wait on it.
    send_capability(CHANNEL, 0, MEMORY, READ | WRITE).expect("send");
    send_capability(CHANNEL, 0, READY, WAIT).expect("send");
    send_capability(CHANNEL, 0, SPACE, SIGNAL).expect("send");

    // SAFETY: RING is the zeroed page just mapped, shared only with the consumer.
    let mut channel = unsafe { Producer::new(RING, READY, SPACE) };
    for n in 1..=MESSAGES {
        let mut text = Line::new();
        let _ = write!(text, "message {n}");
        channel.send(text.as_bytes()).expect("send");
    }
    // An empty message marks the end.
    channel.send(b"").expect("send");
    channel.flush().expect("flush");

    let revoked = revoke(MEMORY).expect("revoke");
    println!("producer: all {MESSAGES} delivered; revoked {revoked} capability to the shared page");
    send(CHANNEL, 1).expect("send");
}
