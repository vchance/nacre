//! The start block (`docs/design-posix.md` 4.2): one read-only object a parent
//! maps into the program it starts, whose address is the program's argument.
//! It holds the arguments, the environment, the named handles and the address
//! of the page the exit code goes to.
//!
//! The environment is data: no variable grants anything, and a handle named
//! here is only a name for what the program was given in its capability table.
//!
//! **Version 2** adds the libraries mapped for the program
//! (`docs/design-shared-libraries.md` 6 and 7): the names each has for
//! `dlsym`, and the functions to run before `main`. A block with no library is
//! written as version 1, which is what it was.
//!
//! **Version 3** is written for a program that has an output (`kind::OUTPUT`, `run --output`) and for none other: the layout of version 2
//! with the count of libraries allowed to be 0, and one handle of the kind [`kind::OUTPUT`]. Every other block is written as it was, so a
//! program that is given no output gets the same bytes as before. A program built for version 1 and 2 refuses a block of version 3 with
//! its own [`Error::Version`], which is what says to it (and to its person) that it was given what it does not know.
//!
//! [`parse`] checks everything before it gives any of it out: nothing here
//! panics on any bytes.
//!
//! Layout, little-endian: a [`HEADER`] (magic, version, total length, the
//! counts of arguments, variables and handles, zero, the status page's
//! address), then one [`STRING`] entry (offset, length) for each argument and
//! each variable, one [`HANDLE`] entry (name offset, name length, kind,
//! rights, slot) for each handle, then the strings, each with a NUL after it
//! that its length does not count. In version 2 the zero is the count of
//! libraries, and after the header come the counts of exports and of start
//! functions, four bytes each; after the handles, a [`LIBRARY`] (name offset,
//! name length, its first export, how many) for each library, an [`EXPORT`]
//! (name offset, name length, address) for each export and a word for each
//! start function.
#![no_std]
#![forbid(unsafe_code)]

pub mod wasm;

mod translation_most;
pub use translation_most::TRANSLATION_MOST;

// The runner takes what is translated.
const _: () = assert!(TRANSLATION_MOST <= COMPONENT_MOST);

/// `NACRSTRT`.
pub const MAGIC: u64 = u64::from_le_bytes(*b"NACRSTRT");
pub const VERSION: u32 = 1;
/// A block with libraries.
pub const WITH_LIBRARIES: u32 = 2;
/// A block with an output (and maybe libraries).
pub const WITH_OUTPUT: u32 = 3;
/// The most of a compiled WebAssembly component that the runner maps and the shell hands over: 8 MiB, as much as the shell reads of any program
/// (`storage::PROGRAM_MOST`). One number for the shell's check, its words, and the runner's range (`wasm/runner/src/run.rs`, `AT`).
pub const COMPONENT_MOST: usize = 8 << 20;
/// The most bytes a program may write to its output (`--output`): 4 MiB, half of what the runner takes of a compiled component. The
/// object the shell makes for a translation it starts itself may be larger: [`TRANSLATION_MOST`].
pub const OUTPUT_MOST: usize = 4 << 20;
/// What the object of an output has before the bytes: the capacity, at first, and then the length (see [`kind::OUTPUT`]).
pub const OUTPUT_HEADER: usize = 8;
/// The most bytes a block has.
pub const MOST: usize = 64 << 10;
/// The most arguments, variables, handles or libraries, each.
pub const COUNT: usize = 256;
/// The most exports of all libraries together, and the most start functions:
/// more than a block of [`MOST`] bytes holds.
pub const MANY: usize = MOST / EXPORT;
const PAGE: u64 = 4096;
const HEADER: usize = 40;
const STRING: usize = 8;
const HANDLE: usize = 24;
/// What version 2 has after the header.
const COUNTS: usize = 8;
const LIBRARY: usize = 16;
const EXPORT: usize = 16;
const START: usize = 8;

/// What a handle names.
pub mod kind {
    /// An endpoint of the console's protocol.
    pub const CONSOLE: u32 = 1;
    /// The budget that pays for what the program allocates.
    pub const BUDGET: u32 = 2;
    /// A file handed over to be read: a memory object holding its length, as
    /// eight little-endian bytes, and then its bytes. The handle's name is
    /// the path it was handed over under.
    pub const FILE: u32 = 3;
    /// A folder or a file of the file service, which the program opens below
    /// the handle's name, a path from the top. The slot is the capability of
    /// a derived grant (`docs/filesystem-service.md` 3.1), the same for all of
    /// them: the n-th handle of this kind of one slot is the handle `n` of a
    /// session opened through it. The rights are the file service's.
    pub const PATH: u32 = 4;
    /// As [`PATH`], handed over to be written too. What may be done with it is
    /// the grant's to say; this only tells the program what to expect.
    pub const PATH_WRITE: u32 = 5;
    /// A folder of a stick, the name its path: the slot holds the badged
    /// capability of the stick's reader, the same for all of them, and the
    /// n-th handle of this kind is the folder `n` of the grant
    /// (`docs/design-posix.md` 8.2). Read only.
    pub const STICK_PATH: u32 = 6;
    /// A page of memory, to be written, in which the C library notes the
    /// files it holds open under a hidden name (`docs/design-posix.md` 8.1),
    /// for the shell to remove if the program does not. Given with `--write`.
    pub const NOTES: u32 = 7;
    /// The one output of the program (`run --output FILE`), named `output`: a memory object of the shell's, mapped with read and
    /// write, that is [`OUTPUT_HEADER`](super::OUTPUT_HEADER) + [`OUTPUT_MOST`](super::OUTPUT_MOST) bytes long. Its first 8 bytes,
    /// little-endian, are at first the **size of the whole object**, header included, which the shell sets
    /// ([`OUTPUT_HEADER`](super::OUTPUT_HEADER) + [`OUTPUT_MOST`](super::OUTPUT_MOST)); so the room for the program's bytes is that
    /// size minus 8 (4 MiB). The bytes the program writes begin at offset 8; and the program puts the **length** it wrote in the first
    /// 8 bytes, over the size, **last**, when it is all there and before it ends with exit code 0. A length of 0 is an empty file. The
    /// shell never reads the size back from the object (it keeps its own) and reads the length once; a length above the room (and
    /// the untouched word is always above it, by 8) or a program that ends otherwise than with code 0 (a crash, `end`, another code)
    /// leaves no file, and the shell says which. A block of version 3 is written for it and for nothing else.
    pub const OUTPUT: u32 = 8;
    /// The generator of random numbers, read only (`abi::call::ENTROPY_READ`; the rights are `READ` and never `WRITE` or `CONTROL`): every
    /// program the shell starts for a person is given it, named `entropy`, at the slot the handle says (the owner's decision of
    /// 2027-01-01: every program gets real random numbers, without asking each time). A program finds it by kind, so no slot is reserved
    /// for it; one that never looks is not changed, and a program built before this kind ignores a handle of a kind it does not know. It is
    /// not there if the shell has no generator; a program that asks for bytes of a generator that is not seeded gets an error, never weak
    /// ones. The block is of the version it was (a handle is a handle).
    pub const ENTROPY: u32 = 9;
    /// The screen program's endpoint, badged as the program's window (`run --window`, or a policy's `window = true`;
    /// docs/design-ui.md 2.3): named `window`.
    pub const WINDOW: u32 = 10;
    /// The console's endpoint, badged as the same window: it takes the page of the window's events and nothing else. Named
    /// `events`.
    pub const EVENTS: u32 = 11;
    // The one input of the program (`run --input FILE`) is a [`FILE`] named `input`. The shell refuses a `--read` or a `--write` handed
    // over under the name `input` (or `output`) beside it, and a program finds either by name AND kind (`Start::handle_of`).
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle<'a> {
    pub name: &'a str,
    /// [`kind`].
    pub kind: u32,
    /// Where it is in the program's capability table.
    pub slot: u64,
    /// `abi::rights`, as the parent gave them.
    pub rights: u32,
}

/// A library mapped for the program, as the parent writes it.
#[derive(Clone, Copy, Debug)]
pub struct Library<'a> {
    /// What `dlopen` finds it by.
    pub name: &'a [u8],
    /// Each name it has and its address.
    pub exports: &'a [(&'a [u8], u64)],
}

/// The libraries of a program.
#[derive(Clone, Copy, Debug, Default)]
pub struct Libraries<'a> {
    pub mapped: &'a [Library<'a>],
    /// The functions to run before `main`, in this order.
    pub starts: &'a [u64],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than what it says it holds, or says it is longer than [`MOST`].
    Length,
    Magic,
    Version,
    /// More of something than [`COUNT`].
    Count,
    /// An offset or a length that points outside the strings.
    Offset,
    /// A string with a NUL in it or none after it, or a handle's name that is
    /// not UTF-8.
    Text,
    /// The status page's address is not a page's, or is 0.
    Status,
}

/// Writes the block for these into `out` and returns its length.
pub fn write(
    out: &mut [u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
    handles: &[Handle<'_>],
    status: u64,
) -> Result<usize, Error> {
    write_with(out, argv, envp, handles, status, &Libraries::default())
}

/// The length of the block [`write_with`] would write for these, at most
/// [`MOST`].
pub fn size(
    argv: &[&[u8]],
    envp: &[&[u8]],
    handles: &[Handle<'_>],
    libraries: &Libraries<'_>,
) -> Result<usize, Error> {
    let Libraries { mapped, starts } = *libraries;
    let exports = mapped.iter().try_fold(0usize, |sum, l| sum.checked_add(l.exports.len())).ok_or(Error::Count)?;
    if handles.iter().filter(|h| h.kind == kind::OUTPUT).count() > 1 {
        return Err(Error::Count);
    }
    let output = handles.iter().any(|h| h.kind == kind::OUTPUT);
    let header = if mapped.is_empty() && !output { HEADER } else { HEADER + COUNTS };
    if argv.len() > COUNT || envp.len() > COUNT || handles.len() > COUNT || mapped.len() > COUNT {
        return Err(Error::Count);
    }
    // Start functions are a library's.
    if exports > MANY || starts.len() > if mapped.is_empty() { 0 } else { MANY } {
        return Err(Error::Count);
    }
    let mut total = header
        + (argv.len() + envp.len()) * STRING
        + handles.len() * HANDLE
        + mapped.len() * LIBRARY
        + exports * EXPORT
        + starts.len() * START;
    let strings = argv
        .iter()
        .chain(envp)
        .copied()
        .chain(handles.iter().map(|h| h.name.as_bytes()))
        .chain(mapped.iter().map(|l| l.name))
        .chain(mapped.iter().flat_map(|l| l.exports.iter().map(|e| e.0)));
    for string in strings {
        if string.contains(&0) {
            return Err(Error::Text);
        }
        total = total.checked_add(string.len()).and_then(|a| a.checked_add(1)).ok_or(Error::Length)?;
    }
    if total > MOST { Err(Error::Length) } else { Ok(total) }
}

/// [`write`], for a program that has `libraries` mapped.
pub fn write_with(
    out: &mut [u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
    handles: &[Handle<'_>],
    status: u64,
    libraries: &Libraries<'_>,
) -> Result<usize, Error> {
    let Libraries { mapped, starts } = *libraries;
    let with = !mapped.is_empty();
    let output = handles.iter().any(|h| h.kind == kind::OUTPUT);
    // Version 2's layout, with its counts, for either; version 3 is for the output.
    let wide = with || output;
    if status == 0 || !status.is_multiple_of(PAGE) {
        return Err(Error::Status);
    }
    let header = if wide { HEADER + COUNTS } else { HEADER };
    let total = size(argv, envp, handles, libraries)?;
    let exports: usize = mapped.iter().map(|l| l.exports.len()).sum();
    if total > out.len() {
        return Err(Error::Length);
    }
    let entries = total
        - argv
            .iter()
            .chain(envp)
            .copied()
            .chain(handles.iter().map(|h| h.name.as_bytes()))
            .chain(mapped.iter().map(|l| l.name))
            .chain(mapped.iter().flat_map(|l| l.exports.iter().map(|e| e.0)))
            .map(|s| s.len() + 1)
            .sum::<usize>();
    let out = &mut out[..total];
    out.fill(0);
    put(out, 0, &MAGIC.to_le_bytes());
    put(out, 8, &if output { WITH_OUTPUT } else if with { WITH_LIBRARIES } else { VERSION }.to_le_bytes());
    put(out, 12, &(total as u32).to_le_bytes());
    put(out, 16, &(argv.len() as u32).to_le_bytes());
    put(out, 20, &(envp.len() as u32).to_le_bytes());
    put(out, 24, &(handles.len() as u32).to_le_bytes());
    put(out, 32, &status.to_le_bytes());
    if wide {
        put(out, 28, &(mapped.len() as u32).to_le_bytes());
        put(out, HEADER, &(exports as u32).to_le_bytes());
        put(out, HEADER + 4, &(starts.len() as u32).to_le_bytes());
    }
    let mut text = entries;
    let mut entry = header;
    for string in argv.iter().chain(envp) {
        put(out, entry, &(text as u32).to_le_bytes());
        put(out, entry + 4, &(string.len() as u32).to_le_bytes());
        put(out, text, string);
        text += string.len() + 1;
        entry += STRING;
    }
    for handle in handles {
        put(out, entry, &(text as u32).to_le_bytes());
        put(out, entry + 4, &(handle.name.len() as u32).to_le_bytes());
        put(out, entry + 8, &handle.kind.to_le_bytes());
        put(out, entry + 12, &handle.rights.to_le_bytes());
        put(out, entry + 16, &handle.slot.to_le_bytes());
        put(out, text, handle.name.as_bytes());
        text += handle.name.len() + 1;
        entry += HANDLE;
    }
    let mut first = 0;
    for library in mapped {
        put(out, entry, &(text as u32).to_le_bytes());
        put(out, entry + 4, &(library.name.len() as u32).to_le_bytes());
        put(out, entry + 8, &(first as u32).to_le_bytes());
        put(out, entry + 12, &(library.exports.len() as u32).to_le_bytes());
        put(out, text, library.name);
        text += library.name.len() + 1;
        entry += LIBRARY;
        first += library.exports.len();
    }
    for &(name, address) in mapped.iter().flat_map(|l| l.exports) {
        put(out, entry, &(text as u32).to_le_bytes());
        put(out, entry + 4, &(name.len() as u32).to_le_bytes());
        put(out, entry + 8, &address.to_le_bytes());
        put(out, text, name);
        text += name.len() + 1;
        entry += EXPORT;
    }
    for &at in starts {
        put(out, entry, &at.to_le_bytes());
        entry += START;
    }
    Ok(total)
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
    out[at..at + bytes.len()].copy_from_slice(bytes);
}

fn word32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn word64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// The length the block whose first bytes these are says it has, to know how
/// much to read before [`parse`]. At most [`MOST`].
pub fn length(header: &[u8]) -> Result<usize, Error> {
    if word64(header, 0).ok_or(Error::Length)? != MAGIC {
        return Err(Error::Magic);
    }
    if !matches!(word32(header, 8).ok_or(Error::Length)?, VERSION | WITH_LIBRARIES | WITH_OUTPUT) {
        return Err(Error::Version);
    }
    let total = word32(header, 12).ok_or(Error::Length)? as usize;
    if !(HEADER..=MOST).contains(&total) {
        return Err(Error::Length);
    }
    Ok(total)
}

/// A block that has been checked.
#[derive(Clone, Copy, Debug)]
pub struct Start<'a> {
    bytes: &'a [u8],
    argc: usize,
    envc: usize,
    handles: usize,
    libraries: usize,
    exports: usize,
    starts: usize,
    status: u64,
    /// The layout of version 2 and 3: the counts of exports and of start functions after the header.
    wide: bool,
}

/// Checks the block at the start of `bytes`.
pub fn parse(bytes: &[u8]) -> Result<Start<'_>, Error> {
    let total = length(bytes)?;
    let bytes = bytes.get(..total).ok_or(Error::Length)?;
    let count = |at| -> Result<usize, Error> {
        let count = word32(bytes, at).ok_or(Error::Length)? as usize;
        if count > COUNT { Err(Error::Count) } else { Ok(count) }
    };
    let (argc, envc, handles) = (count(16)?, count(20)?, count(24)?);
    let many = |at| -> Result<usize, Error> {
        let many = word32(bytes, at).ok_or(Error::Length)? as usize;
        if many > MANY { Err(Error::Count) } else { Ok(many) }
    };
    let version = word32(bytes, 8);
    let (libraries, exports, starts) = if version == Some(VERSION) {
        if word32(bytes, 28) != Some(0) {
            return Err(Error::Version);
        }
        (0, 0, 0)
    } else {
        let libraries = count(28)?;
        // Version 2 is written for libraries alone; version 3 for an output, with or without libraries.
        if libraries == 0 && version == Some(WITH_LIBRARIES) {
            return Err(Error::Count);
        }
        (libraries, many(HEADER)?, many(HEADER + 4)?)
    };
    let status = word64(bytes, 32).ok_or(Error::Length)?;
    if status == 0 || !status.is_multiple_of(PAGE) {
        return Err(Error::Status);
    }
    let start = Start { bytes, argc, envc, handles, libraries, exports, starts, status, wide: version != Some(VERSION) };
    let entries = start.start_at(starts);
    if entries > total {
        return Err(Error::Length);
    }
    for i in 0..argc + envc {
        start.check(start.strings_at() + i * STRING, entries)?;
    }
    for i in 0..handles {
        let name = start.check(start.handle_at(i), entries)?;
        core::str::from_utf8(name).map_err(|_| Error::Text)?;
    }
    // Version 3 has its one output and no other version has: a block that says otherwise was not written by this crate.
    let outputs = start.handles().filter(|h| h.kind == kind::OUTPUT).count();
    if outputs != usize::from(version == Some(WITH_OUTPUT)) {
        return Err(Error::Version);
    }
    // Exports belong to libraries, and a start function is one a library has: a block with none has neither.
    if libraries == 0 && (exports != 0 || starts != 0) {
        return Err(Error::Count);
    }
    for i in 0..libraries {
        let at = start.library_at(i);
        start.check(at, entries)?;
        let first = word32(bytes, at + 8).ok_or(Error::Offset)? as usize;
        let count = word32(bytes, at + 12).ok_or(Error::Offset)? as usize;
        if first.checked_add(count).is_none_or(|end| end > exports) {
            return Err(Error::Count);
        }
    }
    for i in 0..exports {
        start.check(start.export_at(i), entries)?;
    }
    Ok(start)
}

impl<'a> Start<'a> {
    fn check(&self, entry: usize, entries: usize) -> Result<&'a [u8], Error> {
        let offset = word32(self.bytes, entry).ok_or(Error::Offset)? as usize;
        let length = word32(self.bytes, entry + 4).ok_or(Error::Offset)? as usize;
        let end = offset.checked_add(length).ok_or(Error::Offset)?;
        // The NUL after it is inside too.
        if offset < entries || end >= self.bytes.len() {
            return Err(Error::Offset);
        }
        let string = &self.bytes[offset..end];
        if string.contains(&0) || self.bytes[end] != 0 {
            return Err(Error::Text);
        }
        Ok(string)
    }

    fn strings_at(&self) -> usize {
        if self.wide { HEADER + COUNTS } else { HEADER }
    }

    fn handle_at(&self, i: usize) -> usize {
        self.strings_at() + (self.argc + self.envc) * STRING + i * HANDLE
    }

    fn library_at(&self, i: usize) -> usize {
        self.handle_at(self.handles) + i * LIBRARY
    }

    fn export_at(&self, i: usize) -> usize {
        self.library_at(self.libraries) + i * EXPORT
    }

    fn start_at(&self, i: usize) -> usize {
        self.export_at(self.exports) + i * START
    }

    /// A string that `parse` has checked.
    fn string(&self, entry: usize) -> &'a [u8] {
        let offset = word32(self.bytes, entry).unwrap_or(0) as usize;
        let length = word32(self.bytes, entry + 4).unwrap_or(0) as usize;
        self.bytes.get(offset..offset + length).unwrap_or(&[])
    }

    pub fn args(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + use<'a> {
        let start = *self;
        (0..self.argc).map(move |i| start.string(start.strings_at() + i * STRING))
    }

    pub fn env(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + use<'a> {
        let start = *self;
        (0..self.envc).map(move |i| start.string(start.strings_at() + (start.argc + i) * STRING))
    }

    pub fn handles(&self) -> impl ExactSizeIterator<Item = Handle<'a>> + use<'a> {
        let start = *self;
        (0..self.handles).map(move |i| {
            let at = start.handle_at(i);
            Handle {
                name: core::str::from_utf8(start.string(at)).unwrap_or(""),
                kind: word32(start.bytes, at + 8).unwrap_or(0),
                rights: word32(start.bytes, at + 12).unwrap_or(0),
                slot: word64(start.bytes, at + 16).unwrap_or(u64::MAX),
            }
        })
    }

    /// The handle of that name.
    pub fn handle(&self, name: &str) -> Option<Handle<'a>> {
        self.handles().find(|h| h.name == name)
    }

    /// The handle of that name AND kind: how a program finds its `output` or its `input`, so that a path of the same name in front of it
    /// (a `--read` or a `--write` is named as it was typed) is not taken for it.
    pub fn handle_of(&self, name: &str, kind: u32) -> Option<Handle<'a>> {
        self.handles().find(|h| h.name == name && h.kind == kind)
    }

    /// The names of the libraries, in their order.
    pub fn libraries(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + use<'a> {
        let start = *self;
        (0..self.libraries).map(move |i| start.string(start.library_at(i)))
    }

    /// The names library `library` has and their addresses. None if there is
    /// no such library.
    pub fn exports(&self, library: usize) -> impl Iterator<Item = (&'a [u8], u64)> + use<'a> {
        let start = *self;
        let (first, count) = if library < self.libraries {
            let at = start.library_at(library);
            (word32(start.bytes, at + 8).unwrap_or(0) as usize, word32(start.bytes, at + 12).unwrap_or(0) as usize)
        } else {
            (0, 0)
        };
        (first..first + count).map(move |i| {
            let at = start.export_at(i);
            (start.string(at), word64(start.bytes, at + 8).unwrap_or(0))
        })
    }

    /// The functions to run before `main`.
    pub fn starts(&self) -> impl ExactSizeIterator<Item = u64> + use<'a> {
        let start = *self;
        (0..self.starts).map(move |i| word64(start.bytes, start.start_at(i)).unwrap_or(0))
    }

    /// Where the exit code goes: the start of a page.
    pub fn status_address(&self) -> u64 {
        self.status
    }
}

/// What the program puts in the first word of the status page to say its exit
/// code. The parent's page starts as zeros: nothing said.
pub const fn said(code: u32) -> u64 {
    1 << 32 | code as u64
}

/// The exit code a status word says, if it says one.
pub const fn code(word: u64) -> Option<u32> {
    if word >> 32 == 1 { Some(word as u32) } else { None }
}
