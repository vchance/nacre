//! A program that uses the console it was lent (docs/terminal.md): reads a
//! line, echoes it and exits. It gives up at the interrupt key.
#![no_std]
#![no_main]

use core::fmt::Write;

use user::link::shell::LENT_CONSOLE;
use user::terminal::{Client, Input};

/// The longest line it keeps.
const LINE: usize = 256;

user::program!(main);

fn main(_: usize) {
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
