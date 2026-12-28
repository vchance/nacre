//! Starts with only a way to receive, is handed a shared ring, and reads from
//! it until its access is revoked: first through a guarded copy, which fails
//! and leaves it running, with the mapping's unmap notice to say why
//! (`docs/ipc.md` 4.15), and then once plainly, which ends it.
#![no_std]
#![no_main]

use ring::{Descriptor, Server};
use user::link::{self, Doorbell, MESSAGE, OP_END, OP_MESSAGE};
use user::{
    BUDGET, NEVER, RING, create_notification, create_reply, delete, guarded, map_with_notice,
    println, receive, signal, wait_until,
};

const PAGE: usize = 4096;

// The one capability slot the root task fills in; it must match `root.rs`.
const CHANNEL: u64 = 0;

user::program!(main);

fn main(_: usize) {
    println!("consumer: started");
    // A reply object is what a receive needs; this program is never called,
    // but it takes the three capabilities the producer sends in one message.
    let reply = create_reply(BUDGET).expect("create a reply object");
    let got = receive(CHANNEL, reply, 3, NEVER).expect("receive");
    let [memory, ready, space] = [0, 1, 2].map(|k| {
        let slot = got.message.slots[k];
        assert!(slot != user::NO_SLOT, "a capability is missing");
        u64::from(slot)
    });
    println!("consumer: was handed capabilities in slots {memory}, {ready} and {space}");
    // `ready` came with the wait right only, so this must be refused.
    println!(
        "consumer: signal with a wait-only capability: {:?}",
        signal(ready)
    );

    // The kernel says when the page is taken away, and a guarded copy from
    // it then fails where a plain read would be the end of this program.
    let gone = create_notification(BUDGET).expect("create a notification");
    guarded::arm().expect("set the recovery range");
    map_with_notice(memory, RING.at(4096), gone, 1).expect("map");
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
    let mut word = [0u8; 4];
    let lost = loop {
        // SAFETY: the shared page while it is mapped, and nothing after.
        if let Err(lost) = unsafe { guarded::copy_in(RING.here() as *const u8, &mut word) } {
            break lost;
        }
    };
    // The rule of `user::guarded`: a failed copy says a byte was not there,
    // not why. Inside the mapping, the session is closed by deleting the
    // capability, and only then is the notice looked for, without waiting:
    // a mapping that was still there would never have sent one otherwise.
    if !lost.within(RING.here(), PAGE) {
        println!("consumer: WRONG, a copy failed at {:#x}, outside the page", lost.address);
        return;
    }
    let _ = delete(memory);
    match wait_until(gone, 0, 0) {
        Ok(1) => println!("consumer: access revoked, told"),
        told => println!("consumer: WRONG, the unmap notice gave {told:?}"),
    }
    // And without the guard, as before: the kernel ends it.
    loop {
        // SAFETY: none once access is revoked; that is the point.
        unsafe { (RING.here() as *const u32).read_volatile() };
    }
}

const _: () = assert!(user::mapping::apart(&[user::SPOTS]));
