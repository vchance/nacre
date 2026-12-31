//! `wasi:filesystem` (WASI 0.3) over exactly the folders a run was given (docs/design-wasm-programs.md, part 2c; the limits of
//! docs/design-wasi.md section 5). The engine knows no file service: the program gives a [`Volume`], handles of one session and
//! what can be done with them, and the folders by name.
//!
//! **What holds, whatever the component does:**
//! - A path goes down from the folder of its descriptor and never leaves ([`crate::path`]): `..`, a leading `/`, an empty or odd name
//!   are refused here, and the service resolves names only under the handle it is given, so a runner taken over gains nothing by
//!   skipping this.
//! - A folder given for reading is read-only for every descriptor below it, also one that was opened before: nothing that changes
//!   a name or a byte is passed on, and the service's own grant has no right to write.
//! - `.nacre` is not there, and not listed.
//! - Nothing given means no preopens: `get-directories` is the empty list, and no descriptor can exist.
//! - Open descriptors: [`MOST_OPEN`] (of the session's 32 handles); a read or write is [`STEP`] bytes at most at a time.
//!
//! **What the service cannot do is refused plainly:** hard links, symbolic links and setting times. Times in `stat` are absent. A
//! rename over a file is whole (one transaction: the old file is removed and the new one takes its name); over a folder it is
//! `exist`. The hash of `metadata-hash` and `is-same-object` are of the
//! *name* below the folder, not of the object (the service has no number for a file that is the same in two sessions), so two
//! names of one file differ. The C library asks for it for every `stat` and entry of a folder. Nothing is pretended.
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering::{Acquire, Relaxed, Release}};
use core::task::{Context, Poll};

use wasmtime::component::{
    Accessor, ComponentType, Destination, FutureProducer, FutureReader, Lift, Linker, Lower, Resource, ResourceType, Source,
    StreamConsumer, StreamProducer, StreamReader, StreamResult, VecBuffer,
};
use wasmtime::{AsContextMut, Error, Result, StoreContextMut};

use crate::cli::Ended;
use crate::path::{Parsed, Refused, parse};

/// The most descriptors a component holds open below its folders: a file service session has 32 handles, and the folders and what
/// a call needs for a moment come out of them too.
pub const MOST_OPEN: usize = 16;
/// The most bytes of one read or write passed to the service at once: a session's buffer.
pub const STEP: usize = 64 << 10;
/// The most descriptors of the folders themselves that `get-directories` may have made and a component not yet dropped.
const MOST_FOLDERS: usize = 64;
/// The most entries a directory stream gives at once.
const MOST_ENTRIES: usize = 64;

const TYPES: &str = "wasi:filesystem/types@0.3.";
const PREOPENS: &str = "wasi:filesystem/preopens@0.3.";

/// Why something could not be done, in what the runner knows; [`ErrorCode`] says it to the component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errno {
    Access,
    Busy,
    Exist,
    FileTooLarge,
    Invalid,
    Io,
    IsDirectory,
    NameTooLong,
    NoEntry,
    /// Too many descriptors open ([`MOST_OPEN`]).
    InsufficientMemory,
    InsufficientSpace,
    NotDirectory,
    NotEmpty,
    Unsupported,
    NotPermitted,
    ReadOnly,
    BadDescriptor,
}

const ALL: [Errno; 17] = [
    Errno::Access,
    Errno::Busy,
    Errno::Exist,
    Errno::FileTooLarge,
    Errno::Invalid,
    Errno::Io,
    Errno::IsDirectory,
    Errno::NameTooLong,
    Errno::NoEntry,
    Errno::InsufficientMemory,
    Errno::InsufficientSpace,
    Errno::NotDirectory,
    Errno::NotEmpty,
    Errno::Unsupported,
    Errno::NotPermitted,
    Errno::ReadOnly,
    Errno::BadDescriptor,
];

impl Errno {
    fn number(self) -> u32 {
        ALL.iter().position(|e| *e == self).map_or(0, |i| i as u32)
    }

    fn from_number(n: u32) -> Errno {
        ALL.get(n as usize).copied().unwrap_or(Errno::Io)
    }
}

impl From<Refused> for Errno {
    fn from(r: Refused) -> Errno {
        match r {
            Refused::Empty | Refused::Hidden => Errno::NoEntry,
            Refused::Leaves => Errno::NotPermitted,
            Refused::Odd => Errno::Invalid,
            Refused::TooLong => Errno::NameTooLong,
        }
    }
}

/// What the service says of an object.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub folder: bool,
    pub size: u64,
    pub links: u64,
    /// The commit that made the object: it tells two objects of one name apart, over time (`is-same-object`, `metadata-hash`).
    pub created: u64,
}

/// A name in a folder.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub folder: bool,
}

/// One session of the file service, as the engine needs it. Handles are the service's numbers; the caller gives each up with
/// [`Volume::release`] when it has done with it. A name is one name; a path is names joined by `/`, never with `..` in it.
pub trait Volume {
    /// The handle of what `path` names below `dir`: a new one, to be released.
    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, Errno>;
    fn stat(&mut self, handle: u64) -> Result<Stat, Errno>;
    /// Makes a file or a folder named `name` in `dir`: its new handle.
    fn create(&mut self, dir: u64, name: &str, folder: bool) -> Result<u64, Errno>;
    /// Reads at most `into.len()` (at most [`STEP`]) bytes at `offset`; 0 at the end.
    fn read(&mut self, file: u64, offset: u64, into: &mut [u8]) -> Result<usize, Errno>;
    /// Writes all of `data` (at most [`STEP`] bytes) at `offset`.
    fn write(&mut self, file: u64, offset: u64, data: &[u8]) -> Result<(), Errno>;
    fn append(&mut self, file: u64, data: &[u8]) -> Result<(), Errno>;
    fn truncate(&mut self, file: u64, size: u64) -> Result<(), Errno>;
    fn remove(&mut self, dir: u64, name: &str) -> Result<(), Errno>;
    fn rename(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno>;
    /// As [`Volume::rename`], over a **file** that has the new name: in one transaction, the old one is removed and the new one takes its
    /// name, whole or not at all. The caller has seen that both are files.
    fn rename_over(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno>;
    /// Some entries of `dir` after the name `after` (empty: from the start), room for `most` of them: the entries it could show, and the
    /// name to go on after, or `None` at the end. A name that is not text is passed over and not shown.
    fn list(&mut self, dir: u64, after: &[u8], most: usize) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno>;
    /// Returns once every change made through this volume is on the drive, or says (`Errno::Io`) that one may have been lost.
    fn sync(&mut self) -> Result<(), Errno>;
    fn release(&mut self, handle: u64);
}

/// One folder given to the run: the name a component finds it under, its handle, and whether it may be written.
pub struct Root {
    pub name: String,
    pub handle: u64,
    pub write: bool,
}

// ---- The types of the WIT ----------------------------------------------------------------------------------------------------

#[derive(ComponentType, Lift, Lower, Clone, Debug)]
#[component(variant)]
enum ErrorCode {
    #[component(name = "access")]
    Access,
    #[component(name = "already")]
    Already,
    #[component(name = "bad-descriptor")]
    BadDescriptor,
    #[component(name = "busy")]
    Busy,
    #[component(name = "deadlock")]
    Deadlock,
    #[component(name = "quota")]
    Quota,
    #[component(name = "exist")]
    Exist,
    #[component(name = "file-too-large")]
    FileTooLarge,
    #[component(name = "illegal-byte-sequence")]
    IllegalByteSequence,
    #[component(name = "in-progress")]
    InProgress,
    #[component(name = "interrupted")]
    Interrupted,
    #[component(name = "invalid")]
    Invalid,
    #[component(name = "io")]
    Io,
    #[component(name = "is-directory")]
    IsDirectory,
    #[component(name = "loop")]
    Loop,
    #[component(name = "too-many-links")]
    TooManyLinks,
    #[component(name = "message-size")]
    MessageSize,
    #[component(name = "name-too-long")]
    NameTooLong,
    #[component(name = "no-device")]
    NoDevice,
    #[component(name = "no-entry")]
    NoEntry,
    #[component(name = "no-lock")]
    NoLock,
    #[component(name = "insufficient-memory")]
    InsufficientMemory,
    #[component(name = "insufficient-space")]
    InsufficientSpace,
    #[component(name = "not-directory")]
    NotDirectory,
    #[component(name = "not-empty")]
    NotEmpty,
    #[component(name = "not-recoverable")]
    NotRecoverable,
    #[component(name = "unsupported")]
    Unsupported,
    #[component(name = "no-tty")]
    NoTty,
    #[component(name = "no-such-device")]
    NoSuchDevice,
    #[component(name = "overflow")]
    Overflow,
    #[component(name = "not-permitted")]
    NotPermitted,
    #[component(name = "pipe")]
    Pipe,
    #[component(name = "read-only")]
    ReadOnly,
    #[component(name = "invalid-seek")]
    InvalidSeek,
    #[component(name = "text-file-busy")]
    TextFileBusy,
    #[component(name = "cross-device")]
    CrossDevice,
    #[component(name = "other")]
    Other(Option<String>),
}

impl From<Errno> for ErrorCode {
    fn from(e: Errno) -> ErrorCode {
        match e {
            Errno::Access => ErrorCode::Access,
            Errno::Busy => ErrorCode::Busy,
            Errno::Exist => ErrorCode::Exist,
            Errno::FileTooLarge => ErrorCode::FileTooLarge,
            Errno::Invalid => ErrorCode::Invalid,
            Errno::Io => ErrorCode::Io,
            Errno::IsDirectory => ErrorCode::IsDirectory,
            Errno::NameTooLong => ErrorCode::NameTooLong,
            Errno::NoEntry => ErrorCode::NoEntry,
            Errno::InsufficientMemory => ErrorCode::InsufficientMemory,
            Errno::InsufficientSpace => ErrorCode::InsufficientSpace,
            Errno::NotDirectory => ErrorCode::NotDirectory,
            Errno::NotEmpty => ErrorCode::NotEmpty,
            Errno::Unsupported => ErrorCode::Unsupported,
            Errno::NotPermitted => ErrorCode::NotPermitted,
            Errno::ReadOnly => ErrorCode::ReadOnly,
            Errno::BadDescriptor => ErrorCode::BadDescriptor,
        }
    }
}

#[derive(ComponentType, Lift, Lower, Clone, Debug)]
#[component(variant)]
enum DescriptorType {
    #[component(name = "block-device")]
    BlockDevice,
    #[component(name = "character-device")]
    CharacterDevice,
    #[component(name = "directory")]
    Directory,
    #[component(name = "fifo")]
    Fifo,
    #[component(name = "symbolic-link")]
    SymbolicLink,
    #[component(name = "regular-file")]
    RegularFile,
    #[component(name = "socket")]
    Socket,
    #[component(name = "other")]
    Other(Option<String>),
}

fn type_of(folder: bool) -> DescriptorType {
    if folder { DescriptorType::Directory } else { DescriptorType::RegularFile }
}

wasmtime::component::flags! {
    DescriptorFlags {
        #[component(name = "read")]
        const READ;
        #[component(name = "write")]
        const WRITE;
        #[component(name = "file-integrity-sync")]
        const FILE_INTEGRITY_SYNC;
        #[component(name = "data-integrity-sync")]
        const DATA_INTEGRITY_SYNC;
        #[component(name = "requested-write-sync")]
        const REQUESTED_WRITE_SYNC;
        #[component(name = "mutate-directory")]
        const MUTATE_DIRECTORY;
    }
}

wasmtime::component::flags! {
    PathFlags {
        #[component(name = "symlink-follow")]
        const SYMLINK_FOLLOW;
    }
}

wasmtime::component::flags! {
    OpenFlags {
        #[component(name = "create")]
        const CREATE;
        #[component(name = "directory")]
        const DIRECTORY;
        #[component(name = "exclusive")]
        const EXCLUSIVE;
        #[component(name = "truncate")]
        const TRUNCATE;
    }
}

/// `wasi:clocks/system-clock` `instant`.
#[derive(ComponentType, Lift, Lower, Clone, Copy, Debug)]
#[component(record)]
struct Instant {
    seconds: i64,
    nanoseconds: u32,
}

#[derive(ComponentType, Lift, Lower, Clone, Copy, Debug)]
#[component(variant)]
enum NewTimestamp {
    #[component(name = "no-change")]
    NoChange,
    #[component(name = "now")]
    Now,
    #[component(name = "timestamp")]
    Timestamp(Instant),
}

#[derive(ComponentType, Lift, Lower, Clone, Debug)]
#[component(record)]
struct DescriptorStat {
    #[component(name = "type")]
    kind: DescriptorType,
    #[component(name = "link-count")]
    link_count: u64,
    size: u64,
    #[component(name = "data-access-timestamp")]
    accessed: Option<Instant>,
    #[component(name = "data-modification-timestamp")]
    modified: Option<Instant>,
    #[component(name = "status-change-timestamp")]
    changed: Option<Instant>,
}

#[derive(ComponentType, Lift, Lower, Clone, Debug)]
#[component(record)]
struct DirectoryEntry {
    #[component(name = "type")]
    kind: DescriptorType,
    name: String,
}

#[derive(ComponentType, Lift, Lower, Clone, Copy, Debug)]
#[component(enum)]
#[repr(u8)]
enum Advice {
    #[component(name = "normal")]
    Normal,
    #[component(name = "sequential")]
    Sequential,
    #[component(name = "random")]
    Random,
    #[component(name = "will-need")]
    WillNeed,
    #[component(name = "dont-need")]
    DontNeed,
    #[component(name = "no-reuse")]
    NoReuse,
}

#[derive(ComponentType, Lift, Lower, Clone, Copy, Debug)]
#[component(record)]
struct MetadataHashValue {
    lower: u64,
    upper: u64,
}

/// The resource type `descriptor`: the host's number for it is the key of the table.
struct Descriptor;

type Plain<T> = core::result::Result<T, ErrorCode>;

// ---- The state ---------------------------------------------------------------------------------------------------------------

/// A lock for one thread: nothing waits on it, it only says that two uses are not at once.
struct Locked<T> {
    held: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: access is only through `with`, which holds `held`; the engine runs on one thread anyway.
unsafe impl<T: Send> Sync for Locked<T> {}

impl<T> Locked<T> {
    fn new(value: T) -> Self {
        Locked { held: AtomicBool::new(false), value: UnsafeCell::new(value) }
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        while self.held.swap(true, Acquire) {
            core::hint::spin_loop();
        }
        // SAFETY: `held` is ours until the store below.
        let r = f(unsafe { &mut *self.value.get() });
        self.held.store(false, Release);
        r
    }
}

/// The number of the name `name` below what has the number `ident`.
fn chain(ident: u64, name: &str) -> u64 {
    let mut h = ident.wrapping_mul(0x0100_0000_01b3) ^ 0xcbf2_9ce4_8422_2325;
    for b in name.bytes().chain(core::iter::once(b'/')) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn ident_of(base: u64, names: &[String]) -> u64 {
    names.iter().fold(base, |h, name| chain(h, name))
}

/// The identity of a root: its path, name by name.
fn root_ident(path: &str) -> u64 {
    path.split('/').filter(|n| !n.is_empty()).fold(0, chain)
}

/// What names an object over time: the path it was reached by and the commit that made it, so that another object that later has the
/// same name is another.
fn mix(path: u64, created: u64) -> u64 {
    (path ^ created.rotate_left(29)).wrapping_mul(0x0100_0000_01b3).rotate_left(23) ^ created
}

fn hash_value(ident: u64) -> MetadataHashValue {
    MetadataHashValue { lower: ident, upper: !ident.rotate_left(17) }
}

/// What a descriptor of the component is.
#[derive(Clone, Copy)]
struct Desc {
    handle: u64,
    folder: bool,
    /// What it was opened for.
    read: bool,
    write: bool,
    /// Below a folder given for reading: nothing that changes anything is passed on, whatever else.
    read_only: bool,
    /// A number for the name it was reached by, below its folder: a hash of the folder's name and the names down to it
    /// (`metadata-hash`, `is-same-object`). It names a path, not an object: two names of one file differ, and a file renamed keeps it.
    ident: u64,
    /// Counts against [`MOST_OPEN`] (the folders themselves do not, but have a limit of their own).
    counted: bool,
}

struct Inner {
    volume: Box<dyn Volume + Send>,
    table: BTreeMap<u32, Desc>,
    next: u32,
    open: usize,
    folders: usize,
    /// How many users each handle has: descriptors and streams. The service's handle is given up at 0, except the folders' own.
    users: BTreeMap<u64, u32>,
}

impl Inner {
    fn desc(&self, rep: u32) -> Result<Desc, Errno> {
        self.table.get(&rep).copied().ok_or(Errno::BadDescriptor)
    }

    fn retain(&mut self, handle: u64) {
        *self.users.entry(handle).or_insert(0) += 1;
    }

    fn release(&mut self, handle: u64) {
        let Some(n) = self.users.get_mut(&handle) else { return };
        *n -= 1;
        if *n == 0 {
            self.users.remove(&handle);
            self.volume.release(handle);
        }
    }

    fn add(&mut self, desc: Desc) -> u32 {
        let rep = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        if desc.counted {
            self.open += 1;
        } else {
            self.folders += 1;
        }
        self.table.insert(rep, desc);
        rep
    }

    fn drop_desc(&mut self, rep: u32) {
        if let Some(desc) = self.table.remove(&rep) {
            if desc.counted {
                self.open -= 1;
            } else {
                self.folders -= 1;
            }
            self.release(desc.handle);
        }
    }

    /// The folder a name is made, removed or renamed in, and the name: the descriptor's own handle for a name directly in it, else a
    /// new handle (to be given up with [`Inner::done_with`]).
    fn parent(&mut self, base: &Desc, path: &Parsed) -> Result<(u64, bool, String), Errno> {
        let Some((name, above)) = path.names.split_last() else { return Err(Errno::Invalid) };
        if above.is_empty() {
            return Ok((base.handle, false, name.clone()));
        }
        let handle = self.volume.lookup(base.handle, &above.join("/"))?;
        Ok((handle, true, name.clone()))
    }

    fn done_with(&mut self, handle: u64, transient: bool) {
        if transient {
            self.volume.release(handle);
        }
    }

    /// A folder or file `path` names, looked at: its stat, the handle given up again.
    fn stat_of(&mut self, base: &Desc, path: &Parsed) -> Result<Stat, Errno> {
        if path.names.is_empty() {
            return self.volume.stat(base.handle);
        }
        let handle = self.volume.lookup(base.handle, &path.joined())?;
        let stat = self.volume.stat(handle);
        self.volume.release(handle);
        let stat = stat?;
        if path.folder && !stat.folder {
            return Err(Errno::NotDirectory);
        }
        Ok(stat)
    }

    fn changeable(base: &Desc) -> Result<(), Errno> {
        if !base.folder {
            return Err(Errno::NotDirectory);
        }
        if base.read_only {
            return Err(Errno::ReadOnly);
        }
        Ok(())
    }
}

/// The folders given to a run, and the descriptors a component holds below them.
pub struct Fs {
    inner: Locked<Inner>,
    roots: Vec<Root>,
    /// The identity of each root (the name it is under, name by name, and the commit that made it).
    idents: Vec<u64>,
}

impl Fs {
    /// The service's handle of each folder is held for as long as this lives. Each is looked at first: what is not a folder is refused,
    /// in words for a person (a component is given folders; it finds a file by its name in one).
    pub fn new(mut volume: Box<dyn Volume + Send>, roots: Vec<Root>) -> Result<Arc<Fs>, String> {
        let mut users = BTreeMap::new();
        let mut idents = Vec::new();
        for root in &roots {
            match volume.stat(root.handle) {
                Ok(stat) if stat.folder => idents.push(mix(root_ident(&root.name), stat.created)),
                Ok(_) => {
                    return Err(alloc::format!("{} is a file, not a folder: name the folder it is in (--read or --write)", crate::text::escape(&root.name)));
                }
                Err(e) => return Err(alloc::format!("{} could not be looked at ({e:?})", crate::text::escape(&root.name))),
            }
            users.insert(root.handle, 1);
        }
        Ok(Arc::new(Fs {
            inner: Locked::new(Inner { volume, table: BTreeMap::new(), next: 1, open: 0, folders: 0, users }),
            roots,
            idents,
        }))
    }

    fn directories(&self) -> Result<Vec<(Resource<Descriptor>, String)>> {
        self.inner.with(|i| {
            if i.folders + self.roots.len() > MOST_FOLDERS {
                return Err(Error::msg("the component asked for its folders more often than the runner allows"));
            }
            let mut list = Vec::new();
            for (root, ident) in self.roots.iter().zip(&self.idents) {
                i.retain(root.handle);
                let rep = i.add(Desc {
                    handle: root.handle,
                    folder: true,
                    read: true,
                    write: root.write,
                    read_only: !root.write,
                    ident: *ident,
                    counted: false,
                });
                list.push((Resource::new_own(rep), root.name.clone()));
            }
            Ok(list)
        })
    }

    fn forget(&self, rep: u32) {
        self.inner.with(|i| i.drop_desc(rep));
    }

    fn get_type(&self, rep: u32) -> (Plain<DescriptorType>,) {
        (self.inner.with(|i| i.desc(rep)).map(|d| type_of(d.folder)).map_err(Into::into),)
    }

    fn get_flags(&self, rep: u32) -> (Plain<DescriptorFlags>,) {
        let flags = self.inner.with(|i| i.desc(rep)).map(|d| {
            let mut f = DescriptorFlags::default();
            if d.read {
                f |= DescriptorFlags::READ;
            }
            if d.write {
                f |= if d.folder { DescriptorFlags::MUTATE_DIRECTORY } else { DescriptorFlags::WRITE };
            }
            f
        });
        (flags.map_err(Into::into),)
    }

    fn stat_reply(kind: Stat) -> DescriptorStat {
        DescriptorStat { kind: type_of(kind.folder), link_count: kind.links, size: kind.size, accessed: None, modified: None, changed: None }
    }

    fn stat(&self, rep: u32) -> (Plain<DescriptorStat>,) {
        let r = self.inner.with(|i| {
            let d = i.desc(rep)?;
            i.volume.stat(d.handle)
        });
        (r.map(Self::stat_reply).map_err(Into::into),)
    }

    fn stat_at(&self, rep: u32, path: &str) -> (Plain<DescriptorStat>,) {
        let r = self.inner.with(|i| {
            let d = i.desc(rep)?;
            if !d.folder {
                return Err(Errno::NotDirectory);
            }
            let path = parse(path)?;
            i.stat_of(&d, &path)
        });
        (r.map(Self::stat_reply).map_err(Into::into),)
    }

    fn open_at(&self, rep: u32, path: &str, open: OpenFlags, flags: DescriptorFlags) -> (Plain<Resource<Descriptor>>,) {
        let r = self.inner.with(|i| -> Result<u32, Errno> {
            let base = i.desc(rep)?;
            if !base.folder {
                return Err(Errno::NotDirectory);
            }
            let write = flags.contains(DescriptorFlags::WRITE);
            let mutate = flags.contains(DescriptorFlags::MUTATE_DIRECTORY);
            let create = open.contains(OpenFlags::CREATE);
            let truncate = open.contains(OpenFlags::TRUNCATE);
            if (write || mutate || create || truncate) && base.read_only {
                return Err(Errno::ReadOnly);
            }
            let path = parse(path)?;
            let read = flags.contains(DescriptorFlags::READ) || !(write || mutate);
            let by_name = ident_of(base.ident, &path.names);
            let made = |handle: u64, folder: bool, ident: u64| Desc {
                handle,
                folder,
                read,
                write: write || mutate,
                read_only: base.read_only,
                ident,
                counted: true,
            };
            // The folder itself, once more.
            if path.names.is_empty() {
                if create && open.contains(OpenFlags::EXCLUSIVE) {
                    return Err(Errno::Exist);
                }
                if write || truncate {
                    return Err(Errno::IsDirectory);
                }
                if i.open >= MOST_OPEN {
                    return Err(Errno::InsufficientMemory);
                }
                i.retain(base.handle);
                return Ok(i.add(made(base.handle, true, base.ident)));
            }
            if i.open >= MOST_OPEN {
                return Err(Errno::InsufficientMemory);
            }
            match i.volume.lookup(base.handle, &path.joined()) {
                Ok(handle) => {
                    let found = match i.volume.stat(handle) {
                        Ok(s) => s,
                        Err(e) => {
                            i.volume.release(handle);
                            return Err(e);
                        }
                    };
                    let refused = if create && open.contains(OpenFlags::EXCLUSIVE) {
                        Some(Errno::Exist)
                    } else if (open.contains(OpenFlags::DIRECTORY) || path.folder) && !found.folder {
                        Some(Errno::NotDirectory)
                    } else if found.folder && (write || truncate) {
                        Some(Errno::IsDirectory)
                    } else if truncate && !write {
                        Some(Errno::Invalid)
                    } else {
                        None
                    };
                    if let Some(e) = refused {
                        i.volume.release(handle);
                        return Err(e);
                    }
                    if truncate && let Err(e) = i.volume.truncate(handle, 0) {
                        i.volume.release(handle);
                        return Err(e);
                    }
                    i.users.insert(handle, 1);
                    Ok(i.add(made(handle, found.folder, mix(by_name, found.created))))
                }
                Err(Errno::NoEntry) if create => {
                    if open.contains(OpenFlags::DIRECTORY) || path.folder {
                        return Err(Errno::Invalid);
                    }
                    let (parent, transient, name) = i.parent(&base, &path)?;
                    let handle = i.volume.create(parent, &name, false);
                    i.done_with(parent, transient);
                    let handle = handle?;
                    let created = i.volume.stat(handle).map(|s| s.created).unwrap_or(0);
                    i.users.insert(handle, 1);
                    Ok(i.add(made(handle, false, mix(by_name, created))))
                }
                Err(e) => Err(e),
            }
        });
        (r.map(Resource::new_own).map_err(Into::into),)
    }

    fn set_size(&self, rep: u32, size: u64) -> (Plain<()>,) {
        let r = self.inner.with(|i| {
            let d = i.desc(rep)?;
            if d.folder {
                return Err(Errno::IsDirectory);
            }
            if d.read_only {
                return Err(Errno::ReadOnly);
            }
            if !d.write {
                return Err(Errno::BadDescriptor);
            }
            i.volume.truncate(d.handle, size)
        });
        (r.map_err(Into::into),)
    }

    fn sync(&self, rep: u32) -> (Plain<()>,) {
        let r = self.inner.with(|i| {
            i.desc(rep)?;
            i.volume.sync()
        });
        (r.map_err(Into::into),)
    }

    fn create_directory_at(&self, rep: u32, path: &str) -> (Plain<()>,) {
        let r = self.inner.with(|i| -> Result<(), Errno> {
            let base = i.desc(rep)?;
            Inner::changeable(&base)?;
            let path = parse(path)?;
            // `.` is the folder itself, which is there.
            if path.names.is_empty() {
                return Err(Errno::Exist);
            }
            let (parent, transient, name) = i.parent(&base, &path)?;
            let made = i.volume.create(parent, &name, true);
            i.done_with(parent, transient);
            i.volume.release(made?);
            Ok(())
        });
        (r.map_err(Into::into),)
    }

    /// Removes a file (`folder` false) or a folder (true); the other kind is the error that POSIX gives.
    fn remove_at(&self, rep: u32, path: &str, folder: bool) -> (Plain<()>,) {
        let r = self.inner.with(|i| {
            let base = i.desc(rep)?;
            Inner::changeable(&base)?;
            let path = parse(path)?;
            if path.names.is_empty() {
                return Err(Errno::Invalid);
            }
            let found = i.stat_of(&base, &path)?;
            if found.folder != folder {
                return Err(if folder { Errno::NotDirectory } else { Errno::IsDirectory });
            }
            let (parent, transient, name) = i.parent(&base, &path)?;
            let r = i.volume.remove(parent, &name);
            i.done_with(parent, transient);
            r
        });
        (r.map_err(Into::into),)
    }

    fn rename_at(&self, rep: u32, old: &str, to: u32, new: &str) -> (Plain<()>,) {
        let r = self.inner.with(|i| {
            let from = i.desc(rep)?;
            let into = i.desc(to)?;
            Inner::changeable(&from)?;
            Inner::changeable(&into)?;
            let old = parse(old)?;
            let new = parse(new)?;
            if old.names.is_empty() || new.names.is_empty() {
                return Err(Errno::Invalid);
            }
            // What is moved must be there; what it is moved over, if there is one, is a file replaced by a file in one transaction. A folder
            // is never taken over (`exist`), a file does not take the place of a folder, nor a folder that of a file.
            let source = i.stat_of(&from, &old)?;
            let target = match i.stat_of(&into, &new) {
                Ok(t) => Some(t),
                Err(Errno::NoEntry) => None,
                Err(e) => return Err(e),
            };
            let over = match target {
                None => false,
                Some(t) if source.folder && !t.folder => return Err(Errno::NotDirectory),
                Some(t) if !source.folder && t.folder => return Err(Errno::IsDirectory),
                Some(t) if t.folder => return Err(Errno::Exist),
                Some(_) => true,
            };
            let (from_dir, from_transient, from_name) = i.parent(&from, &old)?;
            let to_dir = i.parent(&into, &new);
            let (to_dir, to_transient, to_name) = match to_dir {
                Ok(t) => t,
                Err(e) => {
                    i.done_with(from_dir, from_transient);
                    return Err(e);
                }
            };
            let r = if from_dir == to_dir && from_name == to_name {
                // The same name: nothing to do.
                Ok(())
            } else if over {
                i.volume.rename_over(from_dir, &from_name, to_dir, &to_name)
            } else {
                i.volume.rename(from_dir, &from_name, to_dir, &to_name)
            };
            i.done_with(to_dir, to_transient);
            i.done_with(from_dir, from_transient);
            r
        });
        (r.map_err(Into::into),)
    }

    fn same(&self, rep: u32, other: u32) -> (bool,) {
        (self.inner.with(|i| match (i.desc(rep), i.desc(other)) {
            (Ok(a), Ok(b)) => a.ident == b.ident,
            _ => false,
        }),)
    }

    fn metadata_hash(&self, rep: u32) -> (Plain<MetadataHashValue>,) {
        (self.inner.with(|i| i.desc(rep)).map(|d| hash_value(d.ident)).map_err(Into::into),)
    }

    /// The hash of a name that is there.
    fn metadata_hash_at(&self, rep: u32, path: &str) -> (Plain<MetadataHashValue>,) {
        let r = self.inner.with(|i| {
            let d = i.desc(rep)?;
            if !d.folder {
                return Err(Errno::NotDirectory);
            }
            let path = parse(path)?;
            let found = i.stat_of(&d, &path)?;
            if path.names.is_empty() {
                return Ok(hash_value(d.ident));
            }
            Ok(hash_value(mix(ident_of(d.ident, &path.names), found.created)))
        });
        (r.map_err(Into::into),)
    }

    fn ok(&self, rep: u32) -> (Plain<()>,) {
        (self.inner.with(|i| i.desc(rep)).map(|_| ()).map_err(Into::into),)
    }

    fn unsupported<T>(&self, rep: u32) -> (Plain<T>,) {
        (self.inner.with(|i| i.desc(rep)).map_err(ErrorCode::from).and_then(|_| Err(ErrorCode::Unsupported)),)
    }
}

// ---- Streams -----------------------------------------------------------------------------------------------------------------

fn finished(ended: &Arc<Ended>) -> Option<Plain<()>> {
    if ended.closed.load(Acquire) {
        return Some(if ended.failed.load(Relaxed) { Err(Errno::from_number(ended.code.load(Relaxed)).into()) } else { Ok(()) });
    }
    None
}

fn fail(ended: &Ended, e: Errno) {
    ended.code.store(e.number(), Relaxed);
    ended.failed.store(true, Relaxed);
}

/// The future that comes with a stream: ready, with how it went, once the stream is dropped.
struct Finish(Arc<Ended>);

impl<D> FutureProducer<D> for Finish {
    type Item = Plain<()>;

    fn poll_produce(self: Pin<&mut Self>, cx: &mut Context<'_>, _: StoreContextMut<D>, finish: bool) -> Poll<Result<Option<Plain<()>>>> {
        if let Some(r) = finished(&self.0) {
            return Poll::Ready(Ok(Some(r)));
        }
        if finish {
            return Poll::Ready(Ok(None));
        }
        self.0.with_waker(|w| *w = Some(cx.waker().clone()));
        Poll::Pending
    }
}

/// Gives a component the bytes of a file, from an offset, [`STEP`] at most at a time.
struct FileReads {
    fs: Arc<Fs>,
    handle: u64,
    offset: u64,
    /// Why nothing can be read, found when the stream was made.
    refused: Option<Errno>,
    ended: Arc<Ended>,
}

impl Drop for FileReads {
    fn drop(&mut self) {
        let handle = self.handle;
        self.fs.inner.with(|i| i.release(handle));
        self.ended.close();
    }
}

impl<D> StreamProducer<D> for FileReads {
    type Item = u8;
    type Buffer = VecBuffer<u8>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        destination: Destination<'a, u8, VecBuffer<u8>>,
        _finish: bool,
    ) -> Poll<Result<StreamResult>> {
        let this = self.get_mut();
        if let Some(e) = this.refused {
            fail(&this.ended, e);
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        if destination.remaining(store.as_context_mut()) == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let mut destination = destination.as_direct(store, STEP);
        let room = destination.remaining();
        let n = room.len().min(STEP);
        let (fs, handle, offset) = (this.fs.clone(), this.handle, this.offset);
        match fs.inner.with(|i| i.volume.read(handle, offset, &mut room[..n])) {
            Ok(0) => Poll::Ready(Ok(StreamResult::Dropped)),
            Ok(k) => {
                this.offset += k as u64;
                destination.mark_written(k);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Err(e) => {
                fail(&this.ended, e);
                Poll::Ready(Ok(StreamResult::Dropped))
            }
        }
    }
}

/// Takes the bytes a component writes, to a file at an offset or at its end, [`STEP`] at most at a time.
struct FileWrites {
    fs: Arc<Fs>,
    handle: u64,
    offset: u64,
    append: bool,
    refused: Option<Errno>,
    ended: Arc<Ended>,
}

impl Drop for FileWrites {
    fn drop(&mut self) {
        let handle = self.handle;
        self.fs.inner.with(|i| i.release(handle));
        self.ended.close();
    }
}

impl<D> StreamConsumer<D> for FileWrites {
    type Item = u8;

    fn poll_consume(self: Pin<&mut Self>, _: &mut Context<'_>, store: StoreContextMut<D>, source: Source<u8>, _finish: bool) -> Poll<Result<StreamResult>> {
        let this = self.get_mut();
        if let Some(e) = this.refused {
            fail(&this.ended, e);
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        let mut source = source.as_direct(store);
        let bytes = source.remaining();
        if bytes.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let n = bytes.len().min(STEP);
        let (fs, handle, offset, append) = (this.fs.clone(), this.handle, this.offset, this.append);
        let r = fs.inner.with(|i| if append { i.volume.append(handle, &bytes[..n]) } else { i.volume.write(handle, offset, &bytes[..n]) });
        match r {
            Ok(()) => {
                this.offset += n as u64;
                source.mark_read(n);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Err(e) => {
                fail(&this.ended, e);
                Poll::Ready(Ok(StreamResult::Dropped))
            }
        }
    }
}

/// Gives a component the entries of a folder, a few at a time, as many as it has room for.
struct DirReads {
    fs: Arc<Fs>,
    handle: u64,
    after: Vec<u8>,
    done: bool,
    refused: Option<Errno>,
    ended: Arc<Ended>,
}

impl Drop for DirReads {
    fn drop(&mut self) {
        let handle = self.handle;
        self.fs.inner.with(|i| i.release(handle));
        self.ended.close();
    }
}

impl<D> StreamProducer<D> for DirReads {
    type Item = DirectoryEntry;
    type Buffer = VecBuffer<DirectoryEntry>;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        mut destination: Destination<'a, DirectoryEntry, VecBuffer<DirectoryEntry>>,
        _finish: bool,
    ) -> Poll<Result<StreamResult>> {
        let this = self.get_mut();
        if let Some(e) = this.refused {
            fail(&this.ended, e);
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        let room = destination.remaining(store.as_context_mut());
        if room == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let most = room.unwrap_or(MOST_ENTRIES).clamp(1, MOST_ENTRIES);
        let mut out: Vec<DirectoryEntry> = Vec::new();
        while out.len() < most && !this.done {
            let (fs, handle, after) = (this.fs.clone(), this.handle, core::mem::take(&mut this.after));
            let listed = fs.inner.with(|i| i.volume.list(handle, &after, most - out.len()));
            match listed {
                Ok((entries, next)) => {
                    for e in entries {
                        if e.name == crate::path::HIDDEN {
                            continue;
                        }
                        out.push(DirectoryEntry { kind: type_of(e.folder), name: e.name });
                    }
                    match next {
                        Some(next) => this.after = next,
                        None => this.done = true,
                    }
                }
                Err(e) => {
                    this.after = after;
                    fail(&this.ended, e);
                    return Poll::Ready(Ok(StreamResult::Dropped));
                }
            }
        }
        // More than the reader has room for (a batch from the service is longer): what does not fit is asked for again, from the
        // name before it.
        if out.len() > most {
            out.truncate(most);
            if let Some(last) = out.last() {
                this.after = last.name.clone().into_bytes();
                this.done = false;
            }
        }
        if out.is_empty() {
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        destination.set_buffer(VecBuffer::from(out));
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

// ---- The linker --------------------------------------------------------------------------------------------------------------

macro_rules! op {
    ($instance:expr, $fs:expr, $name:expr, $params:pat_param => $types:ty, |$f:ident| $body:expr) => {{
        let fs = $fs.clone();
        $instance.func_wrap_concurrent($name, move |_: &Accessor<()>, $params: $types| {
            let $f = fs.clone();
            Box::pin(async move { Ok($body) })
        })?
    }};
}

/// Defines `wasi:filesystem` for the names in `imports` that ask for it.
pub fn add_filesystem(linker: &mut Linker<()>, imports: &[String], fs: &Arc<Fs>) -> Result<()> {
    for name in imports {
        if name.starts_with(PREOPENS) {
            let f = fs.clone();
            let mut i = linker.instance(name)?;
            // `preopens` uses the type of `types`: an import that is equal to it. Left out, the stub that unknown imports get makes
            // another type for it, and the two are "mismatched resource types". Said here, it is the same one.
            let g = fs.clone();
            i.resource("descriptor", ResourceType::host::<Descriptor>(), move |_, rep| {
                g.forget(rep);
                Ok(())
            })?;
            i.func_wrap("get-directories", move |_, (): ()| Ok((f.directories()?,)))?;
        } else if name.starts_with(TYPES) {
            let mut i = linker.instance(name)?;
            let f = fs.clone();
            i.resource("descriptor", ResourceType::host::<Descriptor>(), move |_, rep| {
                f.forget(rep);
                Ok(())
            })?;
            add_types(&mut i, fs)?;
        }
    }
    Ok(())
}

fn add_types(i: &mut wasmtime::component::LinkerInstance<'_, ()>, fs: &Arc<Fs>) -> Result<()> {
    type D = Resource<Descriptor>;
    op!(i, fs, "[method]descriptor.get-type", (this,) => (D,), |f| f.get_type(this.rep()));
    op!(i, fs, "[method]descriptor.get-flags", (this,) => (D,), |f| f.get_flags(this.rep()));
    op!(i, fs, "[method]descriptor.stat", (this,) => (D,), |f| f.stat(this.rep()));
    op!(i, fs, "[method]descriptor.stat-at", (this, _flags, path) => (D, PathFlags, String), |f| f.stat_at(this.rep(), &path));
    op!(i, fs, "[method]descriptor.open-at", (this, _p, path, open, flags) => (D, PathFlags, String, OpenFlags, DescriptorFlags), |f| f.open_at(this.rep(), &path, open, flags));
    op!(i, fs, "[method]descriptor.set-size", (this, size) => (D, u64), |f| f.set_size(this.rep(), size));
    op!(i, fs, "[method]descriptor.sync", (this,) => (D,), |f| f.sync(this.rep()));
    op!(i, fs, "[method]descriptor.sync-data", (this,) => (D,), |f| f.sync(this.rep()));
    op!(i, fs, "[method]descriptor.advise", (this, _offset, _length, _advice) => (D, u64, u64, Advice), |f| f.ok(this.rep()));
    op!(i, fs, "[method]descriptor.create-directory-at", (this, path) => (D, String), |f| f.create_directory_at(this.rep(), &path));
    op!(i, fs, "[method]descriptor.remove-directory-at", (this, path) => (D, String), |f| f.remove_at(this.rep(), &path, true));
    op!(i, fs, "[method]descriptor.unlink-file-at", (this, path) => (D, String), |f| f.remove_at(this.rep(), &path, false));
    op!(i, fs, "[method]descriptor.rename-at", (this, old, to, new) => (D, String, D, String), |f| f.rename_at(this.rep(), &old, to.rep(), &new));
    op!(i, fs, "[method]descriptor.metadata-hash", (this,) => (D,), |f| f.metadata_hash(this.rep()));
    op!(i, fs, "[method]descriptor.metadata-hash-at", (this, _p, path) => (D, PathFlags, String), |f| f.metadata_hash_at(this.rep(), &path));
    op!(i, fs, "[method]descriptor.is-same-object", (this, other) => (D, D), |f| f.same(this.rep(), other.rep()));
    // What the service cannot do.
    op!(i, fs, "[method]descriptor.set-times", (this, _a, _m) => (D, NewTimestamp, NewTimestamp), |f| f.unsupported::<()>(this.rep()));
    op!(i, fs, "[method]descriptor.set-times-at", (this, _p, _path, _a, _m) => (D, PathFlags, String, NewTimestamp, NewTimestamp), |f| f.unsupported::<()>(this.rep()));
    op!(i, fs, "[method]descriptor.link-at", (this, _p, _old, _d, _new) => (D, PathFlags, String, D, String), |f| f.unsupported::<()>(this.rep()));
    op!(i, fs, "[method]descriptor.symlink-at", (this, _old, _new) => (D, String, String), |f| f.unsupported::<()>(this.rep()));
    op!(i, fs, "[method]descriptor.readlink-at", (this, _path) => (D, String), |f| f.unsupported::<String>(this.rep()));

    // Plain functions in the WIT: they make a stream and its future, and return.
    let f = fs.clone();
    i.func_wrap("[method]descriptor.read-via-stream", move |mut store: StoreContextMut<()>, (this, offset): (D, u64)| {
        let ended = Arc::new(Ended::default());
        let found = f.inner.with(|i| {
            let d = i.desc(this.rep())?;
            if d.folder {
                return Err(Errno::IsDirectory);
            }
            if !d.read {
                return Err(Errno::BadDescriptor);
            }
            i.retain(d.handle);
            Ok(d.handle)
        });
        // No handle of the service is 0: a producer that was refused gives none up.
        let (handle, refused) = match found {
            Ok(h) => (h, None),
            Err(e) => (0, Some(e)),
        };
        let reads = FileReads { fs: f.clone(), handle, offset, refused, ended: ended.clone() };
        let stream = StreamReader::new(&mut store, reads)?;
        let future: FutureReader<Plain<()>> = FutureReader::new(&mut store, Finish(ended))?;
        Ok(((stream, future),))
    })?;
    let f = fs.clone();
    i.func_wrap("[method]descriptor.write-via-stream", move |mut store: StoreContextMut<()>, (this, data, offset): (D, StreamReader<u8>, u64)| {
        writes(&f, &mut store, this.rep(), data, offset, false)
    })?;
    let f = fs.clone();
    i.func_wrap("[method]descriptor.append-via-stream", move |mut store: StoreContextMut<()>, (this, data): (D, StreamReader<u8>)| {
        writes(&f, &mut store, this.rep(), data, 0, true)
    })?;
    let f = fs.clone();
    i.func_wrap("[method]descriptor.read-directory", move |mut store: StoreContextMut<()>, (this,): (D,)| {
        let ended = Arc::new(Ended::default());
        let found = f.inner.with(|i| {
            let d = i.desc(this.rep())?;
            if !d.folder {
                return Err(Errno::NotDirectory);
            }
            i.retain(d.handle);
            Ok(d.handle)
        });
        let (handle, refused) = match found {
            Ok(h) => (h, None),
            Err(e) => (0, Some(e)),
        };
        let dir = DirReads { fs: f.clone(), handle, after: Vec::new(), done: false, refused, ended: ended.clone() };
        let stream = StreamReader::new(&mut store, dir)?;
        let future: FutureReader<Plain<()>> = FutureReader::new(&mut store, Finish(ended))?;
        Ok(((stream, future),))
    })?;
    Ok(())
}

fn writes(f: &Arc<Fs>, store: &mut StoreContextMut<()>, rep: u32, data: StreamReader<u8>, offset: u64, append: bool) -> Result<(FutureReader<Plain<()>>,)> {
    let ended = Arc::new(Ended::default());
    let found = f.inner.with(|i| {
        let d = i.desc(rep)?;
        if d.folder {
            return Err(Errno::IsDirectory);
        }
        if d.read_only {
            return Err(Errno::ReadOnly);
        }
        if !d.write {
            return Err(Errno::BadDescriptor);
        }
        i.retain(d.handle);
        Ok(d.handle)
    });
    let (handle, refused) = match found {
        Ok(h) => (h, None),
        Err(e) => (0, Some(e)),
    };
    let sink = FileWrites { fs: f.clone(), handle, offset, append, refused, ended: ended.clone() };
    data.pipe(&mut *store, sink)?;
    let future: FutureReader<Plain<()>> = FutureReader::new(&mut *store, Finish(ended))?;
    Ok((future,))
}
