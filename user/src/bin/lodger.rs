//! A child that is lent an endpoint and has it taken back (root's check of
//! `DOMAIN_GIVE`, `REVOKE` and `DOMAIN_END`). It calls its parent through the
//! lent endpoint, finds that it can no longer, says so through one it keeps,
//! and waits there to be ended: it never exits by itself.
#![no_std]
#![no_main]

use user::link::lodger::{HELLO, LOAN, REPORT, TAKEN};
use user::{Error, Message, NEVER, call, println};

user::program!(main);

fn main(_: usize) {
    let [loan, report] = [LOAN, REPORT];
    match call(loan, &Message::new(HELLO, [0; 4]), 0, NEVER) {
        Ok(m) if m.label == HELLO => {}
        other => println!("lodger: WRONG, the lent endpoint gave {other:?}"),
    }
    // The parent takes the endpoint back after it has answered: this call is
    // refused, or, if it got to the parent's side first, woken as gone.
    let after = loop {
        match call(loan, &Message::new(HELLO, [0; 4]), 0, NEVER) {
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    if matches!(after, Error::NoCapability | Error::Gone) {
        println!("lodger: the endpoint was taken back");
    } else {
        println!("lodger: WRONG, after the revoke the call gave {after:?}");
    }
    let answered = call(report, &Message::new(TAKEN, [0; 4]), 0, NEVER);
    println!("lodger: WRONG, should have been ended, but got {answered:?}");
}
