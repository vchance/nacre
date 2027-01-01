//! `wasi_snapshot_preview1` (WASI 0.1) for a core module: what each of its 46 functions does, over exactly what the run was given
//! (docs/design-wasm-programs.md, stage W2). Nothing here knows Wasmtime: the functions take the guest's memory as bytes and the
//! guest's numbers, and give an errno, so that a hostile guest is tested on the host (`start/tests/wasm_wasi1.rs`, which includes this
//! file). [`crate::wasi1_link`] is the thin layer that defines them for an instance.
//!
//! **What holds, whatever the guest does:**
//! - Every pointer, length and iovec is checked against the memory before it is used: a wrong one is `fault` (or `inval` for a count),
//!   never a fault of the runner. Each call moves at most [`IOV_MOST`] iovecs and [`crate::volume::STEP`] bytes to the file service at
//!   a time.
//! - A path is parsed by [`crate::path`] and goes down from its folder: `..` and a leading `/` are `notcapable`, `.nacre` is not there.
//!   The descriptors, and every rule about folders given for reading, are [`crate::tree`]'s, the same as for 0.3.
//! - Rights bits only narrow: a descriptor has what its folder and its open allow, and `fd_fdstat_set_rights` can take bits away and
//!   never add any. What a guest asks for in `path_open` widens nothing (the folder decides), except that asking to write in a folder
//!   given for reading is `rofs`, and truncating needs the right to set the size.
//! - Not given, and said plainly: the time of day (`notsup`, and one line to the person at the first ask), the CPU clocks, sockets,
//!   links, and the setting of times. Times in a `filestat` are 0: not known.
//! - Nothing is pretended: standard input is taken as always ready by `poll_oneoff` (its read then waits), and the directory listing
//!   has no `.` and `..`.
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::path::{HIDDEN, NAME_MOST, PATH_MOST, Refused, parse};
use crate::tree::{Desc, MOST_FOLDERS, Tree, Want};
use crate::volume::{Errno, Root, STEP, Stat, Volume};

/// The most iovecs of one call, and subscriptions of one `poll_oneoff`.
pub const IOV_MOST: u32 = 1024;
pub const SUBSCRIPTIONS_MOST: u32 = 128;

/// What `result` of a call is: 0, or an errno of the list below.
pub type R = Result<(), u16>;

/// The errno values of `wasi_snapshot_preview1` that are used.
pub mod e {
    pub const BADF: u16 = 8;
    pub const BUSY: u16 = 10;
    pub const EXIST: u16 = 20;
    pub const FAULT: u16 = 21;
    pub const FBIG: u16 = 22;
    pub const ILSEQ: u16 = 25;
    pub const INVAL: u16 = 28;
    pub const IO: u16 = 29;
    pub const ISDIR: u16 = 31;
    pub const MFILE: u16 = 33;
    pub const NAMETOOLONG: u16 = 37;
    pub const NOENT: u16 = 44;
    pub const NOSPC: u16 = 51;
    pub const NOSYS: u16 = 52;
    pub const NOTDIR: u16 = 54;
    pub const NOTEMPTY: u16 = 55;
    pub const NOTSOCK: u16 = 57;
    pub const NOTSUP: u16 = 58;
    pub const OVERFLOW: u16 = 61;
    pub const PERM: u16 = 63;
    pub const ROFS: u16 = 69;
    pub const SPIPE: u16 = 70;
    pub const NOTCAPABLE: u16 = 76;
    pub const ACCES: u16 = 2;
}

/// Rights bits.
pub mod rights {
    pub const FD_DATASYNC: u64 = 1 << 0;
    pub const FD_READ: u64 = 1 << 1;
    pub const FD_SEEK: u64 = 1 << 2;
    pub const FD_FDSTAT_SET_FLAGS: u64 = 1 << 3;
    pub const FD_SYNC: u64 = 1 << 4;
    pub const FD_TELL: u64 = 1 << 5;
    pub const FD_WRITE: u64 = 1 << 6;
    pub const FD_ADVISE: u64 = 1 << 7;
    pub const FD_ALLOCATE: u64 = 1 << 8;
    pub const PATH_CREATE_DIRECTORY: u64 = 1 << 9;
    pub const PATH_CREATE_FILE: u64 = 1 << 10;
    pub const PATH_OPEN: u64 = 1 << 13;
    pub const FD_READDIR: u64 = 1 << 14;
    pub const PATH_RENAME_SOURCE: u64 = 1 << 16;
    pub const PATH_RENAME_TARGET: u64 = 1 << 17;
    pub const PATH_FILESTAT_GET: u64 = 1 << 18;
    pub const PATH_FILESTAT_SET_SIZE: u64 = 1 << 19;
    pub const FD_FILESTAT_GET: u64 = 1 << 21;
    pub const FD_FILESTAT_SET_SIZE: u64 = 1 << 22;
    pub const PATH_REMOVE_DIRECTORY: u64 = 1 << 25;
    pub const PATH_UNLINK_FILE: u64 = 1 << 26;
    pub const POLL_FD_READWRITE: u64 = 1 << 27;
}
use rights as r;

/// What a file of a folder has, at the most: reading and what writing need only if it was opened for them and the folder is not read-only.
fn file_rights(read: bool, write: bool, read_only: bool) -> u64 {
    let mut b = r::FD_DATASYNC | r::FD_SEEK | r::FD_FDSTAT_SET_FLAGS | r::FD_SYNC | r::FD_TELL | r::FD_ADVISE | r::FD_FILESTAT_GET | r::POLL_FD_READWRITE;
    if read {
        b |= r::FD_READ;
    }
    if write && !read_only {
        b |= r::FD_WRITE | r::FD_ALLOCATE | r::FD_FILESTAT_SET_SIZE;
    }
    b
}

fn dir_rights(read_only: bool) -> u64 {
    let mut b = r::PATH_OPEN | r::FD_READDIR | r::PATH_FILESTAT_GET | r::FD_FILESTAT_GET | r::FD_ADVISE | r::FD_SYNC | r::FD_DATASYNC;
    if !read_only {
        b |= r::PATH_FILESTAT_SET_SIZE | r::PATH_CREATE_DIRECTORY | r::PATH_CREATE_FILE | r::PATH_RENAME_SOURCE | r::PATH_RENAME_TARGET | r::PATH_REMOVE_DIRECTORY | r::PATH_UNLINK_FILE;
    }
    b
}

/// What a folder's descriptor lets the descriptors below it have.
fn dir_inheriting(read_only: bool) -> u64 {
    dir_rights(read_only) | file_rights(true, true, read_only)
}

/// What the program gives the module: the console, the arguments, the clock and the numbers that are not for secrets.
pub struct Io {
    /// The name the program says things under, for the lines it says to the person.
    pub name: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub out: fn(&[u8]) -> bool,
    pub err: fn(&[u8]) -> bool,
    /// Fills the start of the buffer and says how many bytes; `Some(0)` is the end of the input and `None` a failure. May wait.
    pub input: fn(&mut [u8]) -> Option<usize>,
    /// The monotonic clock, in nanoseconds.
    pub now: fn() -> u64,
    /// Fills the whole buffer from Nacre's real generator and says `true`, or says `false` (the buffer may then hold anything and is not
    /// used): there is no weaker source to fall back on, and it must never give numbers that can be guessed.
    pub random: fn(&mut [u8]) -> bool,
    /// One line for the person, on its own line (the console's line is cleaned first).
    pub notice: fn(&str),
}

/// The guest's linear memory.
pub struct Mem<'a>(pub &'a mut [u8]);

impl Mem<'_> {
    fn range(&self, ptr: u32, len: u32) -> Result<core::ops::Range<usize>, u16> {
        let start = ptr as usize;
        let end = start.checked_add(len as usize).ok_or(e::FAULT)?;
        if end > self.0.len() {
            return Err(e::FAULT);
        }
        Ok(start..end)
    }

    pub fn get(&self, ptr: u32, len: u32) -> Result<&[u8], u16> {
        let range = self.range(ptr, len)?;
        Ok(&self.0[range])
    }

    pub fn get_mut(&mut self, ptr: u32, len: u32) -> Result<&mut [u8], u16> {
        let range = self.range(ptr, len)?;
        Ok(&mut self.0[range])
    }

    fn put(&mut self, ptr: u32, bytes: &[u8]) -> R {
        let len = u32::try_from(bytes.len()).map_err(|_| e::FAULT)?;
        self.get_mut(ptr, len)?.copy_from_slice(bytes);
        Ok(())
    }

    pub fn u32_at(&self, ptr: u32) -> Result<u32, u16> {
        Ok(u32::from_le_bytes(self.get(ptr, 4)?.try_into().map_err(|_| e::FAULT)?))
    }

    fn u64_at(&self, ptr: u32) -> Result<u64, u16> {
        Ok(u64::from_le_bytes(self.get(ptr, 8)?.try_into().map_err(|_| e::FAULT)?))
    }

    fn put_u32(&mut self, ptr: u32, v: u32) -> R {
        self.put(ptr, &v.to_le_bytes())
    }

    fn put_u64(&mut self, ptr: u32, v: u64) -> R {
        self.put(ptr, &v.to_le_bytes())
    }

    /// The `i`th iovec of an array of `count` at `ptr`: (address, length). The array is checked as a whole first.
    fn iovec(&self, ptr: u32, count: u32, i: u32) -> Result<(u32, u32), u16> {
        let at = ptr.checked_add(i.checked_mul(8).ok_or(e::FAULT)?).ok_or(e::FAULT)?;
        debug_assert!(i < count);
        Ok((self.u32_at(at)?, self.u32_at(at + 4)?))
    }

    /// Checks an array of iovecs: not too many, and all of it in the memory.
    fn iovecs(&self, ptr: u32, count: u32) -> R {
        if count > IOV_MOST {
            return Err(e::INVAL);
        }
        self.get(ptr, count * 8)?;
        // Every buffer is checked before any byte moves, so that a bad one at the end is not found after the first was written or read.
        for i in 0..count {
            let (at, len) = self.iovec(ptr, count, i)?;
            self.get(at, len)?;
        }
        Ok(())
    }

    /// A path of the guest, as text.
    fn path(&self, ptr: u32, len: u32) -> Result<String, u16> {
        if len as usize > PATH_MOST {
            return Err(e::NAMETOOLONG);
        }
        let text = core::str::from_utf8(self.get(ptr, len)?).map_err(|_| e::ILSEQ)?;
        // The walls of the path are looked at here so that the guest gets the errno of its own interface.
        match parse(text) {
            Ok(_) => Ok(String::from(text)),
            Err(Refused::Leaves) => Err(e::NOTCAPABLE),
            Err(Refused::Empty | Refused::Hidden) => Err(e::NOENT),
            Err(Refused::Odd) => Err(e::INVAL),
            Err(Refused::TooLong) => Err(e::NAMETOOLONG),
        }
    }
}

fn errno(e: Errno) -> u16 {
    match e {
        Errno::Access => e::ACCES,
        Errno::Busy => e::BUSY,
        Errno::Exist => e::EXIST,
        Errno::FileTooLarge => e::FBIG,
        Errno::Invalid => e::INVAL,
        Errno::Io => e::IO,
        Errno::IsDirectory => e::ISDIR,
        Errno::NameTooLong => e::NAMETOOLONG,
        Errno::NoEntry => e::NOENT,
        Errno::InsufficientMemory => e::MFILE,
        Errno::InsufficientSpace => e::NOSPC,
        Errno::NotDirectory => e::NOTDIR,
        Errno::NotEmpty => e::NOTEMPTY,
        Errno::Unsupported => e::NOTSUP,
        Errno::NotPermitted => e::PERM,
        Errno::ReadOnly => e::ROFS,
        Errno::BadDescriptor => e::BADF,
    }
}

/// `Errno` of the tree and the service to the guest's, for `?`.
trait Guest<T> {
    fn guest(self) -> Result<T, u16>;
}

impl<T> Guest<T> for Result<T, Errno> {
    fn guest(self) -> Result<T, u16> {
        self.map_err(errno)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Input,
    Output,
    Error,
    /// A descriptor of the tree.
    Node(u32),
}

#[derive(Default, Clone)]
struct Cursor {
    cookie: u64,
    after: Vec<u8>,
}

struct Fd {
    kind: Kind,
    pos: u64,
    append: bool,
    /// `NONBLOCK` was asked for: it changes nothing, since a file or a folder here never answers `again`; it is only reported back as set.
    nonblock: bool,
    /// What the descriptor may still do, and what the descriptors opened below it may (folders only): only ever taken from.
    base: u64,
    inherit: u64,
    /// The name a folder was given under, while it is the descriptor it was given as.
    preopen: Option<String>,
    cursor: Cursor,
}

impl Fd {
    fn std(kind: Kind) -> Fd {
        let own = r::FD_FILESTAT_GET | r::POLL_FD_READWRITE | r::FD_FDSTAT_SET_FLAGS;
        let base = if kind == Kind::Input { r::FD_READ | own } else { r::FD_WRITE | own };
        Fd { kind, pos: 0, append: false, nonblock: false, base, inherit: 0, preopen: None, cursor: Cursor::default() }
    }

    fn need(&self, bit: u64) -> R {
        if self.base & bit == bit { Ok(()) } else { Err(e::NOTCAPABLE) }
    }

    fn node(&self) -> Result<u32, u16> {
        match self.kind {
            Kind::Node(rep) => Ok(rep),
            _ => Err(e::NOTDIR),
        }
    }
}

/// A sleeping `poll_oneoff`: the subscriptions that are clocks, and where the answer goes.
struct Pending {
    clocks: Vec<(u64, u64)>,
    out: u32,
    nevents: u32,
}

/// What `poll_oneoff` did: its events are written (and how many), or the program is to wait until this time of the monotonic clock and
/// call [`Host::poll_resume`].
#[derive(Debug, PartialEq, Eq)]
pub enum Polled {
    Done(u32),
    Sleep(u64),
}

/// One run's WASI 0.1: the descriptors and what the module has of the console.
pub struct Host {
    io: Io,
    tree: Tree,
    fds: BTreeMap<u32, Fd>,
    pending: Option<Pending>,
    told_time: bool,
    told_random: bool,
}

/// Whether `random_get` gives numbers (see [`Host::random_get`]): the owner's decision of 2027-01-01 is that every program gets real ones.
pub const RANDOM_GIVEN: bool = true;
const MONOTONIC: u32 = 1;
const ABSTIME: u16 = 1;
const APPEND: u32 = 1;
/// `NONBLOCK` has no effect on a file or a folder (POSIX); `DSYNC`, `RSYNC` and `SYNC` are promises about what is on the disk, which are not swallowed.
const NONBLOCK: u32 = 4;

impl Host {
    /// The module's descriptors: 0, 1 and 2 are the console, and the folders of `roots` follow from 3, in order.
    pub fn new(volume: Box<dyn Volume + Send>, roots: Vec<Root>, io: Io) -> Result<Host, String> {
        if roots.len() > MOST_FOLDERS {
            return Err(alloc::format!("more than {MOST_FOLDERS} folders were given"));
        }
        let (mut tree, idents) = Tree::with_roots(volume, &roots)?;
        let mut fds = BTreeMap::new();
        fds.insert(0, Fd::std(Kind::Input));
        fds.insert(1, Fd::std(Kind::Output));
        fds.insert(2, Fd::std(Kind::Error));
        for (n, (root, ident)) in roots.iter().zip(idents).enumerate() {
            tree.retain(root.handle);
            let rep = tree.add(Desc { handle: root.handle, folder: true, read: true, write: root.write, read_only: !root.write, ident, counted: false });
            fds.insert(
                3 + n as u32,
                Fd {
                    kind: Kind::Node(rep),
                    pos: 0,
                    append: false, nonblock: false,
                    base: dir_rights(!root.write),
                    inherit: dir_inheriting(!root.write),
                    preopen: Some(root.name.clone()),
                    cursor: Cursor::default(),
                },
            );
        }
        Ok(Host { io, tree, fds, pending: None, told_time: false, told_random: false })
    }

    fn fd(&self, fd: u32) -> Result<&Fd, u16> {
        self.fds.get(&fd).ok_or(e::BADF)
    }

    fn fd_mut(&mut self, fd: u32) -> Result<&mut Fd, u16> {
        self.fds.get_mut(&fd).ok_or(e::BADF)
    }

    fn lowest_free(&self) -> u32 {
        (3u32..).find(|n| !self.fds.contains_key(n)).unwrap_or(u32::MAX)
    }

    // ---- Arguments, environment, clocks, random ------------------------------------------------------------------------------

    fn sizes(list: &[&str]) -> (u32, u32) {
        (list.len() as u32, list.iter().map(|s| s.len() as u32 + 1).sum())
    }

    fn put_strings(m: &mut Mem, list: &[String], pointers: u32, buf: u32) -> R {
        let total: u32 = list.iter().map(|s| s.len() as u32 + 1).sum();
        m.get(pointers, list.len() as u32 * 4)?;
        m.get(buf, total)?;
        let mut at = buf;
        for (i, s) in list.iter().enumerate() {
            m.put_u32(pointers + i as u32 * 4, at)?;
            m.put(at, s.as_bytes())?;
            m.put(at + s.len() as u32, &[0])?;
            at += s.len() as u32 + 1;
        }
        Ok(())
    }

    pub fn args_sizes_get(&mut self, m: &mut Mem, count: u32, size: u32) -> R {
        let (n, total) = Self::sizes(&self.io.args.iter().map(String::as_str).collect::<Vec<_>>());
        m.get(count, 4)?;
        m.get(size, 4)?;
        m.put_u32(count, n)?;
        m.put_u32(size, total)
    }

    pub fn args_get(&mut self, m: &mut Mem, argv: u32, buf: u32) -> R {
        Self::put_strings(m, &self.io.args, argv, buf)
    }

    fn pairs(&self) -> Vec<String> {
        self.io.env.iter().map(|(k, v)| alloc::format!("{k}={v}")).collect()
    }

    pub fn environ_sizes_get(&mut self, m: &mut Mem, count: u32, size: u32) -> R {
        let list = self.pairs();
        let (n, total) = Self::sizes(&list.iter().map(String::as_str).collect::<Vec<_>>());
        m.get(count, 4)?;
        m.get(size, 4)?;
        m.put_u32(count, n)?;
        m.put_u32(size, total)
    }

    pub fn environ_get(&mut self, m: &mut Mem, env: u32, buf: u32) -> R {
        let list = self.pairs();
        Self::put_strings(m, &list, env, buf)
    }

    fn no_time(&mut self) -> u16 {
        if !self.told_time {
            self.told_time = true;
            let line = alloc::format!("{}: this program asked for the time of day, which no program is given yet", self.io.name);
            (self.io.notice)(&line);
        }
        e::NOTSUP
    }

    /// Only the monotonic clock is given: the time of day is a right no program has yet, and the CPU clocks would be a pretended answer.
    pub fn clock_res_get(&mut self, m: &mut Mem, id: u32, out: u32) -> R {
        m.get(out, 8)?;
        match id {
            MONOTONIC => m.put_u64(out, 1),
            0 => Err(self.no_time()),
            2 | 3 => Err(e::NOTSUP),
            _ => Err(e::INVAL),
        }
    }

    pub fn clock_time_get(&mut self, m: &mut Mem, id: u32, _precision: u64, out: u32) -> R {
        m.get(out, 8)?;
        match id {
            MONOTONIC => m.put_u64(out, (self.io.now)()),
            0 => Err(self.no_time()),
            2 | 3 => Err(e::NOTSUP),
            _ => Err(e::INVAL),
        }
    }

    /// WASI 0.1 promises good random numbers here, and a module cannot tell a predictable answer from a good one: a key made with one would
    /// be guessable. The owner decided (2027-01-01) that every program is given the real generator, and only that: the pointer is checked
    /// first, the request is served whole or not at all (`io`), and if there is no generator or it fails the answer is an error and one
    /// line to the person at the first time, never weaker numbers.
    pub fn random_get(&mut self, m: &mut Mem, buf: u32, len: u32) -> R {
        let bytes = m.get_mut(buf, len)?;
        if RANDOM_GIVEN && (self.io.random)(bytes) {
            return Ok(());
        }
        // Not a byte of what was written may be kept: a module that ignores the error must not read what is there as random.
        bytes.fill(0);
        if !self.told_random {
            self.told_random = true;
            let line = alloc::format!("{}: this program asked for random numbers, and Nacre has no generator ready to give them", self.io.name);
            (self.io.notice)(&line);
        }
        Err(e::IO)
    }

    pub fn sched_yield(&mut self) -> R {
        Ok(())
    }

    // ---- Descriptors ---------------------------------------------------------------------------------------------------------

    pub fn fd_prestat_get(&mut self, m: &mut Mem, fd: u32, out: u32) -> R {
        let name = self.fd(fd)?.preopen.as_ref().ok_or(e::BADF)?;
        let len = u32::try_from(name.len()).map_err(|_| e::OVERFLOW)?;
        m.get(out, 8)?;
        m.put(out, &[0, 0, 0, 0])?;
        m.put_u32(out + 4, len)
    }

    pub fn fd_prestat_dir_name(&mut self, m: &mut Mem, fd: u32, path: u32, len: u32) -> R {
        let name = self.fd(fd)?.preopen.as_ref().ok_or(e::BADF)?;
        if (len as usize) < name.len() {
            return Err(e::NAMETOOLONG);
        }
        m.put(path, name.as_bytes())
    }

    pub fn fd_close(&mut self, fd: u32) -> R {
        let gone = self.fds.remove(&fd).ok_or(e::BADF)?;
        if let Kind::Node(rep) = gone.kind {
            self.tree.drop_desc(rep);
        }
        Ok(())
    }

    /// Moves `from` to `to`, which is closed first: what was open is one descriptor, not counted twice, with the rights it had; a folder
    /// that was a preopen is not one any more.
    pub fn fd_renumber(&mut self, from: u32, to: u32) -> R {
        if !self.fds.contains_key(&from) || !self.fds.contains_key(&to) {
            return Err(e::BADF);
        }
        if from == to {
            return Ok(());
        }
        let mut moved = self.fds.remove(&from).ok_or(e::BADF)?;
        self.fd_close(to)?;
        moved.preopen = None;
        self.fds.insert(to, moved);
        Ok(())
    }

    fn filetype(&self, kind: Kind) -> u8 {
        match kind {
            Kind::Node(rep) => match self.tree.desc(rep) {
                Ok(d) if d.folder => 3,
                Ok(_) => 4,
                Err(_) => 0,
            },
            _ => 2,
        }
    }

    pub fn fd_fdstat_get(&mut self, m: &mut Mem, fd: u32, out: u32) -> R {
        let f = self.fd(fd)?;
        let mut stat = [0u8; 24];
        stat[0] = self.filetype(f.kind);
        stat[2..4].copy_from_slice(&((if f.append { APPEND as u16 } else { 0 }) | (if f.nonblock { NONBLOCK as u16 } else { 0 })).to_le_bytes());
        stat[8..16].copy_from_slice(&f.base.to_le_bytes());
        stat[16..24].copy_from_slice(&f.inherit.to_le_bytes());
        m.put(out, &stat)
    }

    /// `append` and `nonblock` can be set (the second does nothing, and is reported back): the service has no synchronised writes, and a descriptor here never waits for less than it does.
    pub fn fd_fdstat_set_flags(&mut self, fd: u32, flags: u32) -> R {
        let f = self.fd_mut(fd)?;
        f.need(r::FD_FDSTAT_SET_FLAGS)?;
        if flags & !0x1f != 0 {
            return Err(e::INVAL);
        }
        if flags & !(APPEND | NONBLOCK) != 0 {
            return Err(e::NOTSUP);
        }
        if !matches!(f.kind, Kind::Node(_)) {
            return if flags == 0 { Ok(()) } else { Err(e::NOTSUP) };
        }
        f.append = flags & APPEND != 0;
        f.nonblock = flags & NONBLOCK != 0;
        Ok(())
    }

    /// Rights only narrow: every bit asked for must be one the descriptor has.
    pub fn fd_fdstat_set_rights(&mut self, fd: u32, base: u64, inheriting: u64) -> R {
        let f = self.fd_mut(fd)?;
        if base & !f.base != 0 || inheriting & !f.inherit != 0 {
            return Err(e::NOTCAPABLE);
        }
        f.base = base;
        f.inherit = inheriting;
        Ok(())
    }

    fn stat_bytes(kind: u8, stat: Stat, ident: u64) -> [u8; 64] {
        let mut b = [0u8; 64];
        b[8..16].copy_from_slice(&ident.to_le_bytes());
        b[16] = kind;
        b[24..32].copy_from_slice(&stat.links.to_le_bytes());
        b[32..40].copy_from_slice(&stat.size.to_le_bytes());
        // The three times are 0: not known (the service has none to give).
        b
    }

    pub fn fd_filestat_get(&mut self, m: &mut Mem, fd: u32, out: u32) -> R {
        let f = self.fd(fd)?;
        f.need(r::FD_FILESTAT_GET)?;
        match f.kind {
            Kind::Node(rep) => {
                let ident = self.tree.desc(rep).guest()?.ident;
                let stat = self.tree.stat_rep(rep).guest()?;
                let kind = if stat.folder { 3 } else { 4 };
                m.put(out, &Self::stat_bytes(kind, stat, ident))
            }
            _ => m.put(out, &Self::stat_bytes(2, Stat { folder: false, size: 0, links: 1, created: 0 }, 0)),
        }
    }

    pub fn fd_filestat_set_size(&mut self, fd: u32, size: u64) -> R {
        let f = self.fd(fd)?;
        f.need(r::FD_FILESTAT_SET_SIZE)?;
        self.tree.set_size(f.node()?, size).guest()
    }

    /// The flags of a call that sets times (`atim`, `atim_now`, `mtim`, `mtim_now`): a bit that is none of them, or a time both given and
    /// taken from the clock, is `inval` before anything else is said.
    fn times_flags(flags: u32) -> R {
        if flags & !0xf != 0 || flags & 3 == 3 || flags & 12 == 12 {
            return Err(e::INVAL);
        }
        Ok(())
    }

    /// The service sets no times.
    pub fn fd_filestat_set_times(&mut self, fd: u32, flags: u32) -> R {
        self.fd(fd)?;
        Self::times_flags(flags)?;
        Err(e::NOTSUP)
    }

    pub fn fd_advise(&mut self, fd: u32, advice: u32) -> R {
        let f = self.fd(fd)?;
        if advice > 5 {
            return Err(e::INVAL);
        }
        f.need(r::FD_ADVISE)
    }

    /// Makes a file at least `offset + len` long; it never makes one shorter.
    pub fn fd_allocate(&mut self, fd: u32, offset: u64, len: u64) -> R {
        let f = self.fd(fd)?;
        f.need(r::FD_ALLOCATE)?;
        let rep = f.node()?;
        let end = offset.checked_add(len).ok_or(e::FBIG)?;
        if self.tree.stat_rep(rep).guest()?.size < end {
            self.tree.set_size(rep, end).guest()?;
        }
        Ok(())
    }

    pub fn fd_sync(&mut self, fd: u32) -> R {
        let f = self.fd(fd)?;
        f.need(r::FD_SYNC)?;
        match f.kind {
            Kind::Node(rep) => self.tree.sync(rep).guest(),
            _ => Ok(()),
        }
    }

    pub fn fd_datasync(&mut self, fd: u32) -> R {
        let f = self.fd(fd)?;
        f.need(r::FD_DATASYNC)?;
        match f.kind {
            Kind::Node(rep) => self.tree.sync(rep).guest(),
            _ => Ok(()),
        }
    }

    // ---- Reading and writing -------------------------------------------------------------------------------------------------

    /// `fd_read` (`at` is `None`) and `fd_pread` (`at` is the offset, the position is not moved). Moves what the first iovecs hold, and
    /// stops at a short read.
    pub fn fd_read(&mut self, m: &mut Mem, fd: u32, iovs: u32, count: u32, out: u32, at: Option<u64>) -> R {
        m.iovecs(iovs, count)?;
        m.get(out, 4)?;
        let f = self.fd(fd)?;
        if matches!(f.kind, Kind::Output | Kind::Error) {
            return Err(e::BADF);
        }
        f.need(r::FD_READ)?;
        let mut total: u32 = 0;
        match f.kind {
            Kind::Input => {
                if at.is_some() {
                    return Err(e::SPIPE);
                }
                // One read of what is there, into the first iovec that has room.
                for i in 0..count {
                    let (ptr, len) = m.iovec(iovs, count, i)?;
                    let buf = m.get_mut(ptr, len)?;
                    if buf.is_empty() {
                        continue;
                    }
                    let n = buf.len().min(STEP);
                    total = (self.io.input)(&mut buf[..n]).ok_or(e::IO)? as u32;
                    break;
                }
            }
            Kind::Output | Kind::Error => return Err(e::BADF),
            Kind::Node(rep) => {
                let d = self.tree.desc(rep).guest()?;
                if d.folder {
                    return Err(e::ISDIR);
                }
                if !d.read {
                    return Err(e::BADF);
                }
                let mut pos = at.unwrap_or(f.pos);
                'all: for i in 0..count {
                    let (ptr, len) = m.iovec(iovs, count, i)?;
                    let mut buf = m.get_mut(ptr, len)?;
                    while !buf.is_empty() {
                        let room = u32::MAX - total;
                        if room == 0 {
                            break 'all;
                        }
                        let n = buf.len().min(STEP).min(room as usize);
                        let got = self.tree.volume.read(d.handle, pos, &mut buf[..n]).guest()?;
                        total += got as u32;
                        pos = pos.checked_add(got as u64).ok_or(e::OVERFLOW)?;
                        if got < n {
                            break 'all;
                        }
                        buf = &mut buf[n..];
                    }
                }
                if at.is_none() {
                    self.fd_mut(fd)?.pos = pos;
                }
            }
        }
        m.put_u32(out, total)
    }

    /// `fd_write` and `fd_pwrite`.
    pub fn fd_write(&mut self, m: &mut Mem, fd: u32, iovs: u32, count: u32, out: u32, at: Option<u64>) -> R {
        m.iovecs(iovs, count)?;
        m.get(out, 4)?;
        let f = self.fd(fd)?;
        if f.kind == Kind::Input {
            return Err(e::BADF);
        }
        f.need(r::FD_WRITE)?;
        let (append, start) = (f.append, f.pos);
        let mut total: u32 = 0;
        match f.kind {
            Kind::Input => return Err(e::BADF),
            Kind::Output | Kind::Error => {
                if at.is_some() {
                    return Err(e::SPIPE);
                }
                let sink = if f.kind == Kind::Output { self.io.out } else { self.io.err };
                for i in 0..count {
                    let (ptr, len) = m.iovec(iovs, count, i)?;
                    let bytes = m.get(ptr, len)?;
                    total = total.checked_add(len).ok_or(e::OVERFLOW)?;
                    if !bytes.is_empty() && !sink(bytes) {
                        return Err(e::IO);
                    }
                }
            }
            Kind::Node(rep) => {
                let d = self.tree.desc(rep).guest()?;
                if d.folder {
                    return Err(e::ISDIR);
                }
                if d.read_only {
                    return Err(e::ROFS);
                }
                if !d.write {
                    return Err(e::BADF);
                }
                let mut pos = at.unwrap_or(start);
                let mut wrote = Ok(());
                'all: for i in 0..count {
                    let (ptr, len) = m.iovec(iovs, count, i)?;
                    let mut bytes = m.get(ptr, len)?;
                    while !bytes.is_empty() {
                        if u32::MAX - total == 0 {
                            break 'all;
                        }
                        let n = bytes.len().min(STEP).min((u32::MAX - total) as usize);
                        let r = if append && at.is_none() { self.tree.volume.append(d.handle, &bytes[..n]) } else { self.tree.volume.write(d.handle, pos, &bytes[..n]) };
                        if let Err(e) = r {
                            wrote = Err(e);
                            break 'all;
                        }
                        total += n as u32;
                        pos = pos.checked_add(n as u64).ok_or(e::OVERFLOW)?;
                        bytes = &bytes[n..];
                    }
                }
                // A write that went part of the way has written: the count says it. An error is for a write that wrote nothing.
                if total == 0 {
                    wrote.guest()?;
                }
                if at.is_none() {
                    // An append goes to the end, wherever the position was.
                    self.fd_mut(fd)?.pos = if append { self.tree.stat_rep(rep).guest().map_or(pos, |s| s.size) } else { pos };
                }
            }
        }
        m.put_u32(out, total)
    }

    pub fn fd_seek(&mut self, m: &mut Mem, fd: u32, offset: i64, whence: u8, out: u32) -> R {
        m.get(out, 8)?;
        let f = self.fd(fd)?;
        f.need(r::FD_SEEK)?;
        let Kind::Node(rep) = f.kind else { return Err(e::SPIPE) };
        if self.tree.desc(rep).guest()?.folder {
            return Err(e::ISDIR);
        }
        let base = match whence {
            0 => 0,
            1 => f.pos,
            2 => self.tree.stat_rep(rep).guest()?.size,
            _ => return Err(e::INVAL),
        };
        let now = base.checked_add_signed(offset).ok_or(e::INVAL)?;
        self.fd_mut(fd)?.pos = now;
        m.put_u64(out, now)
    }

    pub fn fd_tell(&mut self, m: &mut Mem, fd: u32, out: u32) -> R {
        m.get(out, 8)?;
        let f = self.fd(fd)?;
        f.need(r::FD_TELL)?;
        if !matches!(f.kind, Kind::Node(_)) {
            return Err(e::SPIPE);
        }
        let pos = f.pos;
        m.put_u64(out, pos)
    }

    /// The entries of a folder, packed into the buffer the way WASI says: a 24-byte header and the name, the last one cut where the buffer
    /// ends. A cookie is the number of the entry; the cursor of the descriptor remembers where the last call stopped, so that reading on is
    /// not a start from the top (another cookie is a start from the top).
    pub fn fd_readdir(&mut self, m: &mut Mem, fd: u32, buf: u32, len: u32, cookie: u64, used: u32) -> R {
        m.get(used, 4)?;
        m.get(buf, len)?;
        let f = self.fd(fd)?;
        f.need(r::FD_READDIR)?;
        let rep = f.node()?;
        let d = self.tree.desc(rep).guest()?;
        if !d.folder {
            return Err(e::NOTDIR);
        }
        // A listing begins with `.` (the folder: its own number) and `..` (which says nothing of what is outside the folder handed over: it always has the
        // folder's own number, at the top and below), as WASI 0.1 gives them; their cookies are 1 and 2, and the names of the folder go on from 3. (Nacre's own
        // listings and the 0.3 ones have no such entries.)
        let (first, cookie) = (cookie.min(2), cookie.saturating_sub(2));
        let mut cur = if cookie == f.cursor.cookie { f.cursor.clone() } else { Cursor::default() };
        let mut skip = if cookie == cur.cookie { 0 } else { cookie };
        let mut filled = 0usize;
        let (mut full, mut done, mut rounds) = (false, false, 0u32);
        {
            let out = m.get_mut(buf, len)?;
            // One entry at the end of what is filled: false if only a part of it fitted.
            let mut put = |filled: &mut usize, next: u64, ino: u64, kind: u8, name: &[u8]| -> bool {
                let mut header = [0u8; 24];
                header[0..8].copy_from_slice(&next.to_le_bytes());
                header[8..16].copy_from_slice(&ino.to_le_bytes());
                header[16..20].copy_from_slice(&(name.len() as u32).to_le_bytes());
                header[20] = kind;
                let whole = 24 + name.len();
                let take = whole.min(out.len() - *filled);
                for (i, b) in header.iter().chain(name).take(take).enumerate() {
                    out[*filled + i] = *b;
                }
                *filled += take;
                take == whole
            };
            for (n, dots) in [".", ".."].iter().enumerate().skip(first as usize) {
                if !put(&mut filled, n as u64 + 1, d.ident, 3, dots.as_bytes()) {
                    full = true;
                    break;
                }
            }
            while !full && !done && rounds < 100_000 {
                rounds += 1;
                let (entries, next) = self.tree.volume.list(d.handle, &cur.after, 64).guest()?;
                for entry in entries {
                    if entry.name == HIDDEN || entry.name.len() > NAME_MOST {
                        continue;
                    }
                    if skip > 0 {
                        skip -= 1;
                        cur.cookie += 1;
                        cur.after = entry.name.into_bytes();
                        continue;
                    }
                    // The number `filestat` gives for the name below this folder (0 if it is gone by now).
                    let ino = self.tree.ident_path(rep, &entry.name).unwrap_or(0);
                    if !put(&mut filled, cur.cookie + 3, ino, if entry.folder { 3 } else { 4 }, entry.name.as_bytes()) {
                        full = true;
                        break;
                    }
                    cur.cookie += 1;
                    cur.after = entry.name.into_bytes();
                }
                if !full {
                    match next {
                        Some(token) => cur.after = token,
                        None => done = true,
                    }
                }
            }
        }
        self.fd_mut(fd)?.cursor = cur;
        m.put_u32(used, filled as u32)
    }

    // ---- Paths ---------------------------------------------------------------------------------------------------------------

    /// The descriptor a path is below, with what the call needs of it.
    fn below(&self, dirfd: u32, bit: u64) -> Result<u32, u16> {
        let f = self.fd(dirfd)?;
        f.need(bit)?;
        f.node()
    }

    /// `flags` are `oflags` and `fdflags`.
    pub fn path_open(&mut self, m: &mut Mem, dirfd: u32, path: (u32, u32), flags: (u32, u32), rights_base: u64, out: u32) -> R {
        let (oflags, fdflags) = flags;
        m.get(out, 4)?;
        let text = m.path(path.0, path.1)?;
        if oflags & !0xf != 0 || fdflags & !0x1f != 0 {
            return Err(e::INVAL);
        }
        if fdflags & !(APPEND | NONBLOCK) != 0 {
            return Err(e::NOTSUP);
        }
        let parent = self.fd(dirfd)?;
        parent.need(r::PATH_OPEN)?;
        let creates = oflags & 1 != 0;
        if creates {
            parent.need(r::PATH_CREATE_FILE)?;
        }
        let inherit = parent.inherit;
        let rep = parent.node()?;
        let truncate = oflags & 8 != 0;
        // Asking for the right to write (`fd_write`) in a folder that is given for reading only is refused at the open, as 0.3 does: a program
        // that tries to open for writing and falls back to reading on `rofs` must get `rofs`. (The other bits a module may ask for, allocating
        // and setting the size, are not looked at: the folder decides.) Truncating is a change: it needs the right to set the size, so a folder
        // narrowed to less cannot be made to empty a file.
        let parent_read_only = self.tree.desc(rep).guest()?.read_only;
        if rights_base & r::FD_WRITE != 0 && parent_read_only {
            return Err(e::ROFS);
        }
        // The right is the folder's own (`path_filestat_set_size`), given only to a folder handed over for writing; a program that gives it up
        // does not have it again, and the limit stays in what Nacre handed over, which the rights here only narrow.
        let parent_has_size_right = parent.base & r::PATH_FILESTAT_SET_SIZE != 0;
        if truncate && !parent_has_size_right {
            return Err(e::NOTCAPABLE);
        }
        let write = rights_base & (r::FD_WRITE | r::FD_ALLOCATE | r::FD_FILESTAT_SET_SIZE) != 0 && !parent_read_only || fdflags & APPEND != 0 || truncate;
        let want = Want {
            read: rights_base & (r::FD_READ | r::FD_READDIR) != 0,
            write,
            mutate: false,
            create: creates,
            truncate,
            exclusive: oflags & 4 != 0,
            directory: oflags & 2 != 0,
        };
        let made = self.tree.open_at(rep, &text, want).guest()?;
        let d = self.tree.desc(made).guest()?;
        // What the module asked for (`rights_base`) is not looked at: the folder decides, and the rights only ever narrow.
        let (base, below) = if d.folder { (dir_rights(d.read_only), dir_inheriting(d.read_only)) } else { (file_rights(d.read, d.write, d.read_only), 0) };
        // The right to truncate of a folder opened through another (`.` too) is there only if the folder it was opened through still has it itself:
        // a program that gave it up does not get it back by opening again.
        let kept = if parent_has_size_right { !0 } else { !r::PATH_FILESTAT_SET_SIZE };
        let number = self.lowest_free();
        self.fds.insert(
            number,
            Fd { kind: Kind::Node(made), pos: 0, append: fdflags & APPEND != 0, nonblock: fdflags & NONBLOCK != 0, base: base & inherit & kept, inherit: below & inherit & kept, preopen: None, cursor: Cursor::default() },
        );
        m.put_u32(out, number)
    }

    pub fn path_filestat_get(&mut self, m: &mut Mem, dirfd: u32, _flags: u32, path: (u32, u32), out: u32) -> R {
        m.get(out, 64)?;
        let text = m.path(path.0, path.1)?;
        let rep = self.below(dirfd, r::PATH_FILESTAT_GET)?;
        let stat = self.tree.stat_path(rep, &text).guest()?;
        let ident = self.tree.ident_path(rep, &text).guest()?;
        m.put(out, &Self::stat_bytes(if stat.folder { 3 } else { 4 }, stat, ident))
    }

    pub fn path_filestat_set_times(&mut self, dirfd: u32, flags: u32) -> R {
        self.fd(dirfd)?;
        Self::times_flags(flags)?;
        Err(e::NOTSUP)
    }

    pub fn path_create_directory(&mut self, m: &mut Mem, dirfd: u32, path: (u32, u32)) -> R {
        let text = m.path(path.0, path.1)?;
        let rep = self.below(dirfd, r::PATH_CREATE_DIRECTORY)?;
        self.tree.create_directory_at(rep, &text).guest()
    }

    pub fn path_remove_directory(&mut self, m: &mut Mem, dirfd: u32, path: (u32, u32)) -> R {
        let text = m.path(path.0, path.1)?;
        let rep = self.below(dirfd, r::PATH_REMOVE_DIRECTORY)?;
        self.tree.remove_at(rep, &text, true).guest()
    }

    pub fn path_unlink_file(&mut self, m: &mut Mem, dirfd: u32, path: (u32, u32)) -> R {
        let text = m.path(path.0, path.1)?;
        let rep = self.below(dirfd, r::PATH_UNLINK_FILE)?;
        self.tree.remove_at(rep, &text, false).guest()
    }

    pub fn path_rename(&mut self, m: &mut Mem, dirfd: u32, old: (u32, u32), newfd: u32, new: (u32, u32)) -> R {
        let old = m.path(old.0, old.1)?;
        let new = m.path(new.0, new.1)?;
        let from = self.below(dirfd, r::PATH_RENAME_SOURCE)?;
        let to = self.below(newfd, r::PATH_RENAME_TARGET)?;
        self.tree.rename_at(from, &old, to, &new).guest()
    }

    /// Links, symbolic links and reading them: the service has none.
    pub fn path_unsupported(&mut self, dirfd: u32) -> R {
        self.fd(dirfd)?;
        Err(e::NOTSUP)
    }

    // ---- Waiting -------------------------------------------------------------------------------------------------------------

    fn write_event(m: &mut Mem, out: u32, n: u32, userdata: u64, error: u16, kind: u8, nbytes: u64) -> R {
        let mut ev = [0u8; 32];
        ev[0..8].copy_from_slice(&userdata.to_le_bytes());
        ev[8..10].copy_from_slice(&error.to_le_bytes());
        ev[10] = kind;
        ev[16..24].copy_from_slice(&nbytes.to_le_bytes());
        m.put(out + n * 32, &ev)
    }

    /// Clock subscriptions wait; a descriptor is ready (a file always; standard input is taken as ready, its read then waits); what is
    /// not a descriptor, or a clock that is not the monotonic one, is an event with its error. The events of what is ready now are given at
    /// once; else the answer is [`Polled::Sleep`] until the first deadline, and [`Host::poll_resume`] gives the events then.
    pub fn poll_oneoff(&mut self, m: &mut Mem, subs: u32, out: u32, count: u32, nevents: u32) -> Result<Polled, u16> {
        if count == 0 || count > SUBSCRIPTIONS_MOST {
            return Err(e::INVAL);
        }
        m.get(subs, count * 48)?;
        m.get(out, count * 32)?;
        m.get(nevents, 4)?;
        let now = (self.io.now)();
        let mut ready = 0u32;
        let mut clocks: Vec<(u64, u64)> = Vec::new();
        for i in 0..count {
            let at = subs + i * 48;
            let userdata = m.u64_at(at)?;
            match m.get(at + 8, 1)?[0] {
                0 => {
                    let id = m.u32_at(at + 16)?;
                    let timeout = m.u64_at(at + 24)?;
                    let flags = u16::from_le_bytes(m.get(at + 40, 2)?.try_into().map_err(|_| e::FAULT)?);
                    // A length of time on the realtime clock is no time of day: it is counted by the monotonic clock. Only an absolute time of
                    // day is not given.
                    let relative_realtime = id == 0 && flags & ABSTIME == 0;
                    if id != MONOTONIC && !relative_realtime {
                        let error = if id > 3 { e::INVAL } else { e::NOTSUP };
                        if id == 0 {
                            self.no_time();
                        }
                        Self::write_event(m, out, ready, userdata, error, 0, 0)?;
                        ready += 1;
                        continue;
                    }
                    // One less than the most: `u64::MAX` means "no pause" to the program's wait, which would then wake every millisecond.
                    let deadline = (if flags & ABSTIME != 0 { timeout } else { now.saturating_add(timeout) }).min(u64::MAX - 1);
                    clocks.push((userdata, deadline));
                }
                tag @ (1 | 2) => {
                    let fd = m.u32_at(at + 16)?;
                    let (error, nbytes) = match self.fds.get(&fd) {
                        None => (e::BADF, 0),
                        Some(f) => match (tag, f.kind) {
                            (1, Kind::Output | Kind::Error) | (2, Kind::Input) => (e::BADF, 0),
                            (1, Kind::Node(rep)) => (0, self.tree.stat_rep(rep).map_or(0, |s| s.size.saturating_sub(f.pos))),
                            _ => (0, 0),
                        },
                    };
                    Self::write_event(m, out, ready, userdata, error, tag, nbytes)?;
                    ready += 1;
                }
                _ => return Err(e::INVAL),
            }
        }
        self.settle(m, out, nevents, ready, clocks)
    }

    /// The clocks that are due give their events; if nothing is ready the answer is to wait for the first.
    fn settle(&mut self, m: &mut Mem, out: u32, nevents: u32, mut ready: u32, clocks: Vec<(u64, u64)>) -> Result<Polled, u16> {
        let now = (self.io.now)();
        let due = clocks.iter().any(|c| c.1 <= now);
        if ready == 0 && !due {
            let first = clocks.iter().map(|c| c.1).min().ok_or(e::INVAL)?;
            self.pending = Some(Pending { clocks, out, nevents });
            return Ok(Polled::Sleep(first));
        }
        self.pending = None;
        for (userdata, deadline) in clocks {
            if deadline <= now {
                Self::write_event(m, out, ready, userdata, 0, 0, 0)?;
                ready += 1;
            }
        }
        m.put_u32(nevents, ready)?;
        Ok(Polled::Done(ready))
    }

    /// After the wait of [`Polled::Sleep`]: the events, or another wait (woken early).
    pub fn poll_resume(&mut self, m: &mut Mem) -> Result<Polled, u16> {
        let Pending { clocks, out, nevents } = self.pending.take().ok_or(e::INVAL)?;
        self.settle(m, out, nevents, 0, clocks)
    }

    /// The clock the module is waiting on, if a `poll_oneoff` sleeps (for tests).
    pub fn sleeping(&self) -> bool {
        self.pending.is_some()
    }

    /// A call of the 46 that is given nowhere: sockets. `fd` is looked at first, so that a bad one is `badf` and a good one is not a socket.
    pub fn sock(&mut self, fd: u32) -> R {
        self.fd(fd)?;
        Err(e::NOTSOCK)
    }

    pub fn proc_raise(&mut self, signal: u32) -> R {
        if signal > 31 {
            return Err(e::INVAL);
        }
        Err(e::NOTSUP)
    }
}

/// Every function of the module `wasi_snapshot_preview1` that this host knows, and whether it is given or only answers an errno. The
/// link checks a module's imports against this list before anything starts.
pub const FUNCTIONS: &[&str] = &[
    "args_get",
    "args_sizes_get",
    "clock_res_get",
    "clock_time_get",
    "environ_get",
    "environ_sizes_get",
    "fd_advise",
    "fd_allocate",
    "fd_close",
    "fd_datasync",
    "fd_fdstat_get",
    "fd_fdstat_set_flags",
    "fd_fdstat_set_rights",
    "fd_filestat_get",
    "fd_filestat_set_size",
    "fd_filestat_set_times",
    "fd_pread",
    "fd_prestat_dir_name",
    "fd_prestat_get",
    "fd_pwrite",
    "fd_read",
    "fd_readdir",
    "fd_renumber",
    "fd_seek",
    "fd_sync",
    "fd_tell",
    "fd_write",
    "path_create_directory",
    "path_filestat_get",
    "path_filestat_set_times",
    "path_link",
    "path_open",
    "path_readlink",
    "path_remove_directory",
    "path_rename",
    "path_symlink",
    "path_unlink_file",
    "poll_oneoff",
    "proc_exit",
    "proc_raise",
    "random_get",
    "sched_yield",
    "sock_accept",
    "sock_recv",
    "sock_send",
    "sock_shutdown",
];

/// The errno a call ends with, as the number the guest gets.
pub fn done(r: R) -> u32 {
    match r {
        Ok(()) => 0,
        Err(code) => u32::from(code),
    }
}
