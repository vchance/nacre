//! `alias` and `unalias` (`docs/design-volumes.md` 5), the aliases the shell
//! holds and their file in the pool. What the file may hold, and what of it is
//! taken, is `console::alias`'s. **An alias is a convenience and no proof**: a
//! stick can be made to have another's identity.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use console::alias::{Alias, FILE_MOST, MOST, Refused, State, may_add, state, unchangeable, write};
use console::shell::{AliasCommand, ERROR, Failure, PLAIN, SHELLS};
use console::volume::{Identity, Named, name};

use super::storage;
use super::volumes::{self, Sources};

/// The file's name, in [`SHELLS`].
const FILE: &str = "aliases";
/// Where `unalias all` puts one that cannot be read.
const DAMAGED: &str = "aliases.damaged";
const UNREADABLE: &str = "the aliases cannot be read; none is in use";
/// `off` came before the file was ever read.
const NOT_READ: &str = "files are off, and the aliases were not read";

/// What the shell remembers of names, for this boot.
#[derive(Default)]
pub struct Held {
    pub list: Vec<Alias>,
    /// The name a person typed to `eject` when Ctrl-C ended the wait: root goes on with it, so a later `eject` of it may find the stick gone.
    pub interrupted_eject: Option<(alloc::string::String, alloc::string::String)>,
    #[cfg(feature = "pearl-writes")]
    /// The newest sequence of the newest root this start has seen of each Pearl stick's pool, by its identifier (`docs/design-pearl-sticks.md` 7.2).
    stick_seen: Vec<([u8; 16], u64)>,
    state: State,
    /// The attachment each volume was last asked for on.
    seen: Vec<(Identity, u64)>,
    /// The volume that was named last, and its attachment, if it was put in
    /// again since it was last asked for or its alias's label has changed.
    #[cfg(feature = "stick-save")]
    pub doubtful: Option<(Identity, u64)>,
    /// The one of those a change was last refused for.
    #[cfg(feature = "stick-save")]
    refused: Option<(Identity, u64)>,
}

impl Held {
    #[cfg(feature = "pearl-writes")]
    /// The newest sequence this start has seen of the pool `pool` of a Pearl stick.
    pub fn seen_stick(&self, pool: &[u8; 16]) -> Option<u64> {
        self.stick_seen.iter().find(|(one, _)| one == pool).map(|&(_, sequence)| sequence)
    }

    #[cfg(feature = "pearl-writes")]
    /// Notes that the pool `pool` was seen at `sequence`: never lower than before.
    pub fn saw_stick(&mut self, pool: [u8; 16], sequence: u64) {
        match self.stick_seen.iter_mut().find(|(one, _)| *one == pool) {
            Some((_, seen)) => *seen = (*seen).max(sequence),
            None => self.stick_seen.push((pool, sequence)),
        }
    }

    /// The alias of `identity`, if it has one.
    pub fn of(&self, identity: Identity) -> Option<&Alias> {
        self.list.iter().find(|alias| alias.identity == identity)
    }

    pub fn called(&self, typed: &str) -> Option<&Alias> {
        self.list.iter().find(|alias| alias.name().eq_ignore_ascii_case(typed))
    }

    /// The volume `identity` is asked for on `attachment`: whether that is
    /// another than the last time.
    pub fn attached(&mut self, identity: Identity, attachment: u64) -> bool {
        match self.seen.iter_mut().find(|(seen, _)| *seen == identity) {
            Some((_, last)) => core::mem::replace(last, attachment) != attachment,
            None => {
                // A bound on what hostile sticks in turn can make it hold.
                if self.seen.len() == MOST {
                    self.seen.remove(0);
                }
                self.seen.push((identity, attachment));
                false
            }
        }
    }

    /// Whether a change of the volume that was just named is refused, which is
    /// once for each reason to doubt it (`docs/design-volumes.md` 5.4).
    #[cfg(feature = "stick-save")]
    pub fn refuse_once(&mut self) -> bool {
        let Some(doubtful) = self.doubtful.take() else {
            return false;
        };
        self.refused.replace(doubtful) != Some(doubtful)
    }

    /// Reads the file, once: the first time the file service answers.
    pub fn load(&mut self, sources: Sources, out: &mut impl Write) -> Result<(), Failure> {
        if self.state != State::Unread || sources.off {
            return Ok(());
        }
        let Some(grant) = sources.files else {
            return Ok(());
        };
        let path = alloc::format!("{SHELLS}/{FILE}");
        let Ok(file) = storage::read_whole(grant, &path, FILE_MOST) else {
            return Ok(());
        };
        let mut list = Vec::new();
        self.state = state(file.as_deref(), |alias| list.push(alias));
        if self.state == State::Damaged {
            writeln!(out, "{ERROR}{UNREADABLE}{PLAIN}")?;
        }
        self.list = list;
        self.mark_pool(grant);
        Ok(())
    }

    /// What messages about the pool call it.
    fn mark_pool(&self, grant: u64) {
        if let Some(pool) = volumes::pool_named(grant) {
            volumes::call_pool(self.of(pool.identity).map(Alias::name));
        }
    }

    /// Writes the file. A list that cannot be written lasts until the next
    /// start, and `unsaved` says what that means.
    fn save(&mut self, sources: Sources, unsaved: core::fmt::Arguments<'_>, out: &mut impl Write) -> Result<(), Failure> {
        let why = match sources.files {
            None => "there is no file system",
            Some(_) if sources.off => "files are off",
            Some(grant) => {
                self.mark_pool(grant);
                let mut held = vec![0; FILE_MOST];
                let length = write(&self.list, &mut held).ok_or(Failure::Said("too many aliases"))?;
                match storage::replace(grant, SHELLS, FILE, &held[..length]) {
                    Ok(()) => return Ok(()),
                    Err(Failure::Said(why)) => why,
                    Err(failure) => return Err(failure),
                }
            }
        };
        // "Not saved" is not said of what may be.
        if why == storage::UNCERTAIN {
            writeln!(out, "{why}; if it is not, {unsaved}")?;
        } else {
            writeln!(out, "not saved ({why}): {unsaved}")?;
        }
        Ok(())
    }
}

/// What a volume with `alias`'s identity would be called.
pub fn made_name(alias: &Alias) -> String {
    let named = Named { identity: alias.identity, label: alias.label };
    name(&[named], 0).map(|name| name.to_string()).unwrap_or_default()
}

/// Carries out `command`.
pub fn run(
    command: AliasCommand<'_>,
    sources: Sources,
    held: &mut Held,
    interrupt: u64,
    out: &mut impl Write,
) -> Result<(), Failure> {
    held.load(sources, out)?;
    let can_save = sources.files.is_some() && !sources.off;
    // Without a file system there is no file to replace.
    if sources.files.is_some()
        && !matches!(command, AliasCommand::List)
        && let Some(why) = unchangeable(held.state, matches!(command, AliasCommand::DropAll), sources.off)
    {
        return Err(Failure::Said(why));
    }
    match command {
        AliasCommand::List => {
            if held.state == State::Damaged {
                return Err(Failure::Said(UNREADABLE));
            }
            if held.state == State::Unread && sources.files.is_some() {
                return Err(Failure::Said(if sources.off { NOT_READ } else { "the aliases could not be read" }));
            }
            for alias in &held.list {
                writeln!(out, "{:<19} {}", alias.name(), made_name(alias))?;
            }
            if held.list.is_empty() {
                writeln!(out, "there are no aliases")?;
            }
        }
        AliasCommand::Make(alias, volume) => {
            let volume = volume.strip_suffix(':').unwrap_or(volume);
            let named = volumes::there(sources, held, volume, interrupt, out)?;
            let called = name(&[named], 0).map(|name| name.to_string()).unwrap_or_default();
            if let Err(refused) = may_add(&held.list, alias, named.identity) {
                let other = |at: usize| (held.list[at].name().to_string(), made_name(&held.list[at]));
                match refused {
                    Refused::Name => writeln!(out, "{ERROR}an alias is 1 to 16 small letters, digits and _, beginning with a letter; not all{PLAIN}")?,
                    Refused::Taken(at) => {
                        let (alias, is) = other(at);
                        writeln!(out, "{ERROR}{alias} is {is} already; unalias it first{PLAIN}")?
                    }
                    Refused::Has(at) => {
                        let (has, _) = other(at);
                        writeln!(out, "{ERROR}{called} is {has} already; unalias {has} first{PLAIN}")?
                    }
                    Refused::Full => writeln!(out, "{ERROR}there are {MOST} aliases{PLAIN}")?,
                    Refused::NoIdentity => writeln!(out, "{ERROR}{called} has no identity: another stick can have the same name{PLAIN}")?,
                }
                return Err(Failure::Reported);
            }
            let Some(made) = Alias::new(alias, named.identity, named.label) else {
                return Err(Failure::Said("not an alias"));
            };
            volumes::stopped(interrupt)?;
            held.list.push(made);
            writeln!(out, "{alias} is {called}")?;
            held.save(sources, format_args!("it lasts until the next start"), out)?;
        }
        AliasCommand::Drop(alias) => {
            let Some(at) = held.list.iter().position(|held| held.name() == alias) else {
                return Err(Failure::Said("there is no such alias"));
            };
            volumes::stopped(interrupt)?;
            held.list.remove(at);
            writeln!(out, "{alias} dropped")?;
            held.save(sources, format_args!("{alias} comes back at the next start"), out)?;
        }
        AliasCommand::DropAll => {
            volumes::stopped(interrupt)?;
            if held.state == State::Damaged {
                let Some(grant) = sources.files else {
                    return Err(Failure::Said("there is no file system"));
                };
                storage::put_aside(grant, SHELLS, FILE, DAMAGED)?;
                writeln!(out, "the aliases that could not be read are in {SHELLS}/{DAMAGED}")?;
                held.state = State::Read;
            }
            held.list.clear();
            writeln!(out, "there are no aliases")?;
            held.save(sources, format_args!("they come back at the next start"), out)?;
        }
    }
    Ok(())
}
