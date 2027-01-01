//! The list of policies that the owner said yes to (`docs/design-policy-file.md`, section 5): which program, at which path, may start
//! with which copy of a policy. It is a file of the shell's own, sealed as the library list is (`list::seal`), and **a file that is not
//! whole and right gives no list at all**: half a list could give a program the rights of another.
//!
//! An entry is a program's path and the SHA-256 of what was there, the SHA-256 of the copy of the policy that was shown and said yes to
//! (the copy is a file of `.nacre`, named [`copy_of`]), the variables `--var` gave at the yes, and the identity of every stick volume the
//! policy or the program names, as the shell keeps it for an alias. The path is the key: one entry for a path.
//!
//! Every byte of the file is hostile: nothing here panics on any, and what a table may cost is bounded by the file it is in.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::list::{Damaged, Hash, hex, same_path, seal_whole, unhex, unseal};

/// What an entry's runner line holds for a `.wasm` (`docs/design-wasm-direct.md`, T4): one value of the SHA-256 of the runner and that of the
/// translator this system was made with, as a fixed head and two fields of 32 bytes each. The runner line of a compiled component is the
/// SHA-256 of a runner file, which is never this (it is a hash of a different message), so the two kinds of entry are never equal; and the
/// value changes with either tool, and with their order.
pub fn wasm_pin(runner: &Hash, translator: &Hash) -> Hash {
    let mut message = [0u8; WASM_PIN_HEAD.len() + 64];
    message[..WASM_PIN_HEAD.len()].copy_from_slice(WASM_PIN_HEAD);
    message[WASM_PIN_HEAD.len()..WASM_PIN_HEAD.len() + 32].copy_from_slice(runner);
    message[WASM_PIN_HEAD.len() + 32..].copy_from_slice(translator);
    crate::list::hash(&message)
}

const WASM_PIN_HEAD: &[u8; 20] = b"nacre-wasm-direct 1\n";

/// The most entries: one for a path.
pub const ENTRIES_MOST: usize = 32;
/// The longest path kept, as it is, in plain ASCII.
pub const PATH_MOST: usize = 256;
/// The most volumes one entry names, and the most variables it holds.
pub const VOLUMES_MOST: usize = 4;
pub const VARS_MOST: usize = 4;
/// The longest name of a volume or of a variable, the longest identity of a volume, and the longest value of a variable.
pub const NAME_MOST: usize = 32;
pub const IDENT_MOST: usize = 96;
pub const VALUE_MOST: usize = 128;
/// The most libraries named by path that one entry pins.
pub const LIBS_MOST: usize = 4;
/// The largest file that holds a list: every entry at its longest (about 3 KiB) is less.
pub const FILE_MOST: usize = 128 << 10;
/// The bytes of heap that reading, changing and writing the list take at the most: to be asked for before the list is read.
pub const ROOM: usize = 512 << 10;

const HEAD: &str = "nacre policies 1\n";

/// The name of the copy of a policy, in `.nacre`.
pub fn copy_of(copy: &Hash) -> String {
    alloc::format!("pol-{}", hex(copy))
}

/// Whether a file of `.nacre` by this name is a copy of a policy, or one that was on its way to be.
pub fn is_copy(name: &str) -> bool {
    name.strip_prefix(".incoming-").unwrap_or(name).starts_with("pol-")
}

/// Whether `path` can be kept as it is: plain printable ASCII, and not long.
pub fn keepable(path: &str) -> bool {
    !path.is_empty() && path.len() <= PATH_MOST && path.bytes().all(|b| matches!(b, b' '..=b'~')) && !path.starts_with(' ') && !path.ends_with(' ')
}

fn word(text: &str) -> bool {
    !text.is_empty() && text.len() <= NAME_MOST && text.bytes().all(|b| b.is_ascii_graphic())
}

fn line(text: &str, most: usize) -> bool {
    text.len() <= most && text.bytes().all(|b| matches!(b, b' '..=b'~')) && !text.starts_with(' ') && !text.ends_with(' ')
}

/// What was allowed for one program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The program's path, as the shell resolves it: `/bin/tool`, or `NAME:/tool` for a stick's volume.
    pub path: String,
    /// The SHA-256 of the program's file.
    pub program: Hash,
    /// The SHA-256 of the copy of the policy.
    pub copy: Hash,
    /// Each volume named, by the name or alias the policy uses, and its identity as an alias keeps it.
    pub volumes: Vec<(String, String)>,
    /// The SHA-256 of what the start hands over and where each thing really is: for the program and for each path of the policy, whether it
    /// is read or changed, the identity of its volume (or the pool), and the path there. A name that means another volume later changes it.
    pub reach: Hash,
    /// Each library the policy names by path, with the SHA-256 of the file that was allowed: it runs with the program's rights.
    pub libs: Vec<(String, Hash)>,
    /// For a compiled component, the SHA-256 of the runner that was allowed.
    pub runner: Option<Hash>,
    /// Each `--var` given at the yes.
    pub vars: Vec<(String, String)>,
}

/// What a start differs in from what was allowed, by the first thing found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Difference {
    /// The library at this path is another file than the one allowed.
    Library(String),
    /// A library that was not allowed is read, or one that was is not.
    Libraries(String),
    /// The runner is not the one allowed.
    Runner,
    /// What the policy's paths mean is not what they meant: one is on another volume.
    Reach,
    /// A stick handed over, by its identity, that was not allowed.
    Stick(String),
    /// A stick that was allowed, by its identity, and is not handed over.
    Missing(String),
}

impl Entry {
    /// What a start with these libraries (by path), this runner and these sticks (by identity) differs in from what was allowed.
    pub fn differs(&self, libs: &[(String, Hash)], runner: Option<Hash>, reach: &Hash, sticks: &[String]) -> Option<Difference> {
        for (path, hash) in libs {
            match self.libs.iter().find(|(allowed, _)| allowed == path) {
                Some((_, was)) if was == hash => {}
                Some(_) => return Some(Difference::Library(path.clone())),
                None => return Some(Difference::Libraries(path.clone())),
            }
        }
        if let Some((path, _)) = self.libs.iter().find(|(path, _)| !libs.iter().any(|(read, _)| read == path)) {
            return Some(Difference::Libraries(path.clone()));
        }
        if self.runner != runner {
            return Some(Difference::Runner);
        }
        // Another stick is the plainer sentence, and is said before the paths' meaning, which it changes too.
        if let Some(stick) = sticks.iter().find(|stick| !self.volumes.iter().any(|(_, identity)| identity == *stick)) {
            return Some(Difference::Stick(stick.clone()));
        }
        if self.reach != *reach {
            return Some(Difference::Reach);
        }
        self.volumes.iter().find(|(_, identity)| !sticks.contains(identity)).map(|(_, identity)| Difference::Missing(identity.clone()))
    }

    fn fits(&self) -> bool {
        keepable(&self.path)
            && self.volumes.len() <= VOLUMES_MOST
            && self.vars.len() <= VARS_MOST
            && self.libs.len() <= LIBS_MOST
            && self.libs.iter().all(|(path, _)| keepable(path))
            // What `read` refuses is not put: a name, or a path, twice.
            && self.volumes.iter().enumerate().all(|(at, (name, _))| self.volumes[..at].iter().all(|(had, _)| had != name))
            && self.libs.iter().enumerate().all(|(at, (path, _))| self.libs[..at].iter().all(|(had, _)| had != path))
            && self.vars.iter().enumerate().all(|(at, (name, _))| self.vars[..at].iter().all(|(had, _)| had != name))
            && self.volumes.iter().all(|(name, identity)| word(name) && line(identity, IDENT_MOST) && !identity.is_empty())
            && self.vars.iter().all(|(name, value)| word(name) && !name.contains('=') && line(value, VALUE_MOST))
    }
}

/// What is allowed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policies {
    pub entries: Vec<Entry>,
}

/// Why an entry was not put on the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The list holds [`ENTRIES_MOST`] already.
    Full,
    /// A path, a name or a value that cannot be kept as it is.
    Unkeepable,
}

impl Policies {
    /// The entry for the program at `path`: a stick's volume is told by its name without regard to case, as elsewhere.
    pub fn at(&self, path: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| same_path(&entry.path, path))
    }

    /// An entry for a program of this content, at another path than `not`.
    pub fn elsewhere(&self, program: &Hash, not: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| &entry.program == program && !same_path(&entry.path, not))
    }

    /// Puts `entry` on the list, in place of the one for its path.
    pub fn put(&mut self, entry: Entry) -> Result<(), Refused> {
        if !entry.fits() {
            return Err(Refused::Unkeepable);
        }
        match self.entries.iter().position(|had| same_path(&had.path, &entry.path)) {
            Some(at) => self.entries[at] = entry,
            None if self.entries.len() == ENTRIES_MOST => return Err(Refused::Full),
            None => self.entries.push(entry),
        }
        Ok(())
    }

    /// Takes the entry for `path` off the list.
    pub fn remove(&mut self, path: &str) -> Option<Entry> {
        let at = self.entries.iter().position(|entry| same_path(&entry.path, path))?;
        Some(self.entries.remove(at))
    }

    /// Whether some entry names this copy.
    pub fn names(&self, copy: &Hash) -> bool {
        self.entries.iter().any(|entry| &entry.copy == copy)
    }

    /// The file that holds the list.
    pub fn write(&self) -> Vec<u8> {
        let mut out = String::from(HEAD);
        for entry in &self.entries {
            let _ = writeln!(out, "policy {} {} {}", hex(&entry.program), hex(&entry.copy), entry.path);
            for (name, identity) in &entry.volumes {
                let _ = writeln!(out, "volume {name} {identity}");
            }
            let _ = writeln!(out, "reach {}", hex(&entry.reach));
            for (path, hash) in &entry.libs {
                let _ = writeln!(out, "lib {} {path}", hex(hash));
            }
            if let Some(runner) = &entry.runner {
                let _ = writeln!(out, "runner {}", hex(runner));
            }
            for (name, value) in &entry.vars {
                let _ = writeln!(out, "var {name} {value}");
            }
        }
        seal_whole(out)
    }

    /// The list that `file` holds; [`Damaged`] where it is cut, changed, or not what [`Policies::write`] makes.
    pub fn read(file: &[u8]) -> Result<Policies, Damaged> {
        let lines = unseal(HEAD, file, FILE_MOST)?;
        let mut list = Policies::default();
        for line in lines.split_terminator('\n') {
            list.take(line).ok_or(Damaged)?;
        }
        // Nothing but what `write` makes: no second way to say a thing.
        if list.write() != file { Err(Damaged) } else { Ok(list) }
    }

    fn take(&mut self, line: &str) -> Option<()> {
        let (what, rest) = line.split_once(' ')?;
        match what {
            "policy" => {
                let mut words = rest.splitn(3, ' ');
                let program = unhex(words.next()?)?;
                let copy = unhex(words.next()?)?;
                let path = String::from(words.next()?);
                if self.entries.len() == ENTRIES_MOST || self.at(&path).is_some() {
                    return None;
                }
                let entry = Entry { path, program, copy, volumes: Vec::new(), reach: [0; 32], libs: Vec::new(), runner: None, vars: Vec::new() };
                if !entry.fits() {
                    return None;
                }
                self.entries.push(entry);
            }
            "volume" => {
                let (name, identity) = rest.split_once(' ')?;
                let entry = self.entries.last_mut()?;
                if !entry.vars.is_empty() || !entry.libs.is_empty() || entry.runner.is_some() || entry.reach != [0; 32] || entry.volumes.len() == VOLUMES_MOST || entry.volumes.iter().any(|(had, _)| had == name) {
                    return None;
                }
                entry.volumes.push((String::from(name), String::from(identity)));
                if !entry.fits() {
                    return None;
                }
            }
            "reach" => {
                let entry = self.entries.last_mut()?;
                if !entry.vars.is_empty() || !entry.libs.is_empty() || entry.runner.is_some() || entry.reach != [0; 32] {
                    return None;
                }
                entry.reach = unhex(rest)?;
            }
            "lib" => {
                let (hash, path) = rest.split_once(' ')?;
                let entry = self.entries.last_mut()?;
                if !entry.vars.is_empty() || entry.runner.is_some() || entry.libs.len() == LIBS_MOST || entry.libs.iter().any(|(had, _)| had == path) {
                    return None;
                }
                entry.libs.push((String::from(path), unhex(hash)?));
                if !entry.fits() {
                    return None;
                }
            }
            "runner" => {
                let entry = self.entries.last_mut()?;
                if !entry.vars.is_empty() || entry.runner.is_some() {
                    return None;
                }
                entry.runner = Some(unhex(rest)?);
            }
            "var" => {
                let (name, value) = rest.split_once(' ')?;
                let entry = self.entries.last_mut()?;
                if entry.vars.len() == VARS_MOST || entry.vars.iter().any(|(had, _)| had == name) {
                    return None;
                }
                entry.vars.push((String::from(name), String::from(value)));
                if !entry.fits() {
                    return None;
                }
            }
            _ => return None,
        }
        Some(())
    }
}
