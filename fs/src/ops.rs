//! Files and directories: handles, rights, and the operations of a
//! transaction (`docs/filesystem.md` sections 5, 10 and 11).
//!
//! A [`Handle`] names an object and carries rights. The only way to get one
//! is from another: the root's, by walking down with `lookup`, by creating.
//! Nothing walks up, and a derived handle never has more rights than its
//! source. Sessions, grants that can be revoked, and deadlines are the file
//! service's (stage F3); the core has the data model only.

use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;
use crate::device::BlockDevice;
use crate::format::{
    ATTR_MAX, CHUNK_SHIFT_DEFAULT, CHUNK_SHIFT_MAX, CHUNK_SHIFT_MIN, FILE_MAX, INLINE_MAX, Kind, OBJECT_INLINE,
    OBJECT_NEVER_PURGE, OBJECT_NO_HISTORY, ObjectRecord, chunk_key, entry_decode, entry_encode, item, name_ok, object_key, object_key_parts, VERSION_2,
};
use crate::fs::{Fs, ROOT, Reading, Src, Txn};

/// What a handle allows (`docs/filesystem.md` 11.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights(pub u16);

impl Rights {
    /// Read content and attributes.
    pub const READ: Self = Self(1 << 0);
    /// Change content, truncate, set attributes.
    pub const WRITE: Self = Self(1 << 1);
    /// Add to the end of a file.
    pub const APPEND: Self = Self(1 << 2);
    /// Open a name below a directory.
    pub const LOOKUP: Self = Self(1 << 3);
    /// Enumerate a directory.
    pub const LIST: Self = Self(1 << 4);
    /// Add entries.
    pub const CREATE: Self = Self(1 << 5);
    /// Remove entries.
    pub const REMOVE: Self = Self(1 << 6);
    /// Open older commits.
    pub const HISTORY: Self = Self(1 << 7);
    /// Map content (not used by the core).
    pub const MAP: Self = Self(1 << 8);
    /// Pass a derived handle on (not used by the core).
    pub const GRANT: Self = Self(1 << 9);
    /// Retention, pins, policy.
    pub const ADMIN: Self = Self(1 << 10);
    /// Every right.
    pub const ALL: Self = Self((1 << 11) - 1);
    /// The rights that change something.
    pub const CHANGING: Self = Self(Self::WRITE.0 | Self::APPEND.0 | Self::CREATE.0 | Self::REMOVE.0);

    /// Both sets.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// Whether every right of `other` is here.
    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    /// The rights in both.
    pub const fn and(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
    /// These rights without `other`'s.
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// What a file is marked as (`docs/filesystem-format.md` 6.1; the owner's
/// decisions 12p and 12q of `docs/review-2026-12-15.md`). A file with
/// neither mark has history and can be purged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileFlags(pub u8);

impl FileFlags {
    /// Neither mark.
    pub const NONE: Self = Self(0);
    /// Keep no history: only the current content exists. What is written
    /// over or removed is freed at the next checkpoint, and no older commit
    /// can read the file. On version 1 the mark is chosen when the file is
    /// made. On version 2 [`Fs::set_no_history`] can set it later.
    pub const NO_HISTORY: Self = Self(1 << 0);
    /// Never purge. On version 1 a commit that alone holds a version of the
    /// file is not dropped, neither to make room nor by retention. On version
    /// 2 the mark keeps that version of the file; dropping a snapshot does
    /// not answer [`Error::NeverPurge`].
    pub const NEVER_PURGE: Self = Self(1 << 1);
    /// Both marks.
    pub const ALL: Self = Self(3);

    /// Both sets.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// Whether every mark of `other` is here.
    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    pub(crate) fn of(record: &ObjectRecord) -> Self {
        let mut out = 0;
        if record.no_history() {
            out |= Self::NO_HISTORY.0;
        }
        if record.never_purge() {
            out |= Self::NEVER_PURGE.0;
        }
        Self(out)
    }
    fn bits(self) -> u16 {
        let mut out = 0;
        if self.has(Self::NO_HISTORY) {
            out |= OBJECT_NO_HISTORY;
        }
        if self.has(Self::NEVER_PURGE) {
            out |= OBJECT_NEVER_PURGE;
        }
        out
    }
}

/// An object, and what its holder may do with it. A handle with a fixed
/// commit reads the object as it was then and changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle {
    pub(crate) object: u64,
    pub(crate) kind: Kind,
    pub(crate) rights: Rights,
    pub(crate) at: Option<u64>,
}

impl Handle {
    /// The object's id: the same object in every commit, never reused.
    pub fn id(&self) -> u64 {
        self.object
    }
    /// File or directory.
    pub fn kind(&self) -> Kind {
        self.kind
    }
    /// What the handle allows.
    pub fn rights(&self) -> Rights {
        self.rights
    }
    /// The commit the handle is fixed at, if it is.
    pub fn commit(&self) -> Option<u64> {
        self.at
    }
    /// Whether it names the volume's top folder.
    pub fn is_top(&self) -> bool {
        self.object == ROOT
    }
    /// This handle for an object that is not there and never will be: every use
    /// of it finds nothing. For a holder whose object was lost before it was
    /// written ([`Fs::has_made`]).
    pub fn gone(&self) -> Self {
        Self {
            object: u64::MAX,
            ..*self
        }
    }
    /// A handle to the same object with no right this one lacks.
    pub fn derive(&self, rights: Rights) -> Self {
        Self {
            rights: self.rights.and(rights),
            ..*self
        }
    }
    fn need(&self, rights: Rights) -> Result<(), Error> {
        if self.rights.has(rights) { Ok(()) } else { Err(Error::Denied) }
    }
    fn dir(&self) -> Result<(), Error> {
        if self.kind == Kind::Dir { Ok(()) } else { Err(Error::NotDir) }
    }
    fn file(&self) -> Result<(), Error> {
        if self.kind == Kind::File { Ok(()) } else { Err(Error::IsDir) }
    }
}

/// What `stat` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// The object's id.
    pub id: u64,
    /// File or directory.
    pub kind: Kind,
    /// Bytes in a file; 0 for a directory.
    pub size: u64,
    /// Names that hold a file.
    pub links: u32,
    /// The commit that created it.
    pub created: u64,
    /// The commit that last changed it.
    pub changed: u64,
    /// A file's chunk size in bytes; 0 for a directory.
    pub chunk_size: u64,
    /// A file's marks.
    pub flags: FileFlags,
}

/// One name in a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// The name.
    pub name: String,
    /// The object's id.
    pub id: u64,
    /// File or directory.
    pub kind: Kind,
}

/// The most bytes one `read` answers.
pub const READ_MAX: usize = 16 << 20;

fn utf8(bytes: &[u8]) -> Result<String, Error> {
    core::str::from_utf8(bytes)
        .map(Into::into)
        .map_err(|_| Error::Corrupt("a name is not UTF-8"))
}

impl<D: BlockDevice> Fs<D> {
    /// The root directory of the head, with every right.
    pub fn root(&self) -> Handle {
        Handle {
            object: ROOT,
            kind: Kind::Dir,
            rights: Rights::ALL,
            at: None,
        }
    }

    /// What an operation in `txn` answered. A transaction sees what it has
    /// changed over the pool as it is now: another commit can leave the two
    /// not fitting together, as a record that says a file is inline over a
    /// file that is no longer. That is a lost race, which its commit would
    /// report, and not damage: `Conflict`. Damage that a transaction meets
    /// with nothing it depends on changed stays `Corrupt`.
    fn overtaken<T>(&self, txn: Option<&Txn>, out: Result<T, Error>) -> Result<T, Error> {
        match (out, txn) {
            (Err(Error::Corrupt(_)), Some(txn)) if self.log.overtaken(txn) => Err(Error::Conflict),
            (out, _) => out,
        }
    }

    fn src<'a>(&mut self, txn: Option<&'a mut Txn>, handle: &Handle) -> Result<Src<'a>, Error> {
        match (handle.at, txn) {
            (Some(sequence), _) => Ok(Src::At(self.commit_record(sequence)?.tree)),
            (None, Some(txn)) => Ok(Src::Txn(txn)),
            (None, None) => Ok(Src::Head),
        }
    }

    pub(crate) fn record(&mut self, src: &mut Src<'_>, object: u64) -> Result<ObjectRecord, Error> {
        let bytes = self.item(src, &object_key(object, item::RECORD, &[]))?.ok_or(Error::NotFound)?;
        crate::format::decode_object(self.version, &bytes)
    }

    /// The record of the object a handle names, which must still be what the
    /// handle says it is.
    fn held(&mut self, src: &mut Src<'_>, handle: &Handle) -> Result<ObjectRecord, Error> {
        let record = self.record(src, handle.object)?;
        if record.kind != handle.kind {
            return Err(Error::Corrupt("an object changed kind"));
        }
        Ok(record)
    }

    fn entry(&mut self, src: &mut Src<'_>, dir: u64, name: &str) -> Result<Option<(u64, Kind)>, Error> {
        match self.item(src, &object_key(dir, item::ENTRY, name.as_bytes()))? {
            Some(bytes) => entry_decode(&bytes).map(Some),
            None => Ok(None),
        }
    }

    fn save(&mut self, src: &mut Src<'_>, object: u64, record: &ObjectRecord) -> Result<(), Error> {
        src.txn()?.update(object_key(object, item::RECORD, &[]), record.encode());
        Ok(())
    }

    /// Saves a record whose object changed: it carries the sequence number
    /// of the commit the change will be in.
    fn touch(&mut self, src: &mut Src<'_>, object: u64, record: &mut ObjectRecord) -> Result<(), Error> {
        let next = self.next();
        let file = self.version == VERSION_2 && record.kind == Kind::File;
        // Its bytes are this transaction's already: they stay so when another
        // commit came between.
        if file && src.txn()?.stamps.contains_key(&object) && record.content == record.changed {
            record.content = next;
        }
        record.changed = next;
        src.txn()?.stamps.entry(object).or_insert(false);
        self.save(src, object, record)
    }

    /// The handle of the object at `path` below `dir`: names separated by
    /// `/`, walked downward only. There is no `..` and no leading `/`.
    pub fn lookup(&mut self, mut txn: Option<&mut Txn>, dir: &Handle, path: &str) -> Result<Handle, Error> {
        let out = self.lookup_in(txn.as_deref_mut(), dir, path);
        self.overtaken(txn.as_deref(), out)
    }

    fn lookup_in(&mut self, txn: Option<&mut Txn>, dir: &Handle, path: &str) -> Result<Handle, Error> {
        dir.need(Rights::LOOKUP)?;
        let mut src = self.src(txn, dir)?;
        let mut at = *dir;
        for name in path.split('/') {
            if !name_ok(name) {
                return Err(Error::InvalidName);
            }
            at.dir()?;
            let (object, kind) = self.entry(&mut src, at.object, name)?.ok_or(Error::NotFound)?;
            at = Handle { object, kind, ..at };
        }
        Ok(at)
    }

    fn create(&mut self, txn: &mut Txn, dir: &Handle, name: &str, kind: Kind, chunk_shift: u8, flags: FileFlags) -> Result<Handle, Error> {
        let out = self.create_in(txn, dir, name, kind, chunk_shift, flags);
        self.overtaken(Some(txn), out)
    }

    fn create_in(&mut self, txn: &mut Txn, dir: &Handle, name: &str, kind: Kind, chunk_shift: u8, flags: FileFlags) -> Result<Handle, Error> {
        self.writable()?;
        dir.need(Rights::CREATE)?;
        dir.dir()?;
        if flags.0 & !FileFlags::ALL.0 != 0 {
            return Err(Error::InvalidArgument);
        }
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        let mut src = self.src(Some(txn), dir)?;
        self.held(&mut src, dir)?;
        if self.entry(&mut src, dir.object, name)?.is_some() {
            return Err(Error::Exists);
        }
        let object = self.next_id;
        self.next_id = object.checked_add(1).ok_or(Error::TooLarge)?;
        let record = ObjectRecord {
            kind,
            chunk_shift,
            flags: flags.bits(),
            links: 1,
            size: 0,
            created: self.next(),
            changed: self.next(),
            parent: if kind == Kind::Dir { dir.object } else { 0 },
            content: if self.version == crate::format::VERSION_2 && kind == Kind::File { self.next() } else { 0 },
        };
        let txn = src.txn()?;
        txn.flagged |= flags != FileFlags::NONE;
        txn.stamps.insert(object, true);
        txn.put(object_key(object, item::RECORD, &[]), record.encode());
        txn.put(object_key(dir.object, item::ENTRY, name.as_bytes()), entry_encode(object, kind));
        Ok(Handle { object, kind, ..*dir })
    }

    /// Creates an empty file named `name` in `dir`, with the default chunk
    /// size (128 KiB).
    pub fn create_file(&mut self, txn: &mut Txn, dir: &Handle, name: &str) -> Result<Handle, Error> {
        self.create(txn, dir, name, Kind::File, CHUNK_SHIFT_DEFAULT, FileFlags::NONE)
    }

    /// Creates an empty file whose chunks are `1 << chunk_shift` bytes, 4 KiB
    /// to 1 MiB: small for a file rewritten in place, large for media.
    pub fn create_file_with(&mut self, txn: &mut Txn, dir: &Handle, name: &str, chunk_shift: u8) -> Result<Handle, Error> {
        if !(CHUNK_SHIFT_MIN..=CHUNK_SHIFT_MAX).contains(&chunk_shift) {
            return Err(Error::InvalidArgument);
        }
        self.create(txn, dir, name, Kind::File, chunk_shift, FileFlags::NONE)
    }

    /// Creates an empty file with marks: [`FileFlags::NO_HISTORY`] for a
    /// log, a cache or a temporary file, [`FileFlags::NEVER_PURGE`] for data
    /// whose versions must outlive the dropping of history. On version 1
    /// `NO_HISTORY` can be chosen only here: every commit that holds the file
    /// then says so. On version 2 [`Fs::set_no_history`] can set it later.
    pub fn create_file_flagged(&mut self, txn: &mut Txn, dir: &Handle, name: &str, chunk_shift: u8, flags: FileFlags) -> Result<Handle, Error> {
        if !(CHUNK_SHIFT_MIN..=CHUNK_SHIFT_MAX).contains(&chunk_shift) {
            return Err(Error::InvalidArgument);
        }
        self.create(txn, dir, name, Kind::File, chunk_shift, flags)
    }

    /// Sets or clears a file's [`FileFlags::NEVER_PURGE`] mark: the file is
    /// then kept, or no longer. Setting needs `WRITE`, clearing `WRITE` and
    /// `HISTORY`. A kept file is not removed, and no version of it is given
    /// up, from before the mark or after (`docs/filesystem-format.md` 6.1).
    pub fn set_never_purge(&mut self, txn: &mut Txn, file: &Handle, on: bool) -> Result<(), Error> {
        let out = self.set_never_purge_in(txn, file, on);
        self.overtaken(Some(txn), out)
    }

    fn set_never_purge_in(&mut self, txn: &mut Txn, file: &Handle, on: bool) -> Result<(), Error> {
        self.writable()?;
        file.file()?;
        // Taking the mark away lets the history be given up, so it takes
        // the right to the history too.
        file.need(Rights::WRITE)?;
        if !on {
            file.need(Rights::HISTORY)?;
        }
        // A handle fixed at a commit changes nothing.
        if file.at.is_some() {
            return Err(Error::Denied);
        }
        let mut src = self.src(Some(txn), file)?;
        let mut record = self.held(&mut src, file)?;
        if record.never_purge() == on {
            return Ok(());
        }
        record.flags ^= OBJECT_NEVER_PURGE;
        src.txn()?.flagged |= on;
        self.touch(&mut src, file.object, &mut record)
    }

    /// Sets [`FileFlags::NO_HISTORY`] on a file that already exists. One
    /// checkpoint: the current version keeps its bytes, past content is
    /// dropped, and an older name answers [`Error::NoHistory`]. Version 2
    /// only. Already set is a no-op.
    pub fn set_no_history(&mut self, txn: &mut Txn, file: &Handle) -> Result<(), Error> {
        let out = self.set_no_history_in(txn, file);
        self.overtaken(Some(txn), out)
    }

    fn set_no_history_in(&mut self, txn: &mut Txn, file: &Handle) -> Result<(), Error> {
        if self.version != crate::format::VERSION_2 {
            return Err(Error::InvalidArgument);
        }
        self.writable()?;
        file.file()?;
        file.need(Rights::WRITE)?;
        let mut src = self.src(Some(txn), file)?;
        let mut record = self.held(&mut src, file)?;
        if record.no_history() {
            return Ok(());
        }
        if record.never_purge() {
            return Err(Error::NeverPurge);
        }
        if record.inline() {
            self.spill(&mut src, file.object, &mut record)?;
        }
        record.flags |= OBJECT_NO_HISTORY;
        record.flags &= !OBJECT_INLINE;
        record.content = self.next();
        src.txn()?.forget.insert(file.object);
        src.txn()?.flagged = true;
        self.touch(&mut src, file.object, &mut record)
    }

    /// Creates an empty directory named `name` in `dir`.
    pub fn create_dir(&mut self, txn: &mut Txn, dir: &Handle, name: &str) -> Result<Handle, Error> {
        self.create(txn, dir, name, Kind::Dir, 0, FileFlags::NONE)
    }

    /// Deletes every item of an object but its record.
    fn erase(&mut self, src: &mut Src<'_>, object: u64, record: &ObjectRecord) -> Result<(), Error> {
        let attrs = self.items(src, &object_key(object, item::ATTR, &[]), &object_key(object, item::ATTR + 1, &[]))?;
        let chunks = if record.kind == Kind::File && !record.inline() {
            self.chunk_offsets(src, object, 0, usize::MAX)?
        } else {
            Vec::new()
        };
        let txn = src.txn()?;
        for (k, _) in attrs {
            txn.gone(k);
        }
        for offset in chunks {
            txn.gone(chunk_key(object, offset));
        }
        if record.inline() {
            txn.gone(object_key(object, item::INLINE, &[]));
        }
        Ok(())
    }

    /// Removes the name `name` from `dir`. A file goes with its last name;
    /// a directory must be empty. Every kept commit still holds what was
    /// removed (`docs/filesystem.md` section 7).
    pub fn remove(&mut self, txn: &mut Txn, dir: &Handle, name: &str) -> Result<(), Error> {
        let out = self.remove_in(txn, dir, name);
        self.overtaken(Some(txn), out)
    }

    fn remove_in(&mut self, txn: &mut Txn, dir: &Handle, name: &str) -> Result<(), Error> {
        self.writable()?;
        dir.need(Rights::REMOVE)?;
        dir.dir()?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        let mut src = self.src(Some(txn), dir)?;
        let (object, kind) = self.entry(&mut src, dir.object, name)?.ok_or(Error::NotFound)?;
        let mut record = self.record(&mut src, object).map_err(|_| Error::Corrupt("an entry names no object"))?;
        if record.kind != kind {
            return Err(Error::Corrupt("an entry names another kind"));
        }
        if kind == Kind::Dir {
            let low = object_key(object, item::ENTRY, &[]);
            let high = object_key(object, item::ENTRY + 1, &[]);
            if !self.entries_first(&mut src, &low, &high, 1)?.is_empty() {
                return Err(Error::NotEmpty);
            }
        }
        // A kept file keeps at least one of its names.
        if kind == Kind::File && record.links <= 1 && record.never_purge() {
            return Err(Error::NeverPurge);
        }
        if kind == Kind::File && record.links > 1 {
            record.links -= 1;
            self.touch(&mut src, object, &mut record)?;
        } else {
            self.erase(&mut src, object, &record)?;
            src.txn()?.gone(object_key(object, item::RECORD, &[]));
        }
        src.txn()?.gone(object_key(dir.object, item::ENTRY, name.as_bytes()));
        Ok(())
    }

    /// Moves the name `name` of `from` to `to_name` in `to`. Nothing is
    /// replaced: `Exists` if the new name is taken. A directory cannot move
    /// into itself.
    pub fn rename(&mut self, txn: &mut Txn, from: &Handle, name: &str, to: &Handle, to_name: &str) -> Result<(), Error> {
        let out = self.rename_in(txn, from, name, to, to_name);
        self.overtaken(Some(txn), out)
    }

    fn rename_in(&mut self, txn: &mut Txn, from: &Handle, name: &str, to: &Handle, to_name: &str) -> Result<(), Error> {
        self.writable()?;
        from.need(Rights::REMOVE)?;
        to.need(Rights::CREATE)?;
        from.dir()?;
        to.dir()?;
        if !name_ok(name) || !name_ok(to_name) {
            return Err(Error::InvalidName);
        }
        if from.at.is_some() || to.at.is_some() {
            return Err(Error::Denied);
        }
        // A name is a way to reach the object with its directory's rights,
        // and moving it must not add any (as for `link`; review of F3,
        // F-9). Within one directory nothing is added.
        if from.object != to.object && !from.rights.has(to.rights) {
            return Err(Error::Denied);
        }
        let mut src = Src::Txn(txn);
        self.held(&mut src, to)?;
        let (object, kind) = self.entry(&mut src, from.object, name)?.ok_or(Error::NotFound)?;
        if self.entry(&mut src, to.object, to_name)?.is_some() {
            return Err(Error::Exists);
        }
        if kind == Kind::Dir {
            // Walk up from the target: it must not be the directory moved or
            // below it.
            let mut at = to.object;
            let mut steps = 0u32;
            loop {
                if at == object {
                    return Err(Error::InvalidArgument);
                }
                if at == ROOT {
                    break;
                }
                at = self.record(&mut src, at)?.parent;
                steps += 1;
                if steps > 1 << 16 {
                    return Err(Error::Corrupt("directories form a loop"));
                }
            }
            let mut record = self.record(&mut src, object)?;
            record.parent = to.object;
            self.save(&mut src, object, &record)?;
        }
        let txn = src.txn()?;
        txn.gone(object_key(from.object, item::ENTRY, name.as_bytes()));
        txn.put(object_key(to.object, item::ENTRY, to_name.as_bytes()), entry_encode(object, kind));
        Ok(())
    }

    /// Gives a file another name, `name` in `dir`. The file's handle must
    /// carry every right the directory's does: a name is a way to reach the
    /// file with the directory's rights, and must not add any.
    pub fn link(&mut self, txn: &mut Txn, file: &Handle, dir: &Handle, name: &str) -> Result<(), Error> {
        let out = self.link_in(txn, file, dir, name);
        self.overtaken(Some(txn), out)
    }

    fn link_in(&mut self, txn: &mut Txn, file: &Handle, dir: &Handle, name: &str) -> Result<(), Error> {
        self.writable()?;
        dir.need(Rights::CREATE)?;
        dir.dir()?;
        file.file()?;
        if !file.rights.has(dir.rights) || file.at.is_some() {
            return Err(Error::Denied);
        }
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        let mut src = self.src(Some(txn), dir)?;
        self.held(&mut src, dir)?;
        let mut record = self.held(&mut src, file)?;
        if self.entry(&mut src, dir.object, name)?.is_some() {
            return Err(Error::Exists);
        }
        record.links = record.links.checked_add(1).ok_or(Error::TooLarge)?;
        self.touch(&mut src, file.object, &mut record)?;
        src.txn()?
            .put(object_key(dir.object, item::ENTRY, name.as_bytes()), entry_encode(file.object, Kind::File));
        Ok(())
    }

    fn inline_content(&mut self, src: &mut Src<'_>, object: u64, record: &ObjectRecord) -> Result<Vec<u8>, Error> {
        let content = self
            .item(src, &object_key(object, item::INLINE, &[]))?
            .ok_or(Error::Corrupt("an inline file has no content"))?;
        if content.len() as u64 != record.size {
            return Err(Error::Corrupt("an inline file's size"));
        }
        Ok(content)
    }

    /// Turns an inline file into a chunked one.
    fn spill(&mut self, src: &mut Src<'_>, object: u64, record: &mut ObjectRecord) -> Result<(), Error> {
        let content = self.inline_content(src, object, record)?;
        let txn = src.txn()?;
        txn.gone(object_key(object, item::INLINE, &[]));
        if !content.is_empty() {
            txn.data(chunk_key(object, 0), content);
        }
        record.flags &= !OBJECT_INLINE;
        Ok(())
    }

    fn write_at(&mut self, src: &mut Src<'_>, object: u64, record: &mut ObjectRecord, offset: u64, data: &[u8]) -> Result<(), Error> {
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| end <= FILE_MAX)
            .ok_or(Error::TooLarge)?;
        if data.is_empty() {
            return Ok(());
        }
        let size = record.size.max(end);
        // A file without history is never inline: its content would stay in
        // the tree nodes of older commits.
        if (record.inline() || record.size == 0) && size <= INLINE_MAX as u64 && !record.no_history() {
            let mut content = if record.inline() {
                self.inline_content(src, object, record)?
            } else {
                Vec::new()
            };
            content.resize(size as usize, 0);
            content[offset as usize..end as usize].copy_from_slice(data);
            src.txn()?.put(object_key(object, item::INLINE, &[]), content);
            record.flags |= OBJECT_INLINE;
        } else {
            if record.inline() {
                self.spill(src, object, record)?;
            }
            let chunk = record.chunk_size();
            let mut at = offset;
            let mut rest = data;
            while !rest.is_empty() {
                let base = at / chunk * chunk;
                let within = (at - base) as usize;
                let take = (chunk as usize - within).min(rest.len());
                let bytes = if within == 0 && take == chunk as usize {
                    rest[..take].to_vec()
                } else {
                    let mut bytes = self.chunk(src, object, base, chunk)?.unwrap_or_default();
                    if bytes.len() > chunk as usize {
                        return Err(Error::Corrupt("a chunk is larger than its file allows"));
                    }
                    if bytes.len() < within + take {
                        bytes.resize(within + take, 0);
                    }
                    bytes[within..within + take].copy_from_slice(&rest[..take]);
                    bytes
                };
                src.txn()?.data(chunk_key(object, base), bytes);
                at += take as u64;
                rest = &rest[take..];
            }
        }
        record.size = size;
        if self.version == crate::format::VERSION_2 {
            record.content = self.next();
        }
        self.touch(src, object, record)
    }

    /// Writes `data` at `offset`, growing the file if it ends later. A gap
    /// reads as zeros. A handle with `APPEND` and not `WRITE` may only write
    /// at the end.
    pub fn write(&mut self, txn: &mut Txn, file: &Handle, offset: u64, data: &[u8]) -> Result<(), Error> {
        let out = self.write_in(txn, file, offset, data);
        self.overtaken(Some(txn), out)
    }

    fn write_in(&mut self, txn: &mut Txn, file: &Handle, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.writable()?;
        file.file()?;
        if !file.rights.has(Rights::WRITE) {
            file.need(Rights::APPEND)?;
        }
        let mut src = self.src(Some(txn), file)?;
        let mut record = self.held(&mut src, file)?;
        if !file.rights.has(Rights::WRITE) && offset != record.size {
            return Err(Error::Denied);
        }
        self.write_at(&mut src, file.object, &mut record, offset, data)
    }

    /// Adds `data` at the end. Answers the offset it went to.
    pub fn append(&mut self, txn: &mut Txn, file: &Handle, data: &[u8]) -> Result<u64, Error> {
        let out = self.append_in(txn, file, data);
        self.overtaken(Some(txn), out)
    }

    fn append_in(&mut self, txn: &mut Txn, file: &Handle, data: &[u8]) -> Result<u64, Error> {
        self.writable()?;
        file.file()?;
        if !file.rights.has(Rights::WRITE) {
            file.need(Rights::APPEND)?;
        }
        let mut src = self.src(Some(txn), file)?;
        let mut record = self.held(&mut src, file)?;
        let offset = record.size;
        self.write_at(&mut src, file.object, &mut record, offset, data)?;
        Ok(offset)
    }

    /// Sets the file's size: cuts it, or extends it with zeros.
    pub fn truncate(&mut self, txn: &mut Txn, file: &Handle, size: u64) -> Result<(), Error> {
        let out = self.truncate_in(txn, file, size);
        self.overtaken(Some(txn), out)
    }

    fn truncate_in(&mut self, txn: &mut Txn, file: &Handle, size: u64) -> Result<(), Error> {
        self.writable()?;
        file.file()?;
        file.need(Rights::WRITE)?;
        if size > FILE_MAX {
            return Err(Error::TooLarge);
        }
        let mut src = self.src(Some(txn), file)?;
        let mut record = self.held(&mut src, file)?;
        let object = file.object;
        if size == record.size {
            return Ok(());
        }
        if record.inline() {
            if size == 0 {
                src.txn()?.gone(object_key(object, item::INLINE, &[]));
                record.flags &= !OBJECT_INLINE;
            } else if size <= INLINE_MAX as u64 {
                let mut content = self.inline_content(&mut src, object, &record)?;
                content.resize(size as usize, 0);
                src.txn()?.put(object_key(object, item::INLINE, &[]), content);
            } else {
                self.spill(&mut src, object, &mut record)?;
            }
        } else if size < record.size {
            for offset in self.chunk_offsets(&mut src, object, size, usize::MAX)? {
                src.txn()?.gone(chunk_key(object, offset));
            }
            let chunk = record.chunk_size();
            let base = size / chunk * chunk;
            if base != size {
                if let Some(mut bytes) = self.chunk(&mut src, object, base, chunk)? {
                    if bytes.len() as u64 > size - base {
                        bytes.truncate((size - base) as usize);
                        src.txn()?.cut_data(chunk_key(object, base), bytes);
                    }
                }
            }
        } else if record.size == 0 && size <= INLINE_MAX as u64 && !record.no_history() {
            src.txn()?.put(object_key(object, item::INLINE, &[]), alloc::vec![0; size as usize]);
            record.flags |= OBJECT_INLINE;
        }
        record.size = size;
        if self.version == crate::format::VERSION_2 {
            record.content = self.next();
        }
        self.touch(&mut src, object, &mut record)
    }

    /// For a change that drops too much to hold at once: the sizes to
    /// truncate `file` to on the way to `size`, ascending, the largest first
    /// to be used, so that none drops more than `most` chunks. Empty where
    /// the change itself drops no more.
    pub fn cuts_of(&mut self, mut txn: Option<&mut Txn>, file: &Handle, size: u64, most: usize) -> Result<Vec<u64>, Error> {
        let out = self.cuts_of_in(txn.as_deref_mut(), file, size, most);
        self.overtaken(txn.as_deref(), out)
    }

    fn cuts_of_in(&mut self, txn: Option<&mut Txn>, file: &Handle, size: u64, most: usize) -> Result<Vec<u64>, Error> {
        file.file()?;
        file.need(Rights::WRITE)?;
        let mut src = self.src(txn, file)?;
        let record = self.held(&mut src, file)?;
        self.cuts(&mut src, file.object, &record, size, most)
    }

    /// As [`Self::cuts_of`], of the file whose removal by `name` from `dir`
    /// would drop it: `None` for a folder and for a file with another name
    /// too. The handle answered is to truncate it with and nothing more (`WRITE`),
    /// for who may remove it.
    pub fn cuts_of_removed(
        &mut self,
        mut txn: Option<&mut Txn>,
        dir: &Handle,
        name: &str,
        most: usize,
    ) -> Result<Option<(Handle, Vec<u64>)>, Error> {
        let out = self.cuts_of_removed_in(txn.as_deref_mut(), dir, name, most);
        self.overtaken(txn.as_deref(), out)
    }

    #[allow(clippy::type_complexity)]
    fn cuts_of_removed_in(
        &mut self,
        txn: Option<&mut Txn>,
        dir: &Handle,
        name: &str,
        most: usize,
    ) -> Result<Option<(Handle, Vec<u64>)>, Error> {
        dir.need(Rights::REMOVE)?;
        dir.dir()?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        let mut src = self.src(txn, dir)?;
        let (object, kind) = self.entry(&mut src, dir.object, name)?.ok_or(Error::NotFound)?;
        let record = self.record(&mut src, object).map_err(|_| Error::Corrupt("an entry names no object"))?;
        // A kept file is not shortened ahead of a removal that is refused.
        if kind != Kind::File || record.links > 1 || record.never_purge() {
            return Ok(None);
        }
        let cuts = self.cuts(&mut src, object, &record, 0, most)?;
        Ok(Some((Handle { object, kind, rights: Rights::WRITE, at: dir.at }, cuts)))
    }

    fn cuts(&mut self, src: &mut Src<'_>, object: u64, record: &ObjectRecord, size: u64, most: usize) -> Result<Vec<u64>, Error> {
        if record.inline() || size >= record.size {
            return Ok(Vec::new());
        }
        self.chunk_marks(src, object, size, most)
    }

    /// Reads up to `length` bytes at `offset`: fewer at the end of the file,
    /// and never more than `READ_MAX` at once. Every byte answered was
    /// verified against its hash.
    pub fn read(&mut self, mut txn: Option<&mut Txn>, file: &Handle, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        let out = self.read_in(txn.as_deref_mut(), file, offset, length);
        self.overtaken(txn.as_deref(), out)
    }

    fn read_in(&mut self, txn: Option<&mut Txn>, file: &Handle, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        file.file()?;
        file.need(Rights::READ)?;
        self.read_content(txn, file, offset, length)
    }

    /// Supplies bytes for an eager read-only mapping of a fixed version.
    pub fn map_version(&mut self, file: &Handle, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        file.file()?;
        file.need(Rights::MAP)?;
        if file.at.is_none() || length == 0 || length > READ_MAX || offset.checked_add(length as u64).is_none() {
            return Err(Error::InvalidArgument);
        }
        self.read_content(None, file, offset, length)
    }

    /// Verified bytes for a pager fault. The pager must not expose this as
    /// ordinary READ. Live handles supply private first-touch copies and
    /// fixed handles follow the same withholding rules as eager mappings.
    pub fn map_chunk(&mut self, file: &Handle, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        file.file()?;
        file.need(Rights::MAP)?;
        if length > READ_MAX || offset.checked_add(length as u64).is_none() {
            return Err(Error::InvalidArgument);
        }
        self.read_content(None, file, offset, length)
    }

    fn read_content(
        &mut self,
        txn: Option<&mut Txn>,
        file: &Handle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, Error> {
        let mut src = self.src(txn, file)?;
        let record = self.held(&mut src, file)?;
        let gone = if file.at.is_some() {
            if self.version == crate::format::VERSION_2 {
                // The stub may predate the mark. The current record and key
                // `08` still withhold the bytes.
                self.content_withheld(file.object, &record)?
            } else {
                record.no_history()
            }
        } else {
            false
        };
        if gone {
            return Err(Error::NoHistory);
        }
        if offset >= record.size {
            return Ok(Vec::new());
        }
        let length = (length.min(READ_MAX) as u64).min(record.size - offset);
        let end = offset + length;
        if record.inline() {
            let content = self.inline_content(&mut src, file.object, &record)?;
            return Ok(content[offset as usize..end as usize].to_vec());
        }
        let mut out = alloc::vec![0; length as usize];
        let chunk = record.chunk_size();
        let reading = Reading { chunk, end, size: record.size };
        let mut base = offset / chunk * chunk;
        while base < end {
            if let Some(bytes) = self.chunk_bytes(&mut src, file.object, base, reading)? {
                // The part of the stored bytes that falls in [offset, end).
                let from = offset.max(base);
                let to = end.min(base + bytes.len() as u64);
                if from < to {
                    out[(from - offset) as usize..(to - offset) as usize]
                        .copy_from_slice(&bytes[(from - base) as usize..(to - base) as usize]);
                }
            }
            base += chunk;
        }
        Ok(out)
    }

    /// What the object is.
    pub fn stat(&mut self, mut txn: Option<&mut Txn>, handle: &Handle) -> Result<Stat, Error> {
        let out = self.stat_in(txn.as_deref_mut(), handle);
        self.overtaken(txn.as_deref(), out)
    }

    fn stat_in(&mut self, txn: Option<&mut Txn>, handle: &Handle) -> Result<Stat, Error> {
        let mut src = self.src(txn, handle)?;
        let record = self.held(&mut src, handle)?;
        Ok(Stat {
            id: handle.object,
            kind: record.kind,
            size: record.size,
            links: record.links,
            created: record.created,
            changed: record.changed,
            chunk_size: if record.kind == Kind::File { record.chunk_size() } else { 0 },
            flags: FileFlags::of(&record),
        })
    }

    /// What [`Self::stat`] says of the handle a [`Self::lookup`] of `entry`'s
    /// name in `dir` gives, where `entry` is from a [`Self::list`] of `dir`
    /// with nothing done since. Needs `LOOKUP`, as `lookup` does.
    pub fn stat_entry(&mut self, mut txn: Option<&mut Txn>, dir: &Handle, entry: &DirEntry) -> Result<Stat, Error> {
        let out = self.stat_entry_in(txn.as_deref_mut(), dir, entry);
        self.overtaken(txn.as_deref(), out)
    }

    fn stat_entry_in(&mut self, txn: Option<&mut Txn>, dir: &Handle, entry: &DirEntry) -> Result<Stat, Error> {
        dir.need(Rights::LOOKUP)?;
        self.stat(txn, &Handle { object: entry.id, kind: entry.kind, ..*dir })
    }

    /// The names in a directory, in byte order, after `after` if given, at
    /// most `limit` of them.
    pub fn list(&mut self, mut txn: Option<&mut Txn>, dir: &Handle, after: Option<&str>, limit: usize) -> Result<Vec<DirEntry>, Error> {
        let out = self.list_in(txn.as_deref_mut(), dir, after, limit);
        self.overtaken(txn.as_deref(), out)
    }

    fn list_in(&mut self, txn: Option<&mut Txn>, dir: &Handle, after: Option<&str>, limit: usize) -> Result<Vec<DirEntry>, Error> {
        dir.dir()?;
        dir.need(Rights::LIST)?;
        let mut src = self.src(txn, dir)?;
        self.held(&mut src, dir)?;
        let mut low = object_key(dir.object, item::ENTRY, after.unwrap_or("").as_bytes());
        if after.is_some() {
            // The smallest key above `after`.
            low.push(0);
        }
        let high = object_key(dir.object, item::ENTRY + 1, &[]);
        let mut out = Vec::new();
        for (k, v) in self.entries_first(&mut src, &low, &high, limit)? {
            let (_, _, name) = object_key_parts(&k)?;
            let (id, kind) = entry_decode(&v)?;
            out.push(DirEntry {
                name: utf8(name)?,
                id,
                kind,
            });
        }
        Ok(out)
    }

    /// Sets an attribute, or removes it with `None`. Names are as file
    /// names; values are at most 4096 bytes.
    pub fn set_attr(&mut self, txn: &mut Txn, handle: &Handle, name: &str, value: Option<&[u8]>) -> Result<(), Error> {
        let out = self.set_attr_in(txn, handle, name, value);
        self.overtaken(Some(txn), out)
    }

    fn set_attr_in(&mut self, txn: &mut Txn, handle: &Handle, name: &str, value: Option<&[u8]>) -> Result<(), Error> {
        self.writable()?;
        handle.need(Rights::WRITE)?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        if value.is_some_and(|v| v.len() > ATTR_MAX) {
            return Err(Error::TooLarge);
        }
        let mut src = self.src(Some(txn), handle)?;
        let mut record = self.held(&mut src, handle)?;
        let k = object_key(handle.object, item::ATTR, name.as_bytes());
        match value {
            Some(value) => src.txn()?.put(k, value.to_vec()),
            None => {
                if self.item(&mut src, &k)?.is_none() {
                    return Err(Error::NotFound);
                }
                src.txn()?.gone(k);
            }
        }
        self.touch(&mut src, handle.object, &mut record)
    }

    /// An attribute's value.
    pub fn get_attr(&mut self, mut txn: Option<&mut Txn>, handle: &Handle, name: &str) -> Result<Option<Vec<u8>>, Error> {
        let out = self.get_attr_in(txn.as_deref_mut(), handle, name);
        self.overtaken(txn.as_deref(), out)
    }

    fn get_attr_in(&mut self, txn: Option<&mut Txn>, handle: &Handle, name: &str) -> Result<Option<Vec<u8>>, Error> {
        handle.need(Rights::READ)?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        let mut src = self.src(txn, handle)?;
        self.held(&mut src, handle)?;
        self.item(&mut src, &object_key(handle.object, item::ATTR, name.as_bytes()))
    }

    /// Every attribute, in name order.
    #[allow(clippy::type_complexity)]
    pub fn attrs(&mut self, mut txn: Option<&mut Txn>, handle: &Handle) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let out = self.attrs_in(txn.as_deref_mut(), handle);
        self.overtaken(txn.as_deref(), out)
    }

    fn attrs_in(&mut self, txn: Option<&mut Txn>, handle: &Handle) -> Result<Vec<(String, Vec<u8>)>, Error> {
        handle.need(Rights::READ)?;
        let mut src = self.src(txn, handle)?;
        self.held(&mut src, handle)?;
        let low = object_key(handle.object, item::ATTR, &[]);
        let high = object_key(handle.object, item::ATTR + 1, &[]);
        let mut out = Vec::new();
        for (k, v) in self.items(&mut src, &low, &high)? {
            let (_, _, name) = object_key_parts(&k)?;
            out.push((utf8(name)?, v));
        }
        Ok(out)
    }

    /// The same object as it was at the kept commit `sequence`: a handle
    /// that reads that commit and can change nothing. Needs `HISTORY`.
    /// `NotFound` if the commit is not kept or the object was not there.
    /// `NoHistory` when that commit's record already has the mark. A mark
    /// set later leaves the old stub in place, so this succeeds and
    /// [`Fs::read`] answers `NoHistory`.
    pub fn open_at(&mut self, handle: &Handle, sequence: u64) -> Result<Handle, Error> {
        handle.need(Rights::HISTORY)?;
        let fixed = Handle {
            rights: handle.rights.without(Rights::CHANGING),
            at: Some(sequence),
            ..*handle
        };
        let mut src = self.src(None, &fixed)?;
        let record = self.record(&mut src, fixed.object)?;
        if record.kind != fixed.kind {
            return Err(Error::Corrupt("an object changed kind"));
        }
        if record.no_history() {
            return Err(Error::NoHistory);
        }
        Ok(fixed)
    }
}

#[cfg(test)]
mod damage_tests {
    use super::*;
    use crate::device::MemDevice;
    use crate::fs::Durability;
    use crate::{FormatOptions, Retention};

    /// Content that is missing from the head itself is damage, in a
    /// transaction too, whatever else is committed meanwhile.
    #[test]
    fn missing_content_stays_damage() {
        for version in [1, 2] {
            let options = FormatOptions { version, pool: *b"a damaged pool!!", retention: Retention::DEFAULT, ..FormatOptions::default() };
            let mut fs = Fs::format(MemDevice::new(2048), options).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            let f = fs.create_file(&mut txn, &root, "f").unwrap();
            fs.write(&mut txn, &f, 0, b"small").unwrap();
            fs.commit(txn, Durability::Atomic).unwrap();
            let mut txn = fs.begin();
            txn.gone(object_key(f.object, item::INLINE, &[]));
            fs.commit(txn, Durability::Atomic).unwrap();
            let damaged = |out: Result<Vec<u8>, Error>| assert!(matches!(out, Err(Error::Corrupt(_))), "format {version}: {out:?}");
            damaged(fs.read(None, &f, 0, 100));
            // With nothing else committed, and with another file changed, by a
            // transaction that only reads and by one that holds the record.
            for holds in [false, true] {
                for other in [false, true] {
                    let mut txn = fs.begin();
                    if holds {
                        fs.set_attr(&mut txn, &f, "user.a", Some(b"x")).unwrap();
                    }
                    if other {
                        let mut t = fs.begin();
                        fs.create_file(&mut t, &root, if holds { "g" } else { "h" }).unwrap();
                        fs.commit(t, Durability::Atomic).unwrap();
                    }
                    damaged(fs.read(Some(&mut txn), &f, 0, 100));
                }
            }
        }
    }
    /// A transaction that changed nothing sees no mix of two states, so what
    /// it cannot read is damage, whatever another commits meanwhile: a new file
    /// in the folder it listed, or the very file it reads.
    #[test]
    fn damage_met_by_a_transaction_that_only_reads_stays_damage() {
        for version in [1, 2] {
            let options = FormatOptions { version, pool: *b"a damaged pool!!", retention: Retention::DEFAULT, ..FormatOptions::default() };
            let mut fs = Fs::format(MemDevice::new(2048), options).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            let f = fs.create_file(&mut txn, &root, "f").unwrap();
            fs.write(&mut txn, &f, 0, b"small").unwrap();
            fs.commit(txn, Durability::Atomic).unwrap();
            let mut txn = fs.begin();
            txn.gone(object_key(f.object, item::INLINE, &[]));
            fs.commit(txn, Durability::Atomic).unwrap();
            for sets in [false, true] {
                for round in 0..3 {
                    let mut txn = fs.begin();
                    fs.list(Some(&mut txn), &root, None, 100).unwrap();
                    let mut other = fs.begin();
                    if sets {
                        fs.set_attr(&mut other, &f, "user.a", Some(&[round])).unwrap();
                    } else {
                        fs.create_file(&mut other, &root, &format!("g{round}")).unwrap();
                    }
                    fs.commit(other, Durability::Atomic).unwrap();
                    let out = fs.read(Some(&mut txn), &f, 0, 100);
                    assert!(matches!(out, Err(Error::Corrupt(_))), "format {version}, sets {sets}, round {round}: {out:?}");
                }
            }
        }
    }
}
