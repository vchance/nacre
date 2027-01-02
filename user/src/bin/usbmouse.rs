//! A USB boot mouse (`docs/design-ui.md` 4.1, stage 5): the reports of its
//! interrupt endpoint, over a pipe session to `xhci`, become movements and
//! buttons that the console takes (`nacre_usb::hid::mouse_report`). No report
//! descriptor is read, and so there is no wheel.
//!
//! It holds no device and no DMA space, and of the console only the one
//! capability that may send `POINTER`: it moves and presses, and reads
//! nothing. The root task starts it only for the port the owner named
//! (`usb-mouse=`).
//!
//! One transfer is under way at a time, and no sooner than [`PACE_NS`] after
//! the one before: a device that floods is read at that rate. A mouse that
//! leaves, and a driver that ends for any reason it can see, releases its
//! buttons; for one that dies the root task tells the console.
#![no_std]
#![no_main]

use console::protocol::{Pointer, Reply, Request};
use nacre_usb::hid::{MOUSE_BYTES, mouse_report};
use nacre_usb::request::Setup;
use ring::Descriptor;
use user::link::usb::{
    disk::{AGAIN, FAILED, READY}, keyboard::{ALIVE, CONSOLE, DOORBELL, REPORT, XHCI}, status, CLEAR, CLEAR_LEAST_NS, IN,
    LIMIT_MOST_NS,
};
use user::terminal::{from_message, to_message};
use user::{call, clock, println, signal, slots};

#[path = "usbmouse/session.rs"]
mod session;
use session::{BEAT_NS, Over, Session, Stop, attach, report};

user::program!(main);

/// Between two transfers, at least.
const PACE_NS: u64 = 4_000_000;
/// Well below the time after which the root task takes a driver that says
/// nothing for hung.
const CONSOLE_NS: u64 = 1_800_000_000;
/// Failed transfers in a row after which the mouse is given up.
const ERRORS_MOST: u32 = 8;

/// The console, told where the mouse went; `Err`: it does not take it.
fn send(pointer: Pointer) -> Result<(), Over> {
    let _ = signal(ALIVE);
    let request = to_message(&Request::Pointer(pointer).encode(), None);
    let answer = call(CONSOLE, &request, 0, clock().saturating_add(CONSOLE_NS)).map_err(|_| Over)?;
    match Reply::decode(&from_message(&answer).0) {
        Ok(Reply::Pointed) => Ok(()),
        _ => {
            println!("usbmouse: the console refused the pointer");
            Err(Over)
        }
    }
}

/// Reads reports until the mouse is gone.
fn serve(session: &mut Session) -> Result<core::convert::Infallible, Over> {
    let mut reading = None;
    let mut next_read = 0;
    let mut errors = 0;
    let mut buttons = 0;
    loop {
        let now = clock();
        if reading.is_none() && now >= next_read {
            next_read = now.saturating_add(PACE_NS);
            reading = Some(session.submit(Descriptor {
                opcode: IN,
                offset: 0,
                length: session.length,
                inline: [u64::from(session.endpoint), LIMIT_MOST_NS, 0, 0],
                ..Descriptor::default()
            })?);
        }
        let mut until = now.saturating_add(BEAT_NS);
        if reading.is_none() {
            until = until.min(next_read);
        }
        let Some(done) = session.next(until)? else {
            continue;
        };
        if Some(done.tag) != reading {
            continue;
        }
        reading = None;
        match done.flags {
            status::OK => {
                errors = 0;
                let mut bytes = [0; MOUSE_BYTES];
                let length = (done.length as usize).min(MOUSE_BYTES);
                session.report_bytes(&mut bytes[..length]);
                let Some(motion) = mouse_report(&bytes[..length]) else {
                    continue;
                };
                if motion.buttons != buttons || motion.dx != 0 || motion.dy != 0 {
                    buttons = motion.buttons;
                    send(Pointer { dx: i16::from(motion.dx), dy: i16::from(motion.dy), buttons, gone: false })?;
                }
            }
            // It did not move for as long as a request may wait.
            status::TIMEOUT => {}
            status::GONE => return Err(Over),
            how => {
                errors += 1;
                if errors > ERRORS_MOST {
                    println!("usbmouse: the mouse's transfers keep failing");
                    return Err(Over);
                }
                if how == status::STALL || how == status::HALTED {
                    let endpoint = u64::from(session.endpoint);
                    session.submit(Descriptor {
                        opcode: CLEAR,
                        inline: [endpoint, CLEAR_LEAST_NS, 0, 0],
                        ..Descriptor::default()
                    })?;
                    next_read = clock().saturating_add(100_000_000);
                }
            }
        }
    }
}

/// What says that there is no mouse: nothing held, and no arrow.
const GONE: Pointer = Pointer { dx: 0, dy: 0, buttons: 0, gone: true };

fn run(interface: u8) -> Result<(), Stop> {
    let mut session = attach(MOUSE_BYTES)?;
    let gone = |_| Stop::Failed("the mouse left as it was set up");
    // The boot protocol, which this driver is written for, or nothing.
    let how = session.control(Setup::set_boot_protocol(interface)).map_err(gone)?;
    if how != status::OK {
        return Err(Stop::Failed("the mouse does not take the boot protocol"));
    }
    // What an earlier driver left down in the console is up.
    send(GONE).map_err(|_| Stop::Failed("the console does not answer"))?;
    report(READY);
    let Err(Over) = serve(&mut session);
    let _ = send(GONE);
    println!("usbmouse: the mouse is gone");
    Ok(())
}

fn main(argument: usize) {
    for slot in [CONSOLE, XHCI, DOORBELL, REPORT, ALIVE] {
        slots::reserve(slot);
    }
    match run(argument as u8) {
        Ok(()) => {}
        Err(Stop::Again) => report(AGAIN),
        Err(Stop::Failed(what)) => {
            println!("usbmouse: {what}");
            report(FAILED);
        }
    }
}

const _: () = assert!(user::mapping::apart(&[session::SPOTS]));
