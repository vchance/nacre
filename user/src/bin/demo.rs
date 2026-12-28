//! A program that uses the console it was lent (docs/terminal.md): reads a
//! line, echoes it and exits. It gives up at the interrupt key.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use core::fmt::Write;

use user::link::shell::LENT_CONSOLE;
use user::println;
use user::terminal::{Client, Input};

/// The longest line it keeps.
const LINE: usize = 256;

/// Only its address is looked at: where this program's windows are.
const WINDOW: user::mapping::Spot = user::spot!(0, 1);
const _: () = assert!(user::mapping::apart(&[&[WINDOW]]));

user::program!(main);

/// Text with its addresses: constants that are relocated, and read only once
/// they are.
static WORDS: [&str; 2] = ["read", "only"];

/// Says where this program's code, first stack and heap are, for the matrix to
/// hold against what its parent said (`aslr-` lines).
fn where_it_is() {
    let stack = 0u8;
    let heap = Box::new(0u8);
    println!(
        "demo: at code {:#x} stack {:p} heap {:p} windows {:#x}",
        main as fn(usize) as usize,
        core::hint::black_box(&stack),
        core::hint::black_box(&*heap),
        WINDOW.here(),
    );
}

/// Writes to a relocated constant, which is to be refused: the shell then says
/// that this program crashed (`aslr-` lines).
fn write_read_only() {
    let at = core::hint::black_box(&WORDS).as_ptr().cast::<usize>().cast_mut();
    println!("demo: writing read-only data at {at:p}");
    // SAFETY: none: the page is read only and the write faults, which is what
    // is tested. Were it writable, nothing reads `WORDS` again.
    unsafe { at.write_volatile(0) };
    println!("demo: WRONG, read-only data was written");
}

fn main(_: usize) {
    where_it_is();
    let mut console = Client {
        endpoint: LENT_CONSOLE,
    };
    // A console that cannot be written has been taken back: nothing to do.
    if console.write(b"demo: type a line: ").is_err() {
        return;
    }
    let mut line = [0; LINE];
    let mut length = 0;
    loop {
        match console.read() {
            Ok(Input::Data(data)) => {
                for &byte in data.as_bytes() {
                    if byte == b'\n' {
                        let text = core::str::from_utf8(&line[..length]).unwrap_or("(not text)");
                        if text == "relro" {
                            write_read_only();
                        }
                        let _ = writeln!(console, "demo: you typed: {text}");
                        return;
                    }
                    if length < LINE {
                        line[length] = byte;
                        length += 1;
                    }
                }
            }
            Ok(Input::End) => {
                let _ = console.write(b"demo: end of input\n");
                return;
            }
            Ok(Input::Interrupted) => {
                let _ = console.write(b"demo: interrupted\n");
                return;
            }
            Err(_) => return,
        }
    }
}
