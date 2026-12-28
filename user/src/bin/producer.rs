//! Hands the consumer a shared ring, sends messages through it, then revokes
//! the consumer's access.
#![no_std]
#![no_main]

use core::fmt::Write;

use ring::{Client, Descriptor, Pool};
use user::link::{BUFFER, BUFFERS, COMPLETE, Doorbell, OP_END, OP_MESSAGE, SUBMIT};
use user::rights::{READ, SIGNAL, WAIT, WRITE};
use user::{Line, Message, NEVER, RING, derive, guarded, link, map, println, revoke};

// Capability slots the root task fills in; they must match `root.rs`.
const CHANNEL: u64 = 0;
const MEMORY: u64 = 1;
const READY: u64 = 2;
const SPACE: u64 = 3;

/// More than the ring holds, so it has to wait for the consumer.
const MESSAGES: u32 = 12;

user::program!(main);

type Link = Client<Doorbell>;

/// Which buffers are free, one bit each.
const ALL: u32 = (1 << BUFFERS) - 1;

/// Takes completions, which return buffers, until `wanted` of them are free.
fn reap(link: &mut Link, free: &mut u32, wanted: impl Fn(u32) -> bool) {
    while !wanted(*free) {
        let done = link.complete().expect("complete");
        // A buffer comes back once, and only one we gave out.
        let bit = 1u32
            .checked_shl(done.tag as u32)
            .filter(|_| done.tag < BUFFERS as u64);
        let bit = bit.expect("completion for a buffer that does not exist");
        assert!(*free & bit == 0, "buffer completed twice");
        *free |= bit;
    }
}

/// Copies `message` into a free buffer and submits it, waiting for the ring or
/// a buffer if it must.
fn send(link: &mut Link, pool: &Pool, free: &mut u32, opcode: u32, message: &[u8]) {
    reap(link, free, |free| free != 0);
    let buffer = free.trailing_zeros();
    let offset = buffer as u64 * BUFFER as u64;
    pool.write(offset, message).expect("write");
    let descriptor = Descriptor {
        opcode,
        tag: buffer as u64,
        offset,
        length: message.len() as u32,
        ..Descriptor::default()
    };
    link.submit(&descriptor).expect("submit");
    *free &= !(1 << buffer);
}

fn main(_: usize) {
    println!("producer: started");
    map(MEMORY, RING.at(4096)).expect("map");
    // Ring accesses on this machine are guarded. Arm before the first one.
    guarded::arm().expect("set the recovery range");
    // SAFETY: RING is the zeroed page just mapped, shared only with the consumer.
    let (page, pool) = unsafe { (link::page(), link::pool()) };
    // The header has to be there before the consumer can look at it.
    ring::init(page, SUBMIT, COMPLETE).expect("init");
    // The consumer gets only the rights listed: it can wait on `ready` but not
    // signal it, and signal `space` but not wait on it. All three go in one
    // message, moved: they are children of what the producer keeps, so
    // revoking the producer's capabilities still takes them back.
    let memory = derive(MEMORY, READ | WRITE, 0).expect("derive");
    let ready = derive(READY, WAIT, 0).expect("derive");
    let space = derive(SPACE, SIGNAL, 0).expect("derive");
    let handover = Message::new(0, [0; 4])
        .with_capabilities(&[memory as u16, ready as u16, space as u16], true);
    user::send(CHANNEL, &handover, NEVER).expect("send");

    let bell = Doorbell {
        wait: SPACE,
        signal: READY,
    };
    let mut link = Client::attach(page, bell, link::poll()).expect("attach");
    let mut free = ALL;
    for n in 1..=MESSAGES {
        let mut text = Line::new();
        let _ = write!(text, "message {n}");
        send(&mut link, &pool, &mut free, OP_MESSAGE, text.as_bytes());
    }
    send(&mut link, &pool, &mut free, OP_END, b"");
    // Every buffer back means the consumer has finished with every message.
    reap(&mut link, &mut free, |free| free == ALL);

    let revoked = revoke(MEMORY).expect("revoke");
    println!("producer: all {MESSAGES} delivered; revoked {revoked} capability to the shared page");
}

const _: () = assert!(user::mapping::apart(&[user::SPOTS]));
