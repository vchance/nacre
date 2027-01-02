//! What a person loses who gives up the blocks that do not read, and that keep
//! a part from leaving (`docs/design-strands.md` 5.2): the files by name, those
//! of old versions too. It is asked in a service that has little memory and
//! other things to do, so it goes in steps of a few nodes, holds a page of names
//! at a time, and keeps no list of what it has read.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;
use crate::device::{BlockDevice, DeviceError};
use crate::format::{ObjectRecord, Pointer, TREE_VOLUME, entry_decode, item, object_key, object_key_parts};
use crate::fs::{Fs, ROOT};
use crate::store::Store;
use crate::tree::{Body, Link, Tree, child_index};

/// The files and versions in a page.
pub const PAGE: usize = 16;
/// The bytes of a path that are kept: of a longer one the end.
const PATH_MOST: usize = 1024;

/// A file, or the records of a version, with a block that does not read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    /// The oldest kept commit that has the block. Later ones may have it too.
    pub commit: u64,
    /// The newest has it: what is there today is lost, and not an old version
    /// alone.
    pub now: bool,
    /// The file, by one of its names: today's where `now`, and else the one it
    /// had at `commit`. `None`: records of the version, and anything in it may
    /// be lost.
    pub path: Option<String>,
}

struct Found {
    lost: Lost,
    /// 0: none, for records.
    object: u64,
    /// The commit that the name is looked up in.
    named_in: u64,
    /// The object that is looked for next: the file, and then each folder above
    /// it. [`ROOT`]: the name is whole.
    seek: u64,
}

/// What a step does.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stage {
    /// The trees are read for pointers to what does not read.
    #[default]
    Blocks,
    /// The tree of this commit is read for the names of what was found.
    Names(u64),
    /// The folders above.
    Folders,
    /// The page is whole.
    Ready,
}

/// How far [`Fs::name_unread`] has come. It belongs to one opening of a pool.
#[derive(Default)]
pub struct Naming {
    /// The blocks that do not read, in order. Where they have changed, all
    /// begins again.
    bad: Vec<u64>,
    stage: Stage,
    /// Of the kept commits, those up to this one have been read.
    done: u64,
    /// The one that is read now, and where it goes on. 0: none.
    at: u64,
    key: Vec<u8>,
    /// Where the search for names goes on.
    name_key: Vec<u8>,
    /// Nothing is left to read.
    ended: bool,
    /// What was found last: it may go on in the next step. 0 is for records.
    last: Option<(u64, u64, bool)>,
    records: u64,
    found: Vec<Found>,
    /// How often the steps were doubled: where versions go faster than one is
    /// read, it would begin again for ever.
    grown: u32,
}

/// A step is at most 2 to this many times what was asked for.
const GROWN_MOST: u32 = 4;

impl Naming {
    /// The page, once [`Fs::name_unread`] has said that it is whole.
    pub fn page(&self) -> impl Iterator<Item = &Lost> {
        self.found.iter().filter(|_| self.stage == Stage::Ready).map(|found| &found.lost)
    }

    /// Whether it is the last one.
    pub fn is_last(&self) -> bool {
        self.ended
    }

    /// Goes on to the page after.
    pub fn next_page(&mut self) {
        if self.stage == Stage::Ready {
            self.found.clear();
            self.stage = Stage::Blocks;
        }
    }
}

/// An error that says that a block does not read, and not that the drive or the
/// pool is gone.
fn is_unread(error: &Error) -> bool {
    matches!(error, Error::Device(DeviceError::Medium(_)) | Error::Mismatch(_) | Error::Corrupt(_))
}

enum Seen<'a> {
    /// A node, before it is read, and a key that it may have.
    Node(&'a Pointer, &'a [u8]),
    /// The node that was seen last does not read.
    Unread(&'a Pointer, &'a [u8]),
    Item(&'a [u8], &'a [u8]),
}

/// Visits the items from the key `from` on, and the nodes on the way, but for
/// those that a commit up to `since` has too. `visit` says whether to go on: below
/// that node, or past that item. It stops after `nodes` nodes, and then `from` is
/// where to go on. True at the end.
fn sweep<D: BlockDevice>(
    st: &mut Store<D>,
    pointer: &Pointer,
    low: &[u8],
    from: &mut Vec<u8>,
    since: u64,
    nodes: &mut u32,
    visit: &mut dyn FnMut(Seen<'_>) -> bool,
) -> Result<bool, Error> {
    if pointer.birth <= since || !visit(Seen::Node(pointer, low)) {
        return Ok(true);
    }
    let node = match st.load(pointer, TREE_VOLUME) {
        Ok(node) => node,
        Err(error) if is_unread(&error) => {
            visit(Seen::Unread(pointer, low));
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    *nodes = nodes.saturating_sub(1);
    match &node.body {
        Body::Leaf(items) => {
            for (k, v) in items.iter().filter(|(k, _)| k.as_slice() >= from.as_slice()).collect::<Vec<_>>() {
                if !visit(Seen::Item(k, v)) {
                    *from = k.clone();
                    return Ok(false);
                }
            }
        }
        Body::Inner(children) => {
            let first = child_index(children, from);
            for (n, (k, child)) in children.iter().enumerate().skip(first) {
                // At least one is seen to, or it would never end.
                if n > first && *nodes == 0 {
                    from.clone_from(k);
                    return Ok(false);
                }
                let Link::Disk(child) = child else { continue };
                if !sweep(st, child, if n == 0 { low } else { k.as_slice() }, from, since, nodes, visit)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Whether the tree below `root` has this node, which may have the key `key`.
fn has_node<D: BlockDevice>(st: &mut Store<D>, root: &Pointer, node: &Pointer, key: &[u8]) -> Result<bool, Error> {
    let mut at = *root;
    while at.level > node.level {
        let above = match st.load(&at, TREE_VOLUME) {
            Ok(above) => above,
            // Then it is not known, and that one is lost as well.
            Err(error) if is_unread(&error) => return Ok(true),
            Err(error) => return Err(error),
        };
        let Body::Inner(children) = &above.body else { return Ok(false) };
        let Some((_, Link::Disk(below))) = children.get(child_index(children, key)) else { return Ok(false) };
        at = *below;
    }
    Ok(at == *node)
}

impl<D: BlockDevice> Fs<D> {
    /// One step, of about `nodes` nodes, of finding what has one of the blocks
    /// which the move of a part found not to read. True: a page is whole.
    /// `Busy` if there are changes that are in no checkpoint yet.
    ///
    /// The commits are read from the oldest on. What one shares with the one
    /// before it was seen there: a pointer that was made no later than that one
    /// is in it too. So nothing is read twice, and there is no list of what was.
    pub fn name_unread(&mut self, naming: &mut Naming, nodes: u32) -> Result<bool, Error> {
        if self.unsaved() {
            return Err(Error::Busy);
        }
        let mut bad = self.unread();
        bad.sort_unstable();
        if naming.bad != bad {
            *naming = Naming { bad, ..Naming::default() };
        }
        let nodes = nodes.saturating_mul(1 << naming.grown);
        match naming.stage {
            Stage::Blocks => self.find_unread(naming, nodes)?,
            Stage::Names(commit) => self.name_found(naming, commit, nodes)?,
            Stage::Folders => {
                // For a folder two paths are read, which are a few nodes.
                for _ in 0..nodes.div_ceil(4) {
                    self.name_folder(naming)?;
                    if naming.stage != Stage::Folders {
                        break;
                    }
                }
            }
            Stage::Ready => {}
        }
        Ok(naming.stage == Stage::Ready)
    }

    fn find_unread(&mut self, naming: &mut Naming, mut nodes: u32) -> Result<(), Error> {
        let Some(commit) = self.commits.range(naming.done + 1..).next().copied() else {
            naming.ended = true;
            self.choose(naming);
            return Ok(());
        };
        if commit != naming.at {
            if naming.at > naming.done {
                // The one that was being read is gone. What it had is looked for in the next, from the start.
                naming.grown = (naming.grown + 1).min(GROWN_MOST);
            }
            (naming.at, naming.last) = (commit, None);
            naming.key.clear();
        }
        let tree = self.commit_record(commit)?.tree;
        let head = self.commit_record(self.vol.head)?.tree;
        let Naming { bad, key, done, .. } = naming;
        let done = *done;
        let hit = |pointer: &Pointer| {
            let first = bad.partition_point(|&at| at < pointer.address);
            bad.get(first).is_some_and(|&at| at < pointer.address + pointer.blocks())
        };
        // At most one more object than there is room for a name.
        let mut room = PAGE.saturating_sub(naming.found.len());
        let mut of = naming.last.map(|(_, object, _)| object);
        let mut records: Vec<(Pointer, Vec<u8>)> = Vec::new();
        let mut chunks: Vec<(u64, Vec<u8>, Pointer)> = Vec::new();
        let all = sweep(&mut self.st, &tree, &[], key, done, &mut nodes, &mut |seen| match seen {
            Seen::Node(pointer, low) => {
                let hit = hit(pointer);
                if hit {
                    records.push((*pointer, low.to_vec()));
                }
                !hit
            }
            Seen::Unread(pointer, low) => {
                records.push((*pointer, low.to_vec()));
                false
            }
            Seen::Item(k, v) => {
                let (Ok((object, item::CHUNK, _)), Ok(pointer)) = (object_key_parts(k), Pointer::decode(v)) else { return true };
                // A leaf that was written anew has old chunks beside the new one.
                if pointer.birth <= done || !hit(&pointer) {
                    return true;
                }
                if of != Some(object) {
                    if room == 0 {
                        return false;
                    }
                    room -= 1;
                    of = Some(object);
                }
                chunks.push((object, k.to_vec(), pointer));
                true
            }
        })?;
        for (pointer, low) in records {
            let now = has_node(&mut self.st, &head, &pointer, &low)?;
            let known = naming.found.iter_mut().find(|found| found.object == 0 && found.lost.commit == commit);
            match known {
                Some(found) => found.lost.now |= now,
                None if naming.records == commit && !now => {}
                None => naming.found.push(Found { lost: Lost { commit, now, path: None }, object: 0, named_in: commit, seek: ROOT }),
            }
            naming.records = commit;
        }
        for (object, k, pointer) in chunks {
            if naming.last.is_some_and(|last| last == (commit, object, true)) {
                continue;
            }
            let now = match Tree::open(head, TREE_VOLUME).get(&mut self.st, &k) {
                Ok(there) => there.is_some_and(|there| Pointer::decode(&there).is_ok_and(|there| there == pointer)),
                Err(error) if is_unread(&error) => true,
                Err(error) => return Err(error),
            };
            // The blocks of a file without history are the newest commit's alone:
            // what an older one says of them may be another file's by now.
            let plain = self.keeps_no_history(&tree, object)?;
            if !now && plain {
                continue;
            }
            let named_in = if now { self.vol.head } else { commit };
            let again = naming.last.is_some_and(|(at, last, _)| (at, last) == (commit, object));
            // Such a file is the newest's too, whichever commit it was found in.
            let first = if plain { self.vol.head } else { commit };
            let known = naming.found.iter_mut().find(|found| found.object == object && found.lost.commit == first);
            match known {
                Some(found) => (found.lost.now, found.named_in) = (found.lost.now || now, if now { named_in } else { found.named_in }),
                None if again && !now => {}
                None => naming.found.push(Found { lost: Lost { commit: first, now, path: None }, object, named_in, seek: object }),
            }
            naming.last = Some((commit, object, now));
        }
        if all {
            naming.done = commit;
        }
        if naming.found.len() >= PAGE {
            self.choose(naming);
        }
        Ok(())
    }

    fn keeps_no_history(&mut self, tree: &Pointer, object: u64) -> Result<bool, Error> {
        match Tree::open(*tree, TREE_VOLUME).get(&mut self.st, &object_key(object, item::RECORD, &[])) {
            Ok(record) => Ok(record.is_some_and(|record| ObjectRecord::decode(&record).is_ok_and(|record| record.no_history()))),
            Err(error) if is_unread(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// What is done next for the names: the next commit whose tree has some, or
    /// the folders above them.
    fn choose(&mut self, naming: &mut Naming) {
        // A version that is gone since has nothing to lose. Of a file that is there
        // today the name is asked of today's newest.
        let head = self.vol.head;
        naming.found.retain_mut(|found| {
            let gone = !self.commits.contains(&found.named_in);
            if gone && found.lost.now {
                found.named_in = head;
            }
            !gone || found.lost.now
        });
        let next = naming.found.iter().find(|found| found.object != 0 && found.lost.path.is_none()).map(|found| found.named_in);
        naming.name_key.clear();
        naming.stage = next.map_or(Stage::Folders, Stage::Names);
    }

    /// Names of the files that were found, from the tree of `commit`.
    fn name_found(&mut self, naming: &mut Naming, commit: u64, mut nodes: u32) -> Result<(), Error> {
        if !self.commits.contains(&commit) {
            self.choose(naming);
            return Ok(());
        }
        let tree = self.commit_record(commit)?.tree;
        let Naming { found, name_key: key, .. } = naming;
        let wanted = |found: &Found| found.object != 0 && found.named_in == commit && found.lost.path.is_none();
        let all = sweep(&mut self.st, &tree, &[], key, 0, &mut nodes, &mut |seen| {
            let Seen::Item(k, v) = seen else { return true };
            if let Ok((dir, item::ENTRY, name)) = object_key_parts(k)
                && let (Ok((object, _)), Ok(name)) = (entry_decode(v), core::str::from_utf8(name))
            {
                for found in found.iter_mut().filter(|found| wanted(found) && found.object == object) {
                    (found.lost.path, found.seek) = (Some(name.into()), dir);
                }
            }
            true
        })?;
        if all {
            // Its folder does not read.
            for found in found.iter_mut().filter(|found| wanted(found)) {
                (found.lost.path, found.seek) = (Some(format!("(file number {})", found.object)), ROOT);
            }
        }
        if !found.iter().any(wanted) {
            self.choose(naming);
        }
        Ok(())
    }

    /// One folder above one of the files.
    fn name_folder(&mut self, naming: &mut Naming) -> Result<(), Error> {
        let Some(found) = naming.found.iter_mut().find(|found| found.seek != ROOT) else {
            naming.stage = Stage::Ready;
            return Ok(());
        };
        let dir = core::mem::replace(&mut found.seek, ROOT);
        let Some(path) = found.lost.path.as_mut() else { return Ok(()) };
        let above = if path.len() > PATH_MOST || !self.commits.contains(&found.named_in) {
            None
        } else {
            let tree = self.commit_record(found.named_in)?.tree;
            self.folder(&tree, dir)?
        };
        match above {
            Some((parent, name)) => {
                path.insert(0, '/');
                path.insert_str(0, &name);
                found.seek = parent;
            }
            None => path.insert_str(0, ".../"),
        }
        Ok(())
    }

    /// The folder that has the folder `dir`, and its name there. `None` if that
    /// does not read.
    fn folder(&mut self, tree: &Pointer, dir: u64) -> Result<Option<(u64, String)>, Error> {
        let tree = Tree::open(*tree, TREE_VOLUME);
        let mut name = None;
        let found = tree.get(&mut self.st, &object_key(dir, item::RECORD, &[])).and_then(|record| {
            let Some(parent) = record.and_then(|record| ObjectRecord::decode(&record).ok()).map(|record| record.parent) else { return Ok(None) };
            let (low, high) = (object_key(parent, item::ENTRY, &[]), object_key(parent, item::ENTRY + 1, &[]));
            tree.scan(&mut self.st, &low, Some(&high), &mut |k, v| {
                let here = entry_decode(v).is_ok_and(|(object, _)| object == dir);
                if here && let Ok((_, _, text)) = object_key_parts(k) {
                    name = core::str::from_utf8(text).ok().map(String::from);
                }
                !here
            })?;
            Ok(Some(parent))
        });
        match found {
            Ok(parent) => Ok(parent.zip(name)),
            Err(error) if is_unread(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
