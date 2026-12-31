//! The reference model: the specification the store is tested against
//! (`docs/filesystem-format.md` section 11; `docs/filesystem.md` section 22).
//!
//! A volume is a map of objects; a file is a byte vector; history is a map
//! from sequence number to such a map. There are no blocks, trees or hashes
//! here, and nothing can be lost: whatever the store answers, after any
//! sequence of operations, checkpoints and crashes, must be what this
//! answers.
//!
//! [`Op`] is one operation by path, [`Model::apply`] runs it here and
//! [`Op::run`] runs it on a store, so that a test can compare the two answers;
//! [`observe`] reads a store's whole tree into the form [`Model::tree`] gives.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;
use crate::device::BlockDevice;
use crate::format::{ATTR_MAX, FILE_MAX, Kind, name_ok};
use crate::fs::{Fs, Txn};
use crate::ops::{FileFlags, Handle, READ_MAX};

/// An object of the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Object {
    /// A file.
    File {
        /// Its content.
        bytes: Vec<u8>,
        /// Its attributes.
        attrs: BTreeMap<String, Vec<u8>>,
        /// How many names hold it.
        links: u32,
        /// The commit that created it.
        created: u64,
        /// The commit that last changed it.
        changed: u64,
        /// Its marks.
        flags: FileFlags,
    },
    /// A directory.
    Dir {
        /// Its names.
        entries: BTreeMap<String, u64>,
        /// Its attributes.
        attrs: BTreeMap<String, Vec<u8>>,
        /// The directory it is in; 0 for the root.
        parent: u64,
        /// The commit that created it.
        created: u64,
        /// The commit that last changed its attributes.
        changed: u64,
    },
}

/// One operation, by path below the root. `""` is the root itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Create a file with chunks of `1 << shift` bytes.
    CreateFile {
        /// The directory.
        dir: String,
        /// The new name.
        name: String,
        /// The chunk shift.
        shift: u8,
    },
    /// Create a file with marks.
    CreateFlagged {
        /// The directory.
        dir: String,
        /// The new name.
        name: String,
        /// The chunk shift.
        shift: u8,
        /// The marks.
        flags: FileFlags,
    },
    /// Set or clear a file's never-purge mark.
    SetNeverPurge {
        /// The file.
        path: String,
        /// Whether it is marked.
        on: bool,
    },
    /// Create a directory.
    Mkdir {
        /// The directory.
        dir: String,
        /// The new name.
        name: String,
    },
    /// Remove a name.
    Remove {
        /// The directory.
        dir: String,
        /// The name.
        name: String,
    },
    /// Move a name.
    Rename {
        /// The directory it is in.
        from: String,
        /// The name.
        name: String,
        /// The directory it goes to.
        to: String,
        /// The name it gets.
        to_name: String,
    },
    /// Give a file another name.
    Link {
        /// The file.
        file: String,
        /// The directory of the new name.
        dir: String,
        /// The new name.
        name: String,
    },
    /// Write at an offset.
    Write {
        /// The file.
        path: String,
        /// Where.
        offset: u64,
        /// What.
        data: Vec<u8>,
    },
    /// Write at the end.
    Append {
        /// The file.
        path: String,
        /// What.
        data: Vec<u8>,
    },
    /// Set the size.
    Truncate {
        /// The file.
        path: String,
        /// The new size.
        size: u64,
    },
    /// Set or remove an attribute.
    SetAttr {
        /// The object.
        path: String,
        /// The attribute.
        name: String,
        /// Its value; `None` removes it.
        value: Option<Vec<u8>>,
    },
    /// Read.
    Read {
        /// The file.
        path: String,
        /// Where.
        offset: u64,
        /// How much.
        length: usize,
    },
    /// List a directory.
    List {
        /// The directory.
        dir: String,
    },
    /// Describe an object.
    Stat {
        /// The object.
        path: String,
    },
    /// Read an attribute.
    GetAttr {
        /// The object.
        path: String,
        /// The attribute.
        name: String,
    },
}

impl Op {
    /// Whether the operation only reads.
    pub fn reads_only(&self) -> bool {
        matches!(self, Op::Read { .. } | Op::List { .. } | Op::Stat { .. } | Op::GetAttr { .. })
    }
}

/// What an object is, as far as the model and the store must agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    /// File or directory.
    pub kind: Kind,
    /// A file's size.
    pub size: u64,
    /// Names that hold it.
    pub links: u32,
    /// The commit that created it.
    pub created: u64,
    /// The commit that last changed it.
    pub changed: u64,
    /// A file's marks.
    pub flags: FileFlags,
}

/// What an operation answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Done.
    Done,
    /// The offset an append went to.
    Offset(u64),
    /// Bytes read.
    Bytes(Vec<u8>),
    /// A directory's names and kinds, in order.
    Names(Vec<(String, Kind)>),
    /// An object's facts.
    Facts(Facts),
    /// An attribute's value.
    Value(Option<Vec<u8>>),
}

/// One object of a tree read out whole: what [`Model::tree`] and [`observe`]
/// give for each path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its facts.
    pub facts: Facts,
    /// A file's content.
    pub bytes: Vec<u8>,
    /// Its attributes.
    pub attrs: BTreeMap<String, Vec<u8>>,
}

/// A volume's objects.
pub type Objects = BTreeMap<u64, Object>;

/// The model of one volume and its history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// The head.
    pub objects: Objects,
    next: u64,
    /// The last checkpoint.
    pub seq: u64,
    /// The kept commits.
    pub commits: BTreeMap<u64, Objects>,
    /// The pins.
    pub pins: BTreeMap<String, u64>,
}

impl Default for Model {
    fn default() -> Self {
        Self::new()
    }
}

fn split(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(move |_| !path.is_empty())
}

fn resolve(objects: &Objects, path: &str) -> Result<u64, Error> {
    let mut at = 1;
    for name in split(path) {
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        match objects.get(&at) {
            Some(Object::Dir { entries, .. }) => at = *entries.get(name).ok_or(Error::NotFound)?,
            _ => return Err(Error::NotDir),
        }
    }
    Ok(at)
}

fn facts(object: &Object) -> Facts {
    match object {
        Object::File {
            bytes,
            links,
            created,
            changed,
            flags,
            ..
        } => Facts {
            kind: Kind::File,
            size: bytes.len() as u64,
            links: *links,
            created: *created,
            changed: *changed,
            flags: *flags,
        },
        Object::Dir { created, changed, .. } => Facts {
            kind: Kind::Dir,
            size: 0,
            links: 1,
            created: *created,
            changed: *changed,
            flags: FileFlags::NONE,
        },
    }
}

/// The tree below the root of `objects`, by path. The root is `""`.
pub fn tree_of(objects: &Objects) -> BTreeMap<String, Entry> {
    let mut out = BTreeMap::new();
    let mut stack = alloc::vec![(1u64, String::new())];
    while let Some((id, path)) = stack.pop() {
        let Some(object) = objects.get(&id) else { continue };
        let (bytes, attrs) = match object {
            Object::File { bytes, attrs, .. } => (bytes.clone(), attrs.clone()),
            Object::Dir { entries, attrs, .. } => {
                for (name, &child) in entries {
                    let below = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
                    stack.push((child, below));
                }
                (Vec::new(), attrs.clone())
            }
        };
        out.insert(
            path,
            Entry {
                facts: facts(object),
                bytes,
                attrs,
            },
        );
    }
    out
}

/// The tree of a kept commit that is read as history, by path: as
/// [`tree_of`], but a file that keeps no history has no content there (a
/// read of it answers `NoHistory`). Its name, size and attributes are still
/// what they were.
pub fn history_tree_of(objects: &Objects) -> BTreeMap<String, Entry> {
    let mut tree = tree_of(objects);
    for entry in tree.values_mut() {
        if entry.facts.flags.has(FileFlags::NO_HISTORY) {
            entry.bytes = Vec::new();
        }
    }
    tree
}

impl Model {
    /// Whether the kept commit `sequence` alone holds a version of a kept
    /// (never-purge) file, as it is now or, if gone, as last seen: one newer than the kept commit before it, that the
    /// kept commit after it (or the head, if none is) does not have. Such a
    /// commit is never dropped.
    pub fn holds_never_purge(&self, sequence: u64) -> bool {
        let Some(mine) = self.commits.get(&sequence) else {
            return false;
        };
        let before = self.commits.range(..sequence).next_back().map_or(0, |(&s, _)| s);
        let after = self.commits.range(sequence + 1..).next().map_or(&self.objects, |(_, objects)| objects);
        mine.iter().any(|(id, object)| match object {
            Object::File { changed, .. } if *changed > before && self.kept_since(sequence, *id) => {
                !matches!(after.get(id), Some(Object::File { changed: then, .. }) if then == changed)
            }
            _ => false,
        })
    }

    fn kept_since(&self, sequence: u64, id: u64) -> bool {
        let last = self.objects.get(&id).or_else(|| self.commits.range(sequence..).rev().find_map(|(_, objects)| objects.get(&id)));
        matches!(last, Some(Object::File { flags, .. }) if flags.has(FileFlags::NEVER_PURGE))
    }

    /// A new volume as `Fs::format` leaves it: an empty root directory, one
    /// commit, sequence 1.
    pub fn new() -> Self {
        let mut objects = Objects::new();
        objects.insert(
            1,
            Object::Dir {
                entries: BTreeMap::new(),
                attrs: BTreeMap::new(),
                parent: 0,
                created: 1,
                changed: 1,
            },
        );
        Self {
            commits: BTreeMap::from([(1, objects.clone())]),
            objects,
            next: 2,
            seq: 1,
            pins: BTreeMap::new(),
        }
    }

    /// The head's tree, by path.
    pub fn tree(&self) -> BTreeMap<String, Entry> {
        tree_of(&self.objects)
    }

    /// The store made checkpoint `sequence` with a new commit.
    pub fn checkpointed(&mut self, sequence: u64) {
        self.seq = sequence;
        self.commits.insert(sequence, self.objects.clone());
    }

    /// The store made checkpoint `sequence` without a new commit.
    pub fn advanced(&mut self, sequence: u64) {
        self.seq = sequence;
    }

    /// Power was lost, or the store was closed without a checkpoint: the
    /// head is the newest commit again.
    pub fn crash(&mut self) {
        if let Some((_, objects)) = self.commits.iter().next_back() {
            self.objects = objects.clone();
        }
    }

    fn dir(&mut self, path: &str) -> Result<(u64, &mut BTreeMap<String, u64>), Error> {
        let id = resolve(&self.objects, path)?;
        match self.objects.get_mut(&id) {
            Some(Object::Dir { entries, .. }) => Ok((id, entries)),
            _ => Err(Error::NotDir),
        }
    }

    fn file(&mut self, path: &str) -> Result<(&mut Vec<u8>, &mut u64), Error> {
        let id = resolve(&self.objects, path)?;
        match self.objects.get_mut(&id) {
            Some(Object::File { bytes, changed, .. }) => Ok((bytes, changed)),
            _ => Err(Error::IsDir),
        }
    }

    fn create(&mut self, dir: &str, name: &str, object: impl FnOnce(u64, u64) -> Object) -> Result<Answer, Error> {
        let stamp = self.seq + 1;
        let id = self.next;
        let (parent, entries) = self.dir(dir)?;
        if !name_ok(name) {
            return Err(Error::InvalidName);
        }
        if entries.contains_key(name) {
            return Err(Error::Exists);
        }
        entries.insert(name.into(), id);
        self.objects.insert(id, object(parent, stamp));
        self.next += 1;
        Ok(Answer::Done)
    }

    fn write(&mut self, path: &str, offset: Option<u64>, data: &[u8]) -> Result<Answer, Error> {
        let stamp = self.seq + 1;
        let (bytes, changed) = self.file(path)?;
        let offset = offset.unwrap_or(bytes.len() as u64);
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| end <= FILE_MAX)
            .ok_or(Error::TooLarge)?;
        if !data.is_empty() {
            if (bytes.len() as u64) < end {
                bytes.resize(end as usize, 0);
            }
            bytes[offset as usize..end as usize].copy_from_slice(data);
            *changed = stamp;
        }
        Ok(Answer::Offset(offset))
    }

    /// Runs one operation on the head. An operation that fails changes
    /// nothing.
    pub fn apply(&mut self, op: &Op) -> Result<Answer, Error> {
        let stamp = self.seq + 1;
        match op {
            Op::CreateFile { dir, name, .. } => self.create(dir, name, |_, stamp| Object::File {
                bytes: Vec::new(),
                attrs: BTreeMap::new(),
                links: 1,
                created: stamp,
                changed: stamp,
                flags: FileFlags::NONE,
            }),
            Op::CreateFlagged { dir, name, flags, .. } => {
                self.dir(dir)?;
                if flags.0 & !FileFlags::ALL.0 != 0 {
                    return Err(Error::InvalidArgument);
                }
                self.create(dir, name, |_, stamp| Object::File {
                    bytes: Vec::new(),
                    attrs: BTreeMap::new(),
                    links: 1,
                    created: stamp,
                    changed: stamp,
                    flags: *flags,
                })
            }
            Op::SetNeverPurge { path, on } => {
                let id = resolve(&self.objects, path)?;
                let Some(Object::File { flags, changed, .. }) = self.objects.get_mut(&id) else {
                    return Err(Error::IsDir);
                };
                if flags.has(FileFlags::NEVER_PURGE) != *on {
                    flags.0 ^= FileFlags::NEVER_PURGE.0;
                    *changed = stamp;
                }
                Ok(Answer::Done)
            }
            Op::Mkdir { dir, name } => self.create(dir, name, |parent, stamp| Object::Dir {
                entries: BTreeMap::new(),
                attrs: BTreeMap::new(),
                parent,
                created: stamp,
                changed: stamp,
            }),
            Op::Remove { dir, name } => {
                let (_, entries) = self.dir(dir)?;
                if !name_ok(name) {
                    return Err(Error::InvalidName);
                }
                let id = *entries.get(name).ok_or(Error::NotFound)?;
                let gone = match self.objects.get_mut(&id) {
                    Some(Object::Dir { entries, .. }) => {
                        if !entries.is_empty() {
                            return Err(Error::NotEmpty);
                        }
                        true
                    }
                    Some(Object::File { links, changed, flags, .. }) => {
                        if *links <= 1 && flags.has(FileFlags::NEVER_PURGE) {
                            return Err(Error::NeverPurge);
                        }
                        if *links > 1 {
                            *links -= 1;
                            *changed = stamp;
                            false
                        } else {
                            true
                        }
                    }
                    None => return Err(Error::NotFound),
                };
                if gone {
                    self.objects.remove(&id);
                }
                self.dir(dir)?.1.remove(name);
                Ok(Answer::Done)
            }
            Op::Rename { from, name, to, to_name } => {
                resolve(&self.objects, from)?;
                resolve(&self.objects, to)?;
                let (_, from_entries) = self.dir(from)?;
                let moved = from_entries.get(name).copied();
                let (target, to_entries) = self.dir(to)?;
                if !name_ok(name) || !name_ok(to_name) {
                    return Err(Error::InvalidName);
                }
                let moved = moved.ok_or(Error::NotFound)?;
                if to_entries.contains_key(to_name) {
                    return Err(Error::Exists);
                }
                if matches!(self.objects.get(&moved), Some(Object::Dir { .. })) {
                    let mut at = target;
                    loop {
                        if at == moved {
                            return Err(Error::InvalidArgument);
                        }
                        match self.objects.get(&at) {
                            Some(Object::Dir { parent, .. }) if at != 1 => at = *parent,
                            _ => break,
                        }
                    }
                    if let Some(Object::Dir { parent, .. }) = self.objects.get_mut(&moved) {
                        *parent = target;
                    }
                }
                self.dir(from)?.1.remove(name);
                self.dir(to)?.1.insert(to_name.clone(), moved);
                Ok(Answer::Done)
            }
            Op::Link { file, dir, name } => {
                let id = resolve(&self.objects, file)?;
                let (_, entries) = self.dir(dir)?;
                let taken = entries.contains_key(name);
                let Some(Object::File { links, changed, .. }) = self.objects.get_mut(&id) else {
                    return Err(Error::IsDir);
                };
                if !name_ok(name) {
                    return Err(Error::InvalidName);
                }
                if taken {
                    return Err(Error::Exists);
                }
                *links += 1;
                *changed = stamp;
                self.dir(dir)?.1.insert(name.clone(), id);
                Ok(Answer::Done)
            }
            Op::Write { path, offset, data } => self.write(path, Some(*offset), data).map(|_| Answer::Done),
            Op::Append { path, data } => self.write(path, None, data),
            Op::Truncate { path, size } => {
                let (bytes, changed) = self.file(path)?;
                if *size > FILE_MAX {
                    return Err(Error::TooLarge);
                }
                if bytes.len() as u64 != *size {
                    bytes.resize(*size as usize, 0);
                    *changed = stamp;
                }
                Ok(Answer::Done)
            }
            Op::SetAttr { path, name, value } => {
                let id = resolve(&self.objects, path)?;
                if !name_ok(name) {
                    return Err(Error::InvalidName);
                }
                if value.as_ref().is_some_and(|v| v.len() > ATTR_MAX) {
                    return Err(Error::TooLarge);
                }
                let (Some(Object::File { attrs, changed, .. }) | Some(Object::Dir { attrs, changed, .. })) =
                    self.objects.get_mut(&id)
                else {
                    return Err(Error::NotFound);
                };
                match value {
                    Some(value) => {
                        attrs.insert(name.clone(), value.clone());
                    }
                    None => {
                        attrs.remove(name).ok_or(Error::NotFound)?;
                    }
                }
                *changed = stamp;
                Ok(Answer::Done)
            }
            Op::Read { path, offset, length } => {
                let (bytes, _) = self.file(path)?;
                let from = (*offset).min(bytes.len() as u64) as usize;
                let to = from.saturating_add((*length).min(READ_MAX)).min(bytes.len());
                Ok(Answer::Bytes(bytes[from..to].to_vec()))
            }
            Op::List { dir } => {
                let (_, entries) = self.dir(dir)?;
                let entries = entries.clone();
                Ok(Answer::Names(
                    entries
                        .into_iter()
                        .map(|(name, id)| {
                            let kind = match self.objects.get(&id) {
                                Some(Object::Dir { .. }) => Kind::Dir,
                                _ => Kind::File,
                            };
                            (name, kind)
                        })
                        .collect(),
                ))
            }
            Op::Stat { path } => {
                let id = resolve(&self.objects, path)?;
                self.objects.get(&id).map(|o| Answer::Facts(facts(o))).ok_or(Error::NotFound)
            }
            Op::GetAttr { path, name } => {
                let id = resolve(&self.objects, path)?;
                if !name_ok(name) {
                    return Err(Error::InvalidName);
                }
                match self.objects.get(&id) {
                    Some(Object::File { attrs, .. } | Object::Dir { attrs, .. }) => Ok(Answer::Value(attrs.get(name).cloned())),
                    None => Err(Error::NotFound),
                }
            }
        }
    }
}

fn at<D: BlockDevice>(fs: &mut Fs<D>, txn: &mut Txn, root: &Handle, path: &str) -> Result<Handle, Error> {
    if path.is_empty() {
        Ok(*root)
    } else {
        fs.lookup(Some(txn), root, path)
    }
}

impl Op {
    /// Runs the operation on a store, inside `txn`, by paths below `root`.
    pub fn run<D: BlockDevice>(&self, fs: &mut Fs<D>, txn: &mut Txn, root: &Handle) -> Result<Answer, Error> {
        match self {
            Op::CreateFile { dir, name, shift } => {
                let dir = at(fs, txn, root, dir)?;
                fs.create_file_with(txn, &dir, name, *shift).map(|_| Answer::Done)
            }
            Op::CreateFlagged { dir, name, shift, flags } => {
                let dir = at(fs, txn, root, dir)?;
                fs.create_file_flagged(txn, &dir, name, *shift, *flags).map(|_| Answer::Done)
            }
            Op::SetNeverPurge { path, on } => {
                let file = at(fs, txn, root, path)?;
                fs.set_never_purge(txn, &file, *on).map(|_| Answer::Done)
            }
            Op::Mkdir { dir, name } => {
                let dir = at(fs, txn, root, dir)?;
                fs.create_dir(txn, &dir, name).map(|_| Answer::Done)
            }
            Op::Remove { dir, name } => {
                let dir = at(fs, txn, root, dir)?;
                fs.remove(txn, &dir, name).map(|_| Answer::Done)
            }
            Op::Rename { from, name, to, to_name } => {
                let from = at(fs, txn, root, from)?;
                let to = at(fs, txn, root, to)?;
                fs.rename(txn, &from, name, &to, to_name).map(|_| Answer::Done)
            }
            Op::Link { file, dir, name } => {
                let file = at(fs, txn, root, file)?;
                let dir = at(fs, txn, root, dir)?;
                fs.link(txn, &file, &dir, name).map(|_| Answer::Done)
            }
            Op::Write { path, offset, data } => {
                let file = at(fs, txn, root, path)?;
                fs.write(txn, &file, *offset, data).map(|_| Answer::Done)
            }
            Op::Append { path, data } => {
                let file = at(fs, txn, root, path)?;
                fs.append(txn, &file, data).map(Answer::Offset)
            }
            Op::Truncate { path, size } => {
                let file = at(fs, txn, root, path)?;
                fs.truncate(txn, &file, *size).map(|_| Answer::Done)
            }
            Op::SetAttr { path, name, value } => {
                let object = at(fs, txn, root, path)?;
                fs.set_attr(txn, &object, name, value.as_deref()).map(|_| Answer::Done)
            }
            Op::Read { path, offset, length } => {
                let file = at(fs, txn, root, path)?;
                fs.read(Some(txn), &file, *offset, *length).map(Answer::Bytes)
            }
            Op::List { dir } => {
                let dir = at(fs, txn, root, dir)?;
                let entries = fs.list(Some(txn), &dir, None, usize::MAX)?;
                Ok(Answer::Names(entries.into_iter().map(|e| (e.name, e.kind)).collect()))
            }
            Op::Stat { path } => {
                let object = at(fs, txn, root, path)?;
                let stat = fs.stat(Some(txn), &object)?;
                Ok(Answer::Facts(Facts {
                    kind: stat.kind,
                    size: stat.size,
                    links: stat.links,
                    created: stat.created,
                    changed: stat.changed,
                    flags: stat.flags,
                }))
            }
            Op::GetAttr { path, name } => {
                let object = at(fs, txn, root, path)?;
                fs.get_attr(Some(txn), &object, name).map(Answer::Value)
            }
        }
    }
}

/// The longest file `observe` holds. A damaged record can give a file any size,
/// and a file with holes reads for that long.
const OBSERVED: u64 = 1 << 24;

/// Reads everything below `root` out of a store, by path, in the form
/// [`Model::tree`] gives: every name, every byte, every attribute.
pub fn observe<D: BlockDevice>(fs: &mut Fs<D>, root: &Handle) -> Result<BTreeMap<String, Entry>, Error> {
    let mut out = BTreeMap::new();
    let mut stack = alloc::vec![(*root, String::new())];
    while let Some((handle, path)) = stack.pop() {
        let stat = fs.stat(None, &handle)?;
        let mut bytes = Vec::new();
        if stat.kind == Kind::File && stat.flags.has(FileFlags::NO_HISTORY) && handle.commit().is_some() {
            // Only the current content exists: an older commit must say so.
            match fs.read(None, &handle, 0, 1) {
                Err(Error::NoHistory) => {}
                Ok(_) => return Err(Error::Corrupt("a file without history was read from an older commit")),
                Err(error) => return Err(error),
            }
        } else if stat.kind == Kind::File {
            if stat.size > OBSERVED {
                return Err(Error::Corrupt("a file longer than is observed"));
            }
            while (bytes.len() as u64) < stat.size {
                let more = fs.read(None, &handle, bytes.len() as u64, READ_MAX)?;
                if more.is_empty() {
                    return Err(Error::Corrupt("a file is shorter than its size"));
                }
                bytes.extend_from_slice(&more);
            }
        } else {
            for entry in fs.list(None, &handle, None, usize::MAX)? {
                let below = if path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{path}/{}", entry.name)
                };
                if out.len() + stack.len() > 1 << 20 {
                    return Err(Error::Corrupt("directories form a loop"));
                }
                stack.push((fs.lookup(None, &handle, &entry.name)?, below));
            }
        }
        out.insert(
            path,
            Entry {
                facts: Facts {
                    kind: stat.kind,
                    size: stat.size,
                    links: stat.links,
                    created: stat.created,
                    changed: stat.changed,
                    flags: stat.flags,
                },
                bytes,
                attrs: fs.attrs(None, &handle)?.into_iter().collect(),
            },
        );
    }
    Ok(out)
}
