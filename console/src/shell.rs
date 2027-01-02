//! The shell's core: a command line, parsed into fixed buffers, and the
//! built-in commands over a [`System`] that the program implements with
//! system calls.

use core::fmt::Write;

use crate::policy::{Asked, VARS, is_var};

/// The longest command line, the longest a console line can be.
pub const LINE: usize = crate::LINE;
/// The longest program name.
pub const NAME: usize = 32;
/// Bright green, then the default colours again for what is typed.
pub const PROMPT: &str = "\x1b[1;32m> \x1b[0m";
/// Around a line that says something went wrong: bright red. The line's text
/// stays in one piece between them.
pub const ERROR: &str = "\x1b[91m";
pub const PLAIN: &str = "\x1b[0m";

const HELP: &str = "help        this text
list        the programs, and those running
run <name>  start a program
end <n>     end a running program
stats       counters
off         finish the files, and say when the power may go
Ctrl-C      to the running program
Ctrl-]      take the terminal back
";

/// The rest of it, where there is a file system.
const FILE_HELP: &str = "files [folder]       the files of a folder
show <file> [n]      what is in a file, or was in its version n
versions <file>      its earlier versions; of a folder, the names gone from it
restore <file> [n]   bring a version back; without n, a removed file
info <file>          its size, times, versions and marks
keep <file>          it cannot be removed or replaced, and no version of it
                     is given up, until `keep off <file>`. Changing it in
                     place works; a program that saves by writing a new file
                     and renaming it over the old one gets an error. One that
                     may write above its folder can still rename the folder
                     and put another file at the old path; the kept one stays
                     whole under the new
changes [run]        what a run changed in what it was given to write
undo [run]           put that back, after asking. It is undo and not a trial:
                     what a program sent over the network or copied elsewhere
                     stays. The last 8 runs are remembered until the next start
access               what running programs were given, and how
                     in `files`, * is a file changed since it was made; one
                     that `copy`, `fetch` or `restore` replaced has none
                     files of a removed folder are not listed, but kept
write <file> <text>  make a file of one line, or replace it
remove <file>        remove a file, or an empty folder
folder <path>        make a folder
copy <file> <file>   copy a file, of this volume or another
copy <file> <dir>/   the same, into a folder, keeping its name
rename <old> <new>   rename or move; a new ending in / is a folder to move into
                     a name with blanks goes in \"quotes\"
                     docs/a means a, in the folder docs
";

/// And where there are both.
/// And with files, for programs that are files.
const RUN_HELP: &str = "run </path> [args]   start a program from a file; it gets the console alone
run --mem 8M </path> with that much memory, not 2 MiB (K, M or G)
run --read <path> </path>  and that file or folder to read
run --write <path> </path> or to read and change
run --space 128M ... </path>  and each run may store that much, not 64M
run --lib <file> </path>   and that shared library mapped into it
run --input <file> </path> a file of the pool, up to 4M, handed to it whole, to read
run --output <file> </path> a file of the pool it makes of one output, up to 4M,
                     only if it ends with exit code 0; not with --policy
run --policy <file> </path> [args]  what it gets is in a policy file, and in no
                     other option: it is shown, and asked about each time
    --var name=value goes with it, for ${name} in the file
inspect --policy <file> </path>  the same, shown only
policy allow [--var name=value] <file> </path>  show it as inspect does, ask once,
                     and remember: a plain run of that program then has it
policy list          what was allowed: program, whether it is still that file,
                     and what it may reach
policy remove </path>|all  forget it (all also clears a list that cannot be read)
run --bare </path>   start it with the console alone, whatever was allowed it;
                     with any other option the remembered policy is not used either
a --lib file, like the program's own, is taken as it is at the start; a library
on the list is Nacre's own checked copy
a compiled WebAssembly component (.cwasm, told by its content) is run by
/bin/wasm-run, with the same options and the rights of this run only; it has
8 MiB unless --mem says more (less than 8M is refused)
";

/// Where there is a desktop (docs/design-ui.md).
const DESKTOP_HELP: &str = "windows:    Ctrl-] shows them, Ctrl-\\ comes back to the text, Alt-Tab and
            Alt-Shift-Tab go round them and the shell's pane, Shift-PgUp and
            PgDn scroll, Alt-C copies, Alt-V pastes
run --window <program> [args]  with a window of its own drawing and no console
run --term <program> [args]    with its console in a window; so is every program
                     typed in the shell's pane among the windows
                     Both run beside the shell
";

/// And with files too: the list of who may use which shared library
/// (`docs/design-shared-libraries.md`, stage 3).
const LIBRARY_HELP: &str = "library              the shared libraries, and the programs that may use each
library add <file>   keep a copy of a library; no program may use it yet
library allow <name> </path>|any   let that program, or any, use it
library deny <name> </path>|any    and not any more
library remove <name>|all          drop it, and who may use it
library needs <file> what a program or library needs
";

/// And the translated WebAssembly files the shell keeps (`docs/design-wasm-direct.md`, section 8).
const TRANSLATION_HELP: &str = "translation          the WebAssembly files translated and kept, with what each cost
translation remove <digits>|all|stale  forget one (digits as listed), all, or those made by another translator than this Nacre's
wasm setup         copy the WebAssembly runner and translator of this Nacre from a stick that holds them
";

/// And where there are volumes to name (`docs/design-volumes.md`).
const VOLUMES_HELP: &str = "volumes              what volumes there are, and their names
parts                the partitions the pool is made of, and those that may join it
join NAME <number>   make that partition a part of the pool called NAME; what is in the partition is lost
separate NAME <number>  take that partition out of the pool: what it holds moves to the others meanwhile
separate NAME stop   let it stay after all
files NAME:[folder]  a path that begins with a volume's name and : is on that volume
alias [name volume]  give a volume a name of your own, or list those given
unalias <name>|all   drop one, or all
default [name]       the volume of a path with no name, until the next start
eject NAME           make a stick safe to remove: what it holds is made durable and it is not served any more
";

/// And where there is a clock to read and set.
const DATE_HELP: &str = "date                 the time, where it came from, and how often it was set
date set <day> <time>  set the time (in your zone, else UTC), until the next start
date zone [+01:00|none]  the zone times are shown in; change it with daylight saving
date hardware [local|utc|none]  what the machine's clock keeps (local: Windows)
";

/// And where the time can be had from the network.
const TIME_HELP: &str = "date auto            take the network's time in place of one you typed
date network [on|off]  ask the network for the time, or stop
date server [A B|default]  the two operators of network time (NTS servers)
";

/// And where the kernel's lines are kept.
const LOG_HELP: &str = "log                  the kernel's own messages, a screenful at a time
";

/// The most bytes of the default volume's name the prompt shows.
const CHOSEN: usize = 40;

/// Prints the prompt, with the default volume's name where it has been
/// changed.
fn prompt(system: &mut impl System) -> core::fmt::Result {
    let mut name = [0; CHOSEN];
    let length = system.chosen().map_or(0, |chosen| {
        let mut length = chosen.len().min(CHOSEN);
        while !chosen.is_char_boundary(length) {
            length -= 1;
        }
        name[..length].copy_from_slice(&chosen.as_bytes()[..length]);
        length
    });
    match core::str::from_utf8(&name[..length]) {
        Ok(name) if !name.is_empty() => write!(system, "\x1b[1;32m{name}> \x1b[0m"),
        _ => system.write_str(PROMPT),
    }
}

/// What asks for the next screenful of `log`.
pub const MORE: &str = "-- Enter for more, q and Enter to stop -- ";

/// And where there is a network.
const NET_HELP: &str = "network              this machine's address
lookup <name>        the addresses of a name
ping <host>          whether a machine answers
fetch <url> <file>   get a file over HTTP or HTTPS (follows https redirects)
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command<'a> {
    /// A blank line.
    Nothing,
    Help,
    List,
    /// A program of the image, by name, with nothing more said.
    Run(&'a str),
    /// `run` with a file, arguments or `--mem`.
    Launch(Launch<'a>),
    /// `run --policy` and `inspect`.
    Policy(Asked<'a>),
    /// `policy list` and `policy remove`: what the owner said yes to (`docs/design-policy-file.md`, section 5).
    Remembered(RememberedCommand<'a>),
    End(u32),
    Stats,
    /// Finish the files, before the power goes.
    Off,
    Log,
    File(FileCommand<'a>),
    /// What running programs were handed of the files.
    Access,
    /// What a run changed in what it was handed to write; without a number,
    /// the last that changed something.
    Changes(Option<u32>),
    /// Put that back.
    Undo(Option<u32>),
    Net(NetCommand<'a>),
    Date(DateCommand<'a>),
    /// `stick`, which is gone.
    Stick,
    /// The file to copy, and where it goes.
    Copy(At<'a>, Destination<'a>),
    /// `copy` with more than one file: to a stick, where that can be done.
    CopyAll(Sources<'a>, Destination<'a>),
    /// The volumes there are.
    Volumes,
    /// The partitions the pool is made of.
    Parts,
    /// `join NAME NUMBER`: the partition of that number becomes a part of the
    /// pool of that name.
    Join(&'a str, u32),
    /// `separate NAME NUMBER`, `separate NAME NUMBER give-up` or `separate NAME
    /// stop`: a partition leaves the pool of that name, or stays.
    Separate(&'a str, Separate),
    /// `eject NAME`: the stick of that name is made safe to remove.
    Eject(&'a str),
    Alias(AliasCommand<'a>),
    Library(LibraryCommand<'a>),
    /// `translation list` and `translation remove`: the translated WebAssembly files kept (`docs/design-wasm-direct.md`, section 8).
    Translation(TranslationCommand<'a>),
    /// The volume a path with no name is on from here; with none, the usual
    /// one.
    Default(Option<&'a str>),
}

/// What `separate` is to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Separate {
    /// The partition of this number leaves.
    Part(u32),
    /// The one of this number leaves without the blocks that do not read, which
    /// hold it up.
    GiveUp(u32),
    /// The one that is leaving stays.
    Stop,
}

/// `policy list` and `policy remove`; `policy allow` is [`Command::Policy`], asked as `inspect` is and remembered at the yes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RememberedCommand<'a> {
    List,
    /// The program's path, or `all`.
    Remove(&'a str),
}

/// `alias` and `unalias` (`docs/design-volumes.md` 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasCommand<'a> {
    List,
    /// The alias, and the name of the volume it is to be.
    Make(&'a str, &'a str),
    Drop(&'a str),
    DropAll,
}

/// `translation`: what the shell keeps of the WebAssembly files it has translated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslationCommand<'a> {
    List,
    /// The digits of a file's hash as `list` shows them (at least 8), `all`, or `stale`.
    Remove(&'a str),
    /// `wasm setup`: the runner and the translator this Nacre was made with, copied to the pool from a stick.
    Setup,
}

/// What comes after `translation`.
fn translation<'a>(words: &mut Words<'a>) -> Result<TranslationCommand<'a>, ParseError> {
    let command = match words.next() {
        None | Some("list") => {
            words.next().map_or(Ok(()), |_| Err(ParseError::Extra))?;
            TranslationCommand::List
        }
        Some("remove") => {
            let which = words.needed()?;
            if words.next().is_some() {
                return Err(ParseError::Extra);
            }
            let digits = (8..=64).contains(&which.len()) && which.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if which != "all" && which != "stale" && !digits {
                return Err(ParseError::Translation);
            }
            TranslationCommand::Remove(which)
        }
        Some(_) => return Err(ParseError::Translation),
    };
    Ok(command)
}

/// `library` (`docs/design-shared-libraries.md`, stage 3). A library is
/// called by its name, or `name@digits` where two builds have it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryCommand<'a> {
    List,
    /// The program or library whose needs are asked for, as typed.
    Needs(&'a str),
    Add(&'a str),
    /// The library, and the program's path, or `any`.
    Allow(&'a str, &'a str),
    /// The library, and the program's path, `any` or `@digits` of its hash.
    Deny(&'a str, &'a str),
    /// The library, or `all`.
    Remove(&'a str),
}

/// What comes after `library`.
fn library<'a>(words: &mut Words<'a>) -> Result<LibraryCommand<'a>, ParseError> {
    let file = |words: &mut Words<'a>| {
        let path = words.needed()?;
        a_file(path).map(|_| path)
    };
    let word = |words: &mut Words<'a>| words.next().ok_or(ParseError::Missing);
    Ok(match words.next() {
        None | Some("list") => LibraryCommand::List,
        Some("needs") => LibraryCommand::Needs(file(words)?),
        Some("add") => LibraryCommand::Add(file(words)?),
        Some("allow") => LibraryCommand::Allow(word(words)?, words.needed()?),
        Some("deny") => LibraryCommand::Deny(word(words)?, words.needed()?),
        Some("remove") => LibraryCommand::Remove(word(words)?),
        Some(_) => return Err(ParseError::Unknown),
    })
}

/// The least and the most `--mem` may ask for.
pub const MEM_LEAST: u64 = 64 << 10;
/// The most `--mem` is read as: a guard against a number that means nothing. What
/// this computer has is the shell's budget ([`pool_pages`]), and a start that
/// asks for more than is free says how much there is.
pub const MEM_MOST: u64 = 1 << 40;

/// Below this much free at the start (512 MiB, in pages) the shell has the least.
const POOL_FROM: usize = 512 << 8;
/// What is always left free beside the shell's budget on a larger machine (in
/// pages): the file service's 64 MiB, and 384 MiB for drivers, the network,
/// programs of the system, restarts and what the kernel takes as they run.
pub const POOL_LEAVES: usize = (64 + 384) << 8;
/// The budget is a multiple of this: 2 MiB, a large page.
const POOL_STEP: usize = 512;

/// Pages of the shell's budget, which every program it starts is paid from, on a
/// computer with `free` pages when it starts: `least` under 512 MiB free, and
/// else half of what is free, but never so much that under [`POOL_LEAVES`] is
/// left (64 MiB at 512 MiB free, half from 896 MiB free up).
pub const fn pool_pages(free: usize, least: usize) -> usize {
    if free < POOL_FROM {
        return least;
    }
    let (half, spare) = (free / 2, free - POOL_LEAVES);
    let pool = if half < spare { half } else { spare };
    pool / POOL_STEP * POOL_STEP
}
/// The most a policy file's `memory` gives: more is asked for by the person,
/// with `--mem`.
pub const POLICY_MEM_MOST: u64 = 16 << 20;

/// What `run` was asked for beyond a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch<'a> {
    /// The name of a program of the image, or, beginning with `/`, the path
    /// of a file.
    pub program: &'a str,
    /// The rest of the line: the program's arguments, as [`words`] gives them.
    pub arguments: &'a str,
    /// `--mem`, in bytes.
    pub mem: Option<u64>,
    /// `--read` and `--write`: the files and folders handed to the program,
    /// filled from the front.
    pub reads: [Option<&'a str>; READS],
    /// Those of `reads` that `--write` gave: bit `n` for the `n`-th.
    pub writes: u8,
    /// `--space`: the most the program may store through them, in MiB.
    pub space: Option<u64>,
    /// `--lib`: the shared libraries it is handed, filled from the front.
    pub libs: [Option<&'a str>; LIBS],
    /// `--output`: the file of the pool the program's output is made into when it ends with exit code 0, and not otherwise.
    pub output: Option<&'a str>,
    /// `--input`: the file of the pool the program is handed whole, to read, under the name `input`.
    pub input: Option<&'a str>,
    /// `--bare`: the start is as if nothing were remembered of the program's policy.
    pub bare: bool,
    /// `--window`: one window, on a desktop (docs/design-ui.md 2.6), and no console.
    pub window: bool,
    /// `--term`: its console is a window of its own, which `term` shows.
    pub term: bool,
}

impl Launch<'_> {
    /// Whether nothing is said beyond the program and its arguments: the start a remembered policy is used for.
    pub fn plain(&self) -> bool {
        self.mem.is_none() && self.reads[0].is_none() && self.libs[0].is_none() && self.space.is_none() && self.output.is_none() && self.input.is_none() && !self.bare && !self.window && !self.term
    }

    pub fn is_file(&self) -> bool {
        is_path(self.program)
    }
}

/// Whether what `run` was given is a file's path and not the name of a
/// program of the image: it begins with `/`, or with a volume's name.
fn is_path(program: &str) -> bool {
    program.starts_with('/') || At::typed(program).volume.is_some()
}

/// The words of `text`, which [`parse`] has looked at, as names are read: one
/// with blanks in it goes in double quotes.
pub fn words(text: &str) -> impl Iterator<Item = &str> {
    let mut words = Words(text);
    core::iter::from_fn(move || words.name().ok().flatten())
}

/// `8M`, `512K`, `2G` or a number of bytes.
fn size(word: &str) -> Option<u64> {
    let (digits, unit) = match word.as_bytes().last()? {
        b'K' | b'k' => (&word[..word.len() - 1], 1 << 10),
        b'M' | b'm' => (&word[..word.len() - 1], 1 << 20),
        b'G' | b'g' => (&word[..word.len() - 1], 1 << 30),
        _ => (word, 1),
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bytes = digits.parse::<u64>().ok()?.checked_mul(unit)?;
    (MEM_LEAST..=MEM_MOST).contains(&bytes).then_some(bytes)
}

/// Whether the first folder of `path`, with `.` and `..` taken as a program's
/// `open` takes them, is `vol`: where a volume's file is handed over, so that
/// no other file may be.
fn under_vol(path: &str) -> bool {
    let (mut first, mut names) = ("", 0usize);
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => names = names.saturating_sub(1),
            name => {
                if names == 0 {
                    first = name;
                }
                names += 1;
            }
        }
    }
    names > 1 && first == "vol"
}

/// The most files and folders `run` hands over.
pub const READS: usize = 4;

/// Whether a program the shell starts is given the generator, read only (`start::kind::ENTROPY`; the owner's decision of 2027-01-01): the
/// shell holds it (`has`), the program has a start block to name the slot (`block`), and it is a program a person runs, lent the console
/// (`console`). The translator is started without the console: it parses what a stranger wrote, has no use for random numbers, and gets none.
pub const fn is_given_the_generator(has: bool, block: bool, console: bool) -> bool {
    has && block && console
}
/// Whether the memory a program is started with counts as asked for, the memory a shell with much keeps for those (see `NOT_ASKED`): a component
/// given none has its 8 MiB counted; memory the person named with `--mem` counts; and memory a permission file names counts only when the person
/// confirmed that file in this same start (`confirmed`: a yes to the screen that showed the amount, or an entry of `policy allow` whose pins all
/// still match). A file that is only found, or whose hash no longer matches, is never confirmed (and such a start is refused before it gets here).
/// The amount counted is the one the start has, shown and confirmed; the most a file may name stays `POLICY_MEM_MOST`.
pub const fn counts_as_asked(component: bool, memory_named: bool, by_policy: bool, confirmed: bool) -> bool {
    (component && !memory_named) || (memory_named && (!by_policy || confirmed))
}
/// The most `--space` takes, in MiB.
pub const SPACE_MOST: u64 = 4096;

/// `--space`'s `128M` or `1G`, in MiB.
fn space(word: &str) -> Option<u64> {
    let (digits, unit) = match word.as_bytes().last()? {
        b'M' | b'm' => (&word[..word.len() - 1], 1),
        b'G' | b'g' => (&word[..word.len() - 1], 1024),
        _ => return None,
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mebibytes = digits.parse::<u64>().ok()?.checked_mul(unit)?;
    (1..=SPACE_MOST).contains(&mebibytes).then_some(mebibytes)
}

/// Why `--write` is refused in a build, if it is. Whether programs from files
/// change anything in the laptop's writing build is the owner's to say, and
/// may be said again: `opened` is that answer.
pub fn write_refusal(writing_build: bool, opened: bool) -> Option<&'static str> {
    (writing_build && !opened).then_some("--write is not open in the laptop's writing build: a program there changes no file. --read works")
}
/// What `run --write` may let a program store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    /// That many MiB: what was asked, or the default.
    Give(u64),
    /// The default does not fit: that many MiB, which is to be said.
    Lowered(u64),
    /// What was asked does not fit, or nothing does: the MiB that would.
    Refused(u64),
}

/// The default of `--space`, in MiB.
pub const SPACE: u64 = 64;

/// What a program may store, from what `--space` asked and the blocks of
/// 4 KiB that are free. A program's space grows to about twice its limit where
/// it also removes, and past what is free the history is what gives way: so
/// twice the limit must be free.
pub fn space_for(asked: Option<u64>, free_blocks: u64) -> Space {
    let fits = free_blocks / 256 / 2;
    match asked {
        Some(asked) if asked <= fits => Space::Give(asked),
        Some(_) => Space::Refused(fits),
        None if SPACE <= fits => Space::Give(SPACE),
        None if fits > 0 => Space::Lowered(fits),
        None => Space::Refused(0),
    }
}
/// The most libraries `run` hands over.
pub const LIBS: usize = 4;

/// Whether `--read` and `--write` take `path`.
pub(crate) fn handed(path: &str) -> Result<(), ParseError> {
    // With a volume's name, the path there is what is looked at; the program
    // is given `/vol/<name>/<path>`.
    let at = At::typed(path);
    let there = at.volume.is_none_or(|_| nacre_posix::path::openable(at.path.as_bytes()));
    if path.ends_with('/') || !there || !nacre_posix::path::openable(path.as_bytes()) {
        return Err(ParseError::Read);
    }
    if at.volume.is_none() && under_vol(path) {
        return Err(ParseError::Vol);
    }
    Ok(())
}

/// Whether `--lib` takes `path`.
pub(crate) fn library_path(path: &str) -> Result<(), ParseError> {
    // As for `--read`.
    let at = At::typed(path);
    let there = at.volume.is_none_or(|_| nacre_posix::path::openable(at.path.as_bytes()));
    if path.ends_with('/') || !there || !nacre_posix::path::openable(path.as_bytes()) {
        return Err(ParseError::Lib);
    }
    Ok(())
}

/// What comes after `policy`.
fn remembered<'a>(words: &mut Words<'a>) -> Result<Command<'a>, ParseError> {
    let mut vars = [None; VARS];
    Ok(match words.next() {
        None | Some("list") => {
            words.next().map_or(Ok(()), |_| Err(ParseError::Extra))?;
            Command::Remembered(RememberedCommand::List)
        }
        Some("remove") => {
            let program = words.needed()?;
            if words.next().is_some() {
                return Err(ParseError::Extra);
            }
            if program != "all" {
                a_file(program).ok().filter(|_| is_path(program)).ok_or(ParseError::Remember)?;
            }
            Command::Remembered(RememberedCommand::Remove(program))
        }
        Some("allow") => {
            let mut policy = words.needed()?;
            while policy == "--var" {
                let (name, value) = words.needed()?.split_once('=').ok_or(ParseError::Var)?;
                let free = vars.iter().position(Option::is_none).ok_or(ParseError::Var)?;
                if !is_var(name) || vars.iter().flatten().any(|(before, _)| *before == name) {
                    return Err(ParseError::Var);
                }
                vars[free] = Some((name, value));
                policy = words.needed()?;
            }
            if policy.starts_with("--") {
                return Err(ParseError::Dashes);
            }
            a_file(policy)?;
            let program = words.needed()?;
            if !is_path(program) {
                return Err(ParseError::Policy);
            }
            a_file(program)?;
            // No arguments: they are typed at each start.
            if words.next().is_some() {
                return Err(ParseError::Extra);
            }
            Command::Policy(Asked { policy, vars, program, arguments: "", look: false, allow: true })
        }
        Some(_) => return Err(ParseError::Remember),
    })
}

/// What comes after `inspect`: as after `run`, with a policy.
fn inspect<'a>(words: &mut Words<'a>) -> Result<Command<'a>, ParseError> {
    match run(words)? {
        Command::Policy(asked) => Ok(Command::Policy(Asked { look: true, ..asked })),
        _ => Err(ParseError::Inspect),
    }
}

/// What comes after `run`.
fn run<'a>(words: &mut Words<'a>) -> Result<Command<'a>, ParseError> {
    let mut mem = None;
    let mut reads = [None; READS];
    let mut libs = [None; LIBS];
    let (mut writes, mut mebibytes) = (0u8, None);
    let (mut policy, mut vars) = (None, [None; VARS]);
    let (mut output, mut input) = (None, None);
    let (mut bare, mut window, mut term) = (false, false, false);
    let mut program = words.needed()?;
    while program.starts_with("--") {
        match program {
            "--mem" if mem.is_none() => {
                mem = Some(size(words.next().ok_or(ParseError::Missing)?).ok_or(ParseError::Size)?);
            }
            "--space" if mebibytes.is_none() => {
                mebibytes = Some(space(words.next().ok_or(ParseError::Missing)?).ok_or(ParseError::Space)?);
            }
            "--read" | "--write" => {
                let n = reads.iter().position(Option::is_none).ok_or(ParseError::Option)?;
                let path = words.needed()?;
                if path.starts_with("--") {
                    return Err(ParseError::Dashes);
                }
                handed(path)?;
                reads[n] = Some(path);
                if program == "--write" {
                    writes |= 1 << n;
                }
            }
            "--output" if output.is_none() => {
                let path = words.needed()?;
                if path.starts_with("--") {
                    return Err(ParseError::Dashes);
                }
                // A file of the pool, with a name that may be made: not a volume's, which is the stick's.
                let at = made(path)?;
                if at.volume.is_some() {
                    return Err(ParseError::Output);
                }
                output = Some(path);
            }
            "--input" if input.is_none() => {
                let path = words.needed()?;
                if path.starts_with("--") {
                    return Err(ParseError::Dashes);
                }
                // A file of the pool to be read whole.
                if a_file(path)?.volume.is_some() {
                    return Err(ParseError::Output);
                }
                input = Some(path);
            }
            "--bare" if !bare => bare = true,
            "--window" if !window && !term => window = true,
            "--term" if !window && !term => term = true,
            "--lib" => {
                let free = libs.iter_mut().find(|l| l.is_none()).ok_or(ParseError::Option)?;
                let path = words.needed()?;
                if path.starts_with("--") {
                    return Err(ParseError::Dashes);
                }
                library_path(path)?;
                *free = Some(path);
            }
            "--policy" if policy.is_none() => {
                let path = words.needed()?;
                if path.starts_with("--") {
                    return Err(ParseError::Dashes);
                }
                a_file(path)?;
                policy = Some(path);
            }
            "--var" => {
                let (name, value) = words.needed()?.split_once('=').ok_or(ParseError::Var)?;
                let free = vars.iter().position(Option::is_none).ok_or(ParseError::Var)?;
                if !is_var(name) || vars.iter().flatten().any(|(before, _)| *before == name) {
                    return Err(ParseError::Var);
                }
                vars[free] = Some((name, value));
            }
            _ => return Err(ParseError::Option),
        }
        program = words.needed()?;
    }
    if mebibytes.is_some() && writes == 0 && policy.is_none() {
        return Err(ParseError::Space);
    }
    if !is_path(program) && program.len() > NAME {
        return Err(ParseError::Name);
    }
    let arguments = words.0.trim_start_matches(BLANK);
    // A quote that is not closed is refused here, not met half way.
    while words.name()?.is_some() {}
    if policy.is_some() || vars[0].is_some() {
        // What was accepted would not be what is in the file.
        let alone = !bare && !window && !term && mem.is_none() && reads[0].is_none() && libs[0].is_none() && mebibytes.is_none() && output.is_none() && input.is_none() && is_path(program);
        let policy = policy.filter(|_| alone).ok_or(ParseError::Policy)?;
        return Ok(Command::Policy(Asked { policy, vars, program, arguments, look: false, allow: false }));
    }
    if bare && !is_path(program) {
        return Err(ParseError::Bare);
    }
    // The output is made by a program of a file: the programs of the image have no start block of their own to carry it.
    if (output.is_some() || input.is_some()) && !is_path(program) {
        return Err(ParseError::Output);
    }
    Ok(if is_path(program) || mem.is_some() || reads[0].is_some() || libs[0].is_some() || !arguments.is_empty() || window || term {
        Command::Launch(Launch { program, arguments, mem, reads, writes, space: mebibytes, libs, output, input, bare, window, term })
    } else {
        Command::Run(program)
    })
}

/// A path as typed (`docs/design-volumes.md` 6): the volume it names, if it
/// names one, and the path there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct At<'a> {
    /// What stands before the first `:` of the path's first part.
    pub volume: Option<&'a str>,
    /// No `/` at its start or end; the empty one is the top folder.
    pub path: &'a str,
}

impl<'a> At<'a> {
    pub fn typed(word: &'a str) -> Self {
        let first = word.find('/').unwrap_or(word.len());
        match word[..first].find(':') {
            Some(colon) => At { volume: Some(&word[..colon]), path: word[colon + 1..].trim_matches('/') },
            None => At { volume: None, path: word.trim_matches('/') },
        }
    }
}

/// The files of a `copy` with more than one, as they were typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sources<'a>(&'a str);

impl<'a> Sources<'a> {
    /// Each of them, in order.
    pub fn each(self) -> impl Iterator<Item = At<'a>> {
        let mut words = Words(self.0);
        // `copy_of` has read them all once.
        core::iter::from_fn(move || a_file(words.path().ok()??).ok())
    }
}

/// `copy`: the last path says where to, those before it what.
fn copy_of<'a>(words: &mut Words<'a>) -> Result<Command<'a>, ParseError> {
    let all = words.0;
    let from = a_file(words.needed()?)?;
    let mut rest = words.0;
    let mut to = words.needed()?;
    let mut several = false;
    loop {
        let after = words.0;
        let Some(next) = words.path()? else {
            break;
        };
        a_file(to)?;
        (to, rest, several) = (next, after, true);
    }
    let to = Destination::typed(to)?;
    Ok(if several { Command::CopyAll(Sources(&all[..all.len() - rest.len()]), to) } else { Command::Copy(from, to) })
}

/// Where `copy` and `rename` put something. Typed with a `/` at its end, or as
/// a volume's name alone, it is the folder that it goes into under the name it
/// had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Destination<'a> {
    pub volume: Option<&'a str>,
    /// No `/` at its start or end; the empty one is the top folder, which
    /// only `into` names.
    pub path: &'a str,
    pub into: bool,
}

impl<'a> Destination<'a> {
    fn typed(word: &'a str) -> Result<Self, ParseError> {
        let At { volume, path } = At::typed(word);
        let into = word.ends_with('/') || path.is_empty() && volume.is_some();
        let path = if into { path } else { made_or_named(path)? };
        // Under a name of its own it is refused where it is put; `into` here.
        let (folder, name) = if into { (path, "") } else { split_path(path) };
        if in_shells(folder, name) || into && path.split('/').next() == Some(SHELLS) {
            return Err(ParseError::Shells);
        }
        Ok(Destination { volume, path, into })
    }

    /// The folder and the name under which what was at `from` goes there.
    pub fn place(self, from: &'a str) -> (&'a str, &'a str) {
        if self.into { (self.path, split_path(from).1) } else { split_path(self.path) }
    }
}

/// A destination that names something.
fn made_or_named(path: &str) -> Result<&str, ParseError> {
    if path.is_empty() { Err(ParseError::Missing) } else { Ok(path) }
}

/// Whether every character of `name` can be typed at this shell, whose screen
/// and a PC's keys have ASCII alone.
pub fn typeable(name: &str) -> bool {
    name.bytes().all(|b| matches!(b, b' '..=b'~'))
}

/// The folder a path is in (empty: the top one), and its last name.
pub fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The commands on the network (`docs/design-shell-net.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetCommand<'a> {
    Address,
    Lookup(&'a str),
    Ping(&'a str),
    /// The URL, and the path of the file its content becomes.
    Fetch(&'a str, At<'a>),
}

/// `date` and `date set` (`docs/design-tls.md` 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateCommand<'a> {
    Show,
    /// Ask the network for the time again and let it have its way: `date auto`.
    Auto,
    /// Show, or turn on or off, the asking of the network.
    Network(Option<bool>),
    /// Show the two operators, or name them; `Some(None)` is the defaults.
    Server(Option<Option<[&'a str; 2]>>),
    /// The time to set, in seconds since 1970, as if the zone were UTC: the
    /// shell takes the zone from it.
    Set(u64),
    /// Show the zone, or give one (`Some(None)`: none).
    Zone(Option<Option<i16>>),
    /// Show or say whether the machine's clock keeps local time.
    Hardware(Option<Option<bool>>),
}

/// What the name of a file on its way begins with: a `copy` or a `fetch` takes
/// away what has the one it wants, so nothing else is given such a name.
pub const INCOMING: &str = ".incoming-";
pub const RESERVED_NAME: &str = "names that begin with .incoming- are for files on their way";

/// The folder at the top of the pool that is the shell's own: no command
/// writes there but `alias`, `unalias` and `library`.
pub const SHELLS: &str = ".nacre";
pub const SHELLS_NAME: &str = "what is in .nacre is the shell's; alias, unalias and library change it";

/// Whether `name` in the folder at `folder` is the shell's.
pub fn in_shells(folder: &str, name: &str) -> bool {
    if folder.is_empty() { name == SHELLS } else { folder.split('/').next() == Some(SHELLS) }
}

/// The commands on files (`docs/design-shell-files.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileCommand<'a> {
    List(At<'a>),
    Show(At<'a>),
    /// The file as the version of that number has it.
    ShowVersion(At<'a>, u64),
    /// The versions of a file, or the names gone from a folder.
    Versions(At<'a>),
    /// The version to bring back; none for the newest of a file not there.
    Restore(At<'a>, Option<u64>),
    Info(At<'a>),
    /// The file, and whether it is to be kept or no longer.
    Keep(At<'a>, bool),
    /// The path, and the line that becomes all the file holds.
    Write(At<'a>, &'a str),
    /// The path, and whether a `/` ended it: it is then to be a folder.
    Remove(At<'a>, bool),
    /// The folder to make.
    Folder(At<'a>),
    /// What is to be renamed, whether a `/` ended it, and what it is to be.
    Rename(At<'a>, bool, Destination<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Not UTF-8, or a control character.
    NotText,
    TooLong,
    Unknown,
    /// The command takes an argument and was given none.
    Missing,
    /// More words than the command takes.
    Extra,
    /// Not a program number.
    Number,
    /// Not the number of a version.
    Version,
    /// A program name longer than [`NAME`].
    Name,
    /// Not a day and a time in the form `date set` takes.
    Date,
    /// Not two different host names.
    Server,
    /// Not a zone `date zone` takes.
    Zone,
    /// A `/` at the end of what is to be a file.
    Slash,
    /// A name that begins with [`INCOMING`] for a file to be made.
    Reserved,
    /// A change in [`SHELLS`].
    Shells,
    /// A name's quote with no other, or with more of a word after that one.
    /// A `"` inside a path that does not begin with one.
    Inside,
    /// `--read` of a path under `/vol` with no volume's name.
    Vol,
    Quote,
    /// An option of `run` that it does not have, or has been given.
    Option,
    /// A path `--read` cannot hand over under.
    Read,
    /// As much for `--lib`.
    Lib,
    /// Not a size `--mem` takes.
    Size,
    /// Not a size `--space` takes, or no `--write` with it.
    Space,
    /// An option where `--read`, `--write` or `--lib` take a path.
    Dashes,
    /// `--policy` with another option, `--var` without it, or a program that
    /// is no file.
    Policy,
    /// Not what `--var` takes.
    Var,
    /// `inspect` without a policy.
    Inspect,
    /// `--output` or `--input` with a volume's name, or for a program of the image.
    Output,
    /// `--bare` for a program of the image.
    Bare,
    /// `policy` with what it does not take.
    Remember,
    /// `translation` with what it does not take.
    Translation,
    /// `wasm` with what it does not take.
    Wasm,
}

impl ParseError {
    pub fn message(self) -> &'static str {
        match self {
            ParseError::NotText => "not text",
            ParseError::TooLong => "line too long",
            ParseError::Unknown => "unknown command; try help",
            ParseError::Missing => "argument missing",
            ParseError::Extra => "too many arguments",
            ParseError::Number => "not a program number",
            ParseError::Version => "not a version number",
            ParseError::Name => "name too long",
            ParseError::Slash => "that ends in /, which says a folder; a file is wanted",
            ParseError::Reserved => RESERVED_NAME,
            ParseError::Shells => SHELLS_NAME,
            ParseError::Quote => "a quote is not closed, or has no blank after it",
            ParseError::Inside => "a quote goes before the whole path: \"NAME:my notes\"",
            ParseError::Vol => "--read takes /vol/... only as a volume's file: write NAME:path",
            ParseError::Option => "run has --mem, --space, --input and --output, once, --read and --write, 4 together, and --lib, 4 times",
            ParseError::Space => "--space goes with --write and is 1M to 4G",
            ParseError::Policy => "--policy says all a program gets: only --var goes with it (not --input or --output either), and the program is a file, /path",
            ParseError::Var => "--var takes name=value, 4 times, each name once; ${plugin_dir} is always the program's folder",
            ParseError::Inspect => "inspect --policy <file> </path> [args]",
            ParseError::Output => "--output and --input, once each, go with a program that is a file, /path, and name a file of the pool, with no volume's name",
            ParseError::Bare => "--bare goes with a program that is a file, /path: it starts with the console alone, whatever policy was allowed it",
            ParseError::Remember => "policy allow [--var name=value] <file> </path>, policy list, policy remove </path>|all",
            ParseError::Translation => "translation list, translation remove <digits that list shows, 8 or more>|all|stale",
            ParseError::Wasm => "wasm setup",
            ParseError::Dashes => "--read, --write, --policy and --lib take a path next: what begins with -- is an option. For a file of that name write ./--name",
            ParseError::Read => "--read and --write take the path of a file or folder: no / at its end, 32 names at most",
            ParseError::Lib => "--lib takes the path of a file: no / at its end, 32 names at most",
            ParseError::Size => "not a size; --mem 8M, 512K or 2G, 64K at the least",
            ParseError::Date => "not a time; date set 2027-03-01 12:00:00 (the year 1970 to 2261)",
            ParseError::Server => "not two different server names; date server time.example nts.example, or date server default",
            ParseError::Zone => "not a zone; date zone +01:00, -05:30, utc or none",
        }
    }
}

/// What separates words.
const BLANK: [char; 2] = [' ', '\t'];

/// The words of a line, taken from its start.
struct Words<'a>(&'a str);

impl<'a> Words<'a> {
    fn next(&mut self) -> Option<&'a str> {
        let rest = self.0.trim_start_matches(BLANK);
        if rest.is_empty() {
            return None;
        }
        let (word, after) = rest.split_at(rest.find(BLANK).unwrap_or(rest.len()));
        self.0 = after;
        Some(word)
    }

    /// The next argument that is the name or path of a file or folder. One
    /// with blanks in it goes in double quotes. A `"` that begins it is
    /// closed by the next one, after which a blank or the line's end comes;
    /// anything else is refused, and not taken for some other name. Quotes
    /// with no blank between them are part of the name.
    fn name(&mut self) -> Result<Option<&'a str>, ParseError> {
        let Some(quoted) = self.0.trim_start_matches(BLANK).strip_prefix('"') else {
            return Ok(self.next());
        };
        let end = quoted.find('"').ok_or(ParseError::Quote)?;
        if quoted[end + 1..].chars().next().is_some_and(|c| !BLANK.contains(&c)) {
            return Err(ParseError::Quote);
        }
        if quoted[..end].contains(BLANK) {
            self.0 = &quoted[end + 1..];
            Ok(Some(&quoted[..end]))
        } else {
            Ok(self.next())
        }
    }

    /// The next argument that is a path, or a volume's name. A `"` inside one
    /// that does not begin with it is refused: in `v:"my notes"` it would be
    /// taken for part of a name that nobody meant.
    fn path(&mut self) -> Result<Option<&'a str>, ParseError> {
        let word = self.name()?;
        if word.is_some_and(|word| !word.starts_with('"') && word.contains('"')) {
            return Err(ParseError::Inside);
        }
        Ok(word)
    }

    /// What `remove` and `rename` are given to take away: a name that is there
    /// may have a `"` in it, from before one was refused.
    fn there(&mut self) -> Result<&'a str, ParseError> {
        self.name()?.ok_or(ParseError::Missing)
    }

    /// The same as [`Words::path`], which must be there.
    fn needed(&mut self) -> Result<&'a str, ParseError> {
        self.path()?.ok_or(ParseError::Missing)
    }
}

impl FileCommand<'_> {
    /// Whether it may change anything.
    pub fn changes(&self) -> bool {
        !matches!(self, Self::List(_) | Self::Show(_) | Self::ShowVersion(..) | Self::Versions(_) | Self::Info(_))
    }
}

/// The number of a run, if the line has another word.
fn run_number(words: &mut Words<'_>) -> Result<Option<u32>, ParseError> {
    let Some(word) = words.next() else {
        return Ok(None);
    };
    match word.parse() {
        Ok(number) if word.bytes().all(|b| b.is_ascii_digit()) => Ok(Some(number)),
        _ => Err(ParseError::Number),
    }
}

/// The number of a version, if the line has another word.
fn version(words: &mut Words<'_>) -> Result<Option<u64>, ParseError> {
    let Some(word) = words.next() else {
        return Ok(None);
    };
    match word.parse() {
        Ok(number) if number != 0 && word.bytes().all(|b| b.is_ascii_digit()) => Ok(Some(number)),
        _ => Err(ParseError::Version),
    }
}

/// Parses one line, without its `\n`. Words are separated by spaces or tabs;
/// a name with blanks goes in quotes ([`Words::name`]).
pub fn parse(line: &[u8]) -> Result<Command<'_>, ParseError> {
    if line.len() > LINE {
        return Err(ParseError::TooLong);
    }
    let line = core::str::from_utf8(line).map_err(|_| ParseError::NotText)?;
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return Err(ParseError::NotText);
    }
    let mut words = Words(line);
    let Some(command) = words.next() else {
        return Ok(Command::Nothing);
    };
    if command == "write" {
        // The text is the rest of the line as it was typed, after one blank.
        let path = words.needed()?;
        let text = words.0.strip_prefix(BLANK).ok_or(ParseError::Missing)?;
        if text.is_empty() {
            return Err(ParseError::Missing);
        }
        return Ok(Command::File(FileCommand::Write(ours(made(path)?)?, text)));
    }
    fn argument<'a>(words: &mut Words<'a>) -> Result<&'a str, ParseError> {
        words.next().ok_or(ParseError::Missing)
    }
    fn named<'a>(words: &mut Words<'a>) -> Result<At<'a>, ParseError> {
        file(words.needed()?)
    }
    let parsed = match command {
        "help" => Command::Help,
        "list" => Command::List,
        "stats" => Command::Stats,
        "off" => Command::Off,
        "log" => Command::Log,
        "files" => Command::File(FileCommand::List(At::typed(words.path()?.unwrap_or("")))),
        "show" => {
            let at = a_file(words.needed()?)?;
            match version(&mut words)? {
                // Nothing of the shell's own is shown as it was.
                Some(number) => Command::File(FileCommand::ShowVersion(ours(at)?, number)),
                None => Command::File(FileCommand::Show(at)),
            }
        }
        "versions" => Command::File(FileCommand::Versions(ours(At::typed(words.path()?.unwrap_or("")))?)),
        "restore" => {
            let at = ours(made(words.needed()?)?)?;
            Command::File(FileCommand::Restore(at, version(&mut words)?))
        }
        "info" => Command::File(FileCommand::Info(ours(file(words.needed()?)?)?)),
        "access" => Command::Access,
        "changes" => Command::Changes(run_number(&mut words)?),
        "undo" => Command::Undo(run_number(&mut words)?),
        "keep" => {
            // `keep off` by itself keeps a file called off.
            let first = words.there()?;
            let off = first == "off" && !words.0.trim_start_matches(BLANK).is_empty();
            let word = if off { words.there()? } else { first };
            Command::File(FileCommand::Keep(ours(file(word)?)?, !off))
        }
        "remove" => {
            let word = words.there()?;
            Command::File(FileCommand::Remove(ours(file(word)?)?, word.ends_with('/')))
        }
        "stick" => {
            words.0 = "";
            Command::Stick
        }
        "volumes" => Command::Volumes,
        "parts" => Command::Parts,
        "join" => {
            let name = words.needed()?;
            Command::Join(name.strip_suffix(':').unwrap_or(name), run_number(&mut words)?.ok_or(ParseError::Missing)?)
        }
        "separate" => {
            let name = words.needed()?;
            let name = name.strip_suffix(':').unwrap_or(name);
            let what = words.needed()?;
            let separate = if what == "stop" {
                Separate::Stop
            } else {
                let number = what.parse().ok().filter(|_| what.bytes().all(|b| b.is_ascii_digit())).ok_or(ParseError::Number)?;
                match words.next() {
                    None => Separate::Part(number),
                    Some("give-up") => Separate::GiveUp(number),
                    Some(_) => return Err(ParseError::Extra),
                }
            };
            Command::Separate(name, separate)
        }
        "eject" => {
            let name = words.needed()?;
            Command::Eject(name.strip_suffix(':').unwrap_or(name))
        }
        "default" => Command::Default(words.next().map(|name| name.strip_suffix(':').unwrap_or(name))),
        "alias" => Command::Alias(match words.next() {
            None => AliasCommand::List,
            Some(alias) => AliasCommand::Make(alias, words.needed()?),
        }),
        "unalias" => Command::Alias(match argument(&mut words)? {
            "all" => AliasCommand::DropAll,
            alias => AliasCommand::Drop(alias),
        }),
        "library" => Command::Library(library(&mut words)?),
        "folder" => Command::File(FileCommand::Folder(ours(named(&mut words)?)?)),
        "rename" => {
            let word = words.there()?;
            // A file that has the shell's folder's name can be renamed out of
            // its way. A folder of that name cannot: the shell looks.
            let from = if word == SHELLS { file(word)? } else { ours(file(word)?)? };
            Command::File(FileCommand::Rename(from, word.ends_with('/'), Destination::typed(words.needed()?)?))
        }
        "copy" => copy_of(&mut words)?,
        "date" => match words.next() {
            None => Command::Date(DateCommand::Show),
            Some("set") => {
                let day = argument(&mut words)?;
                // `2027-03-01T12:00:00`, or the day and the time as two words.
                let (day, time) = match day.split_once('T') {
                    Some(both) => both,
                    None => (day, argument(&mut words)?),
                };
                Command::Date(DateCommand::Set(crate::date::parse(day, time).ok_or(ParseError::Date)?))
            }
            Some("auto") => Command::Date(DateCommand::Auto),
            Some("network") => Command::Date(DateCommand::Network(match words.next() {
                None => None,
                Some("on") => Some(true),
                Some("off") => Some(false),
                Some(_) => return Err(ParseError::Unknown),
            })),
            Some("server") => Command::Date(DateCommand::Server(match words.next() {
                None => None,
                Some("default") => Some(None),
                Some(first) => {
                    let second = argument(&mut words)?;
                    if !crate::date::server_name(first) || !crate::date::server_name(second) || first.eq_ignore_ascii_case(second) {
                        return Err(ParseError::Server);
                    }
                    Some(Some([first, second]))
                }
            })),
            Some("zone") => Command::Date(DateCommand::Zone(match words.next() {
                None => None,
                Some("none") => Some(None),
                Some(zone) => Some(Some(crate::date::parse_zone(zone).ok_or(ParseError::Zone)?)),
            })),
            Some("hardware") => Command::Date(DateCommand::Hardware(match words.next() {
                None => None,
                Some("none") => Some(None),
                Some("local") => Some(Some(true)),
                Some("utc") => Some(Some(false)),
                Some(_) => return Err(ParseError::Unknown),
            })),
            Some(_) => return Err(ParseError::Unknown),
        },
        "network" => Command::Net(NetCommand::Address),
        "lookup" => Command::Net(NetCommand::Lookup(argument(&mut words)?)),
        "ping" => Command::Net(NetCommand::Ping(argument(&mut words)?)),
        "fetch" => Command::Net(NetCommand::Fetch(argument(&mut words)?, ours(made(words.needed()?)?)?)),
        "run" => run(&mut words)?,
        "inspect" => inspect(&mut words)?,
        "policy" => remembered(&mut words)?,
        "translation" => Command::Translation(translation(&mut words)?),
        "wasm" => match words.needed()? {
            "setup" => {
                words.next().map_or(Ok(()), |_| Err(ParseError::Extra))?;
                Command::Translation(TranslationCommand::Setup)
            }
            _ => return Err(ParseError::Wasm),
        },
        "end" => {
            let number = argument(&mut words)?;
            if !number.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError::Number);
            }
            Command::End(number.parse().map_err(|_| ParseError::Number)?)
        }
        _ => return Err(ParseError::Unknown),
    };
    match words.next() {
        Some(_) => Err(ParseError::Extra),
        None => Ok(parsed),
    }
}

/// A path that a command changes, which is not the shell's own.
fn ours(at: At<'_>) -> Result<At<'_>, ParseError> {
    let (folder, name) = split_path(at.path);
    if in_shells(folder, name) { Err(ParseError::Shells) } else { Ok(at) }
}

/// A path that must name something in the top folder or below it.
fn file(word: &str) -> Result<At<'_>, ParseError> {
    let at = At::typed(word);
    made_or_named(at.path)?;
    Ok(at)
}

/// The path of a file that is to be read: a `/` at its end says a folder.
fn a_file(word: &str) -> Result<At<'_>, ParseError> {
    let at = file(word)?;
    if word.ends_with('/') { Err(ParseError::Slash) } else { Ok(at) }
}

/// The path of a file that a command is to make or replace.
fn made(word: &str) -> Result<At<'_>, ParseError> {
    let at = a_file(word)?;
    if split_path(at.path).1.starts_with(INCOMING) {
        Err(ParseError::Reserved)
    } else {
        Ok(at)
    }
}

/// Prints bytes that anyone may have written: what is not printable ASCII is
/// shown as `\xNN`, so that a file or a name cannot move the cursor, change
/// colours or answer for the terminal. With `lines`, a line's end and a tab are
/// left as they are.
pub fn print_bytes(out: &mut (impl Write + ?Sized), mut bytes: &[u8], lines: bool) -> core::fmt::Result {
    let plain = |b: u8| matches!(b, b' '..=b'~') || lines && matches!(b, b'\n' | b'\t');
    while let Some(&first) = bytes.first() {
        let run = bytes.iter().take_while(|&&b| plain(b)).count();
        if run == 0 {
            write!(out, "\\x{first:02x}")?;
            bytes = &bytes[1..];
        } else {
            // All ASCII, so this is always text.
            out.write_str(core::str::from_utf8(&bytes[..run]).unwrap_or("?"))?;
            bytes = &bytes[run..];
        }
    }
    Ok(())
}

/// What can be said of a listed entry's short name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Short {
    /// Typing it asks for this entry.
    Asks,
    /// It is an earlier entry's too, and asks for that one.
    Taken,
    /// It holds bytes that cannot be typed.
    Untypable,
}

/// A name between quotes, if it could be taken for what is printed around it.
fn print_quoted(out: &mut (impl Write + ?Sized), name: &[u8], print: impl FnOnce(&mut dyn Write) -> core::fmt::Result) -> core::fmt::Result {
    let quote = name.starts_with(b" ") || name.windows(2).any(|pair| pair == b"  " || pair == b" [");
    let mut out = out;
    if quote {
        out.write_str("\"")?;
    }
    print(&mut Through(&mut out))?;
    if quote {
        out.write_str("\"")?;
    }
    Ok(())
}

/// A writer that may be unsized, as one that is not.
struct Through<'a, W: Write + ?Sized>(&'a mut W);

impl<W: Write + ?Sized> Write for Through<'_, W> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        self.0.write_str(text)
    }
}

/// One line of a listed folder of a stick. The screen shows ASCII: any other
/// character of a long name is printed as `\u{…}`, which can be typed. The
/// short name is then said too, as when the name is too long to type on one
/// line after the `before` bytes of its volume's name and folder's path, and when it is `unsure`:
/// typing it might ask for another entry.
#[allow(clippy::too_many_arguments)]
pub fn print_listed(
    out: &mut (impl Write + ?Sized),
    short: &[u8],
    long: Option<&str>,
    folder: bool,
    size: u32,
    unsure: bool,
    asks: Short,
    before: usize,
) -> core::fmt::Result {
    out.write_str("  ")?;
    let mut marked = false;
    // The shortest command line that asks for the long name: `files
    // NAME:<folder>`, or `copy NAME:<file> <file>` with a file of one letter.
    // The path has a `/` after its folder, and quotes if the name has a blank.
    let mut typed = if folder { "files ".len() } else { "copy  x".len() };
    typed += before + usize::from(before > 0);
    typed += 2 * usize::from(long.is_some_and(|long| long.contains(' ')));
    match long {
        None => print_quoted(out, short, |out| print_bytes(out, short, false))?,
        Some(long) => {
            marked = before + long.len() > LINE / 2;
            print_quoted(out, long.as_bytes(), |out| {
                for c in long.chars() {
                    // No name has these; one that says it has is not believed.
                    if matches!(c, ' '..='~') && !"\\\"/".contains(c) {
                        typed += 1;
                        out.write_char(c)?;
                    } else {
                        typed += c.escape_unicode().len();
                        write!(out, "\\u{{{:x}}}", u32::from(c))?;
                        marked = true;
                    }
                }
                Ok(())
            })?;
        }
    }
    if folder {
        out.write_str("/")?;
    }
    if marked || unsure {
        match asks {
            Short::Asks => {
                out.write_str(" [")?;
                print_quoted(out, short, |out| print_bytes(out, short, false))?;
                out.write_str("]")?;
            }
            Short::Taken => out.write_str(" [the short name is an earlier one's]")?,
            // Neither a long name in doubt, nor one no command line holds, can
            // be asked for.
            Short::Untypable if unsure || typed > LINE => out.write_str(" [the short name cannot be typed]")?,
            Short::Untypable => {}
        }
    }
    if !folder {
        write!(out, "  {size} bytes")?;
    }
    out.write_str("\n")
}

/// Why the file service did not make a request that committed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unmade {
    /// It answered that it failed.
    Failed,
    /// It answered that the transaction is gone.
    Aborted,
}

/// What the shell says of it. `opened_again`: the service's pool was opened
/// again since the command began, after its driver's end or a failure of the
/// disk, which the answer does not tell apart: neither "restarted" nor "try
/// again" would be true of both. A transaction that is gone without that had
/// been open longer than the service allows.
pub const fn unmade(why: Unmade, opened_again: bool) -> &'static str {
    match (why, opened_again) {
        (_, true) => "the file system failed and was opened again; nothing was changed",
        (Unmade::Failed, false) => "the file system failed",
        (Unmade::Aborted, false) => "it took too long; nothing was changed",
    }
}

/// Why a command on files or the network did not do what it says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The terminal is gone.
    Print,
    Said(&'static str),
    /// A file that is kept was to be removed or replaced. A command that
    /// knows its name says it instead.
    Kept,
    /// The same, with a number after it.
    Number(&'static str, u32),
    /// No USB network adapter on the port the owner named, as the one number
    /// of its path: the controller's port in the low byte, then four bits for
    /// each hub.
    NoAdapter(u32),
    /// The command has said what went wrong itself, in a line of its own (a refusal with the clock's words in it).
    Reported,
}

impl From<core::fmt::Error> for Failure {
    fn from(_: core::fmt::Error) -> Self {
        Failure::Print
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunError {
    NoSuchProgram,
    /// No memory, or no room for another program.
    NoRoom,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndError {
    NoSuchProgram,
    Failed,
}

/// What the shell can do, and where it prints (through [`Write`]).
pub trait System: Write {
    /// What this system has to say after `help`.
    fn after_help(&mut self) -> core::fmt::Result {
        Ok(())
    }
    /// The name of the `index`th program there is to run; `None` past the
    /// last.
    fn program(&self, index: usize) -> Option<&str>;
    /// Calls `each` with the number and name of every running program.
    fn running(&mut self, each: &mut dyn FnMut(u32, &str));
    /// Starts a program and returns its number.
    fn run(&mut self, name: &str) -> Result<u32, RunError>;
    /// The memory the shell could give now and what it has in all, in MiB, said with a start that it had no room for; none where
    /// nobody can tell.
    fn free_mib(&mut self) -> Option<(usize, usize)> {
        None
    }

    /// Starts a program of a file, or one with arguments or memory of its
    /// own choosing, and returns its number. One that could not be started
    /// says why.
    fn launch(&mut self, _launch: Launch<'_>) -> Result<u32, Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Starts a program with what a policy file gives, if that is wanted when
    /// it has been shown, and returns its number. One that is not wanted, or
    /// was only to be shown, is [`Failure::Reported`].
    fn policy(&mut self, _asked: Asked<'_>) -> Result<u32, Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// `policy list` and `policy remove`, where there are files.
    fn remembered(&mut self, _command: RememberedCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Reports the start of program `number`, after `run`. A system whose
    /// programs may write as soon as they run reports it itself, before they
    /// do, and does nothing here.
    fn announce(&mut self, number: u32) -> core::fmt::Result {
        writeln!(self, "started {number}")
    }
    /// Called once the start of program `number` has been reported: a system
    /// that lends it the terminal waits here until it has it back.
    fn foreground(&mut self, _number: u32) -> core::fmt::Result {
        Ok(())
    }
    fn end(&mut self, number: u32) -> Result<(), EndError>;
    /// Prints the counters.
    fn stats(&mut self) -> core::fmt::Result;
    /// Finishes the files for good, makes the disk ready for the power to go,
    /// and says whether it may.
    fn off(&mut self) -> Result<(), Failure> {
        Err(Failure::Said("there are no files to finish"))
    }
    /// Whether the kernel's lines are kept and can be read.
    fn has_log(&self) -> bool {
        false
    }
    /// Prints the first screenful of the kernel's log, or with `first` false
    /// the one after the last printed; whether there is more.
    fn log(&mut self, _first: bool) -> Result<bool, Failure> {
        Err(Failure::Said("there is no log"))
    }
    /// Whether there is a file system to ask.
    fn has_files(&self) -> bool {
        false
    }
    /// Carries out a command on files, and prints what it has to say.
    fn file(&mut self, _command: FileCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Says which running program was handed which files.
    fn access(&mut self) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Lists what a run changed.
    fn changes(&mut self, _run: Option<u32>) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Puts back what a run changed.
    fn undo(&mut self, _run: Option<u32>) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Whether there is USB to ask for a stick.
    fn has_stick(&self) -> bool {
        false
    }
    /// What `help` says of saving to a stick, where that can be done.
    fn stick_help(&self) -> &'static str {
        ""
    }
    /// Copies the file `from`, which names its volume, to `to`.
    fn copy(&mut self, _from: At<'_>, _to: Destination<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no USB"))
    }
    /// Copies the files `from` to `to`, where several can be.
    fn copy_all(&mut self, _from: Sources<'_>, _to: Destination<'_>) -> Result<(), Failure> {
        Err(Failure::Said(ParseError::Extra.message()))
    }
    /// Makes the volume called `volume` the one a path with no name is on,
    /// or with none the usual one.
    fn choose(&mut self, _volume: Option<&str>) -> Result<(), Failure> {
        Err(Failure::Said("there are no volumes"))
    }
    /// The name of the default volume where it is not the usual one, which
    /// the prompt shows.
    fn chosen(&self) -> Option<&str> {
        None
    }
    /// Lists, makes or drops aliases.
    fn alias(&mut self, _command: AliasCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there are no volumes"))
    }
    /// `library`, where there are files.
    fn library(&mut self, _command: LibraryCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// `translation`, where there are files.
    fn translation(&mut self, _command: TranslationCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Prints which partitions the pool is made of.
    fn parts(&mut self) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// `join NAME NUMBER`: asks the person, and makes the partition of that
    /// number a part of the pool.
    fn join(&mut self, _name: &str, _number: u32) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// `separate NAME ...`: asks the person, and has a partition leave the pool, or
    /// stay.
    fn separate(&mut self, _name: &str, _what: Separate) -> Result<(), Failure> {
        Err(Failure::Said("there is no file system"))
    }
    /// Prints the volumes there are.
    fn volumes(&mut self) -> Result<(), Failure> {
        Err(Failure::Said("there are no volumes"))
    }
    /// `eject NAME`: makes the stick of that name safe to remove, and says when it is (or why not).
    fn eject(&mut self, _name: &str) -> Result<(), Failure> {
        Err(Failure::Said("there are no sticks to eject"))
    }
    /// Whether there is a clock to read and set with `date`.
    fn has_clock(&self) -> bool {
        false
    }
    /// Shows or sets the clock, and prints what it has to say.
    fn date(&mut self, _command: DateCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no clock to set"))
    }
    /// Whether the system gets the time from the network, and so has `date auto`, `date network` and `date server`.
    fn has_network_time(&self) -> bool {
        false
    }
    /// Whether there is a desktop, and so `run --window`.
    fn has_desktop(&self) -> bool {
        false
    }
    /// Whether there is a network to ask.
    fn has_network(&self) -> bool {
        false
    }
    /// Carries out a command on the network, and prints what it has to say.
    fn net(&mut self, _command: NetCommand<'_>) -> Result<(), Failure> {
        Err(Failure::Said("there is no network"))
    }
}

/// The most running programs `list` shows.
const LISTED: usize = 32;

/// Carries out one parsed line. An error is one of printing only.
pub fn execute(
    line: Result<Command<'_>, ParseError>,
    system: &mut impl System,
) -> core::fmt::Result {
    match line {
        Err(error) => complain(system, format_args!("{}", error.message())),
        Ok(Command::Nothing) => Ok(()),
        Ok(Command::Help) => {
            system.write_str(HELP)?;
            if system.has_files() {
                system.write_str(FILE_HELP)?;
                system.write_str(RUN_HELP)?;
                system.write_str(LIBRARY_HELP)?;
                system.write_str(TRANSLATION_HELP)?;
            }
            if system.has_files() || system.has_stick() {
                system.write_str(VOLUMES_HELP)?;
            }
            system.write_str(system.stick_help())?;
            if system.has_desktop() {
                system.write_str(DESKTOP_HELP)?;
            }
            if system.has_network() {
                system.write_str(NET_HELP)?;
            }
            if system.has_clock() {
                system.write_str(DATE_HELP)?;
                if system.has_network_time() {
                    system.write_str(TIME_HELP)?;
                }
            }
            if system.has_log() {
                system.write_str(LOG_HELP)?;
            }
            system.after_help()
        }
        Ok(Command::Access) => {
            let done = system.access();
            outcome(system, done)
        }
        Ok(Command::Changes(run)) => {
            let done = system.changes(run);
            outcome(system, done)
        }
        Ok(Command::Undo(run)) => {
            let done = system.undo(run);
            outcome(system, done)
        }
        Ok(Command::File(command)) => {
            let done = system.file(command);
            outcome(system, done)
        }
        Ok(Command::Stick) => complain(system, format_args!("type volumes, then files NAME:")),
        Ok(Command::Alias(command)) => {
            let done = system.alias(command);
            outcome(system, done)
        }
        Ok(Command::Library(command)) => {
            let done = system.library(command);
            outcome(system, done)
        }
        Ok(Command::Translation(command)) => {
            let done = system.translation(command);
            outcome(system, done)
        }
        Ok(Command::Default(volume)) => {
            let done = system.choose(volume);
            outcome(system, done)
        }
        Ok(Command::Parts) => {
            let done = system.parts();
            outcome(system, done)
        }
        Ok(Command::Join(name, number)) => {
            let done = system.join(name, number);
            outcome(system, done)
        }
        Ok(Command::Separate(name, what)) => {
            let done = system.separate(name, what);
            outcome(system, done)
        }
        Ok(Command::Volumes) => {
            let done = system.volumes();
            outcome(system, done)
        }
        Ok(Command::Eject(name)) => {
            let done = system.eject(name);
            outcome(system, done)
        }
        Ok(Command::Copy(from, to)) => {
            let done = system.copy(from, to);
            outcome(system, done)
        }
        Ok(Command::CopyAll(from, to)) => {
            let done = system.copy_all(from, to);
            outcome(system, done)
        }
        Ok(Command::Net(command)) => {
            let done = system.net(command);
            outcome(system, done)
        }
        Ok(Command::Date(command)) => {
            let done = system.date(command);
            outcome(system, done)
        }
        Ok(Command::List) => list(system),
        Ok(Command::Run(name)) => match system.run(name) {
            Ok(number) => {
                system.announce(number)?;
                system.foreground(number)
            }
            Err(RunError::NoSuchProgram) => complain(system, format_args!("no such program")),
            Err(RunError::NoRoom) => complain(system, format_args!("no room to start it")),
            Err(RunError::Failed) => complain(system, format_args!("could not start it")),
        },
        Ok(Command::Launch(launch)) => match system.launch(launch) {
            Ok(number) => {
                system.announce(number)?;
                system.foreground(number)
            }
            Err(failed) => not_started(system, failed),
        },
        Ok(Command::Policy(asked)) => match system.policy(asked) {
            Ok(number) => {
                system.announce(number)?;
                system.foreground(number)
            }
            Err(failed) => not_started(system, failed),
        },
        Ok(Command::Remembered(command)) => {
            let done = system.remembered(command);
            outcome(system, done)
        }
        Ok(Command::End(number)) => match system.end(number) {
            Ok(()) => writeln!(system, "ended {number}"),
            Err(EndError::NoSuchProgram) => complain(system, format_args!("no program {number}")),
            Err(EndError::Failed) => complain(system, format_args!("could not end it")),
        },
        Ok(Command::Stats) => system.stats(),
        Ok(Command::Off) => {
            let done = system.off();
            outcome(system, done)
        }
        // [`Shell`] asks for what follows; alone, this is the first screenful.
        Ok(Command::Log) => page(system, true).map(drop),
    }
}

/// A screenful of the log: whether there is more.
fn page(system: &mut impl System, first: bool) -> Result<bool, core::fmt::Error> {
    match system.log(first) {
        Ok(more) => Ok(more),
        Err(failed) => outcome(system, Err(failed)).map(|()| false),
    }
}

/// A port path written as `usb-net=` takes it: `3`, `3.1.4`.
pub struct Port(pub u32);

impl core::fmt::Display for Port {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0 & 0xff)?;
        let mut route = self.0 >> 8;
        while route != 0 {
            write!(f, ".{}", route & 15)?;
            route >>= 4;
        }
        Ok(())
    }
}

/// Says what went wrong, if anything did.
fn outcome(system: &mut impl System, done: Result<(), Failure>) -> core::fmt::Result {
    match done {
        Ok(()) => Ok(()),
        Err(Failure::Print) => Err(core::fmt::Error),
        Err(Failure::Said(what)) => complain(system, format_args!("{what}")),
        Err(Failure::Kept) => complain(system, format_args!("it is kept: `keep off` it first")),
        Err(Failure::Number(what, number)) => complain(system, format_args!("{what} {number}")),
        Err(Failure::NoAdapter(port)) => complain(system, format_args!("there is no network adapter on port {}", Port(port))),
        Err(Failure::Reported) => Ok(()),
    }
}

/// What follows a refusal for memory: how much there is, of how much, and what else is paid for out of it (both in MiB).
pub struct FreeNow(pub usize, pub usize);

impl core::fmt::Display for FreeNow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, ". {} MiB of the shell's memory is free now, of {} MiB: running programs, the program's file, --input and --output come out of the same memory", self.0, self.1)
    }
}

/// Why `run` started nothing. Every refusal for memory says how much is free, from wherever it came.
fn not_started(system: &mut impl System, failed: Failure) -> core::fmt::Result {
    if let Failure::Said(why) = failed
        && why.starts_with("no room")
        && let Some((free, all)) = system.free_mib()
    {
        return complain(system, format_args!("{why}{}", FreeNow(free, all)));
    }
    outcome(system, Err(failed))
}

/// Prints a line that says something went wrong.
fn complain(system: &mut impl System, what: core::fmt::Arguments<'_>) -> core::fmt::Result {
    writeln!(system, "{ERROR}{what}{PLAIN}")
}

fn list(system: &mut impl System) -> core::fmt::Result {
    system.write_str("programs:\n")?;
    let mut index = 0;
    loop {
        // The name borrows the system, which also prints it: copy it out.
        let mut name = [0; NAME];
        let Some(full) = system.program(index) else {
            break;
        };
        let mut len = full.len().min(NAME);
        while !full.is_char_boundary(len) {
            len -= 1;
        }
        name[..len].copy_from_slice(&full.as_bytes()[..len]);
        if let Ok(name) = core::str::from_utf8(&name[..len]) {
            writeln!(system, "  {name}")?;
        }
        index += 1;
    }
    system.write_str("running:\n")?;
    let mut entries = [(0, [0u8; NAME], 0); LISTED];
    let mut count = 0;
    system.running(&mut |number, full| {
        if let Some(entry) = entries.get_mut(count) {
            let mut len = full.len().min(NAME);
            while !full.is_char_boundary(len) {
                len -= 1;
            }
            entry.0 = number;
            entry.1[..len].copy_from_slice(&full.as_bytes()[..len]);
            entry.2 = len;
            count += 1;
        }
    });
    for (number, name, len) in &entries[..count] {
        if let Ok(name) = core::str::from_utf8(&name[..*len]) {
            writeln!(system, "  {number} {name}")?;
        }
    }
    Ok(())
}

/// Gathers the pieces reads give into lines and carries them out.
pub struct Shell {
    line: [u8; LINE],
    len: usize,
    /// The line has overflowed: discard up to its end.
    overflowed: bool,
    /// `log` has more to show: the next line says whether to.
    paging: bool,
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Shell {
    pub const fn new() -> Self {
        Shell {
            line: [0; LINE],
            len: 0,
            overflowed: false,
            paging: false,
        }
    }

    /// Prints the first prompt.
    pub fn start(&mut self, system: &mut impl System) -> core::fmt::Result {
        prompt(system)
    }

    /// Takes the data of one read. Each line ended in it is carried out and
    /// followed by a prompt.
    pub fn input(&mut self, bytes: &[u8], system: &mut impl System) -> core::fmt::Result {
        for &byte in bytes {
            if byte == b'\n' {
                let line = if self.overflowed {
                    Err(ParseError::TooLong)
                } else {
                    parse(&self.line[..self.len])
                };
                let done = if self.paging {
                    // An empty line goes on; anything else stops, and is not
                    // carried out.
                    match line {
                        Ok(Command::Nothing) => page(system, false),
                        _ => Ok(false),
                    }
                } else if line == Ok(Command::Log) {
                    page(system, true)
                } else {
                    execute(line, system).map(|()| false)
                };
                self.len = 0;
                self.overflowed = false;
                self.paging = done?;
                if self.paging {
                    system.write_str(MORE)?;
                } else {
                    prompt(system)?;
                }
            } else if self.len < LINE {
                self.line[self.len] = byte;
                self.len += 1;
            } else {
                self.overflowed = true;
            }
        }
        Ok(())
    }

    /// The read was interrupted: forget the part of a line and start again.
    /// The console has already moved to a new line.
    pub fn interrupted(&mut self, system: &mut impl System) -> core::fmt::Result {
        self.len = 0;
        self.overflowed = false;
        self.paging = false;
        prompt(system)
    }
}
