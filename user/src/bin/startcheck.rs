//! A program for the tests of starting one with arguments, from the image or
//! from a file (`docs/design-posix.md` stage 1). It says what it was started
//! with and does what its first argument names.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::print_bytes;
use user::link::shell::LENT_CONSOLE;
use user::start::{self, Start};
use user::mapping::Spot;
use user::terminal::{Client, Input};
use user::{Error, delete, derive, rights};

/// Only its address is looked at: where this program's windows are.
const WINDOW: user::mapping::Spot = user::spot!(0, 1);
const _: () = assert!(user::mapping::apart(&[&[WINDOW], user::start::SPOTS]));

user::program!(main);

fn main(argument: usize) {
    let mut console = Client { endpoint: LENT_CONSOLE };
    // SAFETY: the shell starts this program with a start block or with 0.
    let Some(start) = (unsafe { start::adopt(argument) }) else {
        let _ = writeln!(console, "startcheck: started with nothing");
        return;
    };
    let code = run(&start, &mut console).unwrap_or(1);
    // SAFETY: `start` is this program's own.
    unsafe { start::exit(&start, code) };
}

fn run(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    for (i, argument) in start.args().enumerate() {
        write!(console, "startcheck: argument {i}: [")?;
        print_bytes(console, argument, false)?;
        writeln!(console, "]")?;
    }
    writeln!(console, "startcheck: {} variables", start.env().len())?;
    for handle in start.handles() {
        writeln!(console, "startcheck: handle {} at {}", handle.name, handle.slot)?;
    }
    let mut arguments = start.args().skip(1);
    let what = arguments.next().unwrap_or(b"");
    let number = arguments.next().and_then(|n| core::str::from_utf8(n).ok()).and_then(|n| n.parse::<u32>().ok());
    match what {
        b"" => Ok(0),
        b"exit" => Ok(number.unwrap_or(0)),
        // As many KiB of memory, which `--mem` decides whether there are.
        b"heap" => {
            let bytes = number.unwrap_or(0) as usize * 1024;
            let mut memory = Vec::<u8>::new();
            let got = memory.try_reserve_exact(bytes).is_ok();
            writeln!(console, "startcheck: {} KiB: {}", bytes / 1024, if got { "got" } else { "no memory" })?;
            Ok(u32::from(!got))
        }
        b"reach" => reach(console),
        b"handed" => handed(start, console),
        // The block is the parent's words: writing it is to fault.
        b"write-block" => {
            let block = start.args().next().map_or(0, |a| a.as_ptr() as usize);
            writeln!(console, "startcheck: writing the start block")?;
            // SAFETY: none: the page is read only and the write faults, which
            // is what is tested.
            unsafe { core::ptr::write_volatile(block as *mut u8, 0) };
            writeln!(console, "startcheck: WRONG, the start block was written")?;
            Ok(1)
        }
        b"panic" => panic!("startcheck: asked to panic"),
        // Says its code and then faults: the shell is not to believe it.
        b"code-then-fault" => {
            // SAFETY: `start` is this program's own.
            unsafe { start::report(start, number.unwrap_or(0)) };
            // SAFETY: none: nothing is mapped at 0, and the write faults.
            unsafe { core::ptr::write_volatile(core::ptr::without_provenance_mut::<u8>(0), 0) };
            Ok(1)
        }
        // Takes of the machine's tables what a budget lets it, says how much,
        // and holds it until it is given a line or ended.
        b"greedy" => greedy(console),
        // Reads a line, so that it runs until it is given one or ended.
        b"wait" => {
            let asleep = never()?;
            writeln!(console, "startcheck: waiting")?;
            hold(console, asleep);
            Ok(0)
        }
        _ => {
            writeln!(console, "startcheck: no such check")?;
            Ok(2)
        }
    }
}

/// Domains, then threads, then endpoints, each until the kernel refuses: a
/// program's budget pays for them, and nothing else limits how many it makes.
fn greedy(console: &mut Client) -> Result<u32, core::fmt::Error> {
    let budget = abi::BUDGET_SLOT as u64;
    // Before the rest is taken.
    let asleep = never()?;
    let mut domains = 0;
    let why = loop {
        match user::domain_create(budget, "greedy") {
            Ok(_) => domains += 1,
            Err(why) => break why,
        }
    };
    writeln!(console, "startcheck: took {domains} domains, then {why:?}")?;
    let mut threads = 0;
    let why = loop {
        match user::thread_create(budget) {
            Ok(_) => threads += 1,
            Err(why) => break why,
        }
    };
    writeln!(console, "startcheck: took {threads} threads, then {why:?}")?;
    let mut endpoints = 0;
    let why = loop {
        match user::create_endpoint(budget) {
            Ok(_) => endpoints += 1,
            Err(why) => break why,
        }
    };
    writeln!(console, "startcheck: took {endpoints} endpoints, then {why:?}")?;
    writeln!(console, "startcheck: holding")?;
    hold(console, asleep);
    Ok(0)
}

/// Where a handed file is looked at.
const HANDED: Spot = user::spot!(0x7_4000_0000, 1 << 20);
const _: () = assert!(user::mapping::apart(&[&[HANDED], start::SPOTS]));

/// Says what `--read` handed over: each file's name, length and first line.
fn handed(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    for handle in start.handles().filter(|h| h.kind == start::kind::FILE) {
        if user::map(handle.slot, HANDED.part(0, 1 << 20)).is_err() {
            writeln!(console, "startcheck: handed {}: not mapped", handle.name)?;
            return Ok(1);
        }
        // SAFETY: the object is mapped there and starts with its length, which
        // the shell wrote; nothing can write it, the capability has no right.
        let bytes = unsafe {
            let base = HANDED.here() as *const u8;
            let length = base.cast::<u64>().read() as usize;
            core::slice::from_raw_parts(base.add(8), length.min((1 << 20) - 8))
        };
        write!(console, "startcheck: handed {}: {} bytes [", handle.name, bytes.len())?;
        print_bytes(console, bytes.split(|&b| b == b'\n').next().unwrap_or(b""), false)?;
        writeln!(console, "]")?;
        // One file: the spot holds one.
        return Ok(0);
    }
    writeln!(console, "startcheck: nothing handed")?;
    Ok(1)
}

/// A notification nothing signals.
fn never() -> Result<u64, core::fmt::Error> {
    user::create_notification(abi::BUDGET_SLOT as u64).map_err(|_| core::fmt::Error)
}

/// Returns once a line is typed to this program. A console that is taken back
/// answers the read with no line, and the program then stays until it is ended.
fn hold(console: &mut Client, asleep: u64) {
    if !matches!(console.read(), Ok(Input::Data(_))) {
        while user::wait(asleep).is_ok() {}
    }
}

/// Looks at every place of this program's capability table: it may hold the
/// console, the budget, and nothing else; and nothing it holds opens a file
/// or a network session.
fn reach(console: &mut Client) -> Result<u32, core::fmt::Error> {
    write!(console, "startcheck: holds places")?;
    let mut held = [false; abi::SLOTS];
    for place in 0..abi::SLOTS as u64 {
        // Anything that is there can be derived, with no rights at all, or is
        // refused for a reason that says it is there.
        match derive(place, 0, 0) {
            Err(Error::NoCapability) => continue,
            Ok(copy) => {
                let _ = delete(copy);
            }
            Err(_) => {}
        }
        held[place as usize] = true;
        write!(console, " {place}")?;
    }
    writeln!(console)?;
    // The shell's places of the file service and the network.
    for (name, place) in [("files", user::link::shell::FILES), ("network", user::link::shell::NETWORK)] {
        let opened = derive(place, rights::SEND, 0).is_ok();
        writeln!(console, "startcheck: {name}: {}", if opened { "WRONG, there" } else { "not there" })?;
    }
    let others = held.iter().enumerate().any(|(place, &held)| {
        held && place as u64 != LENT_CONSOLE && place != abi::BUDGET_SLOT
    });
    Ok(u32::from(others))
}
