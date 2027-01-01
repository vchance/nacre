//! The descriptors of one run over a [`Volume`], and what can be done with them: open, stat, make, remove, rename. Every WASI host of the
//! runner is a thin layer over this (`wasi:filesystem` 0.3 in [`crate::filesystem`], `wasi_snapshot_preview1` in [`crate::wasi1`]), so that
//! what a path may be, what a folder given for reading refuses and what is counted are written once. It knows nothing of Wasmtime.
//!
//! A descriptor is a number (`rep`) the host hands to its guest in its own way. The paths are parsed by [`crate::path`]: nothing
//! leaves the folder it is below. `.nacre` is not there.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::path::{Parsed, parse};
use crate::volume::{Errno, MOST_OPEN, Root, Stat, Volume};

/// The most descriptors of the folders themselves that a host may have made and its guest not yet dropped.
pub(crate) const MOST_FOLDERS: usize = 64;

/// The number of the name `name` below what has the number `ident`.
pub(crate) fn chain(ident: u64, name: &str) -> u64 {
    let mut h = ident.wrapping_mul(0x0100_0000_01b3) ^ 0xcbf2_9ce4_8422_2325;
    for b in name.bytes().chain(core::iter::once(b'/')) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(crate) fn ident_of(base: u64, names: &[String]) -> u64 {
    names.iter().fold(base, |h, name| chain(h, name))
}

/// The identity of a root: its path, name by name.
pub(crate) fn root_ident(path: &str) -> u64 {
    path.split('/').filter(|n| !n.is_empty()).fold(0, chain)
}

/// What names an object over time: the path it was reached by and the commit that made it, so that another object that later has the
/// same name is another.
pub(crate) fn mix(path: u64, created: u64) -> u64 {
    (path ^ created.rotate_left(29)).wrapping_mul(0x0100_0000_01b3).rotate_left(23) ^ created
}

/// What a descriptor of the component is.
#[derive(Clone, Copy)]
pub(crate) struct Desc {
    pub(crate) handle: u64,
    pub(crate) folder: bool,
    /// What it was opened for.
    pub(crate) read: bool,
    pub(crate) write: bool,
    /// Below a folder given for reading: nothing that changes anything is passed on, whatever else.
    pub(crate) read_only: bool,
    /// A number for the name it was reached by, below its folder: a hash of the folder's name and the names down to it
    /// (`metadata-hash`, `is-same-object`). It names a path, not an object: two names of one file differ, and a file renamed keeps it.
    pub(crate) ident: u64,
    /// Counts against [`MOST_OPEN`] (the folders themselves do not, but have a limit of their own).
    pub(crate) counted: bool,
}

pub(crate) struct Tree {
    pub(crate) volume: Box<dyn Volume + Send>,
    pub(crate) table: BTreeMap<u32, Desc>,
    pub(crate) next: u32,
    pub(crate) open: usize,
    pub(crate) folders: usize,
    /// How many users each handle has: descriptors and streams. The service's handle is given up at 0, except the folders' own.
    pub(crate) users: BTreeMap<u64, u32>,
}

impl Tree {
    pub(crate) fn desc(&self, rep: u32) -> Result<Desc, Errno> {
        self.table.get(&rep).copied().ok_or(Errno::BadDescriptor)
    }

    pub(crate) fn retain(&mut self, handle: u64) {
        *self.users.entry(handle).or_insert(0) += 1;
    }

    pub(crate) fn release(&mut self, handle: u64) {
        let Some(n) = self.users.get_mut(&handle) else { return };
        *n -= 1;
        if *n == 0 {
            self.users.remove(&handle);
            self.volume.release(handle);
        }
    }

    pub(crate) fn add(&mut self, desc: Desc) -> u32 {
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

    pub(crate) fn drop_desc(&mut self, rep: u32) {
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
    pub(crate) fn parent(&mut self, base: &Desc, path: &Parsed) -> Result<(u64, bool, String), Errno> {
        let Some((name, above)) = path.names.split_last() else { return Err(Errno::Invalid) };
        if above.is_empty() {
            return Ok((base.handle, false, name.clone()));
        }
        let handle = self.volume.lookup(base.handle, &above.join("/"))?;
        Ok((handle, true, name.clone()))
    }

    pub(crate) fn done_with(&mut self, handle: u64, transient: bool) {
        if transient {
            self.volume.release(handle);
        }
    }

    /// A folder or file `path` names, looked at: its stat, the handle given up again.
    pub(crate) fn stat_of(&mut self, base: &Desc, path: &Parsed) -> Result<Stat, Errno> {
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

    pub(crate) fn changeable(base: &Desc) -> Result<(), Errno> {
        if !base.folder {
            return Err(Errno::NotDirectory);
        }
        if base.read_only {
            return Err(Errno::ReadOnly);
        }
        Ok(())
    }
}

/// How a path is opened: what the guest asked for, as every host says it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Want {
    pub(crate) read: bool,
    pub(crate) write: bool,
    /// The folder is to be changed through this descriptor.
    pub(crate) mutate: bool,
    pub(crate) create: bool,
    pub(crate) truncate: bool,
    pub(crate) exclusive: bool,
    /// Only a folder will do.
    pub(crate) directory: bool,
}

impl Tree {
    /// The tree of a run over `volume`, and the identity of each of `roots`. The service's handle of each folder is held for as long as
    /// this lives. Each is looked at first: what is not a folder is refused, in words for a person (a guest is given folders; it finds a
    /// file by its name in one).
    pub(crate) fn with_roots(mut volume: Box<dyn Volume + Send>, roots: &[Root]) -> Result<(Tree, Vec<u64>), String> {
        let mut users = BTreeMap::new();
        let mut idents = Vec::new();
        for root in roots {
            match volume.stat(root.handle) {
                Ok(stat) if stat.folder => idents.push(mix(root_ident(&root.name), stat.created)),
                Ok(_) => {
                    return Err(alloc::format!("{} is a file, not a folder: name the folder it is in (--read or --write)", crate::text::escape(&root.name)));
                }
                Err(e) => return Err(alloc::format!("{} could not be looked at ({e:?})", crate::text::escape(&root.name))),
            }
            users.insert(root.handle, 1);
        }
        Ok((Tree { volume, table: BTreeMap::new(), next: 1, open: 0, folders: 0, users }, idents))
    }

    /// Opens `path` below the folder `rep`. The new descriptor's number.
    pub(crate) fn open_at(&mut self, rep: u32, path: &str, want: Want) -> Result<u32, Errno> {
        let base = self.desc(rep)?;
        if !base.folder {
            return Err(Errno::NotDirectory);
        }
        let Want { write, mutate, create, truncate, .. } = want;
        if (write || mutate || create || truncate) && base.read_only {
            return Err(Errno::ReadOnly);
        }
        let path = parse(path)?;
        let read = want.read || !(write || mutate);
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
            if create && want.exclusive {
                return Err(Errno::Exist);
            }
            if write || truncate {
                return Err(Errno::IsDirectory);
            }
            if self.open >= MOST_OPEN {
                return Err(Errno::InsufficientMemory);
            }
            self.retain(base.handle);
            return Ok(self.add(made(base.handle, true, base.ident)));
        }
        if self.open >= MOST_OPEN {
            return Err(Errno::InsufficientMemory);
        }
        match self.volume.lookup(base.handle, &path.joined()) {
            Ok(handle) => {
                let found = match self.volume.stat(handle) {
                    Ok(s) => s,
                    Err(e) => {
                        self.volume.release(handle);
                        return Err(e);
                    }
                };
                let refused = if create && want.exclusive {
                    Some(Errno::Exist)
                } else if (want.directory || path.folder) && !found.folder {
                    Some(Errno::NotDirectory)
                } else if found.folder && (write || truncate) {
                    Some(Errno::IsDirectory)
                } else if truncate && !write {
                    Some(Errno::Invalid)
                } else {
                    None
                };
                if let Some(e) = refused {
                    self.volume.release(handle);
                    return Err(e);
                }
                if truncate && let Err(e) = self.volume.truncate(handle, 0) {
                    self.volume.release(handle);
                    return Err(e);
                }
                self.users.insert(handle, 1);
                Ok(self.add(made(handle, found.folder, mix(by_name, found.created))))
            }
            Err(Errno::NoEntry) if create => {
                if want.directory || path.folder {
                    return Err(Errno::Invalid);
                }
                let (parent, transient, name) = self.parent(&base, &path)?;
                let handle = self.volume.create(parent, &name, false);
                self.done_with(parent, transient);
                let handle = handle?;
                let created = self.volume.stat(handle).map(|s| s.created).unwrap_or(0);
                self.users.insert(handle, 1);
                Ok(self.add(made(handle, false, mix(by_name, created))))
            }
            Err(e) => Err(e),
        }
    }

    /// What a path below the folder `rep` is, looked at.
    pub(crate) fn stat_path(&mut self, rep: u32, path: &str) -> Result<Stat, Errno> {
        let d = self.desc(rep)?;
        if !d.folder {
            return Err(Errno::NotDirectory);
        }
        let path = parse(path)?;
        self.stat_of(&d, &path)
    }

    /// The identity of what a path below the folder `rep` names (for an inode number, and `metadata-hash`).
    pub(crate) fn ident_path(&mut self, rep: u32, path: &str) -> Result<u64, Errno> {
        let d = self.desc(rep)?;
        if !d.folder {
            return Err(Errno::NotDirectory);
        }
        let path = parse(path)?;
        let found = self.stat_of(&d, &path)?;
        if path.names.is_empty() {
            return Ok(d.ident);
        }
        Ok(mix(ident_of(d.ident, &path.names), found.created))
    }

    pub(crate) fn create_directory_at(&mut self, rep: u32, path: &str) -> Result<(), Errno> {
        let base = self.desc(rep)?;
        Tree::changeable(&base)?;
        let path = parse(path)?;
        // `.` is the folder itself, which is there.
        if path.names.is_empty() {
            return Err(Errno::Exist);
        }
        let (parent, transient, name) = self.parent(&base, &path)?;
        let made = self.volume.create(parent, &name, true);
        self.done_with(parent, transient);
        self.volume.release(made?);
        Ok(())
    }

    /// Removes a file (`folder` false) or a folder (true); the other kind is the error that POSIX gives.
    pub(crate) fn remove_at(&mut self, rep: u32, path: &str, folder: bool) -> Result<(), Errno> {
        let base = self.desc(rep)?;
        Tree::changeable(&base)?;
        let path = parse(path)?;
        if path.names.is_empty() {
            return Err(Errno::Invalid);
        }
        let found = self.stat_of(&base, &path)?;
        if found.folder != folder {
            return Err(if folder { Errno::NotDirectory } else { Errno::IsDirectory });
        }
        let (parent, transient, name) = self.parent(&base, &path)?;
        let r = self.volume.remove(parent, &name);
        self.done_with(parent, transient);
        r
    }

    pub(crate) fn rename_at(&mut self, rep: u32, old: &str, to: u32, new: &str) -> Result<(), Errno> {
        let from = self.desc(rep)?;
        let into = self.desc(to)?;
        Tree::changeable(&from)?;
        Tree::changeable(&into)?;
        let old = parse(old)?;
        let new = parse(new)?;
        if old.names.is_empty() || new.names.is_empty() {
            return Err(Errno::Invalid);
        }
        // What is moved must be there; what it is moved over, if there is one, is a file replaced by a file in one transaction. A folder
        // is never taken over (`exist`), a file does not take the place of a folder, nor a folder that of a file.
        let source = self.stat_of(&from, &old)?;
        let target = match self.stat_of(&into, &new) {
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
        let (from_dir, from_transient, from_name) = self.parent(&from, &old)?;
        let to_dir = self.parent(&into, &new);
        let (to_dir, to_transient, to_name) = match to_dir {
            Ok(t) => t,
            Err(e) => {
                self.done_with(from_dir, from_transient);
                return Err(e);
            }
        };
        let r = if from_dir == to_dir && from_name == to_name {
            // The same name: nothing to do.
            Ok(())
        } else if over {
            self.volume.rename_over(from_dir, &from_name, to_dir, &to_name)
        } else {
            self.volume.rename(from_dir, &from_name, to_dir, &to_name)
        };
        self.done_with(to_dir, to_transient);
        self.done_with(from_dir, from_transient);
        r
    }

    pub(crate) fn set_size(&mut self, rep: u32, size: u64) -> Result<(), Errno> {
        let d = self.desc(rep)?;
        if d.folder {
            return Err(Errno::IsDirectory);
        }
        if d.read_only {
            return Err(Errno::ReadOnly);
        }
        if !d.write {
            return Err(Errno::BadDescriptor);
        }
        self.volume.truncate(d.handle, size)
    }

    pub(crate) fn sync(&mut self, rep: u32) -> Result<(), Errno> {
        self.desc(rep)?;
        self.volume.sync()
    }

    pub(crate) fn stat_rep(&mut self, rep: u32) -> Result<Stat, Errno> {
        let d = self.desc(rep)?;
        self.volume.stat(d.handle)
    }
}
