//! The shell's command on a USB stick (`docs/design-one-kernel.md` 3.3):
//! `stick [folder]`. Each opens a session with `usbread`, lists and closes.
//! What a stick says is hostile: names are printed with `print_bytes`.
//!
//! A command that did not get to its end, refused or interrupted, leaves its
//! session without `CLOSE`: the buffer is taken back as it is dropped, and the
//! next `OPEN` takes the session's place.

use core::fmt::Write;

use console::shell::{Failure, print_bytes};
use user::stick::{Error, Failed};
use user::wait_until;

/// The most names one command prints.
const SHOWN: usize = 500;

/// What an error comes to for who typed the command.
fn said(error: Error) -> Failure {
    Failure::Said(error.say())
}

/// Lists `folder` of the stick through `endpoint`. `interrupt` is signalled
/// when Ctrl-C or the attention key is pressed.
pub fn run(folder: &str, endpoint: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    let stop = || wait_until(interrupt, 0, 0).is_ok();
    let mut session = user::stick::open(endpoint).map_err(|error| match error {
        // Twice gone: nobody will ever receive there.
        Error::Call(Failed::Gone) => Failure::Said("USB is off"),
        error => said(error),
    })?;
    if !session.clean() {
        writeln!(out, "the stick was not put away cleanly")?;
    }
    let (mut from, mut shown) = (0, 0);
    loop {
        if stop() {
            return Err(Failure::Said("interrupted"));
        }
        let (entries, next) = session.list(folder.as_bytes(), from).map_err(said)?;
        for entry in &entries {
            if stop() {
                return Err(Failure::Said("interrupted"));
            }
            if shown == SHOWN {
                writeln!(out, "the list is cut here, after {SHOWN} names")?;
                let _ = session.close();
                return Ok(());
            }
            write!(out, "  ")?;
            print_bytes(out, entry.name(), false)?;
            if entry.folder {
                writeln!(out, "/")?;
            } else {
                writeln!(out, "  {} bytes", entry.size)?;
            }
            shown += 1;
        }
        match next {
            Some(next) => from = next,
            None => break,
        }
    }
    if shown == 0 {
        writeln!(out, "nothing there")?;
    }
    let _ = session.close();
    Ok(())
}
