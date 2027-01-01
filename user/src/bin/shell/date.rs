//! `date` (docs/design-tls.md 7, docs/design-time.md).
//!
//! The wall clock is in the slot [`user::link::shell::CLOCK`] with `READ | WRITE`, given by the root task to the shell of every kernel.
//! It is set here and nowhere else: `tls` is lent a `READ` copy, and no other program the shell starts is given it at all. It is moved
//! by the words typed at the console, and by what the owner said of the machine's clock before, kept in `.nacre/time` on the pool. The
//! floor is the system's (`abi::time::EARLIEST`, 2024-01-01: a date before it is refused here, with the words, and by the kernel);
//! moving it moves what dates a certificate is valid at, and the command says so.
//!
//! Nothing here claims more than is known: a zone that was given is not checked, and is said to be given.

use core::fmt::Write;

use abi::time::{EARLIEST, source, standing};
use console::date::{self, Change, Local, Reading, Settings, Zone};
use console::shell::{DateCommand, Failure};
use user::Error;
use user::time::{self, Time};

const NS: u64 = 1_000_000_000;
/// How far off a time a person typed may be.
const TYPED_NS: u64 = 60 * NS;
const WINDOWS: &str = "a machine that also runs Windows keeps local time there, and then this is wrong by the zone: date zone +01:00, then date hardware local";

/// What the shell holds of time from one command to the next.
#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    pub settings: Settings,
    /// Minutes taken from the machine's clock to make the time, while it is
    /// that clock set again by the settings.
    taken: i16,
}

/// Where a reading came from, in words.
fn where_from(source_of: u64) -> &'static str {
    match source_of {
        source::FIRMWARE => "the firmware's clock, read once at boot",
        source::CMOS => "the battery clock (CMOS), read once at boot, taken to be UTC",
        source::PL031 => "the PL031 clock, read once at boot",
        source::SET => "set by hand",
        source::NETWORK => "the network, authenticated",
        source::UNPROVEN => "the network, unproven",
        source::ZONE => "the machine's clock, read by your settings",
        _ => "somewhere unknown",
    }
}

fn boot_reading(source_of: u64) -> bool {
    matches!(source_of, source::FIRMWARE | source::CMOS | source::PL031)
}

fn firmware_zoned(now: &Time) -> bool {
    boot_reading(now.source) && matches!(now.standing, standing::CONFIRMED | standing::FIRMWARE_ZONED | standing::DISAGREES_ZONED)
}

/// Why the time is not to be relied on; `None` for an authenticated one.
pub fn doubt(now: &Time) -> Option<&'static str> {
    Some(match now.source {
        source::NETWORK => return None,
        source::UNPROVEN => "network time that anyone on the way could have changed",
        source::ZONE => "the zone and the setting you gave are not checked",
        source::SET => "typed by hand",
        _ if now.standing == standing::DISAGREES_ZONED => "the battery clock and the firmware do not agree",
        _ if firmware_zoned(now) => "the firmware gave a zone for it; nothing here has checked it",
        _ => "zone not known: may be hours off",
    })
}

fn reading(now: &Time) -> Reading {
    match now.source {
        source::ZONE => Reading::Corrected,
        _ if firmware_zoned(now) => Reading::FirmwareZoned,
        s if boot_reading(s) => Reading::Hardware,
        _ => Reading::Other,
    }
}

/// Makes the kernel's clock what the settings say. False if that waits for the
/// next start.
fn apply(state: &mut State, clock: u64) -> Result<bool, Failure> {
    let now = match time::now(clock) {
        Ok(now) => now,
        Err(Error::NotReady) => return Ok(true),
        Err(_) => return Err(Failure::Said("the clock could not be read")),
    };
    let done = match date::change(reading(&now), now.zone, state.taken, state.settings) {
        Change::Nothing => Ok(()),
        Change::NextStart => return Ok(false),
        Change::Zone(zone) => time::set_zone(clock, zone),
        Change::Correct { shift, zone, taken } => {
            // Read again just before it is set, so that no time is lost.
            let now = time::now(clock).map_err(|_| Failure::Said("the clock could not be read"))?;
            let wall = now.wall.saturating_add_signed(i64::from(shift) * 60 * NS as i64);
            time::set_from(clock, wall, source::ZONE, None, Some(zone)).map(|()| state.taken = taken)
        }
    };
    done.map(|()| true).map_err(|_| Failure::Said("the clock could not be set"))
}

/// At the shell's start, with the settings as they were saved: applies them,
/// and says in one line what is doubtful of the time.
pub fn start(state: &mut State, clock: u64, out: &mut impl Write) -> core::fmt::Result {
    if let Ok(now) = time::now(clock)
        && now.source == source::ZONE
        && state.settings.local == Some(true)
    {
        // This shell is not the first of this start: the clock was corrected.
        state.taken = state.settings.zone.unwrap_or(0);
    }
    if apply(state, clock).is_err() {
        writeln!(out, "time: the saved settings could not be applied")?;
    }
    match time::now(clock) {
        Ok(now) => {
            let quiet = matches!(now.source, source::NETWORK | source::ZONE) || firmware_zoned(&now) && now.standing != standing::DISAGREES_ZONED;
            match doubt(&now) {
                Some(why) if !quiet => writeln!(out, "time: {}, not confirmed: {why} (date)", Local(now.seconds(), now.zone)),
                _ => Ok(()),
            }
        }
        Err(Error::NotReady) => writeln!(out, "time: no clock; date set"),
        Err(_) => Ok(()),
    }
}

/// `https`: whether this kernel fetches over it, and so has something that a
/// wrong time upsets. True if the settings changed, and are to be saved.
pub fn run(command: DateCommand, state: &mut State, clock: u64, https: bool, out: &mut impl Write) -> Result<bool, Failure> {
    match command {
        DateCommand::Show => show(state, clock, out).map(|()| false),
        DateCommand::Set(seconds) => set(state, clock, seconds, https, out).map(|()| false),
        DateCommand::Zone(None) => {
            match state.settings.zone {
                Some(zone) => writeln!(out, "zone: {} (given, not checked; change it when daylight saving begins or ends)", Zone(zone)),
                None => writeln!(out, "zone: not given, times are in UTC"),
            }
            .map_err(|_| Failure::Print)?;
            Ok(false)
        }
        DateCommand::Hardware(None) => {
            let keeps = match state.settings.local {
                Some(true) => "local time (you said so)",
                Some(false) => "UTC (you said so)",
                None => "not said, taken to be UTC",
            };
            writeln!(out, "the machine's clock keeps: {keeps}").map_err(|_| Failure::Print)?;
            Ok(false)
        }
        DateCommand::Zone(Some(zone)) => {
            state.settings.zone = zone;
            changed(state, clock, out).map(|()| true)
        }
        DateCommand::Hardware(Some(local)) => {
            state.settings.local = local;
            changed(state, clock, out).map(|()| true)
        }
    }
}

/// After a setting changed: applies it and says what came of it.
fn changed(state: &mut State, clock: u64, out: &mut impl Write) -> Result<(), Failure> {
    let now_applies = apply(state, clock)?;
    let said = |out: &mut dyn Write| -> core::fmt::Result {
        if !now_applies {
            writeln!(out, "this start's time was worked out with what was said before: this takes effect at the next start")?;
        }
        match (state.settings.zone, state.settings.local) {
            (None, Some(true)) => writeln!(out, "local time needs the zone: date zone +01:00")?,
            (Some(_), None) => writeln!(out, "does this machine's clock keep local time (Windows) or UTC? date hardware local|utc")?,
            _ => {}
        }
        if let Ok(now) = time::now(clock) {
            if firmware_zoned(&now) && state.settings.local == Some(true) {
                writeln!(out, "the firmware gives a zone for this clock, so date hardware local is not applied")?;
            }
            writeln!(out, "it is {}", Local(now.seconds(), state.settings.zone))?;
        }
        Ok(())
    };
    said(out).map_err(|_| Failure::Print)
}

fn show(state: &State, clock: u64, out: &mut impl Write) -> Result<(), Failure> {
    match time::now(clock) {
        Ok(now) => {
            let said = |out: &mut dyn Write| -> core::fmt::Result {
                writeln!(out, "{}", Local(now.seconds(), state.settings.zone))?;
                writeln!(out, "from {}; set {} time(s) since the system started", where_from(now.source), now.steps)?;
                match (doubt(&now), now.bound) {
                    (Some(why), _) => writeln!(out, "not confirmed: {why}")?,
                    (None, Some(bound)) => writeln!(out, "within {} ms", bound.div_ceil(1_000_000))?,
                    (None, None) => {}
                }
                if boot_reading(now.source) && !firmware_zoned(&now) && state.settings.local.is_none() {
                    writeln!(out, "{WINDOWS}")?;
                }
                Ok(())
            };
            said(out).map_err(|_| Failure::Print)
        }
        Err(Error::NotReady) => {
            writeln!(out, "no clock: this machine has none, and nobody has set one; date set 2027-03-01 12:00:00").map_err(|_| Failure::Print)
        }
        Err(_) => Err(Failure::Said("the clock could not be read")),
    }
}

/// `typed` is the day and time as typed, in seconds as if they were UTC.
fn set(state: &State, clock: u64, typed: u64, https: bool, out: &mut impl Write) -> Result<(), Failure> {
    let zone = state.settings.zone;
    let seconds = typed.saturating_add_signed(-i64::from(zone.unwrap_or(0)) * 60);
    if seconds * NS < EARLIEST {
        return Err(Failure::Said("the system does not take a time before 2024-01-01 00:00:00 UTC"));
    }
    let before = time::now(clock).ok();
    match time::set_from(clock, seconds * NS, source::SET, Some(TYPED_NS), zone) {
        Ok(()) => {}
        Err(Error::Invalid) => return Err(Failure::Said("the system does not take that time")),
        Err(_) => return Err(Failure::Said("the clock could not be set")),
    }
    let said = |out: &mut dyn Write| -> core::fmt::Result {
        match before {
            Some(was) => writeln!(out, "the time was {}; it is now {}", Local(was.seconds(), zone), Local(seconds, zone))?,
            None => writeln!(out, "the time is now {}", Local(seconds, zone))?,
        }
        if state.settings.local.is_some() && zone.is_some() {
            writeln!(out, "a typed time is lost at the next start, which reads the machine's clock by your zone and setting")?;
        } else {
            writeln!(out, "a typed time is lost at the next start; date zone and date hardware local|utc make the next start right by itself")?;
        }
        if https {
            writeln!(out, "certificates' dates are checked against this time, and a time before the list of authorities in the system is refused by https")?;
        }
        Ok(())
    };
    said(out).map_err(|_| Failure::Print)
}
