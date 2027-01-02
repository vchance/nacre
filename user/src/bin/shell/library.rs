//! `library` and what a start takes from the owner's list
//! (`docs/design-shared-libraries.md`, stage 3). What the list may hold, and
//! what a change to it means, is `nacre_linker::list`'s.
//!
//! The list and a copy of each library on it are in `.nacre/` **of the pool**,
//! read through the shell's own grant and no other way: a stick's `.nacre` is
//! a folder like any other. Every file looked at is read whole first, and the
//! hash is of the bytes that are then used.

use alloc::borrow::Cow;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::{At, ERROR, Failure as Refusal, Launch, LibraryCommand, PLAIN, SHELLS, print_bytes};
use nacre_linker::Library;
use nacre_linker::list::{self, FILE_MOST, Hash, Kind, List, Loss, PER_PROGRAM, Program, Refused, Who, hex, is_copy, is_name, printable, same_path, shown_path};
use user::link::shell::FILES;

use super::storage::{self, ProgramFile};
use super::volumes::{self, Place};
use super::{Jobs, LIBRARIES, NO_ROOM, SHIPPED, is_hex, room_for, stick};

/// The list's file, in [`SHELLS`].
const FILE: &str = "libraries";
/// Where `library remove all` puts one that cannot be read.
const DAMAGED: &str = "libraries.damaged";
const UNREADABLE: &str = "the library list cannot be read, so nothing on it is allowed\n    library remove all";

/// What is written to nowhere.
struct Quiet;

impl Write for Quiet {
    fn write_str(&mut self, _: &str) -> core::fmt::Result {
        Ok(())
    }
}

/// The path of a file as the list keeps it: with its volume's name where that
/// is a stick's, and none for the pool.
fn kept(volume: Option<&str>, typed: &str) -> String {
    let path = At::typed(typed).path;
    match volume {
        Some(volume) => alloc::format!("{volume}:/{path}"),
        None => alloc::format!("/{path}"),
    }
}

/// Refuses what there is not the heap for: a shell that runs out of it ends.
fn room(bytes: usize, pages: usize) -> Result<(), Refusal> {
    if room_for(bytes.div_ceil(4096), pages) { Ok(()) } else { Err(Refusal::Said(NO_ROOM)) }
}

/// The name of the copy of a library, in [`SHELLS`].
fn copy_of(library: &Hash) -> String {
    alloc::format!("lib-{}", hex(library))
}

/// `path` as a command that is suggested would have it typed: all of it.
fn typed(path: &str) -> String {
    let shown = printable(path);
    if shown.contains(' ') { alloc::format!("\"{shown}\"") } else { shown }
}

/// The bytes of the file that was read as the `n`th library.
fn read_bytes<'a>(n: usize, file: &ProgramFile) -> &'a [u8] {
    // SAFETY: `file.bytes` bytes were left mapped there, which nothing writes
    // until the capability is deleted, after their last use.
    unsafe { core::slice::from_raw_parts(LIBRARIES[n].here() as *const u8, file.bytes) }
}

/// The SHA-256 of the file that was read as the `n`th library: made once,
/// whoever asks, of the bytes that are then used.
pub(super) fn digest(n: usize, file: &ProgramFile) -> Hash {
    *file.digest.get_or_init(|| list::hash(read_bytes(n, file)))
}

fn shipped(name: &[u8]) -> bool {
    SHIPPED.iter().any(|(shipped, _)| shipped.as_bytes() == name)
}

/// What a program needs, whether it lends a plugin its names, and whether it
/// is a program at all.
struct Uses<'a> {
    needs: Vec<&'a [u8]>,
    lends: bool,
    program: bool,
}

fn uses(image: &[u8]) -> Uses<'_> {
    let machine = user::spawn::MACHINE;
    let limits = loader::Limits::NACRE;
    let needs = Library::program(image, machine).map(|p| p.needs().to_vec()).unwrap_or_default();
    let lends = needs.is_empty() && nacre_linker::lends(image, machine);
    let program = loader::parse(image, machine, &limits).is_ok()
        || !needs.is_empty() && loader::parse_needing(image, machine, &limits).is_ok();
    Uses { needs, lends, program }
}

impl Jobs {
    fn say(&mut self, line: core::fmt::Arguments<'_>) -> Result<(), Refusal> {
        writeln!(self, "{line}").map_err(|_| Refusal::Print)
    }

    /// Says why a `library` command did nothing.
    fn no(&mut self, why: core::fmt::Arguments<'_>) -> Refusal {
        match writeln!(self, "{ERROR}{why}{PLAIN}") {
            Ok(()) => Refusal::Reported,
            Err(_) => Refusal::Print,
        }
    }

    /// The list; `None` where the one that is there cannot be read.
    fn load_list(&mut self) -> Result<Option<List>, Refusal> {
        self.files_there()?;
        let path = alloc::format!("{SHELLS}/{FILE}");
        Ok(match storage::read_whole(FILES, &path, FILE_MOST)? {
            None => Some(List::default()),
            Some(file) => List::read(&file).ok(),
        })
    }

    /// The list, for a command that needs one that reads.
    fn list_there(&mut self) -> Result<List, Refusal> {
        match self.load_list()? {
            Some(list) => Ok(list),
            None => Err(self.no(format_args!("{UNREADABLE}"))),
        }
    }

    /// Writes the list: whole, or what was there stays.
    fn save_list(&mut self, list: &List) -> Result<(), Refusal> {
        self.unstopped()?;
        storage::replace(FILES, SHELLS, FILE, &list.write())
    }

    /// Reads the file typed as `path` whole, as the first library.
    fn read_typed(&mut self, path: &str, most: u64, words: &'static storage::Words) -> Result<ProgramFile, Refusal> {
        self.read_one(path, 0, most, words)?
            .map_err(|(prefix, failure)| stick::said_on(self, &prefix, failure))
    }

    /// Where the file typed as `path` is, and its path as the list keeps it.
    fn locate(&mut self, path: &str) -> Result<(Place, String), Refusal> {
        let at = At::typed(path);
        let place = match at.volume {
            Some(name) => self.place(name, at.path)?,
            None => self.unnamed()?,
        };
        let kept = match &place {
            Place::Pool => kept(None, path),
            Place::Stick { called, .. } | Place::Pearl { called, .. } => kept(Some(called), path),
        };
        Ok((place, kept))
    }

    /// What the file typed as `path` holds, if it can be read, and its path as
    /// the list keeps it. Nothing is said of a volume or a file that is not
    /// there: `deny` goes on without.
    fn look_quietly(&mut self, path: &str) -> Result<(Option<Hash>, String), Refusal> {
        let at = At::typed(path);
        let (sources, interrupt) = (self.sources(), self.interrupt);
        let (place, volume) = match (at.volume, self.default.as_ref()) {
            (Some(name), _) => {
                let place = self.with_names(|_, names| volumes::place(sources, names, name, at.path, false, interrupt, &mut Quiet));
                (place.ok(), Some(String::from(name)))
            }
            (None, Some(chosen)) => {
                let session = volumes::still(sources, chosen, &mut Quiet).ok();
                let called = chosen.called.clone();
                (session.map(|session| Place::Stick { called: called.clone(), session }), Some(called))
            }
            (None, None) => (Some(Place::Pool), None),
        };
        self.unstopped()?;
        let as_kept = match &place {
            Some(Place::Pool) => kept(None, path),
            Some(Place::Stick { called, .. } | Place::Pearl { called, .. }) => kept(Some(called), path),
            None => kept(volume.as_deref(), path),
        };
        let mut now = None;
        if let Some(place) = place
            && !matches!(place, Place::Pearl { .. })
            && let Ok(file) = self.read_in(place, path, 0, storage::PROGRAM_MOST, &storage::PROGRAM)?
        {
            now = Some(list::hash(read_bytes(0, &file)));
            let _ = user::delete(file.memory);
        }
        Ok((now, as_kept))
    }

    pub(super) fn library_watched(&mut self, command: LibraryCommand<'_>) -> Result<(), Refusal> {
        self.read_names()?;
        room(list::ROOM + nacre_linker::LOOK_ROOM, 1)?;
        let pending = self.library_pending.take();
        match command {
            LibraryCommand::List => self.library_list(),
            LibraryCommand::Needs(path) => self.library_needs(path),
            LibraryCommand::Add(path) => self.library_add(path),
            LibraryCommand::Allow(name, who) => self.library_allow(name, who),
            LibraryCommand::Deny(name, who) => self.library_deny(name, who),
            LibraryCommand::Remove(name) => self.library_remove(name, pending),
        }
    }

    fn library_list(&mut self) -> Result<(), Refusal> {
        let list = self.list_there()?;
        let mut none = list.libraries.is_empty();
        for (name, hash) in SHIPPED.iter().rev() {
            if hash.is_some() {
                none = false;
                self.say(format_args!("{name:<20} {:<16}  any program", "shipped"))?;
            }
        }
        for library in &list.libraries {
            let (name, hash) = (&library.name, list.digits(&library.hash));
            let mut used = false;
            for u in list.uses.iter().filter(|u| u.library == library.hash) {
                self.unstopped()?;
                used = true;
                match &u.program {
                    None => self.say(format_args!("{name:<20} {hash}  any program"))?,
                    Some(p) => self.say(format_args!("{name:<20} {hash}  {} {}", list.digits(&p.hash), p.path))?,
                }
            }
            if !used {
                self.say(format_args!("{name:<20} {hash}  no program may use it"))?;
            }
        }
        if none {
            self.say(format_args!("no libraries are on the list"))?;
        }
        Ok(())
    }

    fn library_needs(&mut self, path: &str) -> Result<(), Refusal> {
        let file = self.read_typed(path, storage::PROGRAM_MOST, &storage::PROGRAM)?;
        let done = self.say_needs(path, read_bytes(0, &file));
        let _ = user::delete(file.memory);
        done
    }

    fn say_needs(&mut self, path: &str, bytes: &[u8]) -> Result<(), Refusal> {
        let found = uses(bytes);
        let (needs, hash) = if found.program {
            (found.needs, Some(list::hash(bytes)))
        } else {
            match Library::needing(bytes, user::spawn::MACHINE) {
                Ok(library) => (library.needs().to_vec(), None),
                Err(why) => return Err(self.not_joined(shown_path(path).as_bytes(), why, "a program")),
            }
        };
        let list = self.list_there()?;
        for need in &needs {
            print_bytes(self, need, false).map_err(|_| Refusal::Print)?;
            let name = core::str::from_utf8(need).ok().filter(|_| is_name(need));
            let Some(name) = name else {
                self.say(format_args!("  no library can have that name here"))?;
                continue;
            };
            if shipped(need) {
                self.say(format_args!("  shipped"))?;
            } else if let Some(library) = hash.and_then(|h| list.choose(&h, need)) {
                self.say(format_args!("  {}  it may use it", list.digits(&library.hash)))?;
            } else if list.find(name).is_empty() {
                self.say(format_args!("  not here: library add FILE"))?;
            } else if hash.is_some() {
                self.say(format_args!("  not allowed: library allow {name} {}", typed(path)))?;
            } else {
                self.say(format_args!("  on the list"))?;
            }
        }
        if let Some(hash) = hash {
            for library in list.theirs(&hash).filter(|l| !needs.contains(&l.name.as_bytes())) {
                self.say(format_args!("{}  {}  handed to it for a plugin", library.name, list.digits(&library.hash)))?;
            }
        }
        if needs.is_empty() {
            self.say(format_args!("it needs no shared library"))?;
            if found.lends {
                self.say(format_args!("it takes plugins: allow one by name"))?;
            }
        }
        Ok(())
    }

    fn library_add(&mut self, path: &str) -> Result<(), Refusal> {
        let file = self.read_typed(path, storage::LIBRARY_MOST, &storage::ADDED)?;
        let done = self.add_read(path, read_bytes(0, &file), digest(0, &file));
        let _ = user::delete(file.memory);
        done
    }

    fn add_read(&mut self, path: &str, bytes: &[u8], hash: Hash) -> Result<(), Refusal> {
        if SHIPPED.iter().any(|(_, shipped)| shipped.is_some_and(|shipped| is_hex(&hash, shipped))) {
            return Err(Refusal::Said("that is shipped with the system: every program may use it"));
        }
        let by_path = nacre_posix::path::last(At::typed(path).path.as_bytes());
        let library = match Library::needing(bytes, user::spawn::MACHINE) {
            Ok(library) => library,
            Err(why) => return Err(self.not_joined(shown_path(path).as_bytes(), why, "a program")),
        };
        // The name a soname says, which is the file's, and so anyone's.
        let name = library.name().unwrap_or(by_path);
        if shipped(name) || shipped(by_path) {
            return Err(Refusal::Said("a library has the name of one the system ships, and is not it"));
        }
        let mut words = Vec::new();
        for word in core::iter::once(&name).chain(library.needs()) {
            match core::str::from_utf8(word).ok().filter(|_| is_name(word)) {
                Some(word) => words.push(String::from(word)),
                None => {
                    print_bytes(self, word, false).map_err(|_| Refusal::Print)?;
                    return Err(self.no(format_args!(
                        " cannot be a library's name here: letters, digits and . _ + - only, 64 at most"
                    )));
                }
            }
        }
        let name = words.remove(0);
        let mut list = self.list_there()?;
        let new = match list.add(list::Library { hash, name: name.clone(), needs: words }) {
            Ok(new) => new,
            Err(Refused::Libraries) => return Err(self.no(format_args!(
                "the list holds {} libraries, which is the most: library remove one", list::LIBRARIES_MOST
            ))),
            Err(_) => return Err(Refusal::Said("that library cannot be listed")),
        };
        // The copy first: a list never names one that was not written. Written
        // again if it is here, which mends a damaged one.
        self.unstopped()?;
        storage::replace(FILES, SHELLS, &copy_of(&hash), bytes)?;
        if !new {
            return self.say(format_args!("{name} (sha256 {}) is here already; its copy was written again", hex(&hash)));
        }
        self.save_list(&list)?;
        self.say(format_args!("{name} is added (sha256 {}); no program may use it yet", hex(&hash)))?;
        if list.find(&name).len() > 1 {
            self.say(format_args!("another build of that name is here: allow this one as {name}@{}", list.digits(&hash)))?;
        }
        Ok(())
    }

    /// The one build that `name` names, saying why not where there is none or
    /// more than one.
    fn one_build(&mut self, list: &List, name: &str, command: &str, rest: &str) -> Result<Hash, Refusal> {
        match list.find(name)[..] {
            [library] => Ok(library),
            [] => Err(self.no(format_args!("no library called {} is on the list\n    library add FILE", shown_path(name)))),
            ref builds => {
                for build in builds {
                    let name = name.split('@').next().unwrap_or(name);
                    self.say(format_args!("    library {command} {name}@{}{rest}", list.digits(build)))?;
                }
                Err(self.no(format_args!("{} builds have that name: say which", builds.len())))
            }
        }
    }

    fn library_allow(&mut self, name: &str, who: &str) -> Result<(), Refusal> {
        if shipped(name.as_bytes()) {
            return self.say(format_args!("{name} is shipped: every program may use it"));
        }
        let mut list = self.list_there()?;
        let rest = alloc::format!(" {}", typed(who));
        let hash = self.one_build(&list, name, "allow", &rest)?;
        let Some(library) = list.library(&hash).cloned() else {
            return Err(Refusal::Said("that library cannot be listed"));
        };
        let called = &library.name;
        let mut needs: Vec<String> = Vec::new();
        let program = match who {
            "any" => None,
            _ => {
                let (place, at) = self.locate(who)?;
                let file = self
                    .read_in(place, who, 0, storage::PROGRAM_MOST, &storage::PROGRAM)?
                    .map_err(|(prefix, failure)| stick::said_on(self, &prefix, failure))?;
                let bytes = read_bytes(0, &file);
                let found = uses(bytes);
                let kind = if found.needs.contains(&called.as_bytes()) {
                    Some(Kind::Needs)
                } else if !found.needs.is_empty() {
                    Some(Kind::May)
                } else {
                    found.lends.then_some(Kind::Takes)
                };
                let program = kind.map(|kind| Program { hash: list::hash(bytes), kind, path: shown_path(&at) });
                needs.extend(found.needs.iter().filter_map(|n| core::str::from_utf8(n).ok()).map(String::from));
                let is_one = found.program;
                let _ = user::delete(file.memory);
                if !is_one {
                    return Err(self.no(format_args!("{} is not a program", shown_path(who))));
                }
                let Some(program) = program else {
                    return Err(self.no(format_args!(
                        "{} uses no shared libraries: it needs none, and takes no plugins", shown_path(who)
                    )));
                };
                Some(program)
            }
        };
        // Earlier content of the same file, which still may.
        let earlier: Vec<Hash> = program.as_ref().map_or_else(Vec::new, |new| {
            list.uses
                .iter()
                .filter(|u| list.library(&u.library).is_some_and(|l| l.name == *called))
                .filter_map(|u| u.program.as_ref())
                .filter(|p| p.hash != new.hash && same_path(&p.path, &new.path))
                .map(|p| p.hash)
                .collect()
        });
        let replaced = match list.allow(&hash, program.clone()) {
            Ok(replaced) => replaced,
            Err(Refused::Program) => return Err(self.no(format_args!(
                "{} is allowed {PER_PROGRAM} libraries, which is the most a program takes: library deny one", shown_path(who)
            ))),
            Err(Refused::Uses) => return Err(self.no(format_args!(
                "the list allows {} pairs, which is the most: library deny one", list::USES_MOST
            ))),
            Err(_) => return Err(Refusal::Said("that library cannot be listed")),
        };
        if let Some(p) = &program {
            // What a start would take, the system's own among them.
            let needs: Vec<&str> = needs.iter().map(String::as_str).collect();
            let mut taken = list.taken(&p.hash, &needs);
            if taken.contains(&"libm.so.1") && !taken.contains(&"libc.so.1") {
                taken.push("libc.so.1");
            }
            if taken.len() > LIBRARIES.len() {
                return Err(self.no(format_args!(
                    "with that one {} would take {} libraries, the system's counted: a program takes {}",
                    p.path, taken.len(), LIBRARIES.len()
                )));
            }
        }
        self.save_list(&list)?;
        match &program {
            None => self.say(format_args!(
                "any program that needs {called} may use it, also one from a stick, and one added later (sha256 {})",
                hex(&hash)
            ))?,
            Some(p) => self.say(format_args!(
                "{} (sha256 {}) may use {called} (sha256 {})", p.path, hex(&p.hash), hex(&hash)
            ))?,
        }
        if let Some(old) = replaced {
            self.say(format_args!("and no longer the build {}", list.digits(&old)))?;
        }
        for old in earlier {
            let digits = list.digits(&old);
            self.say(format_args!("an earlier {} still may: library deny {called} @{digits}", shown_path(who)))?;
        }
        if let Some(p) = &program {
            for need in library.needs.iter().filter(|n| !shipped(n.as_bytes())) {
                if list.choose(&p.hash, need.as_bytes()).is_none() {
                    self.say(format_args!("{called} needs {need}:\n    library allow {need} {}", typed(who)))?;
                }
            }
        }
        Ok(())
    }

    /// Who loses what between `list` and `after`.
    fn say_losses(&mut self, list: &List, after: &List) -> Result<(), Refusal> {
        for (program, name, loss) in list.losses(after) {
            match (program, loss) {
                (None, _) => self.say(format_args!(
                    "a program that needs {name}, with no build of its own, will no longer start"
                ))?,
                (Some(p), Loss::Start) => {
                    self.say(format_args!("{} (sha256 {}) will no longer start", p.path, list.digits(&p.hash)))?;
                }
                (Some(p), Loss::Without) => {
                    self.say(format_args!("{} (sha256 {}) will start without {name}", p.path, list.digits(&p.hash)))?;
                }
                (Some(p), Loss::Maybe) => self.say(format_args!(
                    "{} (sha256 {}) may no longer start, or will go without {name}", p.path, list.digits(&p.hash)
                ))?,
            }
        }
        Ok(())
    }

    fn library_deny(&mut self, name: &str, who: &str) -> Result<(), Refusal> {
        if shipped(name.as_bytes()) {
            return Err(Refusal::Said("a shipped library is for every program"));
        }
        let list = self.list_there()?;
        // Every build of the name: to take away is the safe side.
        let builds = list.find(name);
        if builds.is_empty() {
            return Err(self.no(format_args!("no library called {} is on the list", shown_path(name))));
        }
        let mut after = list.clone();
        match who.strip_prefix('@') {
            _ if who == "any" => after.deny(&builds, Who::Any),
            Some(digits) => after.deny(&builds, Who::Digits(digits)),
            None => {
                let (now, path) = self.look_quietly(who)?;
                if now.is_none() {
                    self.say(format_args!("{} cannot be read now: it is meant by its path", shown_path(who)))?;
                }
                after.deny(&builds, Who::File(now, &path));
            }
        }
        if after == list {
            return self.say(format_args!("it may not use {} anyway", shown_path(name)));
        }
        self.save_list(&after)?;
        self.say(format_args!("{} is denied to {}", shown_path(name), shown_path(who)))?;
        self.say_losses(&list, &after)?;
        let plain = name.split('@').next().unwrap_or(name);
        if who != "any" && after.uses.iter().any(|u| u.program.is_none() && builds.contains(&u.library)) {
            self.say(format_args!("it may still use it, as any program may: library deny {} any", shown_path(plain)))?;
        }
        Ok(())
    }

    fn library_remove(&mut self, name: &str, pending: Option<Hash>) -> Result<(), Refusal> {
        if shipped(name.as_bytes()) {
            return Err(Refusal::Said("a shipped library cannot be removed"));
        }
        let list = match self.load_list()? {
            Some(list) => list,
            None if name == "all" => {
                self.unstopped()?;
                storage::put_aside(FILES, SHELLS, FILE, DAMAGED)?;
                storage::discard_all(FILES, SHELLS, is_copy)?;
                return self.say(format_args!("no libraries are on the list; the one that could not be read is {SHELLS}/{DAMAGED}"));
            }
            None => return Err(self.no(format_args!("{UNREADABLE}"))),
        };
        let mut after = list.clone();
        let mut gone = Vec::new();
        if name == "all" {
            gone.extend(list.libraries.iter().map(|l| l.hash));
        } else {
            gone.push(self.one_build(&list, name, "remove", "")?);
        }
        for library in &gone {
            after.remove(library);
        }
        // Asked for once more where somebody loses by it, of the same list.
        let mut meant = name.to_string().into_bytes();
        meant.extend(list.write());
        let meant = list::hash(&meant);
        if !list.losses(&after).is_empty() && pending != Some(meant) {
            self.say_losses(&list, &after)?;
            self.library_pending = Some(meant);
            return Err(self.no(format_args!("nothing is removed yet; type it again if you mean it")));
        }
        self.save_list(&after)?;
        // The list no longer names them: a copy that stays does no harm.
        if name == "all" {
            // Those nothing names too, which a power cut can leave.
            storage::discard_all(FILES, SHELLS, is_copy)?;
        } else {
            for library in &gone {
                let _ = storage::discard(FILES, SHELLS, &copy_of(library));
            }
        }
        match name {
            "all" => self.say(format_args!("no libraries are on the list")),
            _ => self.say(format_args!("{} is removed", shown_path(name))),
        }
    }

    /// Reads, from the copies in [`SHELLS`], what the owner's list gives the
    /// program in `image` and was not named with `--lib`: what it needs, what
    /// those need, and what it was allowed by name, for a plugin.
    pub(super) fn read_listed<'a>(
        &mut self,
        launch: &Launch<'a>,
        from: Option<&str>,
        image: &[u8],
        pages: usize,
        libraries: &mut Vec<(Cow<'a, str>, ProgramFile)>,
    ) -> Result<(), Refusal> {
        // What `--lib` handed over is parsed here too.
        let looking = if libraries.is_empty() { nacre_linker::LOOK_ROOM } else { nacre_linker::PARSE_ROOM };
        room(looking, pages)?;
        let found = uses(image);
        let mut wanted: Vec<Vec<u8>> = found.needs.iter().map(|n| n.to_vec()).collect();
        // The names that are there: what `--lib` handed over.
        let mut there: Vec<Vec<u8>> = Vec::new();
        for (n, (path, file)) in libraries.iter().enumerate() {
            let bytes = read_bytes(n, file);
            let by_path = nacre_posix::path::last(At::typed(path).path.as_bytes());
            // What is wrong with one is said when all are checked.
            let library = Library::needing(bytes, user::spawn::MACHINE).or_else(|_| Library::shipped(bytes, user::spawn::MACHINE));
            let name = library.as_ref().ok().and_then(Library::name).unwrap_or(by_path);
            there.push(name.to_vec());
            if let Ok(library) = &library {
                wanted.extend(library.needs().iter().map(|n| n.to_vec()));
            }
        }
        wanted.retain(|n| !shipped(n) && !there.contains(n));
        // A program that takes nothing is not looked up, nor hashed.
        if wanted.is_empty() && found.needs.is_empty() && !found.lends {
            return Ok(());
        }
        // Without a file system, or after `off`, there is no list.
        if wanted.is_empty() && (!self.files || self.off.files_off()) {
            return Ok(());
        }
        room(list::ROOM, pages)?;
        let list = match self.load_list()? {
            Some(list) => list,
            None if wanted.is_empty() => {
                return self.say(format_args!("{ERROR}the library list cannot be read: none of its libraries is handed over{PLAIN}"));
            }
            None => return Err(self.cannot(format_args!("{UNREADABLE}"))),
        };
        if wanted.is_empty() && list.uses.is_empty() {
            return Ok(());
        }
        let program = list::hash(image);
        let path = typed(launch.program);
        let as_kept = kept(from, launch.program);
        // Those allowed to it by name are wanted too, but not missed.
        let theirs = list.theirs(&program).map(|l| l.name.clone().into_bytes());
        let mut wanted: Vec<(Vec<u8>, bool)> =
            wanted.into_iter().map(|n| (n, true)).chain(theirs.map(|n| (n, false))).collect();
        if found.lends {
            self.say_changed(&list, &program, launch.program, &as_kept)?;
        }
        let mut next = 0;
        while next < wanted.len() {
            let (need, needed) = (wanted[next].0.clone(), wanted[next].1);
            next += 1;
            if shipped(&need) || there.contains(&need) {
                continue;
            }
            let Some(library) = list.choose(&program, &need) else {
                if needed {
                    return Err(self.not_allowed(&list, &program, launch.program, &as_kept, &need));
                }
                continue;
            };
            let n = libraries.len();
            if n == LIBRARIES.len() {
                return Err(self.cannot(format_args!("too many libraries: a program takes {}", LIBRARIES.len())));
            }
            let taken: u64 = libraries.iter().map(|(_, file)| file.bytes as u64).sum();
            let copy = alloc::format!("{SHELLS}/{}", copy_of(&library.hash));
            let name = &library.name;
            let damaged = alloc::format!(
                "{name} in {SHELLS} is damaged: its content is not what was added\n    library add FILE"
            );
            let interrupt = self.interrupt;
            let file = match storage::read_library(&copy, FILES, interrupt, LIBRARIES[n], storage::LIBRARY_MOST - taken, &storage::LISTED) {
                Ok(file) => file,
                Err(Refusal::Said(why)) if why == storage::NOT_THERE || why == storage::LISTED.empty => {
                    return Err(self.cannot(format_args!("{damaged}")));
                }
                Err(Refusal::Said(why)) => return Err(self.cannot(format_args!("{path} needs {name}: {why}"))),
                Err(failure) => return Err(failure),
            };
            let bytes = read_bytes(n, &file);
            let ours = digest(n, &file) == library.hash;
            // Kept with the others, to be deleted whatever follows.
            libraries.push((Cow::Owned(name.clone()), file));
            if !ours {
                return Err(self.cannot(format_args!("{damaged}")));
            }
            there.push(need);
            if let Ok(library) = Library::needing(bytes, user::spawn::MACHINE) {
                wanted.extend(library.needs().iter().map(|n| (n.to_vec(), true)));
            }
        }
        Ok(())
    }

    /// Of a program that takes plugins and starts without them: that it is not
    /// what was allowed them.
    fn say_changed(&mut self, list: &List, program: &Hash, path: &str, as_kept: &str) -> Result<(), Refusal> {
        let mut names: Vec<&str> = list.libraries.iter().map(|l| l.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            if list.changed(&shown_path(as_kept), program, name.as_bytes()).is_some() {
                self.say(format_args!(
                    "{} has changed since it was allowed {name}, which it is not handed\n    library allow {name} {}",
                    shown_path(path),
                    typed(path)
                ))?;
            }
        }
        Ok(())
    }

    /// Says why the program at `path` does not get `need`, and what would
    /// give it.
    fn not_allowed(&mut self, list: &List, program: &Hash, path: &str, as_kept: &str, need: &[u8]) -> Refusal {
        let name = core::str::from_utf8(need).ok().filter(|_| is_name(need));
        let shown = shown_path(path);
        let Some(name) = name else {
            let said = write!(self, "{ERROR}{shown} needs ")
                .and_then(|()| print_bytes(self, need, false));
            return match said {
                Ok(()) => self.cannot(format_args!(", and no library of that name can be here")),
                Err(_) => Refusal::Print,
            };
        };
        let called = shown.rsplit('/').next().unwrap_or(&shown);
        let path_typed = typed(path);
        let builds = list.find(name);
        if builds.is_empty() {
            return self.cannot(format_args!(
                "{called} needs {name}, and no library of that name is here\n    library add FILE, or run --lib FILE {path_typed}"
            ));
        }
        let at = |build: &Hash| match builds.len() {
            1 => name.to_string(),
            _ => alloc::format!("{name}@{}", list.digits(build)),
        };
        let mut commands = String::new();
        for build in &builds {
            let _ = write!(commands, "\n    library allow {} {path_typed}", at(build));
        }
        if list.changed(&shown_path(as_kept), program, need).is_some() {
            self.cannot(format_args!("{shown} is not the file that was allowed {name}: it has changed since{commands}"))
        } else {
            self.cannot(format_args!("{called} needs {name}, which it may not use{commands}"))
        }
    }
}
