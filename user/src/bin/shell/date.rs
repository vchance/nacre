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
    /// Whether the settings are the ones on the pool.
    pub saved: bool,
    /// Whether the file on the pool is there and was not understood.
    pub damaged: bool,
    /// Whether this start has a reading of the machine's clock that the
    /// settings can be applied to.
    machine: bool,
    /// Whether the network's time is asked for, so that `date set` is a time the network may hold against.
    pub network: bool,
}

const NOT_WRITTEN: &str = "Nacre does not write the machine's clock: after daylight saving changes, Windows moves it when it next runs, and until then a start of Nacre with the new zone is an hour off";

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
        _ if now.standing == standing::DISAGREES_UNZONED => "zone not known, and the battery clock and the firmware do not agree: may be wrong",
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

/// Does to the kernel's clock what `date::change` says for the settings.
fn apply(settings: Settings, clock: u64) -> Result<(), Failure> {
    // Under the lock of every setting of the clock: the network cannot set it between the reading that decides and the one that is shifted.
    super::nettime::locked(|| apply_locked(settings, clock))
}

fn apply_locked(settings: Settings, clock: u64) -> Result<(), Failure> {
    let failed = |_| Failure::Said("the clock could not be set: nothing was changed");
    let now = match time::now(clock) {
        Ok(now) => now,
        Err(Error::NotReady) => return Ok(()),
        Err(_) => return Err(Failure::Said("the clock could not be read: nothing was changed")),
    };
    match date::change(reading(&now), now.zone, settings) {
        Change::Nothing => Ok(()),
        Change::Zone(zone) => time::set_zone(clock, zone).map_err(failed),
        Change::Correct { shift, zone } => {
            // Read again just before it is set, so that no time is lost.
            let again = time::now(clock).map_err(failed)?;
            if again.source != now.source || again.steps != now.steps {
                return Err(Failure::Said("the clock was set meanwhile: nothing was changed; try again"));
            }
            let now = again;
            let wall = now.wall.saturating_add_signed(i64::from(shift) * 60 * NS as i64);
            time::set_from(clock, wall, source::ZONE, None, Some(zone)).map_err(failed)
        }
    }
}

/// At the shell's start, with the settings as they were saved: applies them,
/// and says in one line what is doubtful of the time.
pub fn start(state: &mut State, clock: u64, out: &mut impl Write) -> core::fmt::Result {
    state.machine = time::now(clock).is_ok_and(|now| matches!(reading(&now), Reading::Hardware | Reading::Corrected));
    if apply(state.settings, clock).is_err() {
        state.machine = false;
        writeln!(out, "time: the saved zone and hardware settings could not be applied")?;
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
pub fn run(command: DateCommand<'_>, state: &mut State, clock: u64, https: bool, out: &mut impl Write) -> Result<bool, Failure> {
    match command {
        DateCommand::Show => show(state, clock, out).map(|()| false),
        DateCommand::Set(seconds) => {
            let mut setter = |wall: u64, zone: Option<i16>| match time::set_from(clock, wall, source::SET, Some(TYPED_NS), zone) {
                Ok(()) => Ok(()),
                Err(Error::Invalid) => Err(Failure::Said("the system does not take that time")),
                Err(_) => Err(Failure::Said("the clock could not be set")),
            };
            set(state, clock, seconds, https, out, &mut setter).map(|()| false)
        }
        // Those of network time are the shell's (`Jobs::date`).
        DateCommand::Auto | DateCommand::Network(_) | DateCommand::Server(_) => Ok(false),
        DateCommand::Zone(None) => {
            match state.settings.zone {
                Some(zone) => writeln!(out, "zone: {} (given, not checked; change it when daylight saving begins or ends)", Zone(zone)),
                None => writeln!(out, "zone: not given, times are in UTC"),
            }
            .map_err(|_| Failure::Print)?;
            if state.settings.local == Some(true) {
                writeln!(out, "{NOT_WRITTEN}").map_err(|_| Failure::Print)?;
            }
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
        DateCommand::Zone(Some(zone)) => change_to(state, Settings { zone, ..state.settings }, clock, out).map(|()| true),
        DateCommand::Hardware(Some(local)) => change_to(state, Settings { local, ..state.settings }, clock, out).map(|()| true),
    }
}

/// Takes the new settings, applies them and says what came of it. If the clock
/// cannot be set, the settings stay as they were.
fn change_to(state: &mut State, settings: Settings, clock: u64, out: &mut impl Write) -> Result<(), Failure> {
    let old = state.settings;
    let before = time::now(clock).ok().map(|now| now.source);
    apply(settings, clock)?;
    state.settings = settings;
    let said = |out: &mut dyn Write| -> core::fmt::Result {
        let now = time::now(clock).ok();
        if settings != old && before == Some(source::ZONE) {
            writeln!(out, "the time itself was not changed: the machine's clock is read by this at the next start. If what was given before was a mistake, the time stays off by the difference until then (or date set)")?;
        } else if settings.local != old.local && matches!(before, Some(source::SET | source::NETWORK | source::UNPROVEN)) {
            writeln!(out, "the time set since the start stays: this is used at the next start")?;
        }
        match (settings.zone, settings.local) {
            (None, Some(true)) => writeln!(out, "local time needs the zone: date zone +01:00")?,
            (Some(_), None) => writeln!(out, "does this machine's clock keep local time (Windows) or UTC? date hardware local|utc")?,
            (Some(_), Some(true)) => writeln!(out, "{NOT_WRITTEN}")?,
            _ => {}
        }
        if let Some(now) = now {
            if firmware_zoned(&now) && settings.local == Some(true) {
                writeln!(out, "the firmware gives a zone for this clock, so date hardware local is not applied")?;
            }
            writeln!(out, "it is {}", Local(now.seconds(), settings.zone))?;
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

/// What a time typed with `date set` is, in seconds UTC: the zone is taken from it.
pub fn typed_seconds(state: &State, typed: u64) -> Result<u64, Failure> {
    let seconds = typed.saturating_add_signed(-i64::from(state.settings.zone.unwrap_or(0)) * 60);
    if seconds * NS < EARLIEST {
        return Err(Failure::Said("the system does not take a time before 2024-01-01 00:00:00 UTC"));
    }
    Ok(seconds)
}

/// `typed` is the day and time as typed, in seconds as if they were UTC. `setter` sets the clock to a time in nanoseconds UTC, in the
/// zone: the shell's own write, or through the rule that holds network time.
pub fn set(state: &State, clock: u64, typed: u64, https: bool, out: &mut impl Write, setter: &mut dyn FnMut(u64, Option<i16>) -> Result<(), Failure>) -> Result<(), Failure> {
    let zone = state.settings.zone;
    let seconds = typed_seconds(state, typed)?;
    let before = time::now(clock).ok();
    setter(seconds * NS, zone)?;
    let said = |out: &mut dyn Write| -> core::fmt::Result {
        match before {
            Some(was) => writeln!(out, "the time was {}; it is now {}", Local(was.seconds(), zone), Local(seconds, zone))?,
            None => writeln!(out, "the time is now {}", Local(seconds, zone))?,
        }
        let both = state.settings.local.is_some() && zone.is_some();
        if both && state.saved && state.machine {
            writeln!(out, "a typed time is lost at the next start, which reads the machine's clock by your zone and setting")?;
        } else if both {
            writeln!(out, "a typed time is lost at the next start")?;
        } else {
            writeln!(out, "a typed time is lost at the next start; date zone and date hardware local|utc say how that start reads the machine's clock")?;
        }
        if state.network {
            writeln!(out, "the network's time, where it differs from this by more than a few minutes, does not replace it; date auto takes the network's")?;
        }
        if https {
            writeln!(out, "certificates' dates are checked against this time, and a time before the list of authorities in the system is refused by https")?;
        }
        Ok(())
    };
    said(out).map_err(|_| Failure::Print)
}
