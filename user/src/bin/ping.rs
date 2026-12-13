//! Sends numbers to pong and prints what comes back.
#![no_std]
#![no_main]

use user::{println, receive, send};

// Capability slots the kernel fills in; they must match `kmain.rs`.
const REQUESTS: u64 = 0;
const REPLIES: u64 = 1;

user::program!(main);

fn main(_: usize) {
    println!("ping: started");
    // Both must be refused: REQUESTS only allows sending, and slot 5 is empty.
    println!(
        "ping: receive on a send-only capability: {:?}",
        receive(REQUESTS)
    );
    println!("ping: send on an empty slot: {:?}", send(5, 1));
    for n in 1..=3 {
        send(REQUESTS, n).expect("send");
        let answer = receive(REPLIES).expect("receive");
        println!("ping: sent {n}, got back {answer}");
    }
    // Zero tells pong to stop.
    send(REQUESTS, 0).expect("send");
}
