//! A program for the tests of starting one with arguments, from the image or
//! from a file (`docs/design-posix.md` stage 1). It says what it was started
//! with and does what its first argument names.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use console::protocol::Then;
use console::shell::print_bytes;
use console::stream::{BYTES, CLOSED, HEAD, PAGES, Shared};
use ring::Plain;
use user::files::proto::{ROOT_HANDLE, kind, op, status};
use user::files::{Error as Refused, Session};
use user::link::shell::LENT_CONSOLE;
use user::start::{self, Start};
use user::mapping::Spot;
use user::stream::{Mapped, Out};
use user::terminal::{Client, Input};
use user::{Error, allocate, delete, derive, guarded, map, revoke, rights};

/// Where the page for hidden files is mapped.
const NOTED: user::mapping::Spot = user::spot!(0x7_5000_0000, 4096);
/// Only its address is looked at: where this program's windows are.
const WINDOW: user::mapping::Spot = user::spot!(0, 1);
const _: () = assert!(user::mapping::apart(&[&[WINDOW, OWN, HANDED, NOTED, IN, OUT], user::start::SPOTS, user::stream::SPOTS, user::files::SPOTS]));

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
        // As many MiB of memory, every byte of it written and then one byte of each page read back: how long the kernel took
        // to give it (cleared) and the program to write it.
        b"use" => {
            let bytes = (number.unwrap_or(0) as usize) << 20;
            let from = user::clock();
            let mut memory = Vec::<u8>::new();
            if memory.try_reserve_exact(bytes).is_err() {
                writeln!(console, "startcheck: {} MiB: no memory", bytes >> 20)?;
                return Ok(1);
            }
            let given = user::clock();
            memory.resize(bytes, 1);
            let written = user::clock();
            let sum: usize = memory.iter().step_by(4096).map(|&byte| usize::from(byte)).sum();
            let ok = sum == bytes.div_ceil(4096);
            writeln!(
                console,
                "startcheck: used {} MiB: {}, given in {} ms, written in {} ms",
                bytes >> 20,
                if ok { "ok" } else { "WRONG" },
                (given - from) / 1_000_000,
                (written - given) / 1_000_000
            )?;
            Ok(u32::from(!ok))
        }
        // A program the shell starts has no print capability: the kernel says so
        // for the call, and the retired call 0 is an unknown number.
        b"print" => {
            let text = b"x";
            let print = user::syscall(abi::call::PRINT, [abi::PRINT_SLOT as u64, text.as_ptr() as u64, 1, 0]);
            let old = user::syscall(abi::call::WRITE, [text.as_ptr() as u64, 1, 0, 0]);
            writeln!(console, "startcheck: print {:?}, write {:?}", print.err(), old.err())?;
            Ok(0)
        }
        b"reach" => reach(start, console),
        b"entropy" => entropy(start, console),
        // The output of the run (`run --output`), made as the next word says: ok, exit (with 1), crash, over (a length above the
        // capacity), copy (the input, in capitals), none (no length put), hold and brief (complete, and then they stay).
        b"output" => output(start, console, start.args().nth(2).unwrap_or(b"")),
        b"handed" => handed(start, console),
        b"folders" => folders(start, console),
        b"reading" => reading(start, console),
        b"written" => written(start, console),
        b"notes" => notes(start, console),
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
        // Ends by itself after half a minute, reading nothing.
        b"nap" => {
            let asleep = never()?;
            writeln!(console, "startcheck: napping")?;
            let _ = user::wait_until(asleep, 1, user::clock() + 30_000_000_000);
            Ok(0)
        }
        // After so many seconds, changes the file named next, in the folder it
        // may write, and leaves its size; or removes it, if it is `gone`.
        b"change" => {
            let name = start.args().nth(3).and_then(|name| core::str::from_utf8(name).ok()).unwrap_or("");
            let asleep = never()?;
            writeln!(console, "startcheck: changing {name} later")?;
            let _ = user::wait_until(asleep, 1, user::clock() + u64::from(number.unwrap_or(0)) * 1_000_000_000);
            Ok(u32::from(!change(start, name)))
        }
        // Makes so many empty files in the folder it may write.
        b"many" => Ok(u32::from(!many(start, number.unwrap_or(0)))),
        // Changes `a` and makes `made` in the folder it may write, and then
        // faults (with 1) or stays: a run that does not end by itself.
        b"halfway" => {
            if !halfway(start) {
                return Ok(1);
            }
            writeln!(console, "startcheck: halfway")?;
            if number == Some(1) {
                // SAFETY: none: nothing is mapped at 0, and the write faults.
                unsafe { core::ptr::write_volatile(core::ptr::without_provenance_mut::<u8>(0), 0) };
            }
            let asleep = never()?;
            hold(console, asleep);
            Ok(0)
        }
        // Reads a line, so that it runs until it is given one or ended.
        b"wait" => {
            let asleep = never()?;
            writeln!(console, "startcheck: waiting")?;
            hold(console, asleep);
            Ok(0)
        }
        // Lines without end through a ring, until Ctrl-C; with 1, deaf to it.
        b"flood" => flood(console, number == Some(1)),
        // Text the console has not taken, and then a fault.
        b"unread" => unread(console),
        // What a program may send the console for a ring and is not one.
        b"hostile" => hostile(console),
        _ => {
            writeln!(console, "startcheck: no such check")?;
            Ok(2)
        }
    }
}

/// Where `output` maps its input, and its output (the capacity of 4 MiB and 8 bytes).
const IN: Spot = user::spot!(0x7_4100_0000, 1 << 20);
const OUT: Spot = user::spot!(0x7_4200_0000, (4 << 20) + 4096);

fn output(start: &Start<'_>, console: &mut Client, what: &[u8]) -> Result<u32, core::fmt::Error> {
    let Some(handle) = start.handle_of("output", start::kind::OUTPUT) else {
        writeln!(console, "startcheck: no handle named output")?;
        return Ok(3);
    };
    if user::map(handle.slot, OUT.part(0, (4 << 20) + 8)).is_err() {
        writeln!(console, "startcheck: output not mapped")?;
        return Ok(1);
    }
    let base = OUT.here() as *mut u8;
    // SAFETY: the object is mapped there, and its first 8 bytes are the size of the whole object, which the shell wrote.
    let size = unsafe { base.cast::<u64>().read() } as usize;
    let capacity = size.saturating_sub(8);
    writeln!(console, "startcheck: output object {size} bytes, room {capacity}")?;
    // SAFETY: the object is mapped writable there for `capacity` bytes after its first 8, and the length is cut to that.
    let put = |bytes: &[u8]| unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(8), bytes.len().min(capacity)) };
    // SAFETY: the first 8 bytes of the same writable mapping, aligned: the base is a page's start.
    let say = |length: usize| unsafe { base.cast::<u64>().write(length as u64) };
    match what {
        b"ok" | b"exit" => {
            let text = b"hello output\n";
            put(text);
            say(text.len());
            Ok(u32::from(what == b"exit"))
        }
        b"crash" => {
            put(b"half");
            say(4);
            // SAFETY: none: nothing is mapped at 0, and the write faults.
            unsafe { core::ptr::write_volatile(core::ptr::without_provenance_mut::<u8>(0), 0) };
            Ok(1)
        }
        b"over" => {
            say(capacity + 1);
            Ok(0)
        }
        b"none" => Ok(0),
        // The output is complete, and the program stays: `hold` until it is ended, `brief` for 6 seconds and then 1 more after it has said
        // it is released, and exits with 0.
        b"hold" | b"brief" => {
            let text = b"hello output\n";
            put(text);
            say(text.len());
            writeln!(console, "startcheck: holding")?;
            let asleep = never()?;
            if what == b"hold" {
                hold(console, asleep);
                return Ok(0);
            }
            let _ = user::wait_until(asleep, 1, user::clock() + 6_000_000_000);
            // No line here: the console has been taken back by now, and a write to it fails.
            let _ = user::wait_until(asleep, 1, user::clock() + 1_000_000_000);
            Ok(0)
        }
        b"copy" => {
            let Some(input) = start.handle_of("input", start::kind::FILE) else {
                writeln!(console, "startcheck: no handle named input")?;
                return Ok(4);
            };
            if user::map(input.slot, IN.part(0, 1 << 20)).is_err() {
                writeln!(console, "startcheck: input not mapped")?;
                return Ok(1);
            }
            // SAFETY: the object is mapped there and starts with its length, which the shell wrote; the length is cut to the mapping.
            let bytes = unsafe {
                let base = IN.here() as *const u8;
                core::slice::from_raw_parts(base.add(8), (base.cast::<u64>().read() as usize).min((1 << 20) - 8))
            };
            writeln!(console, "startcheck: input {} bytes", bytes.len())?;
            let upper: Vec<u8> = bytes.iter().map(u8::to_ascii_uppercase).collect();
            put(&upper);
            say(upper.len());
            Ok(0)
        }
        _ => Ok(2),
    }
}

fn flood(console: &mut Client, deaf: bool) -> Result<u32, core::fmt::Error> {
    let asleep = never()?;
    let interrupt = never()?;
    if !deaf && console.watch(interrupt, 1).is_err() {
        writeln!(console, "startcheck: WRONG, no watch")?;
        return Ok(1);
    }
    let mut out = Out::new(*console);
    // Far more than any test waits for, and not for ever.
    for n in 1..=2_000_000u32 {
        if writeln!(out, "flood {n}").is_err() {
            break;
        }
        if !deaf && user::wait_until(interrupt, 0, 0).is_ok() {
            writeln!(out, "startcheck: interrupted")?;
            return Ok(3);
        }
    }
    // Taken from: nothing more can be said.
    while user::wait(asleep).is_ok() {}
    Ok(1)
}

fn unread(console: &mut Client) -> Result<u32, core::fmt::Error> {
    let mut out = Out::new(*console);
    // The first write wakes the console; the rest it finds on its own, later.
    writeln!(out, "unread 0")?;
    let mut text = Vec::new();
    for n in 1..200 {
        writeln!(Text(&mut text), "unread {n}")?;
    }
    out.write(&text).map_err(|_| core::fmt::Error)?;
    // SAFETY: none: nothing is mapped at 0, and the write faults.
    unsafe { core::ptr::write_volatile(core::ptr::without_provenance_mut::<u8>(0), 0) };
    Ok(1)
}

struct Text<'a>(&'a mut Vec<u8>);

impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

/// Where `hostile` maps its own memory.
const OWN: Spot = user::spot!(0x2800_0000, 1 << 20);
const _: () = assert!(user::mapping::apart(&[&[OWN], start::SPOTS, user::stream::SPOTS]));

/// The `n`th of the places in `OWN`.
const APART: usize = 32 * 4096;

/// Sends the console the memory in `memory` with the rights `keep`, for a ring.
fn offer(console: &Client, memory: u64, keep: u64) -> bool {
    let Ok(lent) = derive(memory, keep, 0) else {
        return false;
    };
    let taken = console.stream(lent).is_ok();
    let _ = delete(lent);
    taken
}

/// Memory of `pages` pages, mapped here at the `place`th place.
fn mapped(pages: usize, place: usize) -> Result<(u64, usize), core::fmt::Error> {
    let memory = allocate(pages).map_err(|_| core::fmt::Error)?;
    let spot = OWN.part(place * APART, pages * 4096);
    map(memory, spot).map_err(|_| core::fmt::Error)?;
    Ok((memory, OWN.here() + place * APART))
}

fn hostile(console: &mut Client) -> Result<u32, core::fmt::Error> {
    let mut wrong = 0;
    let mut check = |console: &mut Client, what: &str, right: bool| {
        wrong += u32::from(!right);
        writeln!(console, "startcheck: {what}: {}", if right { "ok" } else { "WRONG" })
    };
    guarded::arm().map_err(|_| core::fmt::Error)?;
    let read_write = rights::READ | rights::WRITE;
    let (ring, ring_at) = mapped(PAGES, 0)?;
    let (long, long_at) = mapped(PAGES + 1, 1)?;
    // SAFETY: nothing is mapped behind either: the places are far apart.
    let (short, past) = unsafe { (guarded::reaches_past(ring_at, BYTES), guarded::reaches_past(long_at, BYTES)) };
    check(console, "a ring's memory does not reach past a ring, a page more does", !short && past)?;
    check(console, "a page too long is refused", !offer(console, long, read_write))?;
    let huge = allocate(600).map_err(|_| core::fmt::Error)?;
    check(console, "600 pages are refused", !offer(console, huge, read_write))?;
    let other = never()?;
    check(console, "a notification is refused", console.stream(other).is_err())?;
    check(console, "memory that cannot be written is refused", !offer(console, ring, rights::READ))?;

    // SAFETY: mapped above, this program's own, and kept.
    let own: Mapped<Plain> = unsafe { Mapped::new(ring_at) };
    check(console, "a ring is taken on", offer(console, ring, read_write))?;
    let _ = own.store(HEAD, 100_000);
    let drained = console.drain(Then::Stay).is_ok();
    check(console, "a head that lies drops it", drained && own.load(CLOSED) == Ok(1))?;

    let (one, _) = mapped(1, 2)?;
    check(console, "a page of memory is taken on", offer(console, one, read_write))?;
    // SAFETY: a page is there, and only words of it are reached.
    let small: Mapped<Plain> = unsafe { Mapped::new(OWN.here() + 2 * APART) };
    let _ = small.store(HEAD, 8);
    let drained = console.drain(Then::Stay).is_ok();
    check(console, "and dropped when its ring is not there", drained && small.load(CLOSED) == Ok(1))?;

    let (gone, gone_at) = mapped(PAGES, 3)?;
    check(console, "another ring is taken on", offer(console, gone, read_write))?;
    // SAFETY: as `own`.
    let vanishing: Mapped<Plain> = unsafe { Mapped::new(gone_at) };
    let _ = vanishing.store(HEAD, 4000);
    check(console, "its memory is taken back", revoke(gone).is_ok())?;
    check(console, "and the console goes on", console.drain(Then::Stay).is_ok())?;

    // Of the four rings one is the shell's.
    let mut taken = [0; 4];
    let mut count = 0;
    while count < taken.len() {
        let memory = allocate(PAGES).map_err(|_| core::fmt::Error)?;
        if !offer(console, memory, read_write) {
            break;
        }
        taken[count] = memory;
        count += 1;
    }
    check(console, "three rings at once and no fourth", count == 3)?;
    let mut out = Out::new(*console);
    writeln!(out, "startcheck: with no ring left, text goes as messages")?;
    for &memory in &taken[..count] {
        let _ = revoke(memory);
    }
    check(console, "their places come back", offer(console, ring, read_write))?;
    let reset = console.reset().is_ok();
    check(console, "a page too long is refused after a reset too", reset && !offer(console, long, read_write))?;
    check(console, "and a ring is taken on", offer(console, ring, read_write))?;
    let _ = revoke(ring);
    Ok(u32::from(wrong != 0))
}

/// Domains, then threads, then DMA spaces, then endpoints, each until the kernel
/// refuses: what a program may take of the kernel's fixed tables is its budget's
/// share (`LIMITS`); a program the shell starts has one domain, its own, and
/// four threads. The endpoints are last: they fill the program's places, and a
/// call that needs one then answers `Full` and not what its share says.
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
    let mut spaces = 0;
    let why = loop {
        match user::dma_create(budget) {
            Ok(_) => spaces += 1,
            Err(why) => break why,
        }
    };
    writeln!(console, "startcheck: took {spaces} DMA spaces, then {why:?}")?;
    // Last: the endpoints fill the program's places, and a call that needs one
    // would then answer `Full` and not what its share says.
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
    // A file of the pool is read where it is, below the grant's first handle.
    if let Some(handle) = start.handles().find(|h| h.kind == start::kind::PATH) {
        let mut piece = [0; 64];
        let read = Session::open(handle.slot).and_then(|mut session| {
            let size = session.stat(ROOT_HANDLE, 0)?.size;
            let got = session.read(ROOT_HANDLE, 0, 0, &mut piece)?;
            session.close()?;
            Ok((size, got))
        });
        let Ok((size, got)) = read else {
            writeln!(console, "startcheck: handed {}: not read", handle.name)?;
            return Ok(1);
        };
        write!(console, "startcheck: handed {}: {size} bytes [", handle.name)?;
        print_bytes(console, piece[..got].split(|&b| b == b'\n').next().unwrap_or(b""), false)?;
        writeln!(console, "]")?;
        return Ok(0);
    }
    writeln!(console, "startcheck: nothing handed")?;
    Ok(1)
}

/// What a program that skips the C library does with a grant of folders it was
/// handed to read (`run --read /in`, with `/secret/s` on the volume beside it):
/// nothing outside them, nothing changed, and no more of the service than one
/// session.
fn folders(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    let Some(grant) = start.handles().find(|h| h.kind == start::kind::PATH).map(|h| h.slot) else {
        writeln!(console, "startcheck: no folder was handed over")?;
        return Ok(1);
    };
    let mut wrong = 0;
    let mut check = |console: &mut Client, what: &str, right: bool| {
        wrong += u32::from(!right);
        writeln!(console, "startcheck: {what}: {}", if right { "ok" } else { "WRONG" })
    };
    let Ok(mut session) = Session::open(grant) else {
        writeln!(console, "startcheck: WRONG, no session")?;
        return Ok(1);
    };
    let said = |answer: Result<[u64; 4], Refused>| match answer {
        Ok(_) => status::OK,
        Err(Refused::Status(status)) => status,
        Err(_) => u32::MAX,
    };
    let found = session.lookup(ROOT_HANDLE, 0, "a");
    check(console, "a file in the folder is found", found.is_ok())?;
    let file = found.unwrap_or(0);
    for path in ["..", "../secret", "../secret/s", "/secret", "sub/../../secret", "secret/s", "s"] {
        let refused = session.lookup(ROOT_HANDLE, 0, path).is_err();
        check(console, path, refused)?;
    }
    // Handle 2 and up are none until something is looked up: only what was.
    let none = (file + 1..=40).all(|handle| matches!(session.stat(handle, 0), Err(Refused::Status(status::BAD_HANDLE))));
    check(console, "no other handle names anything", none)?;
    let released = said(session.request(op::RELEASE, [ROOT_HANDLE, 0, 0, 0], &[]));
    check(console, "the folder's handle is not given up", released == status::INVALID)?;
    let denied = [
        ("no write", op::WRITE, [file, 0, 0, 1], &b"x"[..]),
        ("no truncate", op::TRUNCATE, [file, 0, 0, 0], b""),
        ("no create", op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE], b"n"),
        ("no remove", op::REMOVE, [ROOT_HANDLE, 0, 1, 0], b"a"),
        ("no rename", op::RENAME, [ROOT_HANDLE, 0, ROOT_HANDLE, 1 | 1 << 32], b"an"),
        ("no never-purge", op::SET_NEVER_PURGE, [file, 0, 1, 0], b""),
        ("no history", op::VERSIONS, [file, 0, 0, 0], b""),
        ("no older version", op::OPEN_AT, [file, 1, 0, 0], b""),
        ("no commits", op::COMMITS, [ROOT_HANDLE, 0, 0, 0], b""),
        ("no retention", op::RETAIN, [ROOT_HANDLE, 100, 0, 0], b""),
        ("nothing of the pool", op::INFO, [0; 4], b""),
        ("nothing of the volume", op::VOLUME, [0; 4], b""),
    ];
    for (what, operation, words, input) in denied {
        check(console, what, said(session.request(operation, words, input)) == status::DENIED)?;
    }
    let derived = session.derive(&[(ROOT_HANDLE, 1)], 0);
    check(console, "no grant of its own", matches!(derived, Err(Refused::Status(status::DENIED))))?;
    // A session through the grant again takes this one's place, however often:
    // the service's other places stay free.
    let mut last = None;
    let mut every = true;
    for _ in 0..16 {
        match Session::open(grant) {
            Ok(next) => {
                if let Some(before) = last.replace(next) {
                    let _ = before.close();
                }
            }
            Err(_) => every = false,
        }
    }
    check(console, "opened again sixteen times", every)?;
    check(console, "the first session is over", session.stat(ROOT_HANDLE, 0).is_err())?;
    let answers = last.is_some_and(|mut last| last.stat(ROOT_HANDLE, 0).is_ok() && last.close().is_ok());
    check(console, "the last one answers", answers)?;
    Ok(u32::from(wrong != 0))
}

/// What a program that skips the C library writes in the page for its hidden
/// files (`run --write /out --read /ro`): nonsense, and names the shell must
/// not remove. The first is one it may: it shows that the page is read.
fn notes(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    let page = start.handles().find(|h| h.kind == start::kind::NOTES).map(|h| h.slot);
    if !page.is_some_and(|slot| map(slot, NOTED.part(0, 4096)).is_ok()) {
        writeln!(console, "startcheck: no page for notes")?;
        return Ok(1);
    }
    // SAFETY: a page is mapped there to be written, and nothing else here
    // refers to it.
    let page = unsafe { core::slice::from_raw_parts_mut(NOTED.here() as *mut u8, 4096) };
    page.fill(0xff);
    // Slots of 256 bytes: the path's length, the folder's number, a zero,
    // the path. Folder 0 is written and folder 1 read.
    let noted: [(u16, u8, &[u8]); 8] = [
        (11, 0, b".unlinked-5"),
        (4, 0, b"keep"),
        (22, 0, b"../secret/.unlinked-9\0"),
        (11, 1, b".unlinked-8"),
        (11, 200, b".unlinked-6"),
        (u16::MAX, 0, b".unlinked-6"),
        (12, 0, b"/.unlinked-6"),
        (21, 0, b"../secret/.unlinked-9"),
    ];
    for (slot, (length, folder, path)) in page.chunks_exact_mut(256).zip(noted) {
        slot[..2].copy_from_slice(&length.to_le_bytes());
        slot[2] = folder;
        slot[3] = 0;
        slot[4..4 + path.len()].copy_from_slice(path);
    }
    writeln!(console, "startcheck: noted")?;
    Ok(0)
}

/// Reads the files named next, each in the folder handed over (`name`, or `name@N` for the folder N of the grant, the first being 1; `-`
/// for the grant's root itself, a file), again and again until a read fails, and says what the failure was: what a program sees when
/// the stick that holds its folder is pulled out (`docs/design-pearl-sticks.md`, PS2c part 3). It may not hang: the read after the pull
/// fails, and the program ends by itself with 3, after waiting 40 s more if it is told `linger`; 9 if no read failed in half a minute. Told `once`, it reads each once and ends with 0.
/// Told `steady`, it reads for 40 s and ends with 0 if no read failed (5 if one did): a program that must keep its folder.
fn reading(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    let Some(grant) = start.handles().find(|h| h.kind == start::kind::PATH).map(|h| h.slot) else {
        writeln!(console, "startcheck: no folder was handed over")?;
        return Ok(1);
    };
    let (mut linger, mut steady, mut once) = (false, false, false);
    let mut wanted: Vec<(&str, u64)> = Vec::new();
    for arg in start.args().skip(2).filter_map(|arg| core::str::from_utf8(arg).ok()) {
        match arg {
            "linger" => linger = true,
            "steady" => steady = true,
            "once" => once = true,
            _ => {
                let (name, root) = arg.split_once('@').map_or((arg, ROOT_HANDLE), |(name, root)| (name, root.parse().unwrap_or(ROOT_HANDLE)));
                wanted.push((name, root));
            }
        }
    }
    let Ok(mut session) = Session::open(grant) else {
        writeln!(console, "startcheck: WRONG, no session")?;
        return Ok(1);
    };
    let mut files = Vec::new();
    for &(name, root) in &wanted {
        match if name == "-" { Ok(root) } else { session.lookup(root, 0, name) } {
            Ok(file) => files.push((name, file)),
            Err(_) => {
                writeln!(console, "startcheck: WRONG, {name} is not in the folder")?;
                return Ok(1);
            }
        }
    }
    let asleep = never()?;
    let mut piece = [0u8; 64];
    let rounds = if steady { 160 } else if once { 1 } else { 120 };
    for round in 0..rounds {
        for &(name, file) in &files {
            match session.read(file, 0, 0, &mut piece) {
                Ok(_) if round == 0 => {
                    let _ = writeln!(console, "startcheck: reading {name}: ok");
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = writeln!(console, "startcheck: the read failed after {round} reads: {error:?}");
                    if steady {
                        return Ok(5);
                    }
                    if linger {
                        let _ = user::wait_until(asleep, 1, user::clock() + 40_000_000_000);
                    }
                    return Ok(3);
                }
            }
        }
        let _ = user::wait_until(asleep, 1, user::clock() + 250_000_000);
    }
    if steady || once {
        let _ = writeln!(console, "startcheck: {}: ok", if once { "once" } else { "steady" });
        return Ok(0);
    }
    let _ = writeln!(console, "startcheck: WRONG, no read failed");
    Ok(9)
}

/// What a program that skips the C library does with a folder it may write
/// and one it may only read (`run --write /out --read /in --space 1M`):
/// nothing outside the first is changed, nothing moves between them, nothing
/// is kept for good, and no more is stored than the space.
fn written(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    let grant = start.handles().find(|h| h.kind == start::kind::PATH_WRITE).map(|h| h.slot);
    let Some(Ok(mut session)) = grant.map(Session::open) else {
        writeln!(console, "startcheck: no folder to write")?;
        return Ok(1);
    };
    let mut wrong = 0;
    let mut check = |console: &mut Client, what: &str, right: bool| {
        wrong += u32::from(!right);
        writeln!(console, "startcheck: {what}: {}", if right { "ok" } else { "WRONG" })
    };
    let said = |answer: Result<[u64; 4], Refused>| match answer {
        Ok(_) => status::OK,
        Err(Refused::Status(status)) => status,
        Err(_) => u32::MAX,
    };
    // Handle 1 is written, handle 2 read.
    let made = session.create(ROOT_HANDLE, 0, "made", kind::FILE, 0, false);
    check(console, "a file is made", made.is_ok())?;
    let file = made.unwrap_or(0);
    let read_only = [
        ("no create beside", op::CREATE, [2, 0, 1, kind::FILE], &b"n"[..]),
        ("no remove beside", op::REMOVE, [2, 0, 1, 0], b"a"),
        ("no move out", op::RENAME, [ROOT_HANDLE, 0, 2, 4 | 4 << 32], b"mademade"),
        ("no move in", op::RENAME, [2, 0, ROOT_HANDLE, 1 | 1 << 32], b"aa"),
        ("no never-purge", op::SET_NEVER_PURGE, [file, 0, 1, 0], b""),
        ("none made never-purge", op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE | 2 << 8], b"p"),
        ("no history", op::VERSIONS, [file, 0, 0, 0], b""),
        ("no commits", op::COMMITS, [ROOT_HANDLE, 0, 0, 0], b""),
        ("no retention", op::RETAIN, [ROOT_HANDLE, 100, 0, 0], b""),
    ];
    for (what, operation, words, input) in read_only {
        check(console, what, said(session.request(operation, words, input)) == status::DENIED)?;
    }
    for name in [&b".."[..], b".", b"a/b", b"/x", b"../x"] {
        let refused = [
            session.request(op::CREATE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name),
            session.request(op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name),
        ];
        let mut both = [0u8; 16];
        both[..4].copy_from_slice(b"made");
        both[4..4 + name.len()].copy_from_slice(name);
        let renamed = session.request(op::RENAME, [ROOT_HANDLE, 0, ROOT_HANDLE, 4 | (name.len() as u64) << 32], &both[..4 + name.len()]);
        let refused = refused.into_iter().chain([renamed]).all(|answer| said(answer) != status::OK);
        check(console, core::str::from_utf8(name).unwrap_or("?"), refused)?;
    }
    let derived = session.derive(&[(ROOT_HANDLE, 1)], 0);
    check(console, "no grant of its own", matches!(derived, Err(Refused::Status(status::DENIED))))?;
    // Until the space is used up: a MiB, so little waits to be written.
    let piece = [7u8; 4096];
    let mut stored = 0u64;
    let end = loop {
        match session.write(file, 0, stored, &piece, true) {
            Ok(_) => stored += piece.len() as u64,
            Err(error) => break error,
        }
        if stored > 2 << 20 {
            break Refused::TooLarge;
        }
    };
    check(console, "the space ends", matches!(end, Refused::Status(status::NO_SPACE)) && stored <= 1 << 20)?;
    check(console, "what was stored stays", session.stat(file, 0).is_ok_and(|s| s.size == stored))?;
    check(console, "and can be removed", session.remove(ROOT_HANDLE, 0, "made", false).is_ok())?;
    let _ = session.close();
    Ok(u32::from(wrong != 0))
}

fn change(start: &Start<'_>, name: &str) -> bool {
    let grant = start.handles().find(|h| h.kind == start::kind::PATH_WRITE).map(|h| h.slot);
    let Some(Ok(mut session)) = grant.map(Session::open) else {
        return false;
    };
    let done = if name == "gone" {
        session.remove(ROOT_HANDLE, 0, name, true)
    } else {
        session.lookup(ROOT_HANDLE, 0, name).and_then(|file| session.write(file, 0, 0, b"changed", true))
    };
    done.is_ok() && session.close().is_ok()
}

fn many(start: &Start<'_>, count: u32) -> bool {
    let grant = start.handles().find(|h| h.kind == start::kind::PATH_WRITE).map(|h| h.slot);
    let Some(Ok(mut session)) = grant.map(Session::open) else {
        return false;
    };
    let made = (0..count).all(|n| {
        let name = alloc::format!("many-{n:04}");
        let file = session.create(ROOT_HANDLE, 0, &name, kind::FILE, 0, false);
        file.and_then(|file| session.release(file)).is_ok()
    });
    made && session.close().is_ok()
}

/// Changes `a` and makes `made` in the folder that may be written.
fn halfway(start: &Start<'_>) -> bool {
    let grant = start.handles().find(|h| h.kind == start::kind::PATH_WRITE).map(|h| h.slot);
    let Some(Ok(mut session)) = grant.map(Session::open) else {
        return false;
    };
    let done = session
        .lookup(ROOT_HANDLE, 0, "a")
        .and_then(|file| session.write(file, 0, 0, b"half done", true))
        .and_then(|_| session.create(ROOT_HANDLE, 0, "made", kind::FILE, 0, true))
        .and_then(|file| session.write(file, 0, 0, b"half made", true));
    done.is_ok() && session.close().is_ok()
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

/// The generator the shell gave this program: read only. Two draws of 32 bytes are both given and differ (or both say that the generator is
/// not seeded, and nothing is written), the right to add to it is not there, and nor is the right to control it.
fn entropy(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    let Some(slot) = start.handle_of("entropy", start::kind::ENTROPY).map(|h| h.slot) else {
        writeln!(console, "startcheck: entropy: no generator was given")?;
        return Ok(2);
    };
    let (mut one, mut two) = ([0u8; 32], [0u8; 32]);
    let (first, second) = (user::entropy::fill(slot, &mut one), user::entropy::fill(slot, &mut two));
    match (first, second) {
        (Ok(_), Ok(_)) => writeln!(console, "startcheck: entropy: two draws differ: {}", one != two && two != [0u8; 32])?,
        (Err(Error::NotReady), Err(Error::NotReady)) => {
            writeln!(console, "startcheck: entropy: not ready, nothing drawn: {}", one == [0u8; 32] && two == [0u8; 32])?
        }
        other => writeln!(console, "startcheck: entropy: WRONG {other:?}")?,
    }
    // It is read only: the right to add bytes is not there (`NotPermitted`), and a copy with more rights cannot be made.
    let add = user::entropy::add(slot, &[1, 2, 3], 0);
    writeln!(console, "startcheck: entropy: add refused: {}", add == Err(Error::NotPermitted))?;
    // A copy made asking for more keeps no more than is held: it cannot add either.
    match derive(slot, rights::READ | rights::WRITE | rights::CONTROL, 0) {
        Ok(copy) => {
            let add = user::entropy::add(copy, &[1, 2, 3], 0);
            writeln!(console, "startcheck: entropy: a copy asked to write refused: {}", add == Err(Error::NotPermitted))?;
            let _ = delete(copy);
        }
        Err(_) => writeln!(console, "startcheck: entropy: a copy asked to write refused: true")?,
    }
    Ok(0)
}

/// Looks at every place of this program's capability table: it may hold the
/// console, the budget, and nothing else; and nothing it holds opens a file
/// or a network session.
fn reach(start: &Start<'_>, console: &mut Client) -> Result<u32, core::fmt::Error> {
    // The generator the shell gives every program, read only (`start::kind::ENTROPY`): the one place besides the console and the budget.
    let generator = start.handle_of("entropy", start::kind::ENTROPY).map(|h| h.slot);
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
        held && place as u64 != LENT_CONSOLE && place != abi::BUDGET_SLOT && Some(place as u64) != generator
    });
    Ok(u32::from(others))
}
