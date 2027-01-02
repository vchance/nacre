//! `usb`: what is on the USB ports, and the boot option that would name a port.
//! It asks the USB supervisor for the list it keeps (`link::usb::PORT_ASK`) and
//! nothing of any driver or device; it can change no port. Of a device it says
//! the maker's and the product's numbers and no serial number or address.

use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::{Failure as Refusal, System};
use nacre_stick::list::FIRST_WAIT_NS;
use user::link::usb::{verdict, Record, PORT_ASK, PORT_END, PORT_RECORD};
use user::{call, clock, Message};

/// Records read, at most.
const MOST: usize = 64;

/// The records of the list, or `None` if the supervisor does not answer.
fn records(endpoint: u64) -> Option<Vec<Record>> {
    let mut found = Vec::new();
    for at in 0..MOST {
        // The supervisor takes a few calls a pass: any of them may wait for the next.
        let until = clock().saturating_add(FIRST_WAIT_NS);
        let answer = call(endpoint, &Message::new(PORT_ASK, [at as u64, 0, 0, 0]), 0, until).ok()?;
        match answer.label {
            PORT_RECORD => found.push(Record::from_words(answer.words)),
            PORT_END => break,
            _ => return None,
        }
    }
    Some(found)
}

pub fn run(endpoint: u64, out: &mut impl System) -> Result<(), Refusal> {
    let found = records(endpoint).ok_or(Refusal::Said("the USB ports cannot be listed just now; try again"))?;
    if found.is_empty() {
        writeln!(out, "nothing on the USB ports").map_err(|_| Refusal::Print)?;
    }
    for r in &found {
        let idle = |v| matches!(v, verdict::NOT_SERVED | verdict::PART);
        // A device says its other interfaces once; one with nothing else to say is said as not used.
        let passed = r.verdict == verdict::PART
            || (r.verdict == verdict::NOT_SERVED && found.iter().any(|o| o.generation == r.generation && !idle(o.verdict)));
        if !passed {
            line(r, out).map_err(|_| Refusal::Print)?;
        }
    }
    Ok(())
}

fn line(r: &Record, out: &mut impl System) -> core::fmt::Result {
    let port = r.path();
    let speed = match r.speed {
        1 => "low speed",
        2 => "full speed",
        3 => "high speed",
        4 => "SuperSpeed",
        _ => "unknown speed",
    };
    write!(out, "port {port}  {:04x}:{:04x}  {speed}  ", r.vendor, r.product)?;
    match r.verdict {
        verdict::STORAGE => writeln!(out, "a stick or disk"),
        verdict::KEYBOARD => writeln!(out, "keyboard, used"),
        verdict::MOUSE => writeln!(out, "mouse, used"),
        verdict::ECM => writeln!(out, "network adapter (CDC-ECM), used"),
        verdict::NCM => writeln!(out, "network adapter (CDC-NCM), used"),
        verdict::HUB => writeln!(out, "hub"),
        verdict::UNNAMED_KEYBOARD => writeln!(out, "keyboard, not used: usb-keyboard={port} names it"),
        verdict::UNNAMED_MOUSE => writeln!(out, "mouse, not used: usb-mouse={port} names it"),
        verdict::UNNAMED_ECM => writeln!(out, "network adapter (CDC-ECM), not used: usb-net={port} names it"),
        verdict::UNNAMED_NCM => writeln!(out, "network adapter (CDC-NCM), not used: usb-net={port} names it"),
        verdict::SECOND => writeln!(out, "a second of its kind, not used"),
        verdict::ADAPTERS_PORT => writeln!(out, "not used: the port is kept for a network adapter"),
        _ => writeln!(out, "not used"),
    }
}
