//! What a policy file lets a program reach (`docs/design-policy-file.md`):
//! the meaning of what [`toml`](crate::toml) read, the [`Launch`] it comes to,
//! which is the one the same options on the command line would give, and what
//! is said of it before the start.
//!
//! **A line that cannot be kept stops the start.** No key is skipped, and none
//! is given more than it says.

use core::fmt::{self, Write};

use nacre_posix::path::{Full, PATH_MOST, below};

use crate::shell::{At, LIBS, Launch, MEM_LEAST, MEM_MOST, READS, SPACE_MOST, handed, library_path, print_bytes};
use crate::toml::{Document, Entry, List, NAME, Refused, Value, whole};

/// The most `--var` of one command.
pub const VARS: usize = 4;

/// `run --policy` and `inspect --policy`, as typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asked<'a> {
    /// The policy's path.
    pub policy: &'a str,
    /// Each `--var name=value`, filled from the front.
    pub vars: [Option<(&'a str, &'a str)>; VARS],
    /// The program's path, never the name of one of the image.
    pub program: &'a str,
    pub arguments: &'a str,
    /// `inspect`: it is shown, and nothing is started.
    pub look: bool,
}

/// Whether `name` can be a variable's that `--var` gives.
pub fn is_var(name: &str) -> bool {
    is_name(name) && name != PLUGIN_DIR
}

fn is_name(name: &str) -> bool {
    (1..=NAME).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

const PLUGIN_DIR: &str = "plugin_dir";

/// Which option of the command line a path is as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Read,
    Write,
    Lib,
}

const NOT_YET: &str = "not supported yet";
const NO_COUNT: &str = "not for a program: nothing here counts it";
const REPEATS: &str = "not for a program: it runs on the real clock";
const UNSIGNED: &str = "signatures cannot be checked yet: say required = false, and no keys";

/// A policy whose every key was understood and can be kept.
#[derive(Clone, Debug)]
pub struct Policy<'a> {
    /// By [`Which`].
    lists: [Option<(Entry<'a>, List<'a>)>; 3],
    /// In bytes, whole pages.
    memory: Option<u64>,
    /// In MiB.
    space: Option<u64>,
    /// `net = "linked"`, which here reaches nobody, as `deny`.
    pub linked: bool,
}

impl<'a> Policy<'a> {
    pub fn read(file: &'a [u8]) -> Result<Self, Refused<'a>> {
        let document = Document::read(file)?;
        for (table, line) in document.tables() {
            match table {
                "permissions" | "limits" | "determinism" | "signature" | "nacre" => {}
                "http" => return Err(Refused::at(line, table, "", NOT_YET)),
                _ => return Err(Refused::at(line, table, "", "unknown table")),
            }
        }
        let mut policy = Policy { lists: [None; 3], memory: None, space: None, linked: false };
        let (mut real, mut unsigned, mut space_line) = (false, false, None);
        for entry in document.entries() {
            let refused = |why| Err(entry.refused(why));
            match (entry.table, entry.key) {
                ("permissions", "fs.read") => policy.list(Which::Read, entry)?,
                ("permissions", "fs.write") => policy.list(Which::Write, entry)?,
                ("nacre", "libs") => policy.list(Which::Lib, entry)?,
                ("permissions", "net") => match entry.value {
                    Value::Text("deny") => {}
                    Value::Text("linked") => policy.linked = true,
                    _ => return refused("it is \"deny\" or \"linked\""),
                },
                ("permissions", "logging") => return refused("not for a program: it has its console"),
                ("permissions", "env" | "clocks" | "random") | ("limits", "timeout") => return refused(NOT_YET),
                ("permissions", key) if key.starts_with("env.") => return refused(NOT_YET),
                ("limits", "memory") => match bytes(entry.value) {
                    // Never more than it says: less than a page is left out.
                    Some(bytes) if (MEM_LEAST..=MEM_MOST).contains(&bytes) => policy.memory = Some(bytes & !4095),
                    Some(_) => return refused("a program here has 64 KiB to 16 MiB"),
                    None => return refused(SIZE),
                },
                ("limits", "fuel" | "log_bytes" | "log_messages" | "transfer") => return refused(NO_COUNT),
                ("determinism", "enabled") => match entry.value {
                    Value::Truth(false) => real = true,
                    _ => return refused("a program here runs on the real clock: it must be false"),
                },
                ("determinism", "epoch_seconds" | "monotonic_step_nanos" | "seed") => return refused(REPEATS),
                ("signature", "required") => match entry.value {
                    Value::Truth(false) => unsigned = true,
                    _ => return refused(UNSIGNED),
                },
                ("signature", "keys") => return refused(UNSIGNED),
                ("nacre", "space") => match bytes(entry.value) {
                    Some(bytes) if bytes.is_multiple_of(1 << 20) && (1..=SPACE_MOST).contains(&(bytes >> 20)) => {
                        policy.space = Some(bytes >> 20);
                        space_line = Some(entry);
                    }
                    Some(_) => return refused("it is 1 MiB to 4 GiB, in whole MiB"),
                    None => return refused(SIZE),
                },
                _ => return refused("unknown key"),
            }
        }
        if !real {
            let why = "it must be there and false: a program here runs on the real clock";
            return Err(Refused::at(0, "determinism", "enabled", why));
        }
        if !unsigned {
            let why = "it must be there and false: signatures cannot be checked yet";
            return Err(Refused::at(0, "signature", "required", why));
        }
        // As `--space` without `--write`.
        let writes = policy.lists[Which::Write as usize].is_some_and(|(_, mut list)| list.next().is_some());
        match space_line {
            Some(entry) if !writes => Err(entry.refused("it goes with fs.write, and nothing is there")),
            _ => Ok(policy),
        }
    }

    fn list(&mut self, which: Which, entry: &Entry<'a>) -> Result<(), Refused<'a>> {
        let Value::List(list) = entry.value else {
            return Err(entry.refused("it is a list: [\"/folder\"]"));
        };
        for (line, value) in list {
            if !matches!(value, Value::Text(_)) {
                return Err(Refused { line, ..entry.refused("each entry of the list is a \"text\"") });
            }
        }
        self.lists[which as usize] = Some((*entry, list));
        Ok(())
    }

    /// Gives `each` the paths, those to read first, with the variables' values
    /// in them and resolved ([`resolve`]).
    pub fn paths(&self, vars: &Vars<'_>, each: &mut dyn FnMut(Which, &str)) -> Result<(), Refused<'a>> {
        let (mut folders, mut libraries) = (0, 0);
        for which in [Which::Read, Which::Write, Which::Lib] {
            let Some((entry, list)) = self.lists[which as usize] else { continue };
            for (line, value) in list {
                let refused = |why, word| Refused { line, word, ..entry.refused(why) };
                let Value::Text(text) = value else {
                    return Err(refused("each entry of the list is a \"text\"", ""));
                };
                let (count, most, many) = match which {
                    Which::Lib => (&mut libraries, LIBS, "4 libraries at most"),
                    _ => (&mut folders, READS, "4 paths at most, fs.read and fs.write together"),
                };
                *count += 1;
                if *count > most {
                    return Err(refused(many, ""));
                }
                let mut path = Path::new();
                vars.expand(text, &mut path).map_err(|(why, word)| refused(why, word))?;
                let path = path.text();
                let absolute = path.starts_with('/') || At::typed(path).volume.is_some();
                let why = match () {
                    () if path.contains('*') => Some("a path with * is not taken: a folder goes with all in it"),
                    // On a stick `\u{2e}` is another way to type a dot: what is
                    // shown must be what is meant.
                    () if path.contains('\\') => Some("a path with \\ is not taken"),
                    () if path.contains('"') => Some("a path with \" is not taken"),
                    () if path.chars().any(|c| c.is_control() && c != '\t') => Some("a control character"),
                    () if !absolute => Some("a path begins with / or with a volume's name"),
                    () if which == Which::Lib => library_path(path).err().map(|error| error.message()),
                    () => handed(path).err().map(|error| error.message()),
                };
                if let Some(why) = why {
                    return Err(refused(why, ""));
                }
                let mut whole = Path::new();
                resolve(path, &mut whole).map_err(|why| refused(why, ""))?;
                each(which, whole.text());
            }
        }
        Ok(())
    }

    /// What `run` with the same as options comes to. `paths` are what
    /// [`Self::paths`] gave; `None` if there are more than it gives.
    pub fn launch<'l>(
        &self,
        program: &'l str,
        arguments: &'l str,
        paths: impl Iterator<Item = (Which, &'l str)>,
    ) -> Option<Launch<'l>> {
        let (mut reads, mut libs, mut writes) = ([None; READS], [None; LIBS], 0);
        for (which, path) in paths {
            let to = if which == Which::Lib { &mut libs[..] } else { &mut reads[..] };
            let n = to.iter().position(Option::is_none)?;
            to[n] = Some(path);
            if which == Which::Write {
                writes |= 1 << n;
            }
        }
        Some(Launch { program, arguments, mem: self.memory, reads, writes, space: self.space, libs })
    }
}

const SIZE: &str = "not a size: \"8MiB\", with KiB, MiB or GiB, or a number of bytes";

/// `"8MiB"`, or a number of bytes. watoots takes `MB` and `M` too, which are
/// not what `--mem 8M` means here: they are refused.
fn bytes(value: Value<'_>) -> Option<u64> {
    let text = match value {
        Value::Whole(bytes) => return Some(bytes),
        Value::Text(text) => text,
        _ => return None,
    };
    let (digits, unit) = [("KiB", 1u64 << 10), ("MiB", 1 << 20), ("GiB", 1 << 30)]
        .into_iter()
        .find_map(|(name, unit)| Some((text.strip_suffix(name)?, unit)))?;
    if digits.contains('_') {
        return None;
    }
    whole(digits)?.checked_mul(unit)
}

/// The longest path with its volume's name.
const WHOLE: usize = PATH_MOST + 128;
const LONG: &str = "the path is too long";

/// A path being made. What does not fit is an error, never cut.
struct Path {
    bytes: [u8; WHOLE],
    length: usize,
}

impl Path {
    fn new() -> Self {
        Path { bytes: [0; WHOLE], length: 0 }
    }

    fn text(&self) -> &str {
        // Whole texts were put in.
        core::str::from_utf8(&self.bytes[..self.length]).unwrap_or_default()
    }
}

impl Write for Path {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.length + text.len();
        self.bytes.get_mut(self.length..end).ok_or(fmt::Error)?.copy_from_slice(text.as_bytes());
        self.length = end;
        Ok(())
    }
}

/// What `${name}` stands for.
#[derive(Clone, Copy, Debug)]
pub struct Vars<'v> {
    /// The folder the program is in: [`folder_of`] its path.
    pub plugin_dir: &'v str,
    pub given: &'v [Option<(&'v str, &'v str)>],
}

impl Vars<'_> {
    fn value(&self, name: &str) -> Option<&str> {
        if name == PLUGIN_DIR {
            return Some(self.plugin_dir);
        }
        self.given.iter().flatten().find(|(given, _)| *given == name).map(|(_, value)| *value)
    }

    /// Writes `text` with the values in it, once: a `${` in a value stays. An
    /// error has the variable it is about, where it has a name.
    fn expand<'t>(&self, text: &'t str, out: &mut Path) -> Result<(), (&'static str, &'t str)> {
        let mut rest = text;
        while let Some((before, after)) = rest.split_once("${") {
            let (name, after) = after.split_once('}').ok_or(("${ is not closed by }", ""))?;
            if !is_name(name) {
                return Err(("no variable has such a name", ""));
            }
            let value = self.value(name).ok_or(("nobody gave this variable: --var name=value does", name))?;
            out.write_str(before).and_then(|()| out.write_str(value)).map_err(|_| (LONG, ""))?;
            rest = after;
        }
        out.write_str(rest).map_err(|_| (LONG, ""))
    }
}

/// Writes `path` with `.`, `..` and needless `/` gone: `/bin/tool`, or
/// `NAME:bin/tool` on a volume that is named. It names a file or folder, not
/// the top one.
pub fn resolve(path: &str, out: &mut impl Write) -> Result<(), &'static str> {
    let at = At::typed(path);
    let full = Full::of(at.path.as_bytes()).map_err(|_| "not the path of a file or folder")?;
    let names = core::str::from_utf8(full.bytes()).unwrap_or_default();
    if names.is_empty() {
        return Err("not the path of a file or folder");
    }
    match at.volume {
        Some(volume) => write!(out, "{volume}:{names}"),
        None => write!(out, "/{names}"),
    }
    .map_err(|_| LONG)
}

/// The folder that the file at `path`, which is resolved, is in, so that
/// `/name` can follow: empty for the top one, `NAME:` for a volume's.
pub fn folder_of(path: &str) -> &str {
    match (path.rfind('/'), path.find(':')) {
        (Some(slash), _) => &path[..slash],
        (None, Some(colon)) => &path[..=colon],
        (None, None) => "",
    }
}

/// Whether a program that may change what is at `changed` could change or
/// replace the file at `file`: both resolved paths of the pool.
pub fn reaches(changed: &str, file: &str) -> bool {
    below(file.trim_start_matches('/').as_bytes(), changed.trim_start_matches('/').as_bytes()).is_some()
}

/// Says why a policy is refused, on one line with no end.
pub fn say_refused(out: &mut (impl Write + ?Sized), refused: &Refused<'_>) -> fmt::Result {
    if refused.line != 0 {
        write!(out, "line {}: ", refused.line)?;
    }
    if !refused.table.is_empty() {
        write!(out, "[{}] ", refused.table)?;
    }
    if !refused.key.is_empty() {
        write!(out, "{}: ", refused.key)?;
    }
    out.write_str(refused.why)?;
    if !refused.word.is_empty() {
        out.write_str(": ")?;
        print_bytes(out, refused.word.as_bytes(), false)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Read,
    Change,
    Library,
}

/// One thing the program is handed.
#[derive(Clone, Copy, Debug)]
pub struct Given<'s> {
    pub how: How,
    /// Where it is: resolved, and on a stick with what that is called.
    pub path: &'s str,
    /// What the program opens it as, where that is another path.
    pub opened: Option<&'s str>,
}

/// What a program will be started with, when all of it is there to be handed
/// over. It is made from that, not from the text of the policy.
#[derive(Clone, Copy, Debug)]
pub struct Start<'s> {
    pub program: &'s str,
    pub given: &'s [Given<'s>],
    /// The most it may store, in MiB, if it may change anything.
    pub store: Option<u64>,
    /// Its memory in bytes, and whether the policy says it.
    pub memory: u64,
    pub said_memory: bool,
    pub linked: bool,
}

impl Start<'_> {
    pub fn say(&self, out: &mut (impl Write + ?Sized)) -> fmt::Result {
        path(out, self.program)?;
        out.write_str(" may\n")?;
        for given in self.given {
            out.write_str(match given.how {
                How::Read => "  read       ",
                How::Change => "  change     ",
                How::Library => "  library    ",
            })?;
            path(out, given.path)?;
            if let Some(opened) = given.opened {
                out.write_str(", which it opens as ")?;
                path(out, opened)?;
            }
            out.write_str("\n")?;
        }
        if !self.given.iter().any(|given| given.how != How::Library) {
            out.write_str("  files      none\n")?;
        }
        if let Some(store) = self.store {
            writeln!(out, "  store      {store} MiB at most, in what it may change")?;
        }
        let (size, unit) = match self.memory {
            bytes if bytes.is_multiple_of(1 << 20) => (bytes >> 20, "MiB"),
            bytes => (bytes >> 10, "KiB"),
        };
        let usual = if self.said_memory { "" } else { ", as the policy names none" };
        writeln!(out, "  memory     {size} {unit}{usual}")?;
        out.write_str("  clock      time since the start (every program can read it)\n")?;
        out.write_str("  not        date and time, random numbers, network\n")?;
        if self.linked {
            out.write_str("             (net = \"linked\" reaches nobody here)\n")?;
        }
        Ok(())
    }

    /// The lines that [`Self::say`] takes on a screen of `columns`.
    pub fn rows(&self, columns: usize) -> usize {
        let mut rows = Rows { columns: columns.max(1), column: 0, rows: 0 };
        let _ = self.say(&mut rows);
        rows.rows
    }
}

/// A path as it is shown: whole, what is not printable ASCII as `\xNN`, and
/// in quotes if it has blanks, which could be taken for the text around it.
fn path(out: &mut (impl Write + ?Sized), path: &str) -> fmt::Result {
    let quote = if path.contains(' ') { "\"" } else { "" };
    out.write_str(quote)?;
    print_bytes(out, path.as_bytes(), false)?;
    out.write_str(quote)
}

struct Rows {
    columns: usize,
    column: usize,
    rows: usize,
}

impl Write for Rows {
    // All of it is ASCII.
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for b in text.bytes() {
            if b == b'\n' {
                self.rows += 1;
                self.column = 0;
            } else if self.column == self.columns {
                self.rows += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
        }
        Ok(())
    }
}

/// The question before a start.
pub const QUESTION: &str = "start it? y/n ";

/// The line typed at the question, which comes in parts.
#[derive(Clone, Copy, Debug, Default)]
pub struct Answer {
    parts: bool,
}

impl Answer {
    /// Takes a part. `None`: the line goes on, and its rest must be read, or
    /// it would be taken for a command. **Yes is a line of `y` and nothing
    /// else.**
    pub fn part(&mut self, part: &[u8]) -> Option<bool> {
        let first = !core::mem::replace(&mut self.parts, true);
        part.ends_with(b"\n").then_some(first && part == b"y\n")
    }
}
