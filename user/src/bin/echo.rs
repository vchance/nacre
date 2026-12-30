//! A server: answers every call it receives with a message built from the
//! request and the badge of the capability it came through, until each of
//! its clients has said it is done. One `REPLY_RECEIVE` per call, so a busy
//! server is in the kernel once per request.
#![no_std]
#![no_main]

use user::link::echo::{BAD, DONE, DONE_REPLY, ECHO, ECHO_REPLY, MAGIC};
use user::{BUDGET, Message, NEVER, create_reply, println, receive, reply, reply_receive};

/// The capability slot the root task fills in; it must match `root.rs`.
const SERVICE: u64 = 0;

user::program!(main);

/// The answer to one request: its label and words, and `badge`.
fn answer(request: &Message, badge: u64, served: u64) -> Message {
    let [a, b, c, d] = request.words;
    match request.label {
        ECHO => Message::new(ECHO_REPLY, [a, badge, b ^ MAGIC, c.wrapping_add(d)]),
        DONE => Message::new(DONE_REPLY, [served, 0, 0, 0]),
        _ => Message::new(BAD, [0; 4]),
    }
}

/// The argument is how many clients there are.
fn main(clients: usize) {
    println!("echo: serving {clients} clients");
    // One reply object: it answers one call at a time.
    let object = create_reply(BUDGET).expect("create a reply object");
    let (mut served, mut done) = (0, 0);
    let mut incoming = receive(SERVICE, object, 0, NEVER).expect("receive");
    #[cfg(target_arch = "aarch64")]
    let mut clean = true;
    loop {
        // Each request arrives from another domain, on this core or another;
        // what is left here goes with the answer (`user::userreg`).
        #[cfg(target_arch = "aarch64")]
        {
            clean &= user::userreg::clean(user::userreg::ECHO);
            user::userreg::write(user::userreg::ECHO);
        }
        let request = incoming.message;
        if !request.called() {
            println!("echo: WRONG, a message that expects no answer");
        }
        match request.label {
            ECHO => served += 1,
            DONE => done += 1,
            _ => {}
        }
        let response = answer(&request, incoming.badge, served);
        if done == clients {
            reply(object, &response).expect("reply");
            break;
        }
        incoming = reply_receive(SERVICE, object, &response, 0, NEVER).expect("reply_receive");
        if incoming.message.reply_lost() {
            println!("echo: WRONG, a caller went away");
        }
    }
    println!("echo: answered {served} calls from {clients} clients");
    #[cfg(target_arch = "aarch64")]
    user::userreg::report("echo", clean);
}
