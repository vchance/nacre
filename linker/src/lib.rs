//! Joins shared libraries to a program before it starts
//! (`docs/design-shared-libraries.md`, stage 1). The starter reads the files,
//! this says what to map where and what to write first, and the starter does
//! it.
//!
//! - [`exports`]: the names a program lends.
//! - [`Library::parse`]: a shared library, checked.
//! - [`Library::link`]: at an address, its segments, the words to write into
//!   them, the names it has for `dlsym` and the functions to run at its start.
//!
//! A reference from a file is looked for in the file itself, then in the
//! libraries it names as needed (`DT_NEEDED`), in its order, then in the
//! program, nowhere else: a library cannot replace a function of the
//! program's or of another library's. A reference that names a version is
//! bound to that version or refused (stage 2).
//!
//! For a program that needs libraries, which the loader alone does not take:
//! [`Library::program`], [`order`], [`Library::exports_at`] of each,
//! [`Library::link_in`] of each, and [`Linked::relocations`] of the program's.
//!
//! No `unsafe`, no system calls. **Every byte of both files is hostile**:
//! nothing here panics on any, and what each table may cost is bounded by the
//! length of the file it is in.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod list;
pub mod policies;
pub mod translations;
mod wire;
pub use wire::{Joined, PARSE_ROOM, Unjoined, Wiring, room, wire};

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;

use loader::{Access, ElfError, Limits, PAGE, PROGRAM_HEADER, Segment, headers, segment};

/// The most bytes from a library's first page to the end of its last.
pub const SPAN_MOST: u64 = 1 << 30;
/// The most segments of a library.
pub const SEGMENTS_MOST: usize = 16;
// What a file may make this collect is bounded before it is collected: the
// shell that does the work has little memory left beside a program and its
// libraries (`tests/memory.rs` counts it). Lua, which lends the whole of its C
// library, has 330 symbols.

/// The most symbols of a library, and of a program that lends its names.
pub const SYMBOLS_MOST: usize = 4096;
/// The most relocations of a library, both tables together.
pub const RELOCATIONS_MOST: usize = 8192;
/// The most start functions of a library.
pub const STARTS_MOST: usize = 256;
/// The longest name of a symbol or a library.
pub const NAME_MOST: usize = 1024;
/// The most libraries one file names as needed.
pub const NEEDED_MOST: usize = 8;
/// The most symbol versions a file defines and asks for, together.
pub const VERSIONS_MOST: usize = 256;
// What a program and all its libraries have together, which is what the shell
// holds at once while it wires them (`tests/memory.rs` counts it).

/// The most symbols of a program and its libraries together.
pub const SYMBOLS_TOGETHER: usize = 4096;
/// The most relocations of a program and its libraries together.
pub const RELOCATIONS_TOGETHER: usize = 4096;
/// The most symbol versions of a program and its libraries together.
pub const VERSIONS_TOGETHER: usize = 256;
/// The bytes every C library of Nacre's holds: a library that has one of its
/// own would have a second heap and a second `errno` (design, section 6).
pub const LIBC_MARK: &[u8] = b"NACRE-LIBC-ONCE";

const DYN: u16 = 3;
const LOAD: u32 = 1;
const DYNAMIC: u32 = 2;
const INTERP: u32 = 3;
const TLS: u32 = 7;
const GNU_RELRO: u32 = 0x6474_e552;
const SYMBOL: usize = 24;
const RELA: usize = 24;
const WORD: u64 = 8;

mod tag {
    pub const NULL: u64 = 0;
    pub const NEEDED: u64 = 1;
    pub const PLTRELSZ: u64 = 2;
    pub const HASH: u64 = 4;
    pub const STRTAB: u64 = 5;
    pub const SYMTAB: u64 = 6;
    pub const RELA: u64 = 7;
    pub const RELASZ: u64 = 8;
    pub const RELAENT: u64 = 9;
    pub const STRSZ: u64 = 10;
    pub const SYMENT: u64 = 11;
    pub const INIT: u64 = 12;
    pub const FINI: u64 = 13;
    pub const SONAME: u64 = 14;
    pub const REL: u64 = 17;
    pub const RELSZ: u64 = 18;
    pub const PLTREL: u64 = 20;
    pub const TEXTREL: u64 = 22;
    pub const JMPREL: u64 = 23;
    pub const INIT_ARRAY: u64 = 25;
    pub const FINI_ARRAY: u64 = 26;
    pub const INIT_ARRAYSZ: u64 = 27;
    pub const FINI_ARRAYSZ: u64 = 28;
    pub const FLAGS: u64 = 30;
    pub const PREINIT_ARRAY: u64 = 32;
    pub const RELRSZ: u64 = 35;
    pub const RELR: u64 = 36;
    pub const ANDROID_REL: u64 = 0x6000_000f;
    pub const ANDROID_RELA: u64 = 0x6000_0011;
    pub const ANDROID_RELR: u64 = 0x6fff_e000;
    pub const VERSYM: u64 = 0x6fff_fff0;
    pub const VERDEF: u64 = 0x6fff_fffc;
    pub const VERDEFNUM: u64 = 0x6fff_fffd;
    pub const VERNEED: u64 = 0x6fff_fffe;
    pub const VERNEEDNUM: u64 = 0x6fff_ffff;
    pub const DF_TEXTREL: u64 = 4;
}

/// What a relocation of either machine asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    None,
    /// The base and the addend.
    Relative,
    /// The symbol and the addend.
    Absolute,
    /// The symbol's address, in a table of them.
    Slot,
    Copy,
    ThreadLocal,
    Other,
}

fn kind(machine: u16, number: u32) -> Kind {
    match (machine, number) {
        (_, 0) => Kind::None,
        (loader::machine::X86_64, 8) | (loader::machine::AARCH64, 1027) => Kind::Relative,
        (loader::machine::X86_64, 1) | (loader::machine::AARCH64, 257) => Kind::Absolute,
        (loader::machine::X86_64, 6 | 7) | (loader::machine::AARCH64, 1025 | 1026) => Kind::Slot,
        (loader::machine::X86_64, 5) | (loader::machine::AARCH64, 1024) => Kind::Copy,
        (loader::machine::X86_64, 16..=23 | 34..=36) | (loader::machine::AARCH64, 1028..=1031) => Kind::ThreadLocal,
        _ => Kind::Other,
    }
}

/// Whether a relocation of this number is of a call's address.
fn jumps(machine: u16, number: u32) -> bool {
    matches!((machine, number), (loader::machine::X86_64, 7) | (loader::machine::AARCH64, 1026))
}

/// Why a library is not joined to a program. [`Refusal::say`] has the words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal<'a> {
    /// The loader's checks of a header or a segment.
    Image(ElfError),
    /// Not `ET_DYN`, or without a dynamic section.
    NotALibrary,
    /// A table that points outside the file, or does not agree with itself.
    Damaged(&'static str),
    /// Relocations of code.
    TextRelocations,
    ThreadLocal,
    /// `DT_NEEDED`: the name.
    Needs(&'a [u8]),
    /// A reference to a version of a name that nothing it may look in has:
    /// the name and the version.
    Version(&'a [u8], &'a [u8]),
    /// Libraries that need each other.
    Circle(&'a [u8]),
    /// A name that two of the needed libraries, neither the system's, have.
    Twice(&'a [u8]),
    /// A program that carries a C library, and is to have the system's too.
    OwnLibc,
    /// A reference to what neither the library nor the program has: the name,
    /// and whether it is called.
    Missing(&'a [u8], bool),
    Copy,
    /// A symbol whose value a function of the library's is to choose.
    Indirect,
    RelocationKind(u32),
    /// A table of addresses that would stay writable.
    LateBinding,
    /// It holds a C library.
    Libc,
    /// Functions to run at the end.
    Finalisers,
    /// No `DT_HASH`, which says how many symbols there are.
    NoSymbolCount,
    /// More of something than is taken: what, and the most.
    TooMany(&'static str, usize),
    /// Its tables are in a segment that is executed.
    TablesInCode,
}

impl Refusal<'_> {
    /// The line after the library's name. `program` is the name of the program
    /// it was to be joined to.
    pub fn say(&self, out: &mut impl fmt::Write, program: &str) -> fmt::Result {
        match *self {
            Refusal::Image(why) => write!(out, "is not a library that can be loaded: {why:?}"),
            Refusal::NotALibrary => out.write_str("is not a shared library"),
            Refusal::Damaged(what) => write!(out, "is damaged: {what}"),
            Refusal::TextRelocations => out.write_str("changes its own code (text relocations): build it with -fPIC"),
            Refusal::ThreadLocal => out.write_str("has thread-local data of a kind not taken here: build it with -femulated-tls"),
            Refusal::Needs(name) => {
                out.write_str("needs ")?;
                printable(out, name)?;
                out.write_str(", and no library of that name is here")
            }
            Refusal::Version(name, version) => {
                out.write_str("needs the name ")?;
                printable(out, name)?;
                out.write_str(" of version ")?;
                printable(out, version)?;
                out.write_str(", which nothing it needs has")
            }
            Refusal::Circle(name) => {
                out.write_str("needs ")?;
                printable(out, name)?;
                out.write_str(", which needs it in turn")
            }
            Refusal::Twice(name) => {
                out.write_str("needs ")?;
                printable(out, name)?;
                out.write_str(", which two of the libraries it needs have")
            }
            Refusal::OwnLibc => out.write_str("has its own C library: it takes none of the system's"),
            Refusal::Missing(name, called) => {
                out.write_str(if called { "needs the function " } else { "needs the name " })?;
                printable(out, name)?;
                write!(out, ", which {program} does not have")
            }
            Refusal::Copy => out.write_str("keeps a copy of another's variable: build it with -fPIC"),
            Refusal::Indirect => out.write_str("chooses a function when it is loaded (ifunc), which is not taken here"),
            Refusal::RelocationKind(number) => write!(out, "has a relocation of a kind not taken here ({number})"),
            Refusal::LateBinding => out.write_str("would keep its table of addresses writable: link it with -z relro -z now"),
            Refusal::Libc => out.write_str("has a C library of its own inside: link it without one"),
            Refusal::Finalisers => out.write_str("has functions to run when it ends, which are not run here"),
            Refusal::NoSymbolCount => out.write_str("does not say how many symbols it has: link it with --hash-style=both"),
            Refusal::TooMany(what, most) => write!(out, "has too many {what}: {most} at most are taken"),
            Refusal::TablesInCode => out.write_str("keeps its tables in its code: link it with -z separate-code"),
        }
    }
}

/// What is not printable ASCII as `?`: a name in a file is anyone's.
fn printable(out: &mut impl fmt::Write, name: &[u8]) -> fmt::Result {
    name.iter().take(128).try_for_each(|&b| out.write_char(if b.is_ascii_graphic() { b as char } else { '?' }))
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    at.checked_add(2).and_then(|end| bytes.get(at..end)).and_then(|b| b.try_into().ok()).map_or(0, u16::from_le_bytes)
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    at.checked_add(4).and_then(|end| bytes.get(at..end)).and_then(|b| b.try_into().ok()).map_or(0, u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    at.checked_add(8).and_then(|end| bytes.get(at..end)).and_then(|b| b.try_into().ok()).map_or(0, u64::from_le_bytes)
}

/// The values of a dynamic section, one for each tag that may appear once.
#[derive(Default)]
struct Dynamic {
    values: BTreeMap<u64, u64>,
    /// Each `DT_NEEDED`, and no more than one past the most.
    needed: Vec<u64>,
}

impl Dynamic {
    fn read<'a>(image: &'a [u8], header: &[u8]) -> Result<Dynamic, Refusal<'a>> {
        let (offset, size) = (u64_at(header, 8), u64_at(header, 32));
        let section = usize::try_from(offset)
            .ok()
            .zip(usize::try_from(size).ok())
            .and_then(|(start, size)| image.get(start..start.checked_add(size)?))
            .ok_or(Refusal::Damaged("its dynamic section is outside the file"))?;
        let mut found = Dynamic::default();
        for pair in section.chunks_exact(16) {
            let (name, value) = (u64_at(pair, 0), u64_at(pair, 8));
            match name {
                tag::NULL => break,
                tag::NEEDED => {
                    if found.needed.len() == NEEDED_MOST {
                        return Err(Refusal::TooMany("libraries it needs", NEEDED_MOST));
                    }
                    found.needed.push(value);
                }
                // Only the tags this reads are kept: the table stays small
                // whatever the file holds.
                tag::PLTRELSZ..=tag::PREINIT_ARRAY
                | tag::RELRSZ
                | tag::RELR
                | tag::ANDROID_REL
                | tag::ANDROID_RELA
                | tag::ANDROID_RELR
                | tag::VERSYM
                | tag::VERDEF
                | tag::VERDEFNUM
                | tag::VERNEED
                | tag::VERNEEDNUM
                    if found.values.insert(name, value).is_some() =>
                {
                    return Err(Refusal::Damaged("its dynamic section says a thing twice"));
                }
                _ => {}
            }
        }
        Ok(found)
    }

    fn get(&self, name: u64) -> Option<u64> {
        self.values.get(&name).copied()
    }
}

/// The loadable segments of a file, as linked.
struct Segments<'a> {
    all: [Option<Segment<'a>>; SEGMENTS_MOST],
    count: usize,
}

impl<'a> Segments<'a> {
    fn iter(&self) -> impl Iterator<Item = &Segment<'a>> {
        self.all.iter().take(self.count).flatten()
    }

    /// `size` bytes of the file of a segment that is only read, at `address`:
    /// a table of the file, which `outside` says is not there.
    fn constant(&self, address: u64, size: u64, outside: &'static str) -> Result<&'a [u8], Refusal<'a>> {
        let found = || {
            let end = address.checked_add(size)?;
            let holder = self.iter().find(|s| {
                s.access == Access::ReadOnly && address >= s.address && end <= s.address + s.data.len() as u64
            })?;
            let from = usize::try_from(address - holder.address).ok()?;
            holder.data.get(from..from.checked_add(usize::try_from(size).ok()?)?)
        };
        let in_code = || {
            self.iter().any(|s| s.access == Access::ReadExecute && address >= s.address && address < s.address + s.memory_size)
        };
        found().ok_or_else(|| if in_code() { Refusal::TablesInCode } else { Refusal::Damaged(outside) })
    }
}

/// The symbols of a file.
struct Symbols<'a> {
    table: &'a [u8],
    strings: &'a [u8],
    /// `DT_VERSYM`, two bytes for each symbol; empty if the file has none.
    versym: &'a [u8],
    /// The name of each version the file defines or asks for, by its number,
    /// and the file it is asked of.
    versions: BTreeMap<u16, (&'a [u8], Option<&'a [u8]>)>,
}

/// The number of a version that says nothing: not seen from outside, or none.
const LOCAL: u16 = 0;
const GLOBAL: u16 = 1;
/// A definition that only a reference to its version finds.
const HIDDEN: u16 = 0x8000;

struct Symbol<'a> {
    name: &'a [u8],
    bind: u8,
    kind: u8,
    visibility: u8,
    section: u16,
    value: u64,
    /// The name of its version, if it has one.
    version: Option<&'a [u8]>,
    /// The library that version is asked of.
    of: Option<&'a [u8]>,
    /// `DT_VERSYM`'s word for it; [`GLOBAL`] if the file has no table.
    index: u16,
}

const UNDEFINED: u16 = 0;
const ABSOLUTE: u16 = 0xfff1;
const WEAK: u8 = 2;
const FUNCTION: u8 = 2;
const THREAD_LOCAL: u8 = 6;
const INDIRECT: u8 = 10;

impl<'a> Symbols<'a> {
    /// `None` if the file names no symbol table.
    fn read(dynamic: &Dynamic, segments: &Segments<'a>) -> Result<Option<Symbols<'a>>, Refusal<'a>> {
        let Some(at) = dynamic.get(tag::SYMTAB) else {
            return Ok(None);
        };
        if dynamic.get(tag::SYMENT) != Some(SYMBOL as u64) {
            return Err(Refusal::Damaged("its symbols are not of the size of symbols"));
        }
        // The hash table's second word is the number of symbols. Its chains
        // are not walked: a file could make a circle of them.
        let hash = dynamic.get(tag::HASH).ok_or(Refusal::NoSymbolCount)?;
        let words = segments.constant(hash, 8, "its hash table is outside the file")?;
        let count = u32_at(words, 4) as usize;
        if count > SYMBOLS_MOST {
            return Err(Refusal::TooMany("symbols", SYMBOLS_MOST));
        }
        let table = segments.constant(at, (count * SYMBOL) as u64, "its symbol table is outside the file")?;
        let (at, size) = dynamic
            .get(tag::STRTAB)
            .zip(dynamic.get(tag::STRSZ))
            .ok_or(Refusal::Damaged("its strings are outside the file"))?;
        let strings = segments.constant(at, size, "its strings are outside the file")?;
        let versym = match dynamic.get(tag::VERSYM) {
            Some(at) => segments.constant(at, (count * 2) as u64, "its symbol versions are outside the file")?,
            None => &[],
        };
        let mut found = Symbols { table, strings, versym, versions: BTreeMap::new() };
        found.defined(dynamic, segments)?;
        found.asked(dynamic, segments)?;
        Ok(Some(found))
    }

    fn version(&mut self, number: u16, name: u64, of: Option<&'a [u8]>) -> Result<(), Refusal<'a>> {
        let name = self.string(name)?;
        if name.is_empty() || self.versions.insert(number & !HIDDEN, (name, of)).is_some() {
            return Err(Refusal::Damaged("its symbol versions do not agree"));
        }
        Ok(())
    }

    /// `DT_VERDEF`: the versions it defines. Each entry is read once: the
    /// count bounds the walk, whatever the entries say comes next.
    fn defined(&mut self, dynamic: &Dynamic, segments: &Segments<'a>) -> Result<(), Refusal<'a>> {
        let Some(mut at) = dynamic.get(tag::VERDEF) else { return Ok(()) };
        const OUTSIDE: &str = "its symbol versions are outside the file";
        let count = dynamic.get(tag::VERDEFNUM).ok_or(Refusal::Damaged("its symbol versions do not agree"))?;
        if count > VERSIONS_MOST as u64 {
            return Err(Refusal::TooMany("symbol versions", VERSIONS_MOST));
        }
        for _ in 0..count {
            let entry = segments.constant(at, 20, OUTSIDE)?;
            let (flags, number, aux, next) = (u16_at(entry, 2), u16_at(entry, 4), u32_at(entry, 12), u32_at(entry, 16));
            // The first names the file, and is no version of a symbol.
            if flags & 1 == 0 {
                let aux = segments.constant(at.saturating_add(u64::from(aux)), 8, OUTSIDE)?;
                if number & !HIDDEN <= GLOBAL {
                    return Err(Refusal::Damaged("its symbol versions do not agree"));
                }
                self.version(number, u64::from(u32_at(aux, 0)), None)?;
            }
            if next == 0 {
                break;
            }
            at = at.saturating_add(u64::from(next));
        }
        Ok(())
    }

    /// `DT_VERNEED`: the versions it asks of others, walked as those defined.
    fn asked(&mut self, dynamic: &Dynamic, segments: &Segments<'a>) -> Result<(), Refusal<'a>> {
        let Some(mut at) = dynamic.get(tag::VERNEED) else { return Ok(()) };
        const OUTSIDE: &str = "its symbol versions are outside the file";
        let count = dynamic.get(tag::VERNEEDNUM).ok_or(Refusal::Damaged("its symbol versions do not agree"))?;
        let mut left = VERSIONS_MOST;
        let too_many = || Refusal::TooMany("symbol versions", VERSIONS_MOST);
        if count > VERSIONS_MOST as u64 {
            return Err(too_many());
        }
        for _ in 0..count {
            let entry = segments.constant(at, 16, OUTSIDE)?;
            let (names, aux, next) = (u16_at(entry, 2), u32_at(entry, 8), u32_at(entry, 12));
            let of = self.string(u64::from(u32_at(entry, 4)))?;
            let mut from = at.saturating_add(u64::from(aux));
            for _ in 0..names {
                left = left.checked_sub(1).ok_or_else(too_many)?;
                let aux = segments.constant(from, 16, OUTSIDE)?;
                let (number, name, after) = (u16_at(aux, 6), u32_at(aux, 8), u32_at(aux, 12));
                if number & !HIDDEN <= GLOBAL {
                    return Err(Refusal::Damaged("its symbol versions do not agree"));
                }
                self.version(number, u64::from(name), Some(of))?;
                if after == 0 {
                    break;
                }
                from = from.saturating_add(u64::from(after));
            }
            if next == 0 {
                break;
            }
            at = at.saturating_add(u64::from(next));
        }
        Ok(())
    }

    fn count(&self) -> usize {
        self.table.len() / SYMBOL
    }

    fn string(&self, offset: u64) -> Result<&'a [u8], Refusal<'a>> {
        let rest = usize::try_from(offset)
            .ok()
            .and_then(|from| self.strings.get(from..))
            .ok_or(Refusal::Damaged("a name is outside its strings"))?;
        let length = rest
            .iter()
            .take(NAME_MOST + 1)
            .position(|&b| b == 0)
            .ok_or(Refusal::Damaged("a name is too long, or has no end"))?;
        Ok(&rest[..length])
    }

    fn get(&self, index: usize) -> Result<Symbol<'a>, Refusal<'a>> {
        let entry = index
            .checked_mul(SYMBOL)
            .and_then(|from| self.table.get(from..from.checked_add(SYMBOL)?))
            .ok_or(Refusal::Damaged("a relocation names a symbol that is not there"))?;
        let word = if self.versym.is_empty() { GLOBAL } else { u16_at(self.versym, index * 2) };
        let (version, of) = match word & !HIDDEN {
            LOCAL | GLOBAL => (None, None),
            number => {
                let &(name, of) =
                    self.versions.get(&number).ok_or(Refusal::Damaged("a symbol has a version with no name"))?;
                (Some(name), of)
            }
        };
        Ok(Symbol {
            version,
            of,
            index: word,
            name: self.string(u64::from(u32_at(entry, 0)))?,
            bind: entry[4] >> 4,
            kind: entry[4] & 0xf,
            visibility: entry[5] & 3,
            section: u16_at(entry, 6),
            value: u64_at(entry, 8),
        })
    }
}

impl Symbol<'_> {
    /// Whether others may refer to it: global or weak, seen from outside, and
    /// with a value here.
    fn lent(&self) -> bool {
        matches!(self.bind, 1 | WEAK)
            && matches!(self.visibility, 0 | 3)
            && self.section != UNDEFINED
            && self.section != ABSOLUTE
            && self.index != LOCAL
            && !self.name.is_empty()
            && !matches!(self.kind, THREAD_LOCAL | INDIRECT)
    }
}

/// The names a program or a library lends, with their addresses where it was
/// loaded.
#[derive(Default)]
pub struct Exports<'a> {
    /// What a reference with no version finds.
    names: BTreeMap<&'a [u8], u64>,
    /// By name and version.
    versions: BTreeMap<(&'a [u8], &'a [u8]), u64>,
}

impl<'a> Exports<'a> {
    fn lend(&mut self, symbol: &Symbol<'a>, address: u64) {
        if symbol.index & HIDDEN == 0 {
            self.names.entry(symbol.name).or_insert(address);
        }
        if let Some(version) = symbol.version {
            self.versions.entry((symbol.name, version)).or_insert(address);
        }
    }

    /// `name` of `version`, or what a reference with none finds.
    fn find<'b>(&'b self, name: &'b [u8], version: Option<&'b [u8]>) -> Option<u64>
    where
        'a: 'b,
    {
        match version {
            None => self.names.get(name).copied(),
            Some(version) => {
                let versions: &BTreeMap<(&'b [u8], &'b [u8]), u64> = &self.versions;
                versions.get(&(name, version)).copied()
            }
        }
    }
}

impl Exports<'_> {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn get(&self, name: &[u8]) -> Option<u64> {
        self.names.get(name).copied()
    }
}

/// What a file's headers say, whatever it is.
struct File<'a> {
    segments: Segments<'a>,
    dynamic: Dynamic,
    /// The address of the segment that is read-only once relocated.
    relro: Option<u64>,
}

fn file<'a>(image: &'a [u8], table: &'a [u8], limits: &Limits) -> Result<File<'a>, Refusal<'a>> {
    let mut segments = Segments { all: [None; SEGMENTS_MOST], count: 0 };
    let mut dynamic = None;
    let mut relro = None;
    let mut above = 0;
    for header in table.chunks_exact(PROGRAM_HEADER) {
        match u32_at(header, 0) {
            LOAD => {
                let Some(found) = segment(image, header, limits).map_err(Refusal::Image)? else {
                    continue;
                };
                let start = found.address - found.address % PAGE;
                if start < above {
                    return Err(Refusal::Image(ElfError::Overlap));
                }
                above = (found.address + found.memory_size).next_multiple_of(PAGE);
                *segments.all.get_mut(segments.count).ok_or(Refusal::Damaged("it has too many segments"))? = Some(found);
                segments.count += 1;
            }
            DYNAMIC => {
                if dynamic.replace(Dynamic::read(image, header)?).is_some() {
                    return Err(Refusal::Damaged("it has two dynamic sections"));
                }
            }
            GNU_RELRO if u64_at(header, 40) != 0 => {
                if relro.replace((u64_at(header, 16), u64_at(header, 40))).is_some() {
                    return Err(Refusal::Image(ElfError::Relro));
                }
            }
            TLS => return Err(Refusal::ThreadLocal),
            INTERP => return Err(Refusal::NotALibrary),
            _ => {}
        }
    }
    // As the loader has it: whole segments only.
    let relro = match relro {
        None => None,
        Some((address, size)) => {
            let end = address.checked_add(size).ok_or(Refusal::Image(ElfError::Relro))?;
            let covered = segments.iter().find(|s| s.address == address && s.access == Access::ReadWrite);
            match covered {
                Some(s) if end >= s.address + s.memory_size && end <= (s.address + s.memory_size).next_multiple_of(PAGE) => {
                    Some(address)
                }
                _ => return Err(Refusal::Image(ElfError::Relro)),
            }
        }
    };
    Ok(File { segments, dynamic: dynamic.ok_or(Refusal::NotALibrary)?, relro })
}

/// The names `image`, a program that [`loader::parse`] takes, lends to
/// libraries, at `slide` from where it was linked. Empty if it was not linked
/// to lend any.
pub fn exports<'a>(image: &'a [u8], machine: u16, slide: u64) -> Result<Exports<'a>, Refusal<'a>> {
    let (_, table) = headers(image, machine).map_err(Refusal::Image)?;
    let mut names = Exports::default();
    let file = match file(image, table, &Limits::NACRE) {
        Ok(file) => file,
        // A static program has no dynamic section.
        Err(Refusal::NotALibrary) => return Ok(names),
        Err(why) => return Err(why),
    };
    if let Some(symbols) = Symbols::read(&file.dynamic, &file.segments)? {
        for index in 1..symbols.count() {
            let symbol = symbols.get(index)?;
            if symbol.lent() {
                names.lend(&symbol, symbol.value.wrapping_add(slide));
            }
        }
    }
    Ok(names)
}

/// The bytes of heap that looking at what a program needs ([`Library::program`])
/// and whether it lends ([`lends`]) takes at the most, to be asked for first.
pub const LOOK_ROOM: usize = 64 << 10;

/// Whether `image`, a program, lends libraries a name at all: [`exports`]
/// without what it collects, which ends at the first.
pub fn lends(image: &[u8], machine: u16) -> bool {
    let Ok((_, table)) = headers(image, machine) else { return false };
    let Ok(file) = file(image, table, &Limits::NACRE) else { return false };
    let Ok(Some(symbols)) = Symbols::read(&file.dynamic, &file.segments) else { return false };
    (1..symbols.count()).any(|index| symbols.get(index).is_ok_and(|s| s.lent() && s.index & HIDDEN == 0))
}

/// What a file is to the program that is started.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Library,
    /// One that the system ships, known by its content: the C library.
    Shipped,
    Program,
}

/// How many symbols `image`, a program that lends, has, and how many versions:
/// what [`exports`] would go through, counted.
fn lending<'a>(image: &'a [u8], machine: u16) -> Result<(usize, usize), Refusal<'a>> {
    let (_, table) = headers(image, machine).map_err(Refusal::Image)?;
    let file = match file(image, table, &Limits::NACRE) {
        Ok(file) => file,
        Err(Refusal::NotALibrary) => return Ok((0, 0)),
        Err(why) => return Err(why),
    };
    let symbols = Symbols::read(&file.dynamic, &file.segments)?;
    Ok(symbols.map_or((0, 0), |s| (s.count(), s.versions.len())))
}

/// A shared library, or a program that needs some, that passed every check
/// that does not need another file or an address.
pub struct Library<'a> {
    needed: Vec<&'a [u8]>,
    machine: u16,
    file: File<'a>,
    symbols: Symbols<'a>,
    name: Option<&'a [u8]>,
    /// `DT_JMPREL` and `DT_RELA`: the calls first, so that a name that is
    /// missing is spoken of as a function if it is called.
    tables: [&'a [u8]; 2],
}

/// One segment to make: allocate `pages`, copy `data` to `offset` in them,
/// write `writes`, and map it at `address` with `access`.
#[derive(Debug)]
pub struct Piece<'a> {
    /// In the program, page aligned.
    pub address: u64,
    pub pages: u64,
    pub offset: u64,
    pub data: &'a [u8],
    /// Where in `data`, and the word that goes there.
    pub writes: Vec<(u64, u64)>,
    pub access: Access,
}

/// A library at an address.
#[derive(Debug)]
pub struct Linked<'a> {
    pub pieces: Vec<Piece<'a>>,
    /// What `dlsym` finds in it.
    pub exports: Vec<(&'a [u8], u64)>,
    /// The functions to run before the program's `main`, in this order.
    pub starts: Vec<u64>,
}

/// A library that a file needs, as [`Library::link_in`] looks in it.
pub struct Needed<'n, 'a> {
    pub name: &'n [u8],
    pub names: &'n Exports<'a>,
    /// One of the system's.
    pub shipped: bool,
}

/// Where a reference of a file's to what it does not have is bound.
fn look<'a>(symbol: &Symbol<'a>, needed: &[Needed<'_, '_>], program: &Exports<'_>) -> Result<Option<u64>, Refusal<'a>> {
    let (name, version) = (symbol.name, symbol.version);
    if let Some(of) = symbol.of {
        return Ok(needed.iter().find(|n| n.name == of).and_then(|n| n.names.find(name, version)));
    }
    let among = |shipped| needed.iter().filter(move |n| n.shipped == shipped).filter_map(move |n| n.names.find(name, version));
    if let Some(address) = among(true).next() {
        return Ok(Some(address));
    }
    let mut others = among(false);
    match (others.next(), others.next()) {
        (Some(_), Some(_)) => Err(Refusal::Twice(name)),
        (Some(address), None) => Ok(Some(address)),
        _ => Ok(program.find(name, version)),
    }
}

impl<'a> Library<'a> {
    /// Checks `image`, built for `machine`: a library that needs no other.
    pub fn parse(image: &'a [u8], machine: u16) -> Result<Library<'a>, Refusal<'a>> {
        let found = Self::read(image, machine, Role::Library)?;
        match found.needed.first() {
            Some(&name) => Err(Refusal::Needs(name)),
            None => Ok(found),
        }
    }

    /// Checks a library that may need others.
    pub fn needing(image: &'a [u8], machine: u16) -> Result<Library<'a>, Refusal<'a>> {
        Self::read(image, machine, Role::Library)
    }

    /// Checks a library of the system's own. **The caller has seen that its
    /// content is what was shipped**: it may hold the C library.
    pub fn shipped(image: &'a [u8], machine: u16) -> Result<Library<'a>, Refusal<'a>> {
        Self::read(image, machine, Role::Shipped)
    }

    /// Checks a program that needs libraries. Its header and segments are the
    /// loader's to check.
    pub fn program(image: &'a [u8], machine: u16) -> Result<Library<'a>, Refusal<'a>> {
        Self::read(image, machine, Role::Program)
    }

    /// What it names as needed, in its order.
    pub fn needs(&self) -> &[&'a [u8]] {
        &self.needed
    }

    fn read(image: &'a [u8], machine: u16, role: Role) -> Result<Library<'a>, Refusal<'a>> {
        let (elf, table) = headers(image, machine).map_err(Refusal::Image)?;
        if elf != DYN {
            return Err(Refusal::NotALibrary);
        }
        if role == Role::Library && image.windows(LIBC_MARK.len()).any(|w| w == LIBC_MARK) {
            return Err(Refusal::Libc);
        }
        // A program's addresses are those it was linked at.
        let limits = match role {
            Role::Program => Limits::NACRE,
            Role::Library | Role::Shipped => Limits { user_base: 0, user_end: SPAN_MOST },
        };
        let file = file(image, table, &limits)?;
        let dynamic = &file.dynamic;
        if [tag::TEXTREL].iter().any(|&t| dynamic.get(t).is_some())
            || dynamic.get(tag::FLAGS).is_some_and(|flags| flags & tag::DF_TEXTREL != 0)
        {
            return Err(Refusal::TextRelocations);
        }
        if [tag::REL, tag::RELSZ, tag::RELR, tag::RELRSZ, tag::ANDROID_REL, tag::ANDROID_RELA, tag::ANDROID_RELR]
            .iter()
            .any(|&t| dynamic.get(t).is_some())
        {
            return Err(Refusal::Damaged("its relocations are packed in a way not taken here"));
        }
        if [tag::FINI, tag::FINI_ARRAY, tag::FINI_ARRAYSZ].iter().any(|&t| dynamic.get(t).is_some()) {
            return Err(Refusal::Finalisers);
        }
        if dynamic.get(tag::PREINIT_ARRAY).is_some() {
            return Err(Refusal::NotALibrary);
        }
        let symbols = Symbols::read(dynamic, &file.segments)?.ok_or(Refusal::Damaged("it has no symbol table"))?;
        let mut needed: Vec<&'a [u8]> = Vec::new();
        for &at in &dynamic.needed {
            let name = symbols.string(at)?;
            // One named twice is one.
            if !needed.contains(&name) {
                needed.push(name);
            }
        }
        if needed.iter().any(|name| name.is_empty() || name.contains(&b'/')) {
            return Err(Refusal::Damaged("it needs a name that is empty, or has a / in it"));
        }
        let name = dynamic.get(tag::SONAME).map(|at| symbols.string(at)).transpose()?;
        if name.is_some_and(|name| name.is_empty() || name.contains(&b'/')) {
            return Err(Refusal::Damaged("its name is empty, or has a / in it"));
        }

        let table = |at: u64, size: u64| -> Result<&'a [u8], Refusal<'a>> {
            let at = dynamic.get(at);
            let size = dynamic.get(size);
            match (at, size) {
                (None, None) => Ok(&[]),
                (Some(at), Some(size)) if size.is_multiple_of(RELA as u64) => {
                    file.segments.constant(at, size, "a relocation table is outside the file")
                }
                _ => Err(Refusal::Damaged("a relocation table does not agree with its size")),
            }
        };
        let rela = table(tag::RELA, tag::RELASZ)?;
        if !rela.is_empty() && dynamic.get(tag::RELAENT) != Some(RELA as u64) {
            return Err(Refusal::Damaged("its relocations are not of the size of relocations"));
        }
        let jumps = table(tag::JMPREL, tag::PLTRELSZ)?;
        if !jumps.is_empty() && dynamic.get(tag::PLTREL) != Some(tag::RELA) {
            return Err(Refusal::Damaged("its calls are relocated in a way not taken here"));
        }
        if (rela.len() + jumps.len()) / RELA > RELOCATIONS_MOST {
            return Err(Refusal::TooMany("relocations", RELOCATIONS_MOST));
        }
        // One table named twice would be read twice.
        let range = |at: u64, size: usize| dynamic.get(at).map(|at| (at, at.saturating_add(size as u64)));
        if !rela.is_empty()
            && !jumps.is_empty()
            && let (Some(a), Some(b)) = (range(tag::RELA, rela.len()), range(tag::JMPREL, jumps.len()))
            && a.0 < b.1
            && b.0 < a.1
        {
            return Err(Refusal::Damaged("its two relocation tables overlap"));
        }
        let starts = dynamic.get(tag::INIT_ARRAYSZ).unwrap_or(0) / WORD + u64::from(dynamic.get(tag::INIT).is_some());
        if starts > STARTS_MOST as u64 {
            return Err(Refusal::TooMany("start functions", STARTS_MOST));
        }
        Ok(Library { needed, machine, file, symbols, name, tables: [jumps, rela] })
    }

    /// Its `DT_SONAME`.
    pub fn name(&self) -> Option<&'a [u8]> {
        self.name
    }

    /// The bytes of address it needs: from address 0, which its own addresses
    /// count from, to the end of its last page.
    pub fn span(&self) -> u64 {
        self.file.segments.iter().map(|s| (s.address + s.memory_size).next_multiple_of(PAGE)).max().unwrap_or(0)
    }

    /// The pages its segments take.
    pub fn pages(&self) -> u64 {
        self.file
            .segments
            .iter()
            .map(|s| ((s.address + s.memory_size).next_multiple_of(PAGE) - (s.address - s.address % PAGE)) / PAGE)
            .sum()
    }

    fn inside(&self, value: u64) -> Result<u64, Refusal<'a>> {
        if value <= self.span() { Ok(value) } else { Err(Refusal::Damaged("a symbol is outside the library")) }
    }

    /// The names it lends at `base`: what [`Library::link_in`] of a file that
    /// needs it looks in.
    pub fn exports_at(&self, base: u64) -> Result<Exports<'a>, Refusal<'a>> {
        let mut names = Exports::default();
        for index in 1..self.symbols.count() {
            let symbol = self.symbols.get(index)?;
            if symbol.lent() {
                names.lend(&symbol, base.wrapping_add(self.inside(symbol.value)?));
            }
        }
        Ok(names)
    }

    /// The library at `base`, a page's address, joined to `program`.
    pub fn link(&self, base: u64, program: &Exports<'_>) -> Result<Linked<'a>, Refusal<'a>> {
        self.link_in(base, &[], program)
    }

    /// The file at `base`, a page's address (for a program, how far it was
    /// moved), joined to what it names as needed, in its order, and to
    /// `program`, which is the program's own names, or none for the program.
    ///
    /// A name is looked for in the file, then in the system's libraries among
    /// the needed, so that no other takes their place, then in the other
    /// needed ones, of which one alone may have it, then in the program. A
    /// name of a version asked of a library is looked for there alone.
    pub fn link_in(&self, base: u64, needed: &[Needed<'_, '_>], program: &Exports<'_>) -> Result<Linked<'a>, Refusal<'a>> {
        if !base.is_multiple_of(PAGE) || base.checked_add(SPAN_MOST).is_none() {
            return Err(Refusal::Damaged("it was given no address"));
        }
        let span = self.span();
        // (where, as linked; what goes there; whether it is in a table of
        // addresses).
        let mut writes: Vec<(u64, u64, bool)> = Vec::with_capacity(self.tables.iter().map(|t| t.len() / RELA).sum());
        for entry in self.tables.iter().flat_map(|t| t.chunks_exact(RELA)) {
            let (target, info, addend) = (u64_at(entry, 0), u64_at(entry, 8), u64_at(entry, 16));
            let (number, index) = (info as u32, (info >> 32) as usize);
            let kind = kind(self.machine, number);
            let value = match kind {
                Kind::None => continue,
                Kind::Relative if index == 0 => base.wrapping_add(addend),
                Kind::Relative => return Err(Refusal::Damaged("a relocation is not as its kind is")),
                Kind::Absolute | Kind::Slot => {
                    let symbol = self.symbols.get(index)?;
                    match symbol.kind {
                        THREAD_LOCAL => return Err(Refusal::ThreadLocal),
                        INDIRECT => return Err(Refusal::Indirect),
                        _ => {}
                    }
                    // In the library itself, then in the program.
                    let found = if index != 0 && symbol.section != UNDEFINED {
                        match symbol.section {
                            ABSOLUTE => symbol.value,
                            _ => base.wrapping_add(self.inside(symbol.value)?),
                        }
                    } else if let Some(address) = look(&symbol, needed, program)? {
                        address
                    } else if symbol.bind == WEAK || index == 0 {
                        0
                    } else if let Some(version) = symbol.version {
                        return Err(Refusal::Version(symbol.name, version));
                    } else {
                        return Err(Refusal::Missing(symbol.name, symbol.kind == FUNCTION || jumps(self.machine, number)));
                    };
                    // A slot takes the address alone on x86-64, and the
                    // addend with it on AArch64, where it is 0.
                    if kind == Kind::Slot { found } else { found.wrapping_add(addend) }
                }
                Kind::Copy => return Err(Refusal::Copy),
                Kind::ThreadLocal => return Err(Refusal::ThreadLocal),
                Kind::Other => return Err(Refusal::RelocationKind(number)),
            };
            writes.push((target, value, kind == Kind::Slot));
        }
        writes.sort_unstable_by_key(|w| w.0);
        let mut above = 0;
        for &(target, _, _) in &writes {
            let end = target.checked_add(WORD).ok_or(Refusal::Damaged("a relocation is outside the library's bytes"))?;
            if !target.is_multiple_of(WORD) || target < above {
                return Err(Refusal::Damaged("two relocations are of one place"));
            }
            above = end;
        }

        let mut pieces = Vec::new();
        let mut placed = 0;
        for segment in self.file.segments.iter() {
            let start = segment.address - segment.address % PAGE;
            let end = (segment.address + segment.memory_size).next_multiple_of(PAGE);
            let relro = self.file.relro == Some(segment.address);
            let file_end = segment.address + segment.data.len() as u64;
            let below = writes[placed..].partition_point(|w| w.0 < file_end);
            let mut here = Vec::with_capacity(below);
            while let Some(&(target, value, slot)) = writes.get(placed) {
                if target >= file_end {
                    break;
                }
                if target < segment.address || target + WORD > file_end {
                    return Err(Refusal::Damaged("a relocation is outside the library's bytes"));
                }
                match segment.access {
                    Access::ReadExecute => return Err(Refusal::TextRelocations),
                    Access::ReadOnly => return Err(Refusal::Damaged("a relocation is of a constant")),
                    Access::ReadWrite if slot && !relro => return Err(Refusal::LateBinding),
                    Access::ReadWrite => {}
                }
                here.push((target - segment.address, value));
                placed += 1;
            }
            pieces.push(Piece {
                address: base + start,
                pages: (end - start) / PAGE,
                offset: segment.address - start,
                data: segment.data,
                writes: here,
                access: if relro { Access::ReadOnly } else { segment.access },
            });
        }
        if placed != writes.len() {
            return Err(Refusal::Damaged("a relocation is outside the library's bytes"));
        }

        let code = |address: u64| {
            address.checked_sub(base).is_some_and(|linked| {
                linked < span
                    && self.file.segments.iter().any(|s| {
                        s.access == Access::ReadExecute && linked >= s.address && linked < s.address + s.memory_size
                    })
            })
        };
        let size = self.file.dynamic.get(tag::INIT_ARRAYSZ).unwrap_or(0).min(STARTS_MOST as u64 * WORD);
        let mut starts = Vec::with_capacity((size / WORD) as usize + 1);
        if let Some(init) = self.file.dynamic.get(tag::INIT) {
            starts.push(base.wrapping_add(init));
        }
        match (self.file.dynamic.get(tag::INIT_ARRAY), self.file.dynamic.get(tag::INIT_ARRAYSZ)) {
            (None, None) => {}
            (Some(at), Some(size)) if at.is_multiple_of(WORD) && size.is_multiple_of(WORD) => {
                // The words as they will be: the file's, with what is written.
                let holder = self
                    .file
                    .segments
                    .iter()
                    .zip(&pieces)
                    .find(|(s, _)| {
                        at >= s.address && at.checked_add(size).is_some_and(|end| end <= s.address + s.data.len() as u64)
                    })
                    .ok_or(Refusal::Damaged("its start functions are outside the file"))?;
                let (segment, piece) = holder;
                for word in 0..size / WORD {
                    let offset = at - segment.address + word * WORD;
                    let value = match piece.writes.binary_search_by_key(&offset, |w| w.0) {
                        Ok(found) => piece.writes[found].1,
                        Err(_) => u64_at(segment.data, offset as usize),
                    };
                    starts.push(value);
                }
            }
            _ => return Err(Refusal::Damaged("its start functions do not agree with their size")),
        }
        if !starts.iter().all(|&at| code(at)) {
            return Err(Refusal::Damaged("a start function is not in its code"));
        }

        let mut exports = Vec::with_capacity(self.symbols.count());
        for index in 1..self.symbols.count() {
            let symbol = self.symbols.get(index)?;
            if symbol.lent() && symbol.index & HIDDEN == 0 {
                exports.push((symbol.name, base.wrapping_add(self.inside(symbol.value)?)));
            }
        }
        Ok(Linked { pieces, exports, starts })
    }
}

impl Linked<'_> {
    /// The words to write, as a table the loader takes for a program that was
    /// moved by `slide` (`loader::Image::with_relocations`): addresses as
    /// linked, in ascending order.
    pub fn relocations(&self, slide: u64) -> Vec<u8> {
        let mut table = Vec::with_capacity(self.pieces.iter().map(|p| p.writes.len() * RELA).sum());
        for piece in &self.pieces {
            for &(at, value) in &piece.writes {
                let target = (piece.address + piece.offset + at).wrapping_sub(slide);
                for word in [target, 0, value.wrapping_sub(slide)] {
                    table.extend_from_slice(&word.to_le_bytes());
                }
            }
        }
        table
    }
}

/// The order in which the start functions of libraries run, each after those
/// it needs: the indices of `files`, which are each a name and what it needs.
/// A name that is not among them, and a circle, are refused, with the name.
pub fn order<'a>(files: &[(&'a [u8], &[&'a [u8]])]) -> Result<Vec<usize>, (usize, Refusal<'a>)> {
    let find = |name: &[u8]| files.iter().position(|f| f.0 == name);
    let mut done = alloc::vec![false; files.len()];
    let mut order = Vec::with_capacity(files.len());
    // Each pass places at least one, or nothing more can be: no recursion, and
    // no more passes than there are files.
    while order.len() < files.len() {
        let before = order.len();
        for (n, &(_, needed)) in files.iter().enumerate() {
            if done[n] {
                continue;
            }
            let mut ready = true;
            for &name in needed {
                let at = find(name).ok_or((n, Refusal::Needs(name)))?;
                ready &= done[at];
            }
            if ready {
                done[n] = true;
                order.push(n);
            }
        }
        if order.len() == before {
            // Something not placed needs something not placed.
            let stuck = files.iter().enumerate().filter(|&(n, _)| !done[n]);
            let found = stuck
                .flat_map(|(n, &(_, needed))| needed.iter().map(move |&name| (n, name)))
                .find(|&(_, name)| find(name).is_some_and(|at| !done[at]));
            let (n, name) = found.unwrap_or((0, b""));
            return Err((n, Refusal::Circle(name)));
        }
    }
    Ok(order)
}
