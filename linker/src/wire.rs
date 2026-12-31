//! A program and all its libraries, wired: what the shell does before a
//! program starts, here so that the host tests and the fuzz target run it.

use alloc::vec::Vec;
use core::fmt;

use crate::{
    Exports, LIBC_MARK, Library, Needed, Piece, RELOCATIONS_TOGETHER, RELA, Refusal, SYMBOLS_TOGETHER,
    VERSIONS_TOGETHER, exports, lending, order, printable,
};

/// A shared library to be joined to a program.
pub struct Joined<'a> {
    /// What `dlopen` finds it by: its soname, or the name of its file.
    pub name: &'a [u8],
    pub library: Library<'a>,
    /// One of the system's, known by its content.
    pub shipped: bool,
}

/// What is to be mapped and written for a program and its libraries.
pub struct Wiring<'a> {
    /// The libraries' segments.
    pub pieces: Vec<Piece<'a>>,
    /// What `dlsym` finds in each library.
    pub exports: Vec<Vec<(&'a [u8], u64)>>,
    /// The libraries' start functions, those of the needed first.
    pub starts: Vec<u64>,
    /// What is written into the program itself, if it needs libraries
    /// ([`crate::Linked::relocations`]).
    pub program: Vec<u8>,
}

/// Why they could not be wired.
pub enum Unjoined<'a> {
    /// No address was found for a library.
    NoPlace,
    /// What was refused of library `n`, or of the program, and the libraries
    /// that file needs.
    Refused(Option<usize>, Refusal<'a>, Vec<&'a [u8]>),
}

impl Unjoined<'_> {
    /// The line said of the program called `program`, with `libraries`.
    pub fn say(&self, out: &mut impl fmt::Write, libraries: &[Joined<'_>], program: &str) -> fmt::Result {
        let Unjoined::Refused(n, why, searched) = self else {
            return out.write_str("no free place for a library");
        };
        match n.and_then(|n| libraries.get(n)) {
            Some(library) => printable(out, library.name)?,
            None => out.write_str(program)?,
        }
        out.write_char(' ')?;
        match *why {
            // Where else it was looked for.
            Refusal::Missing(name, called) if !searched.is_empty() => {
                out.write_str(if called { "needs the function " } else { "needs the name " })?;
                printable(out, name)?;
                out.write_str(", which none of ")?;
                for (i, &library) in searched.iter().enumerate() {
                    if i > 0 {
                        out.write_str(", ")?;
                    }
                    printable(out, library)?;
                }
                out.write_str(" has")?;
                if n.is_some() {
                    write!(out, ", nor {program}")?;
                }
                Ok(())
            }
            why => why.say(out, program),
        }
    }
}

/// What a program and its libraries have together.
#[derive(Default)]
struct Counts {
    symbols: usize,
    relocations: usize,
    versions: usize,
}

/// Counts them against the limits of all files together, collecting none of
/// their names.
fn counted<'a>(
    image: &'a [u8],
    machine: u16,
    needing: Option<&Library<'_>>,
    libraries: &[Joined<'_>],
) -> Result<Counts, Unjoined<'a>> {
    let refused = |why| Unjoined::Refused(None, why, Vec::new());
    let mut counts = Counts::default();
    // A program that only lends: its tables as the file has them.
    if needing.is_none() {
        let (symbols, versions) = lending(image, machine).map_err(refused)?;
        counts.symbols = symbols;
        counts.versions = versions;
    }
    for file in libraries.iter().map(|l| &l.library).chain(needing) {
        counts.symbols += file.symbols.count();
        counts.relocations += file.tables.iter().map(|t| t.len() / RELA).sum::<usize>();
        counts.versions += file.symbols.versions.len();
    }
    for (count, most, what) in [
        (counts.symbols, SYMBOLS_TOGETHER, "symbols, with its libraries"),
        (counts.relocations, RELOCATIONS_TOGETHER, "relocations, with its libraries"),
        (counts.versions, VERSIONS_TOGETHER, "symbol versions, with its libraries"),
    ] {
        if count > most {
            return Err(refused(Refusal::TooMany(what, most)));
        }
    }
    Ok(counts)
}

/// The bytes of heap that parsing the files of one start takes at the most
/// ([`Library::needing`], [`Library::shipped`], [`Library::program`]), with all
/// of them held: what the shell asks for before it parses the first.
/// `tests/memory.rs` fails if this is too little.
pub const PARSE_ROOM: usize = 128 << 10;

/// The bytes of heap that [`wire`] of these takes at the most, when it is run
/// twice as the shell does: once to see that it can be done and once, its
/// result kept, for the start. **To be asked for before it is run**: the
/// shell's heap has no more than its budget pays for, and a program that runs
/// out of heap ends. From what `tests/memory.rs` measures on the heap the
/// programs have, which fails if this is too little.
pub fn room<'a>(
    image: &'a [u8],
    machine: u16,
    needing: Option<&Library<'_>>,
    libraries: &[Joined<'_>],
) -> Result<usize, Unjoined<'a>> {
    let Counts { symbols, relocations, versions } = counted(image, machine, needing, libraries)?;
    Ok(ROOM_LEAST + symbols * ROOM_SYMBOL + relocations * ROOM_RELOCATION + versions * ROOM_VERSION)
}

const ROOM_LEAST: usize = 48 << 10;
const ROOM_SYMBOL: usize = 160;
const ROOM_RELOCATION: usize = 112;
const ROOM_VERSION: usize = 256;

/// Joins `libraries` to the program in `image`, which is moved by `slide`,
/// each at the address `place` gives it for the bytes it needs. `needing` is
/// the program if it needs libraries itself.
pub fn wire<'a>(
    image: &'a [u8],
    machine: u16,
    slide: u64,
    needing: Option<&Library<'a>>,
    libraries: &[Joined<'a>],
    mut place: impl FnMut(usize, u64) -> Option<u64>,
) -> Result<Wiring<'a>, Unjoined<'a>> {
    let refused = |n: Option<usize>, why| {
        let needs = match n {
            Some(n) => libraries.get(n).map(|l| l.library.needs()),
            None => needing.map(|p| p.needs()),
        };
        Unjoined::Refused(n, why, needs.map_or_else(Vec::new, Vec::from))
    };
    // A second C library would be a second heap and a second `errno`.
    if libraries.iter().any(|l| l.shipped) && image.windows(LIBC_MARK.len()).any(|w| w == LIBC_MARK) {
        return Err(refused(None, Refusal::OwnLibc));
    }
    // The program first, then the libraries: what each names as needed.
    let mut files: Vec<(&[u8], &[&[u8]])> = alloc::vec![(&b""[..], needing.map_or(&[][..], |p| p.needs()))];
    files.extend(libraries.iter().map(|l| (l.name, l.library.needs())));
    let order = order(&files).map_err(|(n, why)| refused(n.checked_sub(1), why))?;
    // Before anything is collected for them.
    counted(image, machine, needing, libraries)
        .map_err(|why| match why {
            Unjoined::Refused(_, why, _) => refused(None, why),
            Unjoined::NoPlace => Unjoined::NoPlace,
        })?;
    let lent = exports(image, machine, slide).map_err(|why| refused(None, why))?;
    let mut bases = Vec::new();
    let mut theirs: Vec<Exports<'a>> = Vec::new();
    for (n, joined) in libraries.iter().enumerate() {
        let base = place(n, joined.library.span()).ok_or(Unjoined::NoPlace)?;
        bases.push(base);
        theirs.push(joined.library.exports_at(base).map_err(|why| refused(Some(n), why))?);
    }
    // `order` has seen that each is there.
    let needed = |names: &[&'a [u8]]| -> Vec<Needed<'_, 'a>> {
        names
            .iter()
            .filter_map(|&name| libraries.iter().position(|l| l.name == name))
            .map(|at| Needed { name: libraries[at].name, names: &theirs[at], shipped: libraries[at].shipped })
            .collect()
    };
    let mut wiring = Wiring { pieces: Vec::new(), exports: Vec::new(), starts: Vec::new(), program: Vec::new() };
    let mut starts: Vec<Vec<u64>> = libraries.iter().map(|_| Vec::new()).collect();
    for (n, joined) in libraries.iter().enumerate() {
        let linked = joined
            .library
            .link_in(bases[n], &needed(joined.library.needs()), &lent)
            .map_err(|why| refused(Some(n), why))?;
        wiring.pieces.extend(linked.pieces);
        wiring.exports.push(linked.exports);
        starts[n] = linked.starts;
    }
    for at in order.into_iter().filter_map(|at| at.checked_sub(1)) {
        wiring.starts.append(&mut starts[at]);
    }
    if let Some(program) = needing {
        let linked = program
            .link_in(slide, &needed(program.needs()), &Exports::default())
            .map_err(|why| refused(None, why))?;
        wiring.program = linked.relocations(slide);
    }
    Ok(wiring)
}
