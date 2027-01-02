//! `volumes` (`docs/design-volumes.md` 4 and 7): what volumes there are and
//! what each is called, and which one a path's name is (6). The pool is asked
//! of the file service and the stick of its reader; the names are made here, by `console::volume`. What a stick
//! says is hostile: its label is printed with `print_bytes`.

use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering::{Relaxed, SeqCst}};

use alloc::string::{String, ToString};
use console::shell::{ERROR, Failure, PLAIN, Port, print_bytes};
use console::volume::{Found, Identity, LABEL_MOST, Named, chosen, clean, find, name, twin};
use user::files::Session;
use user::files::proto::flag;
use user::link::shell::{ON_NVME, READ_ONLY, SAYS_FILES};
use user::stick::{Error, Failed, Facts, Status};
use user::wait_until;

use super::alias::{Held, made_name};
use super::storage;
use super::waiting::{self, What};

/// What the shell has to ask.
#[derive(Clone, Copy)]
pub struct Sources {
    /// The grant of the file service; `None` where there is no file system.
    pub files: Option<u64>,
    /// `off` was typed: nothing more is asked of the files.
    pub off: bool,
    pub stick: Option<u64>,
    /// The capability to ask which sticks are there (`nacre_stick::list`); `None` where there is no USB supervisor.
    pub list: Option<u64>,
    /// What the shell was started with.
    pub argument: u64,
}

/// A label of the file service's pool is no longer than this.
const LABEL_BYTES: usize = 64;

/// What the pool is.
struct Pool {
    named: Named,
    /// Its label as it is, before cleaning.
    label: [u8; LABEL_BYTES],
    length: usize,
    /// `flag`s of the file service.
    flags: u64,
    /// Saved states given up to make room since the pool was opened.
    given_up: u64,
}

fn pool(grant: u64) -> Result<Pool, Failure> {
    pool_of(grant, true)
}

/// What the volume behind `grant` is. `keep`: it is the pool, whose name is remembered for the boot; a Pearl stick's is not.
fn pool_of(grant: u64, keep: bool) -> Result<Pool, Failure> {
    waiting::for_answer(What::Files, || {
        let mut session = storage::open(grant)?;
        let asked = ask(&mut session, keep);
        let _ = session.close();
        asked
    })
}

/// A volume that is read from a stick is a stick's even if its pool has the identifier of the built-in drive's
/// (`Identity::StickPool`): it is never taken for the pool, and a name given to one is not the other's.
fn on_stick(mut named: Named) -> Named {
    if let Identity::Pool { pool, number } = named.identity {
        named.identity = Identity::StickPool { pool, number };
    }
    named
}

/// What the pool was the last time it said, kept for the boot: identity (2
/// words and the number), label (2 words) and its length, 0 for never. While
/// the pool cannot be asked its name still means it, and no stick.
static SEEN: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn remember(named: &Named) {
    let Identity::Pool { pool, number } = named.identity else {
        return;
    };
    let mut bytes = [0; 16 + LABEL_MOST];
    let label = named.label.text().as_bytes();
    bytes[..16].copy_from_slice(&pool);
    bytes[16..16 + label.len()].copy_from_slice(label);
    let words = bytes.chunks_exact(8).map(|word| u64::from_le_bytes(word.try_into().unwrap_or_default()));
    // The identity in the first two, the label in the next two.
    for (slot, word) in SEEN.iter().zip(words) {
        slot.store(word, SeqCst);
    }
    SEEN[4].store(u64::from(number), SeqCst);
    SEEN[5].store(label.len() as u64, SeqCst);
}

fn remembered() -> Option<Named> {
    let length = usize::try_from(SEEN[5].load(SeqCst)).ok().filter(|&length| (1..=LABEL_MOST).contains(&length))?;
    let mut bytes = [0; 16 + LABEL_MOST];
    for (word, slot) in bytes.chunks_exact_mut(8).zip(&SEEN) {
        word.copy_from_slice(&slot.load(SeqCst).to_le_bytes());
    }
    let (id, label) = bytes.split_first_chunk::<16>()?;
    let identity = Identity::Pool { pool: *id, number: u32::try_from(SEEN[4].load(SeqCst)).ok()? };
    Some(Named { identity, label: clean(&label[..length]) })
}

fn ask(session: &mut Session, keep: bool) -> Result<Pool, Failure> {
    let [bytes, number, given_up, _] = session.volume().map_err(storage::said)?;
    let odd = || Failure::Said("the file system's answer makes no sense");
    let mut held = [0; 16 + LABEL_BYTES];
    let bytes = usize::try_from(bytes).ok().filter(|&bytes| (16..=held.len()).contains(&bytes)).ok_or_else(odd)?;
    session.fetch(&mut held[..bytes]).map_err(storage::said)?;
    let flags = session.info().map_err(storage::said)?[3];
    let (id, own) = held[..bytes].split_first_chunk::<16>().ok_or_else(odd)?;
    let identity = Identity::Pool { pool: *id, number: u32::try_from(number).map_err(|_| odd())? };
    let mut label = [0; LABEL_BYTES];
    let chosen = chosen(own, b"");
    label[..chosen.len()].copy_from_slice(chosen);
    let named = Named { identity, label: clean(chosen) };
    if keep {
        remember(&named);
    }
    Ok(Pool { named, label, length: chosen.len(), flags, given_up })
}

/// The pool's alias, which its messages use; all zeros where it has none. Not
/// in the shell's state, as whatever writes a file says it.
static POOL_ALIAS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

pub fn call_pool(alias: Option<&str>) {
    let mut bytes = [0; 16];
    let alias = alias.unwrap_or("").as_bytes();
    bytes[..alias.len().min(16)].copy_from_slice(&alias[..alias.len().min(16)]);
    let (low, high) = bytes.split_at(8);
    POOL_ALIAS[0].store(u64::from_le_bytes(low.try_into().unwrap_or_default()), Relaxed);
    POOL_ALIAS[1].store(u64::from_le_bytes(high.try_into().unwrap_or_default()), Relaxed);
}

/// What the pool behind `grant` is, if it says.
pub fn pool_named(grant: u64) -> Option<Named> {
    pool(grant).ok().map(|pool| pool.named)
}

/// What a message about `session`'s pool puts before a path: `NAME:`. Nothing
/// if the service does not say what it is, and the command goes on.
pub fn prefix(session: &mut Session, stick: bool) -> String {
    // A Pearl stick's own file service is named by what it says it is: never by the pool's alias, and never kept as the pool's name. It
    // is the caller who says which it is (a place's grant is a capability of its own, and what the session answers may be the pool's
    // identifier: a stick may have it).
    if stick {
        return ask(session, false).ok().map(|pool| on_stick(pool.named)).and_then(|named| name(&[named], 0)).map_or_else(String::new, |called| alloc::format!("{called}:"));
    }
    let mut alias = [0; 16];
    for (word, held) in alias.chunks_mut(8).zip(&POOL_ALIAS) {
        word.copy_from_slice(&held.load(Relaxed).to_le_bytes());
    }
    let length = alias.iter().position(|&b| b == 0).unwrap_or(alias.len());
    if let Ok(alias) = core::str::from_utf8(&alias[..length])
        && !alias.is_empty()
    {
        return alloc::format!("{alias}:");
    }
    match ask(session, true).ok().and_then(|pool| name(&[pool.named], 0)) {
        Some(called) => alloc::format!("{called}:"),
        None => String::new(),
    }
}

/// The volume a path names.
pub enum Place {
    Pool,
    /// The stick, with the session that was asked what it is: **what follows is
    /// done on it**, which no other stick answers.
    Stick { called: String, session: user::stick::Session },
    /// A stick's Pearl partition, read through its own file service: read only except in the `pearl-writes` build. The place holds a capability of its own on that
    /// service, derived from the one grant the shell holds (`user::stick::grant()`), so that a later `place` (which brings a newer grant and
    /// deletes the older slot) does not take it from under whoever holds this one: several places can be held at once, as a program's
    /// several folders need.
    Pearl { called: String, grant: PearlGrant },
}

/// A capability on a Pearl stick's file service that one [`Place::Pearl`] holds, and deletes when the place is dropped.
pub struct PearlGrant(u64);

impl PearlGrant {
    /// The slot, for the calls on the service.
    pub fn slot(&self) -> u64 {
        self.0
    }
}

impl Drop for PearlGrant {
    fn drop(&mut self) {
        let _ = user::delete(self.0);
    }
}

/// What a stick is, as an alias keeps it: the same that `alias` is made from.
pub fn named_of(session: &user::stick::Session) -> Named {
    named_stick(session)
}

fn named_stick(session: &user::stick::Session) -> Named {
    let facts = session.facts();
    Named { identity: identity(facts), label: clean(chosen(&facts.label, facts.partition.as_bytes())) }
}

/// The volumes that are there, the pool first: every one is asked what it is,
/// so that a name two of them have is never taken for one.
struct There {
    known: alloc::vec::Vec<Named>,
    /// The pool is `known[0]`: what it said now, or the last time.
    pool: bool,
    /// Why the pool, which there is, cannot be asked.
    away: Option<&'static str>,
    stick: Option<user::stick::Session>,
    /// Where a stick's Pearl partition is among `known`, if one is served.
    pearl: Option<usize>,
    /// Why something in a port cannot be read, and in which.
    unread: Option<(&'static str, u32)>,
}

fn ask_all(sources: Sources, interrupt: u64) -> Result<There, Failure> {
    let mut known = alloc::vec::Vec::new();
    let mut away = None;
    if let Some(grant) = sources.files {
        let asked = if sources.off { Err(OFF) } else { pool(grant).map_err(why_not) };
        stopped(interrupt)?;
        match asked {
            Ok(pool) => known.push(pool.named),
            Err(why) => {
                away = Some(why);
                known.extend(remembered());
            }
        }
    }
    let pool = !known.is_empty();
    let mut unread = None;
    let mut pearl = None;
    let stick = match sources.stick.map(look) {
        Some(Ok(session)) => {
            user::stick::drop_grant();
            Some(session)
        }
        Some(Err((Error::Status(Status::Pearl), _))) => {
            match user::stick::grant().map(|grant| pool_of(grant, false)) {
                Some(Ok(volume)) => {
                    pearl = Some(known.len());
                    known.push(on_stick(volume.named));
                }
                Some(Err(failure)) => unread = Some((why_not(failure), 0)),
                None => unread = Some(("its file service gave no way to it", 0)),
            }
            None
        }
        Some(Err((Error::Status(Status::NoStick) | Error::Call(Failed::Gone), _))) | None => {
            user::stick::drop_grant();
            None
        }
        Some(Err((error, port))) => {
            unread = Some((why_unread(error), port));
            None
        }
    };
    stopped(interrupt)?;
    if let Some(session) = &stick {
        known.push(named_stick(session));
    }
    Ok(There { known, pool, away, stick, pearl, unread })
}

/// What could not be reached because something in a port cannot be read.
fn say_unread(out: &mut impl Write, typed: &str, why: &str, port: u32) -> core::fmt::Result {
    match port {
        0 => writeln!(out, "there is no volume {typed} that can be read; the USB stick: {why}{PLAIN}"),
        port => writeln!(out, "there is no volume {typed} that can be read; USB port {}: {why}{PLAIN}", Port(port)),
    }
}

/// Which of the volumes `typed` means, by alias or by made name, **and may be
/// used**; it says what is wrong itself. `path` is what came after the name.
///
/// `short`: the label alone of the one volume that has it may be used (`Found::Short`, `docs/design-volumes.md` 4.6): only by a command that
/// changes nothing and starts nothing, and it says the whole name it took. Where it may not be, the answer gives the whole name to type.
fn which(sources: Sources, held: &Held, there: &There, typed: &str, path: &str, short: bool, out: &mut impl Write) -> Result<usize, Failure> {
    let mut meant = None;
    let known = &there.known[..];
    let called = |at| name(known, at).map(|name| name.to_string()).unwrap_or_default();
    let wide = |at: usize| {
        let mut name = name(known, at);
        if let Some(name) = &mut name {
            name.wide = true;
        }
        name.map(|name| name.to_string()).unwrap_or_default()
    };
    out.write_str(ERROR)?;
    let at = if let Some(alias) = held.called(typed) {
        // An alias holds no `-` and a made name always does.
        let mut hits = known.iter().enumerate().filter(|(_, volume)| volume.identity == alias.identity);
        match (hits.next(), hits.next()) {
            (Some((at, _)), None) if twin(known, at) && matches!(alias.identity, Identity::StickPool { .. }) => {
                writeln!(out, "{typed} is {}, which has the same identifier as another volume: name it by {}{PLAIN}", made_name(alias), called(at))?;
                None
            }
            (Some((at, _)), None) => Some(at),
            (Some(_), Some(_)) => {
                writeln!(out, "there are two of {}{PLAIN}", made_name(alias))?;
                None
            }
            (None, _) => {
                match (there.unread, there.away) {
                    (Some((why, port)), _) if matches!(alias.identity, Identity::Fat { .. } | Identity::StickPool { .. }) => say_unread(out, typed, why, port)?,
                    (_, Some(why)) if matches!(alias.identity, Identity::Pool { .. }) => writeln!(out, "{typed}: {why}{PLAIN}")?,
                    _ => writeln!(out, "{} is not here; it is {}{PLAIN}", alias.name(), made_name(alias))?,
                }
                None
            }
        }
    } else {
        match find(known, typed) {
            Found::One(at) => Some(at),
            // The short form: resolved now, to this volume; where it may be used the answer says which.
            Found::Short(at) if short && there.unread.is_none() => {
                meant = Some(called(at));
                Some(at)
            }
            // A stick that cannot be read may be what was meant: its reason,
            // not that there is no such volume.
            Found::Unknown | Found::Short(_) | Found::Meant(_) if there.unread.is_some() => {
                let (why, port) = there.unread.unwrap_or_default();
                say_unread(out, typed, why, port)?;
                None
            }
            Found::Short(at) => {
                writeln!(out, "{typed}: this is {0}: to change something on it, or to start a program from it, type {0}: (or give it an alias){PLAIN}", called(at))?;
                None
            }
            Found::Meant(at) => {
                writeln!(out, "{typed}: did you mean {}:?{PLAIN}", called(at))?;
                None
            }
            Found::Clash(one, other) => {
                writeln!(out, "two volumes are {typed}: type {}: or {}:{PLAIN}", wide(one), wide(other))?;
                None
            }
            Found::Two(at) => {
                let mut name = name(known, at);
                if let Some(name) = &mut name {
                    name.mark = 0;
                }
                writeln!(out, "there are two of {}{PLAIN}", name.map(|name| name.to_string()).unwrap_or_default())?;
                None
            }
            Found::Unknown if sources.off => {
                writeln!(out, "there is no volume {typed} to use: {OFF}{PLAIN}")?;
                None
            }
            Found::Unknown => {
                match there.away.filter(|_| !there.pool) {
                    Some(why) => writeln!(out, "{typed}: {why}{PLAIN}")?,
                    None => writeln!(out, "there is no volume {typed} (a file of that name is /{typed}:{path}){PLAIN}")?,
                }
                None
            }
        }
    };
    let Some(at) = at else {
        return Err(Failure::Reported);
    };
    match there.away {
        Some(why) if at == 0 && there.pool => {
            writeln!(out, "{typed}: {why}{PLAIN}")?;
            return Err(Failure::Reported);
        }
        // A pool that has never said what it is called may be called this
        // too. After `off` nothing of it can be reached by any name, so the
        // stick is used, and that is said; else nothing is.
        Some(why) if !there.pool && sources.off => {
            writeln!(out, "{PLAIN}{typed}: the stick; the pool was not asked what it is called ({why})")?
        }
        Some(why) if !there.pool => {
            writeln!(out, "{typed}: not used: the pool may have that name, and {why}{PLAIN}")?;
            return Err(Failure::Reported);
        }
        _ => out.write_str(PLAIN)?,
    }
    if let Some(full) = meant {
        writeln!(out, "{typed}: is {full}:")?;
    }
    Ok(at)
}

/// `eject NAME`: the Pearl stick of that name is made safe to remove (`docs/design-pearl-sticks.md` 7.1, (b) 2). Asked round by round: the root task
/// answers "working" until the stick's file service has made it safe, and the interrupt key ends the waiting alone (what was asked goes on).
pub fn eject(sources: Sources, held: &mut Held, typed: &str, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    use nacre_stick::client::Ejecting;
    held.load(sources, out)?;
    stopped(interrupt)?;
    let there = ask_all(sources, interrupt)?;
    let at = match which(sources, held, &there, typed, "", true, out) {
        Ok(at) => at,
        Err(failure) => {
            if held.interrupted_eject.take().is_some_and(|(asked, whole)| asked.eq_ignore_ascii_case(typed) || whole.eq_ignore_ascii_case(typed)) {
                writeln!(out, "{typed}: the eject that Ctrl-C interrupted went on: a stick that is not listed any more was put away by it (or was pulled out); one that could not be made safe stays listed")?;
            }
            return Err(failure);
        }
    };
    held.interrupted_eject = None;
    let asked = typed;
    // What is said from here on is said of the whole name when the label alone was typed (the short form): the stick that was put away is named.
    let shown = name(&there.known, at).map(|name| name.to_string()).unwrap_or_default();
    let typed = if held.called(typed).is_none() && !typed.eq_ignore_ascii_case(&shown) && !shown.is_empty() { shown.as_str() } else { typed };
    if there.pearl != Some(at) {
        if at == 0 && there.pool {
            writeln!(out, "{typed}: is the pool, which is put away by off")?;
        } else {
            writeln!(out, "{typed}: is not a Pearl stick: this kind of stick is read, and is safe to remove as it is")?;
        }
        return Err(Failure::Reported);
    }
    let Some(endpoint) = sources.stick else {
        writeln!(out, "{typed}: there is no stick to ask")?;
        return Err(Failure::Reported);
    };
    let until = user::clock().saturating_add(EJECT_WAIT_NS);
    let mut repeat = false;
    loop {
        match user::stick::eject(endpoint, repeat) {
            Ok(Ejecting::Working) => {}
            // The root task may be busy making the stick safe: the time this waits is its own.
            Err(Error::Call(Failed::TimedOut)) => {}
            Ok(Ejecting::Safe { lost: false }) => {
                writeln!(out, "safe to remove {typed}; wait a few seconds before plugging it in again")?;
                return Ok(());
            }
            Ok(Ejecting::Safe { lost: true }) => {
                writeln!(out, "{typed} can be removed; the last changes to it were lost")?;
                return Ok(());
            }
            Ok(Ejecting::Lost) => {
                writeln!(out, "{typed}: changes to it were lost, and it is NOT safe to remove; type eject {typed} again to remove it all the same")?;
                return Err(Failure::Reported);
            }
            Ok(Ejecting::Not) => {
                writeln!(out, "{typed}: NOT safe to remove: it could not be made safe, and is still served")?;
                return Err(Failure::Reported);
            }
            Err(error) => {
                writeln!(out, "{typed}: NOT ejected: {}", error.say())?;
                return Err(Failure::Reported);
            }
        }
        repeat = true;
        if stopped(interrupt).is_err() {
            return Err(interrupted_eject(held, out, asked, typed));
        }
        if user::clock() >= until {
            writeln!(out, "{typed}: NOT safe to remove yet: it takes too long; type eject {typed} to ask again")?;
            return Err(Failure::Reported);
        }
        if wait_until(interrupt, 0, user::clock().saturating_add(EJECT_ROUND_NS)).is_ok() {
            return Err(interrupted_eject(held, out, asked, typed));
        }
    }
}

/// What is said when Ctrl-C stops the wait of `eject`: root goes on with the eject by itself, so the stick may be ended and gone from `volumes` by
/// the time the person types `eject` again (which then says there is no such volume, and not that it is safe).
fn interrupted_eject(held: &mut Held, out: &mut impl Write, asked: &str, typed: &str) -> Failure {
    // What was typed and the whole name it meant: either typed again is the same eject.
    held.interrupted_eject = Some((asked.into(), typed.into()));
    match writeln!(out, "interrupted: the eject of {typed} goes on; when volumes does not list {typed} any more, it can be removed") {
        Ok(()) => Failure::Reported,
        Err(error) => error.into(),
    }
}

/// `off`: a Pearl stick that is served is ejected first, before the pool is put away (`docs/design-pearl-sticks.md` 7.1, (b) 2). Nothing is said
/// of a stick that is not a served Pearl volume. What cannot be made safe is said, and `off` goes on: the power is going, and what cannot be made
/// safe is told, not waited on beyond a minute.
pub fn eject_served(endpoint: u64, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    use nacre_stick::client::Ejecting;
    let until = user::clock().saturating_add(EJECT_WAIT_NS);
    let mut asked = false;
    loop {
        match user::stick::eject(endpoint, asked) {
            Ok(Ejecting::Working) => asked = true,
            Err(Error::Call(Failed::TimedOut)) => asked = true,
            Ok(Ejecting::Safe { lost }) => {
                let loss = if lost { "; the last changes to it were lost" } else { "" };
                writeln!(out, "the stick is safe to remove{loss}")?;
                return Ok(());
            }
            Ok(Ejecting::Lost) => {
                writeln!(out, "the stick: changes to it were lost, and it is NOT safe to remove")?;
                return Ok(());
            }
            Ok(Ejecting::Not) => {
                writeln!(out, "the stick could not be made safe to remove")?;
                return Ok(());
            }
            // Not a Pearl stick, or none: nothing to eject.
            Err(_) if !asked => return Ok(()),
            Err(_) => {
                writeln!(out, "the stick: not confirmed safe to remove")?;
                return Ok(());
            }
        }
        if user::clock() >= until {
            writeln!(out, "the stick: NOT safe to remove yet: it takes too long")?;
            return Ok(());
        }
        if wait_until(interrupt, 0, user::clock().saturating_add(EJECT_ROUND_NS)).is_ok() {
            return Err(Failure::Said("interrupted"));
        }
    }
}

/// How long the shell asks for an eject, and how long it waits between two asks.
const EJECT_WAIT_NS: u64 = 60_000_000_000;
const EJECT_ROUND_NS: u64 = 200_000_000;

/// Every volume that is there now, the pool first: to tell by identity which of them a remembered policy names.
pub fn plugged(sources: Sources, interrupt: u64) -> Result<alloc::vec::Vec<Named>, Failure> {
    Ok(ask_all(sources, interrupt)?.known)
}

/// The volume called `typed`, which must be there, to be given an alias.
pub fn there(sources: Sources, held: &Held, typed: &str, interrupt: u64, out: &mut impl Write) -> Result<Named, Failure> {
    let there = ask_all(sources, interrupt)?;
    let at = which(sources, held, &there, typed, "", false, out)?;
    // A volume with the identifier of another that is there is named by what it is, never by an alias: what is named for it
    // could be taken for the other's.
    if twin(&there.known, at) && matches!(there.known[at].identity, Identity::StickPool { .. }) {
        let with = there.known.iter().enumerate().find(|(i, v)| *i != at && v.identity.pool_and_number() == there.known[at].identity.pool_and_number());
        return Err(Failure::Said(match with {
            Some((_, other)) if matches!(other.identity, Identity::StickPool { .. }) => "this stick has the same identifier as another stick: it is given no alias",
            _ => "this stick has the same identifier as the built-in drive: it is given no alias",
        }));
    }
    Ok(there.known[at])
}

/// A volume chosen as the default: **this attachment of it**.
pub struct Chosen {
    /// What it was called, which the prompt shows.
    pub called: String,
    identity: Identity,
    attachment: u64,
}

/// The default volume `typed` asks for; `None` for the pool, the usual one.
pub fn choose(sources: Sources, held: &mut Held, typed: &str, interrupt: u64, out: &mut impl Write) -> Result<Option<Chosen>, Failure> {
    held.load(sources, out)?;
    let there = ask_all(sources, interrupt)?;
    let at = which(sources, held, &there, typed, "", false, out)?;
    if at == 0 && there.pool {
        return Ok(None);
    }
    let identity = there.known[at].identity;
    let called = match held.of(identity) {
        Some(alias) => alias.name().to_string(),
        None => name(&there.known, at).map(|name| name.to_string()).unwrap_or_default(),
    };
    if there.pearl == Some(at) {
        return Err(Failure::Said("not yet: a Pearl stick cannot be the default volume; name it in each command"));
    }
    let Some(session) = there.stick else {
        return Err(Failure::Said("there is no such volume"));
    };
    held.attached(identity, session.number());
    Ok(Some(Chosen { called, identity, attachment: session.number() }))
}

/// A session on the default volume, if it is still there as it was chosen.
/// **A stick put in since is not it**, the same one again included.
pub fn still(sources: Sources, chosen: &Chosen, out: &mut impl Write) -> Result<user::stick::Session, Failure> {
    let session = match sources.stick.map(look) {
        Some(Ok(session)) => Some(session),
        Some(Err((Error::Status(Status::NoStick) | Error::Call(Failed::Gone), _))) | None => None,
        // It may be there and not read: its own reason.
        Some(Err((error, _))) => {
            writeln!(out, "{ERROR}{}: {}{PLAIN}", chosen.called, why_unread(error))?;
            return Err(Failure::Reported);
        }
    };
    match session {
        Some(session) if session.number() == chosen.attachment && named_stick(&session).identity == chosen.identity => Ok(session),
        _ => {
            writeln!(out, "{ERROR}the default volume {} has gone; type default{PLAIN}", chosen.called)?;
            Err(Failure::Reported)
        }
    }
}

/// The volume a path names, to do something there.
pub fn place(sources: Sources, held: &mut Held, typed: &str, path: &str, short: bool, interrupt: u64, out: &mut impl Write) -> Result<Place, Failure> {
    held.load(sources, out)?;
    stopped(interrupt)?;
    let there = ask_all(sources, interrupt)?;
    let at = which(sources, held, &there, typed, path, short, out)?;
    let volume = there.known[at];
    #[cfg(feature = "stick-save")]
    let mut doubtful = false;
    let called = match held.of(volume.identity).filter(|alias| !(matches!(alias.identity, Identity::StickPool { .. }) && twin(&there.known, at))) {
        Some(alias) => {
            let alias_name = alias.name().to_string();
            if alias.label != volume.label {
                #[cfg(feature = "stick-save")]
                {
                    doubtful = true;
                }
                writeln!(out, "{alias_name}: its label is now {}", volume.label.text())?;
            }
            alias_name
        }
        None => name(&there.known, at).map(|name| name.to_string()).unwrap_or_default(),
    };
    #[cfg(feature = "stick-save")]
    {
        held.doubtful = None;
    }
    // The pool is attached for the whole boot.
    if at == 0 && there.pool {
        return Ok(Place::Pool);
    }
    if there.pearl == Some(at) {
        // A capability of this place's own (see [`Place::Pearl`]).
        let Some(held_grant) = user::stick::grant() else {
            return Err(Failure::Said("the Pearl stick was taken out: try again"));
        };
        let Ok(own) = user::derive(held_grant, user::rights::SEND | user::rights::GRANT, 0) else {
            return Err(Failure::Said("no room to read the stick: try again"));
        };
        // What this start sees of the stick is noted, for the check before a write (a stick older than this is not written).
        #[cfg(feature = "pearl-writes")]
        watch_stick(held, own);
        return Ok(Place::Pearl { called, grant: PearlGrant(own) });
    }
    let Some(session) = there.stick else {
        return Err(Failure::Said("there is no such volume"));
    };
    if held.attached(volume.identity, session.number()) {
        #[cfg(feature = "stick-save")]
        {
            doubtful = true;
        }
        writeln!(out, "{called} was taken out and put in again")?;
    }
    #[cfg(feature = "stick-save")]
    {
        held.doubtful = doubtful.then(|| (volume.identity, session.number()));
    }
    Ok(Place::Stick { called, session })
}

/// After a save the stick has a new reader, and with it another number: waits
/// for it, and takes the number over without a word if the volume is the same.
/// `was`: what the session before the save said.
#[cfg(feature = "stick-save")]
pub fn back(sources: Sources, held: &mut Held, usual: Option<&mut Chosen>, was: (Identity, u64), interrupt: u64) {
    let Some(endpoint) = sources.stick else {
        return;
    };
    let until = user::clock().saturating_add(super::stick::SWITCH_NS);
    let found = waiting::for_answer(What::Switch, || {
        loop {
            match user::stick::look(endpoint) {
                Err((Error::Status(Status::Switching) | Error::Call(Failed::Gone), _)) if super::stick::pause(interrupt, until) => {}
                found => break found,
            }
        }
    });
    let Ok(session) = found else {
        return;
    };
    let number = session.number();
    if was.0.known() && named_stick(&session).identity == was.0 {
        held.attached(was.0, number);
        if let Some(chosen) = usual
            && (chosen.identity, chosen.attachment) == was
        {
            chosen.attachment = number;
        }
    }
    let _ = session.close();
}

/// What a save's volume is known by, for [`back`].
#[cfg(feature = "stick-save")]
pub fn known_by(session: &user::stick::Session) -> (Identity, u64) {
    (named_stick(session).identity, session.number())
}

pub const OFF: &str = "files are off until the next start";

/// Why the pool did not say what it is.
fn why_not(failure: Failure) -> &'static str {
    match failure {
        Failure::Said(why) => why,
        _ => "the file system does not answer",
    }
}

fn why_unread(error: Error) -> &'static str {
    match error {
        Error::Status(status) => unread(status),
        error => error.say(),
    }
}

pub fn stopped(interrupt: u64) -> Result<(), Failure> {
    match wait_until(interrupt, 0, 0) {
        Ok(_) => Err(Failure::Said("interrupted")),
        Err(_) => Ok(()),
    }
}

fn look(endpoint: u64) -> Result<user::stick::Session, (Error, u32)> {
    waiting::for_answer(What::Stick, || user::stick::look(endpoint))
}

/// The line under a volume's that shows its label where its name does not.
fn say_label(out: &mut impl Write, label: &[u8], named: &Named) -> Result<(), Failure> {
    if !label.is_empty() && label != named.label.text().as_bytes() {
        out.write_str("    its label is \"")?;
        print_bytes(out, label, false)?;
        out.write_str("\"\n")?;
    }
    Ok(())
}

fn say_alias(out: &mut impl Write, held: &Held, named: &Named) -> Result<(), Failure> {
    if let Some(alias) = held.of(named.identity) {
        writeln!(out, "    alias: {}", alias.name())?;
    }
    Ok(())
}

/// One volume's line: its name, what it is, what may be done with it.
fn say(out: &mut impl Write, name: impl core::fmt::Display, kind: core::fmt::Arguments<'_>, state: &str, default: bool) -> core::fmt::Result {
    // The kind is put together first: a width is not kept by `format_args`.
    let mut held = alloc::string::String::new();
    held.write_fmt(kind)?;
    let mark = if default { "   default" } else { "" };
    writeln!(out, "{name:<19} {held:<24} {state}{mark}")
}

/// Why something in a port that cannot be read is not.
fn unread(status: Status) -> &'static str {
    match status {
        Status::Ntfs => "NTFS, which is not read",
        Status::ExFat => "exFAT, which is not read",
        Status::Fat16 => "FAT16, which is not read",
        Status::Fat12 => "FAT12, which is not read",
        Status::BitLocker => "encrypted with BitLocker, which is not read",
        Status::NoVolume => "no FAT32 volume",
        Status::Several => "more than one FAT32 volume, which is not read",
        Status::BootStick => "a boot stick, which is not read",
        Status::Damaged => "damaged: check it on another computer",
        Status::Sector => "a sector size that is not read",
        status => status.say(),
    }
}

fn identity(facts: &Facts) -> Identity {
    Identity::Fat { serial: facts.serial, sector: facts.sector, sectors: facts.sectors, guid: facts.guid }
}

/// Prints the volumes there are: the pool first, before the stick is asked,
/// which can take long to fail.
pub fn run(sources: Sources, held: &mut Held, usual: Option<&Chosen>, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
    held.load(sources, out)?;
    let mut known = alloc::vec::Vec::new();
    let mut any = false;
    if let Some(grant) = sources.files {
        any = true;
        if sources.off {
            writeln!(out, "Nacre pool: {OFF}")?;
            known.extend(remembered());
        } else {
            match pool(grant) {
                Ok(pool) => {
                    known.push(pool.named);
                    let drive = match (sources.argument & ON_NVME != 0, sources.argument & SAYS_FILES != 0) {
                        (true, _) => ", NVMe drive",
                        (false, true) => ", virtio disk",
                        (false, false) => "",
                    };
                    let state = if pool.flags & flag::ROLLED_BACK != 0 {
                        "read-only: its newest version does not read"
                    } else if sources.argument & READ_ONLY != 0 {
                        "read-only: this kernel does not write the drive"
                    } else if pool.flags & flag::READ_ONLY != 0 {
                        "read-only: the drive takes no writes"
                    } else {
                        "read and write"
                    };
                    let called = name(&known, 0).ok_or(Failure::Said("no name"))?;
                    say(out, called, format_args!("Nacre pool{drive}"), state, usual.is_none())?;
                    say_label(out, &pool.label[..pool.length], &pool.named)?;
                    say_alias(out, held, &pool.named)?;
                    if pool.given_up != 0 {
                        let were = if pool.given_up == 1 { "was" } else { "were" };
                        writeln!(out, "  {} of the oldest saved states {were} given up to make room since this start", pool.given_up)?;
                    }
                }
                Err(Failure::Said(why)) => {
                    writeln!(out, "Nacre pool: {why}")?;
                    known.extend(remembered());
                }
                Err(failure) => return Err(failure),
            }
        }
    }
    let Some(endpoint) = sources.stick else {
        if !any {
            writeln!(out, "there are no volumes")?;
        }
        return Ok(());
    };
    stopped(interrupt)?;
    let asked = look(endpoint);
    stopped(interrupt)?;
    // The stick that is served, and whether it is a Pearl stick: what a stick that waits is told to take out.
    let mut in_use: Option<(alloc::string::String, bool)> = None;
    match asked {
        Ok(session) => {
            let (facts, port) = (session.facts(), session.port());
            let label = chosen(&facts.label, facts.partition.as_bytes());
            let named = Named { identity: identity(facts), label: clean(label) };
            known.push(named);
            let at = known.len() - 1;
            let called = name(&known, at).ok_or(Failure::Said("no name"))?;
            let default = usual.is_some_and(|chosen| chosen.identity == named.identity && chosen.attachment == session.number());
            #[cfg(not(feature = "stick-save"))]
            let state = "read-only: Nacre does not write FAT";
            #[cfg(feature = "stick-save")]
            let state = match (session.marked(), session.clean()) {
                (true, true) => "new files only, with copy",
                (true, false) => "read-only: it needs a check first",
                (false, _) => "read-only: it has no NACRE.RPT",
            };
            say(out, called, format_args!("FAT32, USB port {}", Port(port)), state, default)?;
            in_use = Some((called.to_string(), false));
            say_label(out, label, &named)?;
            say_alias(out, held, &named)?;
            if !named.identity.known() {
                writeln!(out, "    it has no identity: another stick can have the same name")?;
            }
            if !session.clean() {
                writeln!(out, "    it was not put away cleanly")?;
            }
            // The pool's line was printed before this volume was known.
            if at > 0
                && let Some(pool) = name(&known, 0)
                && (pool.wide || pool.mark != 0)
            {
                writeln!(out, "    the pool's name is now {pool}")?;
            }
            let _ = session.close();
        }
        // A Pearl partition, read through a file service of its own.
        Err((Error::Status(Status::Pearl), _)) => match user::stick::grant().map(|grant| pool_of(grant, false)) {
            Some(Ok(volume)) => {
                known.push(on_stick(volume.named));
                let at = known.len() - 1;
                let called = name(&known, at).ok_or(Failure::Said("no name"))?;
                let default = usual.is_some_and(|chosen| chosen.identity == known[at].identity);
                // What the stick really is: this kernel writes none, or the service opened it read only (a write protected stick, no flush).
                let state = if volume.flags & flag::ROLLED_BACK != 0 {
                    "read-only: its newest version does not read"
                } else if !super::PEARL_WRITES {
                    "read-only: this kernel writes no Pearl stick"
                } else if volume.flags & flag::READ_ONLY != 0 {
                    "read-only: the stick takes no writes, or does not say that it flushes"
                } else {
                    "read and write"
                };
                say(out, called, format_args!("Pearl, USB stick"), state, default)?;
                in_use = Some((called.to_string(), true));
                say_label(out, &volume.label[..volume.length], &volume.named)?;
                if twin(&known, at) {
                    writeln!(out, "    its identifier is the same as another volume's: no alias is used for it")?;
                } else {
                    say_alias(out, held, &on_stick(volume.named))?;
                }
                // The pool's line was printed before this volume was known.
                if at > 0
                    && let Some(pool) = name(&known, 0)
                    && (pool.wide || pool.mark != 0)
                {
                    writeln!(out, "    the pool's name is now {pool}")?;
                }
            }
            Some(Err(Failure::Said(why))) => writeln!(out, "USB stick, a Pearl volume: {why}")?,
            Some(Err(failure)) => return Err(failure),
            None => writeln!(out, "USB stick, a Pearl volume: its file service gave no way to it")?,
        },
        // Nothing in a port, or no USB: nothing to list.
        Err((Error::Status(Status::NoStick) | Error::Call(Failed::Gone), _)) => user::stick::drop_grant(),
        Err((error, port)) => {
            let why = why_unread(error);
            match port {
                0 => writeln!(out, "USB stick: {why}")?,
                port => writeln!(out, "USB port {}: {why}", Port(port))?,
            }
        }
    }
    // The sticks that are there and are not the served one: said, with what is known of each without reading any more. Where the supervisor does not
    // answer, nothing more is known and nothing more is said.
    if let Some(list) = sources.list {
        stopped(interrupt)?;
        let (found, whole, cut) = user::stick::which(list);
        waiting(out, &found, in_use.as_ref())?;
        if cut {
            writeln!(out, "(there are more sticks, or ports turned off, than this list holds)")?;
        }
        if !whole && !found.is_empty() {
            writeln!(out, "(this list of the sticks that are there may not be whole: the USB supervisor stopped answering)")?;
        }
    }
    if known.is_empty() && !any {
        writeln!(out, "there are no volumes")?;
    }
    Ok(())
}

/// One line for each stick that is there and is not served (`docs/design-volumes.md` 4.7), from the supervisor's answer.
fn waiting(out: &mut impl Write, found: &[nacre_stick::list::Listed], in_use: Option<&(alloc::string::String, bool)>) -> core::fmt::Result {
    use nacre_stick::list::{state, why};
    for one in found {
        let (port, maker) = (Port(one.place), format_args!("{:04X}:{:04X}", one.vendor, one.product));
        match one.state {
            state::WAITS => match in_use {
                Some((used, true)) => writeln!(out, "USB port {port}: a stick ({maker}) waits: one stick at a time; take {used} out (eject it first)")?,
                Some((used, false)) => writeln!(out, "USB port {port}: a stick ({maker}) waits: one stick at a time; take {used} out when nothing is being copied")?,
                None => writeln!(out, "USB port {port}: a stick ({maker}) waits: one stick at a time; the one in use is taken out first")?,
            },
            state::REFUSED => {
                let because = match one.why {
                    why::NOT_NAMED => "it is on a port that is not named: this kernel serves the stick of the port the boot options name",
                    why::KEYBOARD_PORT => "it is on the keyboard's port",
                    why::NO_DRIVER => "this kernel serves no stick",
                    _ => "the reason is not known",
                };
                writeln!(out, "USB port {port}: a stick ({maker}) is not used: {because}")?;
            }
            state::PORT_OFF => {
                writeln!(out, "USB port {port}: turned off until it was empty (after an eject or faults): take out what was in it, wait a few seconds, put the stick in again")?;
            }
            state::PENDING => writeln!(out, "USB port {port}: a stick ({maker}) is not served yet")?,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(feature = "pearl-writes")]
/// What `WRITER` says of the Pearl stick behind `grant`: who wrote the newest root of its pool. Asks nothing of the medium.
fn stick_writer(grant: u64) -> Result<user::files::PoolWriter, Failure> {
    let mut session = storage::open(grant).map_err(storage::stick_failure)?;
    let writer = session.writer(user::files::proto::ROOT_HANDLE).map_err(storage::said);
    let _ = session.close();
    writer.map_err(storage::stick_failure)
}

#[cfg(feature = "pearl-writes")]
/// Notes what this start sees of the Pearl stick behind `grant` (its newest sequence), so that a copy older than this is known later. Best
/// effort: a stick that cannot be asked is not noted.
pub fn watch_stick(held: &mut Held, grant: u64) {
    if let Ok(writer) = stick_writer(grant) {
        held.saw_stick(writer.pool, writer.sequence);
    }
}

#[cfg(feature = "pearl-writes")]
/// Before a change to the Pearl stick behind `grant` (`docs/design-pearl-sticks.md` 7.2, the writer of a stick): a stick older than this start has
/// seen it is not written, in plain words; one last written by another start is said and written; the rest is written. What is seen is noted.
pub fn before_write(held: &mut Held, grant: u64, out: &mut impl Write) -> Result<(), Failure> {
    use nacre_stick::pearl::{Writing, may_write};
    use user::files::proto::writer;
    let writer = stick_writer(grant)?;
    let v = storage::prefix_of(grant, true).unwrap_or_default();
    let verdict = may_write(
        held.seen_stick(&writer.pool),
        writer.sequence,
        writer.this_start(),
        writer.flags & writer::WRITTEN_HERE != 0,
        writer.flags & writer::READ_ONLY != 0,
    );
    match verdict {
        Writing::Refuse => {
            let seen = held.seen_stick(&writer.pool).unwrap_or_default();
            writeln!(
                out,
                "{ERROR}{v} NOT written to: this stick is older than this start has seen it (its newest state is number {}, and number {seen} was seen). It was restored from a copy, or it is a clone of an earlier state, or another stick of the same pool was written on since. Nothing was written and nothing is lost; it can still be read. Eject it and plug in the right one (a restart of Nacre forgets what it has seen){PLAIN}",
                writer.sequence
            )?;
            Err(Failure::Reported)
        }
        Writing::GoSaid => {
            writeln!(out, "{v} was last written by another start (its newest state is number {}): it is written to now", writer.sequence)?;
            held.saw_stick(writer.pool, writer.sequence);
            Ok(())
        }
        Writing::Go => {
            held.saw_stick(writer.pool, writer.sequence);
            Ok(())
        }
    }
}
