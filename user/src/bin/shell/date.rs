//! `date` and `date set` (docs/design-tls.md 7).
//!
//! The wall clock is in the slot [`user::link::shell::TLS_CLOCK`] with `READ | WRITE`, given by the root task to the shell of every kernel.
//! It is set here and nowhere else: `tls` is lent a `READ` copy, and no other program the shell starts is given it at all. The only
//! way to move it is these words typed at the console, and the floor is the system's (`abi::time::EARLIEST`, 2024-01-01: a
//! date before it is refused here, with the words, and by the kernel); moving it moves what dates a certificate is valid at, and the
//! command says so.

use core::fmt::Write;

use abi::time::{EARLIEST, source};
use console::date::Stamp;
use console::shell::{DateCommand, Failure};
use user::Error;
use user::time;

const NS: u64 = 1_000_000_000;

/// `https`: whether this kernel fetches over it, and so has something that a wrong time upsets.
pub fn run(command: DateCommand, clock: u64, https: bool, out: &mut impl Write) -> Result<(), Failure> {
    match command {
        DateCommand::Show => show(clock, out),
        DateCommand::Set(seconds) => set(clock, seconds, https, out),
    }
}

/// Where a reading came from, in words.
fn where_from(source_of: u64) -> &'static str {
    match source_of {
        source::FIRMWARE => "the firmware's clock, read once at boot",
        source::CMOS => "the battery clock (CMOS), read once at boot, taken to be UTC",
        source::PL031 => "the PL031 clock, read once at boot",
        source::SET => "set by hand",
        _ => "somewhere unknown",
    }
}

fn show(clock: u64, out: &mut impl Write) -> Result<(), Failure> {
    match time::now(clock) {
        Ok(now) => {
            writeln!(out, "{}", Stamp(now.seconds())).map_err(|_| Failure::Print)?;
            writeln!(out, "from {}; set {} time(s) since the system started", where_from(now.source), now.steps).map_err(|_| Failure::Print)?;
            // Nothing here has a time source to hold a clock against, and the kernel does not tell a program what it made of the reading
            // at boot (`core/src/wallclock.rs`, `Standing`: the `wall clock:` line only).
            writeln!(out, "not confirmed: this system has not checked it against a time source").map_err(|_| Failure::Print)?;
            if now.source != source::SET {
                writeln!(out, "a machine that also runs Windows keeps local time there, and then this is wrong by the zone: date set").map_err(|_| Failure::Print)?;
            }
            Ok(())
        }
        Err(Error::NotReady) => {
            writeln!(out, "no clock: this machine has none, and nobody has set one; date set 2027-03-01 12:00:00 (UTC)").map_err(|_| Failure::Print)
        }
        Err(_) => Err(Failure::Said("the clock could not be read")),
    }
}

fn set(clock: u64, seconds: u64, https: bool, out: &mut impl Write) -> Result<(), Failure> {
    if seconds * NS < EARLIEST {
        return Err(Failure::Said("the system does not take a time before 2024-01-01 00:00:00 UTC"));
    }
    let before = time::now(clock).ok();
    match time::set(clock, seconds * NS) {
        Ok(()) => {}
        Err(Error::Invalid) => return Err(Failure::Said("the system does not take that time")),
        Err(_) => return Err(Failure::Said("the clock could not be set")),
    }
    match before {
        Some(was) => writeln!(out, "the time was {}; it is now {}", Stamp(was.seconds()), Stamp(seconds)),
        None => writeln!(out, "the time is now {}", Stamp(seconds)),
    }
    .map_err(|_| Failure::Print)?;
    // `TIME_SET` moves the kernel's clock only: the machine's own is never written.
    writeln!(out, "this lasts until the next start: the machine's own clock is not changed").map_err(|_| Failure::Print)?;
    if https {
        writeln!(out, "certificates' dates are checked against this time, and a time before the list of authorities in the system is refused by https").map_err(|_| Failure::Print)?;
    }
    Ok(())
}
