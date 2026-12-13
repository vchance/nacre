//! Calls the echo server many times, checks every answer and that the server
//! saw the badge this client gave itself, and prints how long a round trip
//! took on average. Several run at once, on several cores.
#![no_std]
#![no_main]

use user::link::echo::{DONE, DONE_REPLY, ECHO, ECHO_REPLY, MAGIC};
use user::rights::SEND;
use user::{Message, NEVER, call, clock, derive, println};

/// The capability slot the kernel fills in; it must match `kmain.rs`.
const SERVICE: u64 = 0;
const CALLS: u64 = 1000;
/// What identifies a client to the server; the argument is added to it.
const BADGE: u64 = 0xc11e_0000;

user::program!(main);

/// The argument numbers the client, from 1.
fn main(number: usize) {
    let badge = BADGE + number as u64;
    // A capability that says who is calling, whatever the client sends.
    let service = derive(SERVICE, SEND, badge).expect("derive");
    let mut wrong = 0u64;
    let mut elapsed = 0u64;
    for n in 0..CALLS {
        let (a, b, c, d) = (n, !n, n * 3, n ^ badge);
        let request = Message::new(ECHO, [a, b, c, d]);
        let start = clock();
        let result = call(service, &request, 0, NEVER);
        elapsed += clock() - start;
        let answered = match result {
            Ok(m) => m,
            Err(error) => {
                println!("client: WRONG, call {n} failed: {error:?}");
                return;
            }
        };
        let expected = [a, badge, b ^ MAGIC, c.wrapping_add(d)];
        if answered.label != ECHO_REPLY || answered.words != expected || answered.called() {
            wrong += 1;
        }
    }
    let result = call(service, &Message::new(DONE, [0; 4]), 0, NEVER);
    if result.map(|m| m.label) != Ok(DONE_REPLY) {
        wrong += 1;
    }
    if wrong == 0 {
        println!(
            "client: {CALLS} calls answered, badge {badge:#x}, average round trip {} ns",
            elapsed / CALLS
        );
    } else {
        println!("client: WRONG, {wrong} of {CALLS} calls answered wrongly (badge {badge:#x})");
    }
}
