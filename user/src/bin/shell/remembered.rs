//! `policy allow`, `policy list`, `policy remove`, and the start of a program that was allowed its policy
//! (`docs/design-policy-file.md`, section 5). What the list may hold is `nacre_linker::policies`'s.
//!
//! The list and a **copy** of each policy are in `.nacre/` **of the pool**, never on a stick: the original file plays no part after the
//! yes. A start looks a program up by its path; what is then started is the copy, and only if the program is the file whose SHA-256 was
//! allowed and each stick is the volume that was. Anything else starts with the console alone, or is refused, and says so.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use console::alias::write_identity;
use console::policy::{How, Policy, VARS, Vars, Volume, Which, folder_of, resolve, say_reach, say_volumes};
use console::shell::{At, ERROR, Failure as Refusal, Launch, PLAIN, RememberedCommand, SHELLS};
use console::toml::MOST;
use console::volume::Named;
use nacre_linker::list::{Hash, hash, printable};
use nacre_linker::policies::{self, Entry, FILE_MOST, Policies, Refused, copy_of, is_copy};
use user::link::shell::FILES;

use super::policy::{Allowing, Kind, Showing};
use super::storage;
use super::volumes::{self, Place};
use super::{IMAGE, Jobs, NO_ROOM, room_for, stick};

/// The list's file, in [`SHELLS`].
const FILE: &str = "policies";
/// Where `policy remove all` puts one that cannot be read.
const DAMAGED: &str = "policies.damaged";
const UNREADABLE: &str = "the list of allowed policies cannot be read, so none is used\n    policy remove all";

/// The path of a program as the list keeps it: `/path` in the pool, `NAME:/path` on a stick.
fn kept(typed: &str) -> String {
    let at = At::typed(typed);
    match at.volume {
        Some(volume) => alloc::format!("{volume}:/{}", at.path),
        None => alloc::format!("/{}", at.path),
    }
}

/// How the volumes an entry names stand.
enum Volumes {
    Right,
    /// What is said: one is not plugged in, or is another stick.
    Not(String),
}

/// Whether the program of an entry is the file that was allowed.
enum File {
    Same,
    Changed,
    Unread(String),
    /// Not looked at: a volume is not right.
    Unknown,
}

impl Jobs {
    fn say_line(&mut self, line: core::fmt::Arguments<'_>) -> Result<(), Refusal> {
        writeln!(self, "{line}").map_err(|_| Refusal::Print)
    }

    fn refuse(&mut self, why: core::fmt::Arguments<'_>) -> Refusal {
        match writeln!(self, "{ERROR}{why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    pub(super) fn key_of(typed: &str) -> String {
        kept(typed)
    }

    /// The list; `None` where the one that is there cannot be read.
    fn load_policies(&mut self) -> Result<Option<Policies>, Refusal> {
        self.files_there()?;
        // For the file, the list read from it, and what is made of it.
        if !room_for(policies::ROOM.div_ceil(4096), 0) {
            return Err(Refusal::Said(NO_ROOM));
        }
        let path = alloc::format!("{SHELLS}/{FILE}");
        Ok(match storage::read_whole(FILES, &path, FILE_MOST)? {
            None => Some(Policies::default()),
            Some(file) => Policies::read(&file).ok(),
        })
    }

    fn policies_there(&mut self) -> Result<Policies, Refusal> {
        match self.load_policies()? {
            Some(list) => Ok(list),
            None => Err(self.refuse(format_args!("{UNREADABLE}"))),
        }
    }

    /// The copy of a policy, if it is there and is what its name says.
    fn read_copy(&mut self, copy: &Hash) -> Result<Option<Vec<u8>>, Refusal> {
        let path = alloc::format!("{SHELLS}/{}", copy_of(copy));
        Ok(storage::read_whole(FILES, &path, MOST)?.filter(|bytes| bytes.len() <= MOST && hash(bytes) == *copy))
    }

    /// Before `policy allow` reads anything: there is a list that reads, and it has room.
    pub(super) fn allowable(&mut self) -> Result<(), Refusal> {
        self.policies_there().map(drop)
    }

    pub(super) fn remembered_watched(&mut self, command: RememberedCommand<'_>) -> Result<(), Refusal> {
        match command {
            RememberedCommand::List => self.policy_list(),
            RememberedCommand::Remove(which) => self.policy_remove(which),
        }
    }

    /// What is said before the question at `policy allow`: the volumes, and what a yes means.
    pub(super) fn say_allowing(&mut self, showing: &Showing, allowing: &Allowing) -> Result<(), Refusal> {
        let identities: Vec<String> = showing.stick().iter().map(|(_, named)| identity_text(named)).collect();
        let volumes: Vec<Volume<'_>> = showing
            .stick()
            .iter()
            .zip(&identities)
            .map(|((name, named), identity)| Volume { name, label: named.label.text(), identity, here: true })
            .collect();
        // Whether it can be kept at all, before it is asked for.
        let mut list = self.policies_there()?;
        let entry = Entry {
            path: allowing.key.clone(),
            program: [0; 32],
            copy: [0; 32],
            volumes: showing.stick().iter().zip(&identities).map(|((name, _), identity)| (name.clone(), identity.clone())).collect(),
            vars: allowing.vars.clone(),
        };
        match list.put(entry) {
            Ok(()) => {}
            Err(Refused::Full) => {
                return Err(self.refuse(format_args!("{} policies are allowed already, the most: policy remove one first", policies::ENTRIES_MOST)));
            }
            Err(Refused::Unkeepable) => {
                return Err(self.refuse(format_args!(
                    "this cannot be remembered: a path, a volume's name or a value is too long or not plain ASCII, or it names more than {} volumes",
                    policies::VOLUMES_MOST
                )));
            }
        }
        let mut text = String::new();
        say_volumes(&mut text, &volumes, true).map_err(|_| Refusal::Print)?;
        self.write_str(&text).map_err(|_| Refusal::Print)?;
        let at = printable(&allowing.key);
        writeln!(self, "if allowed, run {at} starts with exactly this, without asking, while the file is the same; run --bare {at} starts it with the console alone")
            .map_err(|_| Refusal::Print)
    }

    /// The yes to `policy allow`: the copy of the policy is written first, then the list, whole or not at all.
    pub(super) fn remember(&mut self, stick: &[(String, Named)], program: Option<Hash>, allowing: Allowing) -> Result<(), Refusal> {
        let Some(program) = program else {
            return Err(Refusal::Said("the program was not read"));
        };
        let copy = hash(&allowing.copy);
        let mut list = self.policies_there()?;
        let entry = Entry {
            path: allowing.key.clone(),
            program,
            copy,
            volumes: stick.iter().map(|(name, named)| (name.clone(), identity_text(named))).collect(),
            vars: allowing.vars,
        };
        let before = list.at(&allowing.key).map(|had| had.copy);
        if list.put(entry).is_err() {
            return Err(Refusal::Said("this cannot be remembered"));
        }
        self.unstopped()?;
        storage::replace(FILES, SHELLS, &copy_of(&copy), &allowing.copy)?;
        storage::replace(FILES, SHELLS, FILE, &list.write())?;
        // What the entry named before, if nothing names it now.
        if let Some(before) = before.filter(|before| !list.names(before)) {
            let _ = storage::discard(FILES, SHELLS, &copy_of(&before));
        }
        // The list was read whole: a copy that it does not name is a power cut's, or an allow that did not end.
        let named: Vec<String> = list.entries.iter().map(|entry| copy_of(&entry.copy)).collect();
        let _ = storage::discard_where(FILES, SHELLS, &|name| is_copy(name) && !named.iter().any(|kept| kept == name));
        let at = printable(&allowing.key);
        self.say_line(format_args!("{at} is allowed its policy: run {at} uses it, and says so. policy list shows it, policy remove {at} takes it back"))
    }

    /// `policy remove`.
    fn policy_remove(&mut self, which: &str) -> Result<(), Refusal> {
        let list = match self.load_policies()? {
            Some(list) => list,
            None if which == "all" => {
                self.unstopped()?;
                storage::put_aside(FILES, SHELLS, FILE, DAMAGED)?;
                storage::discard_all(FILES, SHELLS, is_copy)?;
                return self.say_line(format_args!("no policy is allowed; the list that could not be read is {SHELLS}/{DAMAGED}"));
            }
            None => return Err(self.refuse(format_args!("{UNREADABLE}"))),
        };
        let mut after = list.clone();
        let mut gone = Vec::new();
        if which == "all" {
            gone.extend(after.entries.drain(..));
        } else {
            match after.remove(&kept(which)) {
                Some(entry) => gone.push(entry),
                None => return Err(Refusal::Said("no policy is allowed for that program")),
            }
        }
        self.unstopped()?;
        storage::replace(FILES, SHELLS, FILE, &after.write())?;
        if which == "all" {
            // Those nothing names too, which a power cut can leave.
            storage::discard_all(FILES, SHELLS, is_copy)?;
            return self.say_line(format_args!("no policy is allowed"));
        }
        for entry in gone {
            if !after.names(&entry.copy) {
                let _ = storage::discard(FILES, SHELLS, &copy_of(&entry.copy));
            }
            self.say_line(format_args!("{} is no longer allowed a policy", printable(&entry.path)))?;
        }
        Ok(())
    }

    /// `policy list`.
    fn policy_list(&mut self) -> Result<(), Refusal> {
        let list = self.policies_there()?;
        if list.entries.is_empty() {
            return self.say_line(format_args!("no policy is allowed"));
        }
        for entry in &list.entries {
            self.unstopped()?;
            let volumes = self.check_volumes(entry)?;
            let file = match &volumes {
                Volumes::Right => self.program_is(entry)?,
                Volumes::Not(_) => File::Unknown,
            };
            let state = match (&volumes, &file) {
                (Volumes::Not(why), _) => why.clone(),
                (_, File::Same) => String::from("the file is the one that was allowed"),
                (_, File::Changed) => String::from("the file is not the one that was allowed: it runs with the console alone until `policy allow` again"),
                (_, File::Unread(why)) => alloc::format!("the file cannot be read: {why}"),
                (_, File::Unknown) => String::new(),
            };
            self.say_line(format_args!("{}", printable(&entry.path)))?;
            self.say_line(format_args!("  {state}"))?;
            let mut said = String::from("  may reach  ");
            match self.read_copy(&entry.copy)? {
                Some(text) => match reach_of(entry, &text) {
                    Some(given) => {
                        let _ = say_reach(&mut said, given.iter().map(|(how, path)| (*how, path.as_str())));
                    }
                    None => said.push_str("(its kept policy does not read: policy allow again)"),
                },
                None => said.push_str("(its kept policy is gone: policy allow again)"),
            }
            self.say_line(format_args!("{said}"))?;
            let mut shown = Vec::new();
            for (name, identity) in &entry.volumes {
                let here = self.volume_named(name).ok().flatten();
                let now = here.as_ref().is_some_and(|named| identity_text(named) == *identity);
                shown.push((name.clone(), here.map(|named| String::from(named.label.text())).unwrap_or_default(), identity.clone(), now));
            }
            let volumes: Vec<Volume<'_>> = shown.iter().map(|(name, label, identity, here)| Volume { name, label, identity, here: *here }).collect();
            let mut text = String::new();
            let _ = say_volumes(&mut text, &volumes, false);
            self.write_str(&text).map_err(|_| Refusal::Print)?;
        }
        Ok(())
    }

    /// The volume called `typed`, as an alias keeps what it is; `None` where no such volume is plugged in.
    fn volume_named(&mut self, typed: &str) -> Result<Option<Named>, Refusal> {
        let (sources, interrupt) = (self.sources(), self.interrupt);
        Ok(self
            .with_names(|shell, names| {
                names.load(sources, shell)?;
                volumes::there(sources, names, typed, interrupt, shell)
            })
            .ok())
    }

    /// Whether each volume an entry names is there, and is the one.
    fn check_volumes(&mut self, entry: &Entry) -> Result<Volumes, Refusal> {
        for (name, identity) in &entry.volumes {
            let Some(named) = self.volume_named(name)? else {
                return Ok(Volumes::Not(alloc::format!("{name} is not plugged in: it is the volume the policy was allowed with")));
            };
            if identity_text(&named) != *identity {
                return Ok(Volumes::Not(alloc::format!("{name} is another stick than the one that was allowed: plug that one in")));
            }
        }
        Ok(Volumes::Right)
    }

    /// Reads the program of an entry and says whether it is the file that was allowed.
    fn program_is(&mut self, entry: &Entry) -> Result<File, Refusal> {
        let at = At::typed(&entry.path);
        let interrupt = self.interrupt;
        let read = match at.volume {
            None => self.files_there().and_then(|()| storage::read_program(at.path, FILES, interrupt, IMAGE)),
            Some(name) => match self.place(name, at.path) {
                Ok(Place::Stick { called, session }) => {
                    stick::read_program(session, at.path, interrupt, IMAGE, self).map_err(|failure| stick::said_on(self, &alloc::format!("{called}:"), failure))
                }
                Ok(Place::Pool) => self.files_there().and_then(|()| storage::read_program(at.path, FILES, interrupt, IMAGE)),
                Err(_) => return Ok(File::Unread(String::from("the volume does not answer"))),
            },
        };
        let file = match read {
            Ok(file) => file,
            Err(_) => return Ok(File::Unread(String::from("it is not there, or does not read"))),
        };
        // SAFETY: the file was just read there, `bytes` bytes after the length, which nothing writes until it is deleted below.
        let image = unsafe { core::slice::from_raw_parts((IMAGE.here() + storage::HEADER) as *const u8, file.bytes) };
        let same = hash(image) == entry.program;
        let _ = user::delete(file.memory);
        Ok(if same { File::Same } else { File::Changed })
    }

    /// At a plain start of the file program `launch.program`: what the list says of it. `Some` is the start, done the way the list says.
    /// A list that cannot be read is said, and the start goes on with the console alone.
    pub(super) fn remembered_start(&mut self, launch: &Launch<'_>) -> Result<Option<Result<u32, Refusal>>, Refusal> {
        self.policy_seen = None;
        if !self.files || self.off.files_off() {
            return Ok(None);
        }
        let key = kept(launch.program);
        let listed = self.attended(|shell| shell.load_policies());
        let list = match listed {
            Ok(Some(list)) => list,
            Ok(None) => {
                self.say_line(format_args!("{}: the list of allowed policies cannot be read: starting with the console alone (policy remove all)", printable(&key)))?;
                return Ok(None);
            }
            // The file service does not answer: the start will say so where it needs it.
            Err(_) => return Ok(None),
        };
        let Some(entry) = list.at(&key).cloned() else {
            if !list.entries.is_empty() {
                self.policy_seen = Some((list, key));
            }
            return Ok(None);
        };
        let shown = printable(&entry.path);
        if !launch.plain() {
            let why = if launch.bare { "--bare" } else { "options on the line" };
            self.say_line(format_args!("{shown} has an allowed policy, not used with {why}: it starts with the console alone"))?;
            return Ok(None);
        }
        let Some(text) = self.attended(|shell| shell.read_copy(&entry.copy))? else {
            return Err(self.refuse(format_args!("the policy allowed {shown} is gone or has changed: policy allow it again, or run --bare")));
        };
        if let Volumes::Not(why) = self.attended(|shell| shell.check_volumes(&entry))? {
            return Err(self.refuse(format_args!("{shown}: {why} (or run --bare)")));
        }
        let mut program = String::new();
        resolve(launch.program, &mut program).map_err(Refusal::Said)?;
        let interrupts = self.interrupts()?;
        let mut given: [Option<(&str, &str)>; VARS] = [None; VARS];
        for (free, (name, value)) in given.iter_mut().zip(&entry.vars) {
            *free = Some((name.as_str(), value.as_str()));
        }
        let at = shown.clone();
        Ok(Some(self.policy_start(&at, &text, None, &program, launch.arguments, &given, interrupts, Kind::Remembered(entry.clone()))))
    }

    /// After the program is read: a remembered start is of the file that was allowed; a plain one says where the same file is allowed.
    pub(super) fn hashed(&mut self, image: &[u8]) -> Result<(), Refusal> {
        // Nothing asks what the file is: it is not hashed.
        if self.showing.is_none() && self.policy_seen.is_none() {
            return Ok(());
        }
        let digest = hash(image);
        if let Some(showing) = &mut self.showing {
            showing.program_hash = Some(digest);
            let changed = showing.remembered.as_ref().filter(|entry| entry.program != digest).map(|entry| printable(&entry.path));
            return match changed {
                Some(shown) => Err(self.refuse(format_args!(
                    "{shown} is not the file that was allowed its policy: it has changed since (`policy allow` it again, or `run --bare`)"
                ))),
                None => Ok(()),
            };
        }
        if let Some((list, key)) = self.policy_seen.take() {
            if let Some(other) = list.elsewhere(&digest, &key) {
                let (other, here) = (printable(&other.path), printable(&key));
                self.say_line(format_args!("allowed at {other}, not here ({here}): starts with the console alone"))?;
            }
        }
        Ok(())
    }

    /// At a remembered start: each stick that was handed over is the one that was allowed, and no other.
    pub(super) fn same_as_allowed(&mut self, entry: &Entry, showing: &Showing) -> Result<(), Refusal> {
        let shown = printable(&entry.path);
        for (name, named) in showing.stick() {
            match entry.volumes.iter().find(|(allowed, _)| allowed == name) {
                Some((_, identity)) if *identity == identity_text(named) => {}
                _ => {
                    return Err(self.refuse(format_args!(
                        "{shown}: {name} is not the volume that was allowed: plug that one in, or run --bare"
                    )));
                }
            }
        }
        for (name, _) in &entry.volumes {
            if !showing.stick().iter().any(|(seen, _)| seen == name) {
                return Err(self.refuse(format_args!("{shown}: {name} is not where it was allowed: policy allow it again, or run --bare")));
            }
        }
        Ok(())
    }
}

/// What a volume is, as the list keeps it.
fn identity_text(named: &Named) -> String {
    let mut text = String::new();
    let _ = write_identity(&mut text, named.identity);
    text
}

/// What the kept policy lets `entry`'s program reach, in the order of the file.
fn reach_of(entry: &Entry, text: &[u8]) -> Option<Vec<(How, String)>> {
    let policy = Policy::read(text).ok()?;
    let mut program = String::new();
    resolve(&entry.path, &mut program).ok()?;
    let mut given: [Option<(&str, &str)>; VARS] = [None; VARS];
    for (free, (name, value)) in given.iter_mut().zip(&entry.vars) {
        *free = Some((name.as_str(), value.as_str()));
    }
    let vars = Vars { plugin_dir: folder_of(&program), given: &given };
    let mut paths = Vec::new();
    policy
        .paths(&vars, &mut |which, path| {
            let how = match which {
                Which::Read => How::Read,
                Which::Write => How::Change,
                Which::Lib => How::Library,
            };
            paths.push((how, String::from(path)));
        })
        .ok()?;
    Some(paths)
}
