//! The start block (`docs/design-posix.md` 4.2): one read-only object a parent
//! maps into the program it starts, whose address is the program's argument.
//! It holds the arguments, the environment, the named handles and the address
//! of the page the exit code goes to.
//!
//! The environment is data: no variable grants anything, and a handle named
//! here is only a name for what the program was given in its capability table.
//!
//! A later version may add the libraries mapped for a program and their
//! addresses (`docs/design-posix.md` 12.1): the word that is zero now is for
//! their count. This parser takes version 1 alone, with that word zero.
//!
//! [`parse`] checks everything before it gives any of it out: nothing here
//! panics on any bytes.
//!
//! Layout, little-endian: a [`HEADER`] (magic, version, total length, the
//! counts of arguments, variables and handles, zero, the status page's
//! address), then one [`STRING`] entry (offset, length) for each argument and
//! each variable, one [`HANDLE`] entry (name offset, name length, kind,
//! rights, slot) for each handle, then the strings, each with a NUL after it
//! that its length does not count.
#![no_std]
#![forbid(unsafe_code)]

/// `NACRSTRT`.
pub const MAGIC: u64 = u64::from_le_bytes(*b"NACRSTRT");
pub const VERSION: u32 = 1;
/// The most bytes a block has.
pub const MOST: usize = 64 << 10;
/// The most arguments, variables or handles, each.
pub const COUNT: usize = 256;
const PAGE: u64 = 4096;
const HEADER: usize = 40;
const STRING: usize = 8;
const HANDLE: usize = 24;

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
    if argv.len() > COUNT || envp.len() > COUNT || handles.len() > COUNT {
        return Err(Error::Count);
    }
    if status == 0 || !status.is_multiple_of(PAGE) {
        return Err(Error::Status);
    }
    let entries = HEADER + (argv.len() + envp.len()) * STRING + handles.len() * HANDLE;
    let mut at = entries;
    let strings = argv.iter().chain(envp).copied().chain(handles.iter().map(|h| h.name.as_bytes()));
    for string in strings.clone() {
        if string.contains(&0) {
            return Err(Error::Text);
        }
        at = at.checked_add(string.len()).and_then(|a| a.checked_add(1)).ok_or(Error::Length)?;
    }
    let total = at;
    if total > MOST || total > out.len() {
        return Err(Error::Length);
    }
    let out = &mut out[..total];
    out.fill(0);
    put(out, 0, &MAGIC.to_le_bytes());
    put(out, 8, &VERSION.to_le_bytes());
    put(out, 12, &(total as u32).to_le_bytes());
    put(out, 16, &(argv.len() as u32).to_le_bytes());
    put(out, 20, &(envp.len() as u32).to_le_bytes());
    put(out, 24, &(handles.len() as u32).to_le_bytes());
    put(out, 32, &status.to_le_bytes());
    let mut text = entries;
    let mut entry = HEADER;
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
    if word32(header, 8).ok_or(Error::Length)? != VERSION {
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
    status: u64,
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
    if word32(bytes, 28) != Some(0) {
        return Err(Error::Version);
    }
    let status = word64(bytes, 32).ok_or(Error::Length)?;
    if status == 0 || !status.is_multiple_of(PAGE) {
        return Err(Error::Status);
    }
    let entries = HEADER + (argc + envc) * STRING + handles * HANDLE;
    if entries > total {
        return Err(Error::Length);
    }
    let start = Start { bytes, argc, envc, handles, status };
    for i in 0..argc + envc {
        start.check(HEADER + i * STRING, entries)?;
    }
    for i in 0..handles {
        let name = start.check(start.handle_at(i), entries)?;
        core::str::from_utf8(name).map_err(|_| Error::Text)?;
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

    fn handle_at(&self, i: usize) -> usize {
        HEADER + (self.argc + self.envc) * STRING + i * HANDLE
    }

    /// A string that `parse` has checked.
    fn string(&self, entry: usize) -> &'a [u8] {
        let offset = word32(self.bytes, entry).unwrap_or(0) as usize;
        let length = word32(self.bytes, entry + 4).unwrap_or(0) as usize;
        self.bytes.get(offset..offset + length).unwrap_or(&[])
    }

    pub fn args(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + use<'a> {
        let start = *self;
        (0..self.argc).map(move |i| start.string(HEADER + i * STRING))
    }

    pub fn env(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + use<'a> {
        let start = *self;
        (0..self.envc).map(move |i| start.string(HEADER + (start.argc + i) * STRING))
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
