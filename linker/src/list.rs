//! The owner's list of which programs may use which libraries
//! (`docs/design-shared-libraries.md`, stage 3): what it holds, the file that
//! keeps it, and what a change to it means. The shell reads and writes the
//! file; nothing here does.
//!
//! A library and a program are each known by the SHA-256 of their content. A
//! path is kept beside a program for what is said of it, and grants nothing.
//!
//! **A file that is not whole and right gives no list at all**: half a list
//! could give a program another build than the owner chose. It ends with a
//! digest of what is before it, so that damage is seen; that is no defence
//! against someone who writes the drive on purpose.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// The most libraries on the list.
pub const LIBRARIES_MOST: usize = 32;
/// The most uses, of all libraries together.
pub const USES_MOST: usize = 256;
/// The most libraries one program is allowed by name: what a start takes.
pub const PER_PROGRAM: usize = 4;
/// The longest name of a library.
pub const NAME_MOST: usize = 64;
/// The longest path kept of a program.
pub const PATH_MOST: usize = 64;
/// The largest file that holds a list: every line at its longest is less.
pub const FILE_MOST: usize = 96 << 10;
/// The hexadecimal digits of a hash that are printed, and the fewest that
/// choose a build: 64 bits, which no second file can be made to share.
pub const SHOWN: usize = 16;

const HEAD: &str = "nacre libraries 1\n";
/// `end `, 16 digits and the line's end.
const TAIL: usize = 4 + 16 + 1;

pub type Hash = [u8; 32];

/// The SHA-256 of `bytes`.
pub fn hash(bytes: &[u8]) -> Hash {
    let mut hash = nacre_sha256::Sha256::new();
    hash.update(bytes);
    hash.finish()
}

/// The first [`SHOWN`] digits of `hash`.
pub fn short(hash: &Hash) -> String {
    let mut text = hex(hash);
    text.truncate(SHOWN);
    text
}

/// All of `hash` in digits.
pub fn hex(hash: &Hash) -> String {
    let mut text = String::new();
    for byte in hash {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn unhex(text: &str) -> Option<Hash> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let mut hash = [0; 32];
    for (at, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(hash)
}

/// Whether `name` can be a library's on the list. A soname is the file's own
/// word, so it is hostile: nothing that could be taken for another part of a
/// line, or that only looks like a name, is one.
pub fn is_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MOST
        && !matches!(name[0], b'.' | b'-')
        && name != b"any"
        && name != b"all"
        && name.iter().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(b))
}

/// `path` as it is kept and printed: printable ASCII, what is not being `?`,
/// and the end of one that is too long, with `...` for its start.
pub fn shown_path(path: &str) -> String {
    let all: String = path.chars().map(|c| if matches!(c, ' '..='~') { c } else { '?' }).collect();
    if all.len() <= PATH_MOST {
        return all;
    }
    let mut kept = String::from("...");
    kept.push_str(&all[all.len() - (PATH_MOST - 3)..]);
    kept
}

/// How a program came to be allowed a library: what it is without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// It needs it: it does not start without it.
    Needs,
    /// It lends its names to a plugin: it starts without it.
    Takes,
    /// It needs other libraries, and may load this one or be led to it by one.
    May,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub hash: Hash,
    pub kind: Kind,
    /// Where it was when it was allowed, for what is said of it.
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Library {
    pub hash: Hash,
    pub name: String,
    /// The libraries it needs itself (`DT_NEEDED`).
    pub needs: Vec<String>,
}

/// One pair of the list. With no program, any program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Use {
    pub library: Hash,
    pub program: Option<Program>,
}

impl Use {
    fn who(&self) -> Option<Hash> {
        self.program.as_ref().map(|p| p.hash)
    }
}

/// Why the list takes no more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Name,
    /// [`LIBRARIES_MOST`].
    Libraries,
    /// [`USES_MOST`].
    Uses,
    /// [`PER_PROGRAM`].
    Program,
}

/// What a program loses with a change to the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    Start,
    /// It starts without it.
    Without,
    /// It may not start, or goes without it.
    Maybe,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct List {
    pub libraries: Vec<Library>,
    pub uses: Vec<Use>,
}

impl List {
    pub fn library(&self, hash: &Hash) -> Option<&Library> {
        self.libraries.iter().find(|l| l.hash == *hash)
    }

    fn name_of(&self, hash: &Hash) -> &str {
        self.library(hash).map_or("", |l| l.name.as_str())
    }

    /// Adds a library. `false`: that build is here already.
    pub fn add(&mut self, library: Library) -> Result<bool, Refused> {
        if !is_name(library.name.as_bytes())
            || library.needs.len() > crate::NEEDED_MOST
            || !library.needs.iter().all(|n| is_name(n.as_bytes()))
        {
            return Err(Refused::Name);
        }
        if self.library(&library.hash).is_some() {
            return Ok(false);
        }
        if self.libraries.len() == LIBRARIES_MOST {
            return Err(Refused::Libraries);
        }
        self.libraries.push(library);
        Ok(true)
    }

    /// The builds that `typed` names: a name, or `name@digits` of one build.
    pub fn find(&self, typed: &str) -> Vec<Hash> {
        let (name, digits) = match typed.split_once('@') {
            Some((name, digits)) if digits.len() >= SHOWN => (name, Some(digits)),
            Some(_) => return Vec::new(),
            None => (typed, None),
        };
        self.libraries
            .iter()
            .filter(|l| l.name == name && digits.is_none_or(|d| hex(&l.hash).starts_with(d)))
            .map(|l| l.hash)
            .collect()
    }

    /// Allows `program`, or any program, the build `library`, which is on the
    /// list. One program has at most one build of a name: the other that it
    /// had is answered.
    pub fn allow(&mut self, library: &Hash, program: Option<Program>) -> Result<Option<Hash>, Refused> {
        let name = String::from(self.name_of(library));
        if name.is_empty() {
            return Err(Refused::Name);
        }
        let who = program.as_ref().map(|p| p.hash);
        let at = self.uses.iter().position(|u| u.who() == who && self.name_of(&u.library) == name);
        let new = Use { library: *library, program };
        if let Some(at) = at {
            let old = core::mem::replace(&mut self.uses[at], new).library;
            return Ok(Some(old).filter(|old| old != library));
        }
        if self.uses.len() == USES_MOST {
            return Err(Refused::Uses);
        }
        if who.is_some() && self.uses.iter().filter(|u| u.who() == who).count() == PER_PROGRAM {
            return Err(Refused::Program);
        }
        self.uses.push(new);
        Ok(None)
    }

    /// The build of `name` that the program with `hash` may use: its own
    /// before the one for any.
    pub fn choose(&self, program: &Hash, name: &[u8]) -> Option<&Library> {
        let of = |who: Option<Hash>| {
            self.uses
                .iter()
                .filter(|u| u.who() == who)
                .filter_map(|u| self.library(&u.library))
                .find(|l| l.name.as_bytes() == name)
        };
        of(Some(*program)).or_else(|| of(None))
    }

    /// What the program with `hash` is allowed by itself, and not as any is.
    pub fn theirs<'a>(&'a self, program: &'a Hash) -> impl Iterator<Item = &'a Library> {
        self.uses.iter().filter(|u| u.who() == Some(*program)).filter_map(|u| self.library(&u.library))
    }

    /// The hash that the file at `path` had when it was allowed `name`, if it
    /// was, and has another now.
    pub fn changed(&self, path: &str, program: &Hash, name: &[u8]) -> Option<Hash> {
        if self.choose(program, name).is_some() {
            return None;
        }
        self.uses
            .iter()
            .filter(|u| self.name_of(&u.library).as_bytes() == name)
            .filter_map(|u| u.program.as_ref())
            .find(|p| same_path(&p.path, path) && p.hash != *program)
            .map(|p| p.hash)
    }

    /// Takes a build off the list, with all its uses.
    pub fn remove(&mut self, library: &Hash) {
        self.uses.retain(|u| u.library != *library);
        self.libraries.retain(|l| l.hash != *library);
    }

    /// Who loses what when the list becomes `after`: each program once for a
    /// name, and `None` for whoever had it as any program does.
    pub fn losses(&self, after: &List) -> Vec<(Option<&Program>, String, Loss)> {
        let mut losses = Vec::new();
        for gone in self.uses.iter().filter(|u| !after.uses.contains(u)) {
            let name = self.name_of(&gone.library);
            match &gone.program {
                Some(program) if after.choose(&program.hash, name.as_bytes()).is_none() => {
                    let through = self.theirs(&program.hash).any(|l| l.needs.iter().any(|n| n == name));
                    lose(&mut losses, Some(program), name, match program.kind {
                        Kind::Needs => Loss::Start,
                        _ if through => Loss::Start,
                        Kind::Takes => Loss::Without,
                        Kind::May => Loss::Maybe,
                    });
                }
                Some(_) => {}
                None if after.uses.iter().any(|u| u.program.is_none() && after.name_of(&u.library) == name) => {}
                None => {
                    // Those of the list that are led to it by a library of theirs.
                    for u in &self.uses {
                        if let Some(program) = &u.program
                            && after.choose(&program.hash, name.as_bytes()).is_none()
                            && self.theirs(&program.hash).any(|l| l.needs.iter().any(|n| n == name))
                        {
                            lose(&mut losses, Some(program), name, Loss::Start);
                        }
                    }
                    lose(&mut losses, None, name, Loss::Start);
                }
            }
        }
        losses
    }

    /// The file that holds the list.
    pub fn write(&self) -> Vec<u8> {
        let mut out = String::from(HEAD);
        for library in &self.libraries {
            let _ = write!(out, "lib {} {}", hex(&library.hash), library.name);
            for need in &library.needs {
                let _ = write!(out, " {need}");
            }
            out.push('\n');
        }
        for u in &self.uses {
            let _ = write!(out, "use {} ", hex(&u.library));
            let _ = match &u.program {
                None => writeln!(out, "any"),
                Some(p) => {
                    let kind = match p.kind {
                        Kind::Needs => "needs",
                        Kind::Takes => "takes",
                        Kind::May => "may",
                    };
                    writeln!(out, "{} {kind} {}", hex(&p.hash), p.path)
                }
            };
        }
        let digest = digest(out.as_bytes());
        let _ = writeln!(out, "end {digest:016x}");
        out.into_bytes()
    }

    /// The list that `file` holds: whole, or none of it.
    pub fn read(file: &[u8]) -> Result<List, Damaged> {
        let body = file.len().checked_sub(TAIL).filter(|_| file.len() <= FILE_MOST).ok_or(Damaged)?;
        let (body, end) = file.split_at_checked(body).ok_or(Damaged)?;
        let mut said = String::new();
        let _ = writeln!(said, "end {:016x}", digest(body));
        if end != said.as_bytes() {
            return Err(Damaged);
        }
        let lines = core::str::from_utf8(body).map_err(|_| Damaged)?.strip_prefix(HEAD).ok_or(Damaged)?;
        let mut list = List::default();
        for line in lines.split_terminator('\n') {
            list.take(line).ok_or(Damaged)?;
        }
        // Nothing but what `write` makes: no second way to say a thing.
        if list.write() != file { Err(Damaged) } else { Ok(list) }
    }

    /// Takes one line of the file, by the rules that made it.
    fn take(&mut self, line: &str) -> Option<()> {
        let (what, rest) = line.split_once(' ')?;
        match what {
            "lib" if self.uses.is_empty() => {
                let mut words = rest.split(' ');
                let hash = unhex(words.next()?)?;
                let name = String::from(words.next()?);
                let needs = words.take(crate::NEEDED_MOST + 1).map(String::from).collect();
                self.add(Library { hash, name, needs }).ok()?.then_some(())
            }
            "use" => {
                let (library, rest) = rest.split_once(' ')?;
                let library = unhex(library)?;
                let program = match rest {
                    "any" => None,
                    _ => {
                        let mut words = rest.splitn(3, ' ');
                        let hash = unhex(words.next()?)?;
                        let kind = match words.next()? {
                            "needs" => Kind::Needs,
                            "takes" => Kind::Takes,
                            "may" => Kind::May,
                            _ => return None,
                        };
                        let path = words.next()?;
                        if path.is_empty() || shown_path(path) != path {
                            return None;
                        }
                        Some(Program { hash, kind, path: String::from(path) })
                    }
                };
                let before = self.uses.len();
                self.allow(&library, program).ok()?;
                // A second for one program and name took the first's place.
                (self.uses.len() > before).then_some(())
            }
            _ => None,
        }
    }
}

/// Adds a loss that is not said yet.
fn lose<'a>(losses: &mut Vec<(Option<&'a Program>, String, Loss)>, program: Option<&'a Program>, name: &str, loss: Loss) {
    if !losses.iter().any(|(p, n, _)| p.map(|p| p.hash) == program.map(|p| p.hash) && n == name) {
        losses.push((program, String::from(name), loss));
    }
}

/// Whether two paths, as typed, are one: `/bin/x` and `bin/x` are.
pub fn same_path(a: &str, b: &str) -> bool {
    a.trim_start_matches('/') == b.trim_start_matches('/')
}

/// The file is not one this program wrote whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damaged;

fn digest(text: &[u8]) -> u64 {
    hash(text)[..8].iter().fold(0, |held, &byte| held << 8 | u64::from(byte))
}
