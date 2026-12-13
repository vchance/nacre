//! Answers each number from ping with its square, until it gets zero.
#![no_std]
#![no_main]

use user::{println, receive, send};

// Capability slots the kernel fills in; they must match `kmain.rs`.
const REQUESTS: u64 = 0;
const REPLIES: u64 = 1;

user::program!(main);

fn main(_: usize) {
    println!("pong: started");
    loop {
        let n = receive(REQUESTS).expect("receive");
        if n == 0 {
            break;
        }
        send(REPLIES, n * n).expect("send");
    }
    println!("pong: done");
}
