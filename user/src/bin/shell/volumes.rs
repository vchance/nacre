//! `volumes` (`docs/design-volumes.md` 4 and 7): what volumes there are and
//! what each is called, and which one a path's name is (6). The pool is asked
//! of the file service and the stick of its reader; the names are made here, by `console::volume`. What a stick
//! says is hostile: its label is printed with `print_bytes`.

use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use alloc::string::{String, ToString};
use console::shell::{ERROR, Failure, PLAIN, Port, print_bytes};
use console::volume::{Found, Identity, LABEL_MOST, Named, chosen, clean, find, name};
use user::files::Session;
use user::files::proto::flag;
use user::link::shell::{ON_NVME, READ_ONLY, SAYS_FILES};
use user::stick::{Error, Failed, Facts, Status};
use user::wait_until;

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
    waiting::for_answer(What::Files, || {
        let mut session = storage::open(grant)?;
        let asked = ask(&mut session);
        let _ = session.close();
        asked
    })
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
    let named = Named { identity, label: clean(chosen) };
    remember(&named);
    Ok(Pool { named, label, length: chosen.len(), flags })
}

/// What a message about `session`'s pool puts before a path: `NAME:`. Nothing
/// if the service does not say what it is, and the command goes on.
pub fn prefix(session: &mut Session) -> String {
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

/// The volume called `typed`, or why none is. Every volume there is is asked
/// what it is, so that a name two of them have is never taken for one. It
/// says what is wrong itself. `path` is what came after the name.
pub fn place(sources: Sources, typed: &str, path: &str, interrupt: u64, out: &mut impl Write) -> Result<Place, Failure> {
    let mut known = alloc::vec::Vec::new();
    // Why the pool, which there is, cannot be asked.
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
    let pool_listed = !known.is_empty();
    // Why something in a port cannot be read, and in which.
    let mut unread = None;
    let stick = match sources.stick.map(look) {
        Some(Ok(session)) => Some(session),
        Some(Err((Error::Status(Status::NoStick) | Error::Call(Failed::Gone), _))) | None => None,
        Some(Err((error, port))) => {
            unread = Some((why_unread(error), port));
            None
        }
    };
    stopped(interrupt)?;
    if let Some(session) = &stick {
        known.push(named_stick(session));
    }
    let called = |at| name(&known, at).map(|name| name.to_string()).unwrap_or_default();
    let wide = |at: usize| {
        let mut name = name(&known, at);
        if let Some(name) = &mut name {
            name.wide = true;
        }
        name.map(|name| name.to_string()).unwrap_or_default()
    };
    out.write_str(ERROR)?;
    let found = find(&known, typed);
    // A stick that cannot be read may be what was meant: its reason, not that
    // there is no such volume.
    if let (Found::Unknown, Some((why, port))) = (found, unread) {
        match port {
            0 => writeln!(out, "there is no volume {typed} that can be read; the USB stick: {why}{PLAIN}")?,
            port => writeln!(out, "there is no volume {typed} that can be read; USB port {}: {why}{PLAIN}", Port(port))?,
        }
        return Err(Failure::Reported);
    }
    match found {
        Found::One(at) => {
            if at == 0 && pool_listed {
                let Some(why) = away else {
                    out.write_str(PLAIN)?;
                    return Ok(Place::Pool);
                };
                writeln!(out, "{typed}: {why}{PLAIN}")?;
                return Err(Failure::Reported);
            }
            let Some(session) = stick else {
                writeln!(out, "there is no volume {typed}{PLAIN}")?;
                return Err(Failure::Reported);
            };
            // A pool that has never said what it is called may be called this
            // too. After `off` nothing of it can be reached by any name, so
            // the stick is used, and that is said; else nothing is.
            match away.filter(|_| !pool_listed) {
                Some(why) if sources.off => writeln!(out, "{PLAIN}{typed}: the stick; the pool was not asked what it is called ({why})")?,
                Some(why) => {
                    writeln!(out, "{typed}: not used: the pool may have that name, and {why}{PLAIN}")?;
                    return Err(Failure::Reported);
                }
                None => out.write_str(PLAIN)?,
            }
            return Ok(Place::Stick { called: called(at), session });
        }
        Found::Meant(at) => writeln!(out, "{typed}: did you mean {}:?{PLAIN}", called(at))?,
        Found::Clash(one, other) => {
            writeln!(out, "two volumes are {typed}: type {}: or {}:{PLAIN}", wide(one), wide(other))?
        }
        Found::Two(at) => {
            let mut name = name(&known, at);
            if let Some(name) = &mut name {
                name.mark = 0;
            }
            writeln!(out, "there are two of {}{PLAIN}", name.map(|name| name.to_string()).unwrap_or_default())?
        }
        Found::Unknown if sources.off => writeln!(out, "there is no volume {typed} to use: {OFF}{PLAIN}")?,
        Found::Unknown => match away.filter(|_| !pool_listed) {
            Some(why) => writeln!(out, "{typed}: {why}{PLAIN}")?,
            None => writeln!(out, "there is no volume {typed} (a file of that name is /{typed}:{path}){PLAIN}")?,
        },
    }
    Err(Failure::Reported)
}

const OFF: &str = "files are off until the next start";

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

fn stopped(interrupt: u64) -> Result<(), Failure> {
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
pub fn run(sources: Sources, interrupt: u64, out: &mut impl Write) -> Result<(), Failure> {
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
                    say(out, called, format_args!("Nacre pool{drive}"), state, true)?;
                    say_label(out, &pool.label[..pool.length], &pool.named)?;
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
    match asked {
        Ok(session) => {
            let (facts, port) = (session.facts(), session.port());
            let label = chosen(&facts.label, facts.partition.as_bytes());
            let named = Named { identity: identity(facts), label: clean(label) };
            known.push(named);
            let at = known.len() - 1;
            let called = name(&known, at).ok_or(Failure::Said("no name"))?;
            say(out, called, format_args!("FAT32, USB port {}", Port(port)), "read-only: Nacre does not write FAT", false)?;
            say_label(out, label, &named)?;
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
        // Nothing in a port, or no USB: nothing to list.
        Err((Error::Status(Status::NoStick) | Error::Call(Failed::Gone), _)) => {}
        Err((error, port)) => {
            let why = why_unread(error);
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
