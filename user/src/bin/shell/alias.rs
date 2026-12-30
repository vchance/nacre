//! `alias` and `unalias` (`docs/design-volumes.md` 5), the aliases the shell
//! holds and their file in the pool. What the file may hold, and what of it is
//! taken, is `console::alias`'s. **An alias is a convenience and no proof**: a
//! stick can be made to have another's identity.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use console::alias::{Alias, FILE_MOST, MOST, Refused, may_add, read, write};
use console::shell::{AliasCommand, ERROR, Failure, PLAIN, SHELLS};
use console::volume::{Identity, Named, name};

use super::storage;
use super::volumes::{self, Sources};

/// The file's name, in [`SHELLS`].
const FILE: &str = "aliases";
/// Where `unalias all` puts one that cannot be read.
const DAMAGED: &str = "aliases.damaged";
const UNREADABLE: &str = "the aliases cannot be read; none is in use";

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The file has not been read: the file service could not be asked.
    #[default]
    Unread,
    Read,
    Damaged,
}

/// What the shell remembers of names, for this boot.
#[derive(Default)]
pub struct Held {
    pub list: Vec<Alias>,
    state: State,
    /// The attachment each volume was last asked for on.
    seen: Vec<(Identity, u64)>,
}

impl Held {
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
        self.state = match file.map(|file| read(&file, |alias| list.push(alias))) {
            None | Some(Ok(())) => State::Read,
            Some(Err(_)) => {
                writeln!(out, "{ERROR}{UNREADABLE}{PLAIN}")?;
                State::Damaged
            }
        };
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
    /// start, which is said.
    fn save(&mut self, sources: Sources, out: &mut impl Write) -> Result<(), Failure> {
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
        writeln!(out, "not saved ({why}): it lasts until the next start")?;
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
    // A list made beside a file that was not read would take its place.
    if held.state == State::Unread && can_save && !matches!(command, AliasCommand::List) {
        return Err(Failure::Said("the aliases could not be read; try again"));
    }
    let damaged = Failure::Said("the aliases cannot be read; `unalias all` puts them aside");
    match command {
        AliasCommand::List => {
            if held.state == State::Damaged {
                return Err(Failure::Said(UNREADABLE));
            }
            for alias in &held.list {
                writeln!(out, "{:<19} {}", alias.name(), made_name(alias))?;
            }
            if held.list.is_empty() {
                writeln!(out, "there are no aliases")?;
            }
        }
        AliasCommand::Make(alias, volume) => {
            if held.state == State::Damaged {
                return Err(damaged);
            }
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
            held.list.push(made);
            writeln!(out, "{alias} is {called}")?;
            held.save(sources, out)?;
        }
        AliasCommand::Drop(alias) => {
            if held.state == State::Damaged {
                return Err(damaged);
            }
            let Some(at) = held.list.iter().position(|held| held.name() == alias) else {
                return Err(Failure::Said("there is no such alias"));
            };
            held.list.remove(at);
            writeln!(out, "{alias} dropped")?;
            held.save(sources, out)?;
        }
        AliasCommand::DropAll => {
            if held.state == State::Damaged {
                let Some(grant) = sources.files.filter(|_| !sources.off) else {
                    return Err(Failure::Said("files are off"));
                };
                storage::put_aside(grant, SHELLS, FILE, DAMAGED)?;
                writeln!(out, "the aliases that could not be read are in {SHELLS}/{DAMAGED}")?;
                held.state = State::Read;
            }
            held.list.clear();
            writeln!(out, "there are no aliases")?;
            held.save(sources, out)?;
        }
    }
    Ok(())
}
