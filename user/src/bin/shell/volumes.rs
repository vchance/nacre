//! `volumes` (`docs/design-volumes.md` 4 and 7): what volumes there are and
//! what each is called, and which one a path's name is (6). The pool is asked
//! of the file service and the stick of its reader; the names are made here, by `console::volume`. What a stick
//! says is hostile: its label is printed with `print_bytes`.

use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use alloc::string::{String, ToString};
use console::shell::{ERROR, Failure, PLAIN, Port, print_bytes};
use console::volume::{Found, Identity, Named, chosen, clean, find, name};
use user::files::Session;
use user::files::proto::flag;
use user::link::shell::{ON_NVME, READ_ONLY, SAYS_FILES};
use user::stick::{Error, Failed, Facts, Status};
use user::wait_until;

use super::alias::{Held, made_name};
use super::storage;

/// What the shell has to ask.
#[derive(Clone, Copy)]
pub struct Sources {
    /// The grant of the file service; `None` where there is no file system.
    pub files: Option<u64>,
    /// `off` was typed: nothing more is asked of the files.
    pub off: bool,
    pub stick: Option<u64>,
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
}

fn pool(grant: u64) -> Result<Pool, Failure> {
    let mut session = storage::open(grant)?;
    let asked = ask(&mut session);
    let _ = session.close();
    asked
}

fn ask(session: &mut Session) -> Result<Pool, Failure> {
    let [bytes, number, ..] = session.volume().map_err(storage::said)?;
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
    Ok(Pool { named: Named { identity, label: clean(chosen) }, label, length: chosen.len(), flags })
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
pub fn prefix(session: &mut Session) -> String {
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
    match ask(session).ok().and_then(|pool| name(&[pool.named], 0)) {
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
}

fn named_stick(session: &user::stick::Session) -> Named {
    let facts = session.facts();
    Named { identity: identity(facts), label: clean(chosen(&facts.label, facts.partition.as_bytes())) }
}

/// The volumes that are there, the pool first: every one is asked what it is,
/// so that a name two of them have is never taken for one.
struct There {
    known: alloc::vec::Vec<Named>,
    pool: bool,
    stick: Option<user::stick::Session>,
}

fn ask_all(sources: Sources, interrupt: u64) -> Result<There, Failure> {
    let mut known = alloc::vec::Vec::new();
    let pool_there = match sources.files {
        Some(grant) if !sources.off => match pool(grant) {
            Ok(pool) => {
                known.push(pool.named);
                true
            }
            Err(_) => false,
        },
        _ => false,
    };
    if wait_until(interrupt, 0, 0).is_ok() {
        return Err(Failure::Said("interrupted"));
    }
    let stick = sources.stick.and_then(|endpoint| user::stick::look(endpoint).ok());
    if let Some(session) = &stick {
        known.push(named_stick(session));
    }
    Ok(There { known, pool: pool_there, stick })
}

/// Which of `known` `typed` means, by alias or by made name; it says what is
/// wrong itself. `path` is what came after the name.
fn which(sources: Sources, held: &Held, known: &[Named], typed: &str, path: &str, out: &mut impl Write) -> Result<usize, Failure> {
    let called = |at| name(known, at).map(|name| name.to_string()).unwrap_or_default();
    let wide = |at: usize| {
        let mut name = name(known, at);
        if let Some(name) = &mut name {
            (name.wide, name.mark) = (true, 0);
        }
        name.map(|name| name.to_string()).unwrap_or_default()
    };
    out.write_str(ERROR)?;
    // An alias holds no `-` and a made name always does.
    if let Some(alias) = held.called(typed) {
        let mut hits = known.iter().enumerate().filter(|(_, volume)| volume.identity == alias.identity);
        match (hits.next(), hits.next()) {
            (Some((at, _)), None) => {
                out.write_str(PLAIN)?;
                return Ok(at);
            }
            (Some(_), Some(_)) => writeln!(out, "there are two of {}{PLAIN}", made_name(alias))?,
            (None, _) => writeln!(out, "{} is not here; it is {}{PLAIN}", alias.name(), made_name(alias))?,
        }
        return Err(Failure::Reported);
    }
    match find(known, typed) {
        Found::One(at) => {
            out.write_str(PLAIN)?;
            return Ok(at);
        }
        Found::Meant(at) => writeln!(out, "{typed}: did you mean {}:?{PLAIN}", called(at))?,
        Found::Clash(one, other) => {
            writeln!(out, "two volumes are {typed}: type {}: or {}:{PLAIN}", wide(one), wide(other))?
        }
        Found::Two(at) => {
            let mut name = name(known, at);
            if let Some(name) = &mut name {
                name.mark = 0;
            }
            writeln!(out, "there are two of {}{PLAIN}", name.map(|name| name.to_string()).unwrap_or_default())?
        }
        Found::Unknown if sources.off => writeln!(out, "there is no volume {typed} to use: files are off until the next start{PLAIN}")?,
        Found::Unknown => writeln!(out, "there is no volume {typed} (a file of that name is /{typed}:{path}){PLAIN}")?,
    }
    Err(Failure::Reported)
}

/// The volume called `typed`, which must be there, to be given an alias.
pub fn there(sources: Sources, held: &Held, typed: &str, interrupt: u64, out: &mut impl Write) -> Result<Named, Failure> {
    let there = ask_all(sources, interrupt)?;
    let at = which(sources, held, &there.known, typed, "", out)?;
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
    let at = which(sources, held, &there.known, typed, "", out)?;
    if at == 0 && there.pool {
        return Ok(None);
    }
    let identity = there.known[at].identity;
    let called = match held.of(identity) {
        Some(alias) => alias.name().to_string(),
        None => name(&there.known, at).map(|name| name.to_string()).unwrap_or_default(),
    };
    let Some(session) = there.stick else {
        return Err(Failure::Said("there is no such volume"));
    };
    held.attached(identity, session.number());
    Ok(Some(Chosen { called, identity, attachment: session.number() }))
}

/// A session on the default volume, if it is still there as it was chosen.
/// **A stick put in since is not it**, the same one again included.
pub fn still(sources: Sources, chosen: &Chosen, out: &mut impl Write) -> Result<user::stick::Session, Failure> {
    let session = sources.stick.and_then(|endpoint| user::stick::look(endpoint).ok());
    match session {
        Some(session) if session.number() == chosen.attachment && named_stick(&session).identity == chosen.identity => Ok(session),
        _ => {
            writeln!(out, "{ERROR}the default volume {} has gone; type default{PLAIN}", chosen.called)?;
            Err(Failure::Reported)
        }
    }
}

/// The volume a path names, to do something there.
pub fn place(sources: Sources, held: &mut Held, typed: &str, path: &str, interrupt: u64, out: &mut impl Write) -> Result<Place, Failure> {
    held.load(sources, out)?;
    let there = ask_all(sources, interrupt)?;
    let at = which(sources, held, &there.known, typed, path, out)?;
    let volume = there.known[at];
    let called = match held.of(volume.identity) {
        Some(alias) => {
            let alias_name = alias.name().to_string();
            if alias.label != volume.label {
                writeln!(out, "{alias_name}: its label is now {}", volume.label.text())?;
            }
            alias_name
        }
        None => name(&there.known, at).map(|name| name.to_string()).unwrap_or_default(),
    };
    // The pool is attached for the whole boot.
    if at == 0 && there.pool {
        return Ok(Place::Pool);
    }
    let Some(session) = there.stick else {
        return Err(Failure::Said("there is no such volume"));
    };
    if held.attached(volume.identity, session.number()) {
        writeln!(out, "{called} was taken out and put in again")?;
    }
    Ok(Place::Stick { called, session })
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
            writeln!(out, "Nacre pool: files are off until the next start")?;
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
                }
                Err(Failure::Said(why)) => writeln!(out, "Nacre pool: {why}")?,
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
    if wait_until(interrupt, 0, 0).is_ok() {
        return Err(Failure::Said("interrupted"));
    }
    match user::stick::look(endpoint) {
        Ok(session) => {
            let (facts, port) = (session.facts(), session.port());
            let label = chosen(&facts.label, facts.partition.as_bytes());
            let named = Named { identity: identity(facts), label: clean(label) };
            known.push(named);
            let at = known.len() - 1;
            let called = name(&known, at).ok_or(Failure::Said("no name"))?;
            let default = usual.is_some_and(|chosen| chosen.identity == named.identity && chosen.attachment == session.number());
            say(out, called, format_args!("FAT32, USB port {}", Port(port)), "read-only: Nacre does not write FAT", default)?;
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
                && pool.wide
            {
                writeln!(out, "    the pool's name is now {pool}")?;
            }
            let _ = session.close();
        }
        // Nothing in a port, or no USB: nothing to list.
        Err((Error::Status(Status::NoStick) | Error::Call(Failed::Gone), _)) => {}
        Err((error, port)) => {
            let why = match error {
                Error::Status(status) => unread(status),
                error => error.say(),
            };
            match port {
                0 => writeln!(out, "USB stick: {why}")?,
                port => writeln!(out, "USB port {}: {why}", Port(port))?,
            }
        }
    }
    if known.is_empty() && !any {
        writeln!(out, "there are no volumes")?;
    }
    Ok(())
}
