//! Version 2: a file version stores that file's bytes, and a snapshot stores
//! names (`docs/filesystem-format.md` section 14). The label stays version 1.
//!
//! The object tree (tree byte 2, key limit [`KEY_MAX_V2`](crate::format::KEY_MAX_V2))
//! holds file records, attributes and content. A snapshot tree (tree byte 3,
//! the commit record's pointer) holds directories and a file stub. Logical
//! keys stay section 6's; past versions sit under `06` and are translated
//! back to those keys for callers.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::{Change, ChunkPlace, Fs, Over, Reading, Src, Txn, VOLUME, blocks_of};
use crate::Error;
use crate::device::BlockDevice;
use crate::store::Bytes;
use crate::format::{
    self, Items, KEY_MAX, KEY_MAX_V2, KIND_CHUNK, KIND_NODE, LEVEL_MAX, NODE, NODE_BLOCKS, NodeImage,
    ObjectRecord, Pointer, TREE_SNAPSHOT, TREE_VOLUME, VERSION_2, chunk_offset, forgotten_key, item, key, key_numbers,
    object_key, object_key_parts, past_key, past_parts, table,
};
use crate::format::Kind;
use crate::tree::{Body, Link, Node, Tree};

/// One held file version gathered from a version-1 tree.
struct Ver {
    record: ObjectRecord,
    attrs: Vec<(Vec<u8>, Vec<u8>)>,
    chunks: Vec<(u64, Vec<u8>)>,
    inline: Option<Vec<u8>>,
    /// The first kept commit whose tree held this version. Items are taken
    /// from that commit only; later commits share the node.
    origin: u64,
    named: Vec<u64>,
    /// This version stores the `04`/`05` items. Others point `content` at it.
    store: bool,
}

struct Gather {
    vers: BTreeMap<(u64, u64), Ver>,
    kinds: BTreeMap<u64, Kind>,
    /// Object to the changed-at of its record in the head commit.
    head: BTreeMap<u64, u64>,
    nodes: BTreeSet<u64>,
    /// Every chunk run the version-1 trees or the dead list named.
    chunk_runs: BTreeMap<u64, u64>,
    /// Dead-list items: key, address, blocks.
    dead: Vec<(Vec<u8>, u64, u64)>,
    commits: Vec<u64>,
    item_bytes: u64,
}

struct FileInfo {
    current: Option<ObjectRecord>,
    past: BTreeMap<u64, ObjectRecord>,
    forgot: bool,
}

impl FileInfo {
    /// Whether the past versions' bytes are withheld, as `check` judges it:
    /// their records and attributes stay whatever the held table says
    /// (`docs/filesystem-format.md` 14.6). A file converted with `NO_HISTORY`
    /// has no rows, and once removed only its past records tell.
    fn withheld(&self) -> bool {
        self.forgot
            || self.current.as_ref().is_some_and(|record| record.no_history())
            || self.current.is_none() && !self.past.is_empty() && self.past.values().all(|record| record.no_history())
    }
}

impl<D: BlockDevice> Fs<D> {
    /// Format version of the root in use: 1, or 2 once the pool is a
    /// version-2 pool. The label is always version 1.
    pub fn format_version(&self) -> u32 {
        self.version
    }

    /// Converts a version-1 pool to version 2 in one checkpoint. `Busy` when
    /// there are unsaved changes, `InvalidArgument` when the pool is already
    /// version 2, `NoSpace` when the new trees would not fit in what the
    /// current root calls free, above the reserve. A refusal writes nothing
    /// but the root an opening owes ([`Fs::open`]).
    pub fn convert(&mut self) -> Result<(), Error> {
        if self.version == VERSION_2 {
            return Err(Error::InvalidArgument);
        }
        if self.version != crate::format::VERSION {
            return Err(Error::Version(self.version));
        }
        if self.unsaved() {
            return Err(Error::Busy);
        }
        self.writable()?;
        self.make_room(false)?;
        let gather = self.gather_v1()?;
        let nodes = self.conversion_nodes(&gather);
        let reserve = self.reserve();
        let fits = |fs: &Self| fs.st.space.free_blocks >= nodes * NODE_BLOCKS + reserve && fs.st.space.slots(NODE_BLOCKS, nodes);
        if !fits(self) {
            // What waits is free only once this instance has a root.
            self.make_room(true)?;
        }
        if !fits(self) {
            return Err(Error::NoSpace);
        }
        self.mutate(|fs| {
            fs.install(gather)?;
            fs.checkpoint_now()?;
            Ok(())
        })
    }

    pub(crate) fn item_v2(&mut self, src: &mut Src<'_>, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        if let Src::Txn(txn) = src {
            txn.note_read(key);
            match txn.get(key) {
                Some(Change::Put(value)) => return Ok(Some(value.to_vec())),
                Some(Change::Gone) => return Ok(None),
                Some(Change::Data(_)) => return Err(Error::Corrupt("a chunk read as an item")),
                None => {}
            }
        }
        let (object, kind, rest) = object_key_parts(key)?;
        match kind {
            item::ENTRY => self.snap_get(src, key),
            item::RECORD => self.record_bytes(src, object),
            item::ATTR => self.attr_bytes(src, object, rest),
            item::INLINE | item::CHUNK => self.content_item(src, object, kind, rest),
            item::PAST | item::FORGOT => self.obj_get(key),
            _ => Err(Error::Corrupt("key")),
        }
    }

    pub(crate) fn items_v2(&mut self, src: &mut Src<'_>, low: &[u8], high: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        if let Src::Txn(txn) = src {
            txn.note_range(low, high);
        }
        let (object, kind, _) = object_key_parts(low)?;
        let stored = match kind {
            item::ENTRY => self.snap_range(src, low, high)?,
            item::ATTR if self.file_here(src, object)? => self.file_attrs(src, object, low, high)?,
            _ => self.snap_range(src, low, high)?,
        };
        self.merge_over(src, low, high, stored)
    }

    pub(crate) fn chunk_v2(&mut self, src: &mut Src<'_>, object: u64, offset: u64, reading: Reading) -> Result<Option<Bytes>, Error> {
        let logical = format::chunk_key(object, offset);
        if let Src::Txn(txn) = src {
            txn.note_read(&logical);
            match txn.get(&logical) {
                Some(Change::Data(bytes)) => return Ok(Some(Bytes::Owned(bytes.to_vec()))),
                Some(Change::Gone) => return Ok(None),
                Some(Change::Put(_)) => return Err(Error::Corrupt("an item read as a chunk")),
                None => {}
            }
        }
        if !matches!(src, Src::At(_)) {
            if let Some(bytes) = self.dirty.get(&(object, offset)) {
                return Ok(Some(Bytes::Owned(bytes.clone())));
            }
        }
        let Some(place) = self.content_place(src, object)? else {
            return Ok(None);
        };
        let Some(value) = self.stored_at(&place, object, offset)? else {
            return Ok(None);
        };
        self.stored_chunk(src, &ChunkPlace::Objects(place), object, offset, Pointer::decode(&value)?, reading).map(Some)
    }

    /// The object tree's item for the chunk of `object` at `offset`.
    pub(crate) fn stored_at(&mut self, place: &Place, object: u64, offset: u64) -> Result<Option<Vec<u8>>, Error> {
        self.obj_get(&chunk_phys(object, place, offset))
    }

    pub(crate) fn chunk_offsets_v2(&mut self, src: &mut Src<'_>, object: u64, from: u64) -> Result<Vec<u64>, Error> {
        let low = format::chunk_key(object, from);
        let high = object_key(object, item::CHUNK + 1, &[]);
        if let Src::Txn(txn) = src {
            txn.note_range(&low, &high);
        }
        // A file the transaction has made is stored nowhere yet, and may
        // have chunks already.
        let mut offsets = BTreeSet::new();
        if let Some(place) = self.content_place(src, object)? {
            let (plow, phigh) = if place.current {
                (format::chunk_key(object, from), object_key(object, item::CHUNK + 1, &[]))
            } else {
                (
                    past_key(object, place.owner, item::CHUNK, &from.to_be_bytes()),
                    past_key(object, place.owner, item::CHUNK + 1, &[]),
                )
            };
            for (k, _) in self.obj_range(&plow, &phigh)? {
                let offset = if place.current {
                    let (_, _, rest) = object_key_parts(&k)?;
                    chunk_offset(rest)?
                } else {
                    let (_, _, _, rest) = past_parts(&k)?;
                    chunk_offset(rest)?
                };
                if offset >= from {
                    offsets.insert(offset);
                }
            }
        }
        if !matches!(src, Src::At(_)) {
            offsets.extend(self.dirty.range((object, from)..=(object, u64::MAX)).map(|(&(_, offset), _)| offset));
        }
        if let Src::Txn(txn) = src {
            for (k, over) in txn.changes_in(&low, &high) {
                let offset = object_key_parts(k).and_then(|(_, _, rest)| chunk_offset(rest))?;
                match over {
                    Change::Gone => {
                        offsets.remove(&offset);
                    }
                    _ => {
                        offsets.insert(offset);
                    }
                }
            }
        }
        Ok(offsets.into_iter().collect())
    }

    /// Files the transaction touches: a committed file, or a file record the
    /// transaction is putting. A directory entry's object is the directory.
    pub(crate) fn file_ids(&mut self, txn: &Txn) -> Result<BTreeSet<u64>, Error> {
        let mut ids = BTreeSet::new();
        for (k, _) in txn.changes() {
            let (id, kind, _) = object_key_parts(k)?;
            if matches!(kind, item::RECORD | item::ATTR | item::CHUNK | item::INLINE) && self.current_file(id)?.is_some() {
                ids.insert(id);
            }
        }
        for (k, over) in txn.changes() {
            if let Change::Put(bytes) = over {
                let (id, kind, rest) = object_key_parts(k)?;
                if kind == item::RECORD && rest.is_empty() && bytes.first() == Some(&(Kind::File as u8)) {
                    ids.insert(id);
                }
            }
        }
        Ok(ids)
    }

    /// Copies the versions this transaction stops making current into the
    /// object tree, before the transaction's items are applied.
    pub(crate) fn archive_versions(&mut self, txn: &Txn) -> Result<(), Error> {
        let ids = self.file_ids(txn)?;
        let k = self.next();
        for id in ids {
            let Some(old) = self.current_file(id)? else { continue };
            let forget = txn.forget.contains(&id);
            // Born with the mark: nothing older was stored. A chunk replace
            // frees the address it stops using.
            if old.no_history() && !forget {
                continue;
            }
            // In the same checkpoint as the version it replaces, that one is
            // not kept: overwriting it must not file a past key at the same
            // sequence as the record that replaces it.
            if forget {
                if old.changed < k {
                    self.archive_meta(id, old.changed)?;
                }
                self.adopt_content(id, old.content, old.changed)?;
                let gone = self.take_past_content(id)?;
                self.delete_held_for(id)?;
                self.obj_put(&forgotten_key(id), Vec::new())?;
                self.defer_runs(id, &gone)?;
                continue;
            }
            let rec_key = object_key(id, item::RECORD, &[]);
            let bytes_changed = match txn.get(&rec_key) {
                Some(Change::Gone) => true,
                Some(Change::Put(bytes)) => format::decode_object(VERSION_2, bytes)?.content != old.content,
                _ => false,
            };
            // The bytes are an older version's, after a change of metadata
            // alone: the new ones are made from all of them.
            if bytes_changed {
                self.adopt_content(id, old.content, old.changed)?;
            }
            // Two transactions in one checkpoint share a sequence.
            if old.changed >= k {
                continue;
            }
            self.archive_meta(id, old.changed)?;
            let owns = old.content == old.changed;
            let blocks = if owns { self.copy_content(id, old.changed, !bytes_changed)? } else { 0 };
            self.put_held(k, old.changed, id, blocks)?;
        }
        Ok(())
    }

    pub(crate) fn apply_v2(&mut self, k: &[u8], over: Over, files: &BTreeSet<u64>) -> Result<(), Error> {
        let (object, kind, rest) = object_key_parts(k)?;
        if kind == item::CHUNK {
            let offset = chunk_offset(rest)?;
            if let Some(old) = self.dirty.remove(&(object, offset)) {
                self.dirty_bytes -= old.len() as u64;
                self.dirty_blocks -= blocks_of(old.len());
                if blocks_of(old.len()) > NODE_BLOCKS {
                    self.dirty_long -= 1;
                }
            }
            match over {
                Over::Data(bytes) if !bytes.is_empty() => {
                    self.dirty_bytes += bytes.len() as u64;
                    self.dirty_blocks += blocks_of(bytes.len());
                    if blocks_of(bytes.len()) > NODE_BLOCKS {
                        self.dirty_long += 1;
                        self.dirty_biggest = self.dirty_biggest.max(blocks_of(bytes.len()));
                    }
                    self.dirty.insert((object, offset), bytes);
                }
                _ => {
                    if let Some(old) = self.obj_delete(k)? {
                        let pointer = Pointer::decode(&old)?;
                        if pointer.kind == KIND_CHUNK {
                            self.defer_runs(object, &[pointer])?;
                        }
                    }
                }
            }
            return Ok(());
        }
        let file = files.contains(&object);
        let put = match over {
            Over::Put(value) => Some(value),
            _ => None,
        };
        match kind {
            item::RECORD if file => {
                match &put {
                    Some(value) => {
                        self.obj_put(k, value.clone())?;
                        self.tree.put(&mut self.st, k, value.clone())?;
                    }
                    None => {
                        self.obj_delete(k)?;
                        self.tree.delete(&mut self.st, k)?;
                    }
                }
            }
            item::RECORD | item::ENTRY => match put {
                Some(value) => {
                    self.tree.put(&mut self.st, k, value)?;
                }
                None => {
                    self.tree.delete(&mut self.st, k)?;
                }
            },
            item::ATTR if file => match put {
                Some(value) => {
                    self.obj_put(k, value)?;
                }
                None => {
                    self.obj_delete(k)?;
                }
            },
            item::ATTR => match put {
                Some(value) => {
                    self.tree.put(&mut self.st, k, value)?;
                }
                None => {
                    self.tree.delete(&mut self.st, k)?;
                }
            },
            item::INLINE | item::PAST | item::FORGOT => match put {
                Some(value) => {
                    self.obj_put(k, value)?;
                }
                None => {
                    self.obj_delete(k)?;
                }
            },
            _ => return Err(Error::Corrupt("key")),
        }
        Ok(())
    }

    pub(crate) fn write_chunks_v2(&mut self) -> Result<(), Error> {
        let birth = self.next();
        for ((object, offset), bytes) in core::mem::take(&mut self.dirty) {
            let blocks = blocks_of(bytes.len());
            let address = self.st.alloc(blocks)?;
            let hash = self.st.write_run(address, &bytes)?;
            let pointer = Pointer {
                address,
                length: bytes.len() as u32,
                hash,
                birth,
                kind: KIND_CHUNK,
                level: 0,
            };
            let old = self.obj_put(&format::chunk_key(object, offset), pointer.encode().to_vec())?;
            if let Some(old) = old {
                let old = Pointer::decode(&old)?;
                if old.address != address {
                    self.defer_runs(object, &[old])?;
                }
            }
            self.st.written.data_bytes += blocks * crate::device::BLOCK as u64;
        }
        self.dirty_bytes = 0;
        self.dirty_blocks = 0;
        self.dirty_biggest = 0;
        self.dirty_long = 0;
        Ok(())
    }

    /// Drops a snapshot on a version-2 pool. Never `NeverPurge`: the mark
    /// keeps that file's version, not the snapshot.
    pub(crate) fn drop_commit_v2(&mut self, sequence: u64) -> Result<u64, Error> {
        self.writable()?;
        if !self.commits.contains(&sequence) {
            return Err(Error::NotFound);
        }
        if sequence == self.vol.head || self.pinned()?.contains(&sequence) {
            return Err(Error::Pinned);
        }
        let dead = self.dead_only_held_by(sequence)?;
        let plan = self.plan_drop(sequence)?;
        // The items of the versions that go, as `take_version` takes them.
        let mut going: Vec<_> = plan
            .drop_seqs
            .iter()
            .map(|(id, seq)| {
                let high = if *seq == u64::MAX {
                    object_key(*id, item::PAST + 1, &[])
                } else {
                    past_key(*id, *seq + 1, 0, &[])
                };
                (past_key(*id, *seq, 0, &[]), high)
            })
            .collect();
        going.sort();
        let commit = key(table::COMMIT, &[VOLUME, sequence], &[]);
        let keys = dead.iter().map(|d| &d.0[..]).chain(plan.held_keys.iter().map(|k| &k[..])).chain([&commit[..]]);
        self.room_to_drop(keys.map(|k| (k.to_vec(), [k, &[0]].concat())).collect(), &going)?;
        self.mutate(|fs| {
            let birth = fs.next();
            let mut freed = 0;
            for (at, address, count) in dead {
                fs.pool.delete(&mut fs.st, &at)?;
                fs.st.space.defer(birth, address, count)?;
                fs.vol.dead_blocks = fs.vol.dead_blocks.checked_sub(count).ok_or(Error::Corrupt("the dead list's block count"))?;
                freed += count;
            }
            for at in &plan.held_keys {
                fs.pool.delete(&mut fs.st, at)?;
            }
            let mut pointers = Vec::new();
            for (id, seq) in &plan.drop_seqs {
                pointers.extend(fs.take_version(*id, *seq)?);
            }
            let mut runs: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
            for (id, pointer) in pointers {
                runs.entry(pointer.address).or_insert((id, pointer.blocks()));
            }
            for (address, (id, count)) in runs {
                if fs.file_stores(id, address)? || fs.st.space.is_available(address) {
                    continue;
                }
                fs.st.space.defer(birth, address, count)?;
                freed += count;
            }
            fs.pool.delete(&mut fs.st, &key(table::COMMIT, &[VOLUME, sequence], &[]))?;
            fs.commits.remove(&sequence);
            fs.pool_dirty = true;
            Ok(freed)
        })
    }

    /// Whether an older name of `object` must answer `NoHistory`: the stub,
    /// the current record, or key `08`.
    pub(crate) fn content_withheld(&mut self, object: u64, stub: &ObjectRecord) -> Result<bool, Error> {
        if stub.no_history() {
            return Ok(true);
        }
        if self.current_file(object)?.is_some_and(|record| record.no_history()) {
            return Ok(true);
        }
        Ok(self.obj_get(&forgotten_key(object))?.is_some())
    }

    pub(crate) fn current_file(&mut self, object: u64) -> Result<Option<ObjectRecord>, Error> {
        match self.obj_get(&object_key(object, item::RECORD, &[]))? {
            Some(bytes) => Ok(Some(ObjectRecord::decode_file(&bytes)?)),
            None => Ok(None),
        }
    }

    fn obj_get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let tree = self.objects.as_ref().ok_or(Error::Corrupt("no object tree"))?;
        tree.get(&mut self.st, key)
    }

    fn obj_put(&mut self, key: &[u8], value: Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
        let tree = self.objects.as_mut().ok_or(Error::Corrupt("no object tree"))?;
        tree.put(&mut self.st, key, value)
    }

    fn obj_delete(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let tree = self.objects.as_mut().ok_or(Error::Corrupt("no object tree"))?;
        tree.delete(&mut self.st, key)
    }

    fn obj_range(&mut self, low: &[u8], high: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        let tree = self.objects.as_ref().ok_or(Error::Corrupt("no object tree"))?;
        tree.range(&mut self.st, low, Some(high))
    }

    fn snap_get(&mut self, src: &Src<'_>, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        match src {
            Src::At(root) => Tree::open(*root, TREE_SNAPSHOT).get(&mut self.st, key),
            _ => self.tree.get(&mut self.st, key),
        }
    }

    fn snap_range(&mut self, src: &Src<'_>, low: &[u8], high: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        match src {
            Src::At(root) => Tree::open(*root, TREE_SNAPSHOT).range(&mut self.st, low, Some(high)),
            _ => self.tree.range(&mut self.st, low, Some(high)),
        }
    }

    fn record_bytes(&mut self, src: &Src<'_>, object: u64) -> Result<Option<Vec<u8>>, Error> {
        let key = object_key(object, item::RECORD, &[]);
        if let Src::At(_) = src {
            return self.snap_get(src, &key);
        }
        if let Some(bytes) = self.obj_get(&key)? {
            return Ok(Some(bytes));
        }
        self.snap_get(src, &key)
    }

    fn file_here(&mut self, src: &Src<'_>, object: u64) -> Result<bool, Error> {
        let key = object_key(object, item::RECORD, &[]);
        if let Src::Txn(txn) = src {
            match txn.get(&key) {
                Some(Change::Put(bytes)) => return Ok(bytes.first() == Some(&(Kind::File as u8))),
                Some(Change::Gone) => return Ok(false),
                Some(Change::Data(_)) => return Err(Error::Corrupt("a chunk read as an item")),
                None => {}
            }
        }
        if let Src::At(_) = src {
            let Some(bytes) = self.snap_get(src, &key)? else { return Ok(false) };
            return Ok(bytes.first() == Some(&(Kind::File as u8)));
        }
        Ok(self.current_file(object)?.is_some())
    }

    /// `(changed-at, items are on the current keys)`.
    fn asked_version(&mut self, src: &Src<'_>, object: u64) -> Result<(u64, bool), Error> {
        if let Src::At(_) = src {
            let bytes = self.record_bytes(src, object)?.ok_or(Error::NotFound)?;
            let stub = format::decode_object(VERSION_2, &bytes)?;
            let current = self.current_file(object)?.is_some_and(|record| record.changed == stub.changed);
            return Ok((stub.changed, current));
        }
        match self.current_file(object)? {
            Some(record) => Ok((record.changed, true)),
            None => Ok((0, true)),
        }
    }

    fn attr_bytes(&mut self, src: &Src<'_>, object: u64, name: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        if !self.file_here(src, object)? {
            return self.snap_get(src, &object_key(object, item::ATTR, name));
        }
        let (seq, current) = self.asked_version(src, object)?;
        let phys = if current {
            object_key(object, item::ATTR, name)
        } else {
            past_key(object, seq, item::ATTR, name)
        };
        self.obj_get(&phys)
    }

    fn file_attrs(&mut self, src: &Src<'_>, object: u64, low: &[u8], high: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        let (seq, current) = self.asked_version(src, object)?;
        if current {
            return self.obj_range(low, high);
        }
        let plow = past_key(object, seq, item::ATTR, &[]);
        let phigh = past_key(object, seq, item::ATTR + 1, &[]);
        let mut out = Vec::new();
        for (k, v) in self.obj_range(&plow, &phigh)? {
            let logical = logical_key(&k)?;
            if logical.as_slice() >= low && logical.as_slice() < high {
                out.push((logical, v));
            }
        }
        Ok(out)
    }

    fn content_item(&mut self, src: &Src<'_>, object: u64, kind: u8, rest: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let Some(place) = self.content_place(src, object)? else {
            return Ok(None);
        };
        let phys = if place.current {
            object_key(object, kind, rest)
        } else {
            past_key(object, place.owner, kind, rest)
        };
        self.obj_get(&phys)
    }

    fn content_place(&mut self, src: &Src<'_>, object: u64) -> Result<Option<Place>, Error> {
        let record = if let Src::At(_) = src {
            match self.record_bytes(src, object)? {
                Some(bytes) => format::decode_object(VERSION_2, &bytes)?,
                None => return Ok(None),
            }
        } else {
            match self.current_file(object)? {
                Some(record) => record,
                None => return Ok(None),
            }
        };
        if record.kind != Kind::File {
            return Ok(None);
        }
        let current = if let Src::At(_) = src {
            self.current_file(object)?.is_some_and(|now| now.changed == record.content)
        } else {
            // A file with the mark has one version: its bytes are where the
            // current ones are, also where a change of metadata alone left
            // the record naming the sequence before.
            record.changed == record.content || record.no_history()
        };
        Ok(Some(Place { owner: record.content, current }))
    }

    fn merge_over(
        &mut self,
        src: &Src<'_>,
        low: &[u8],
        high: &[u8],
        stored: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = stored.into_iter().collect();
        if let Src::Txn(txn) = src {
            for (k, over) in txn.changes_in(low, high) {
                match over {
                    Change::Put(value) => {
                        merged.insert(k.to_vec(), value.to_vec());
                    }
                    Change::Gone => {
                        merged.remove(k);
                    }
                    Change::Data(_) => {}
                }
            }
        }
        Ok(merged.into_iter().collect())
    }

    fn archive_meta(&mut self, id: u64, seq: u64) -> Result<(), Error> {
        let bytes = self.obj_get(&object_key(id, item::RECORD, &[]))?.ok_or(Error::Corrupt("a file record vanished"))?;
        self.obj_put(&past_key(id, seq, item::RECORD, &[]), bytes)?;
        let attrs = self.obj_range(&object_key(id, item::ATTR, &[]), &object_key(id, item::ATTR + 1, &[]))?;
        for (k, v) in attrs {
            let (_, _, name) = object_key_parts(&k)?;
            self.obj_put(&past_key(id, seq, item::ATTR, name), v)?;
        }
        Ok(())
    }

    /// Copies the current `04`/`05` items onto the past version. `relocate`
    /// removes them from the current keys: the new version does not store them.
    fn copy_content(&mut self, id: u64, seq: u64, relocate: bool) -> Result<u64, Error> {
        let chunks = self.obj_range(&object_key(id, item::CHUNK, &[]), &object_key(id, item::CHUNK + 1, &[]))?;
        let inline = self.obj_get(&object_key(id, item::INLINE, &[]))?;
        let mut blocks = 0;
        for (k, v) in &chunks {
            let (_, _, rest) = object_key_parts(k)?;
            blocks += Pointer::decode(v)?.blocks();
            self.obj_put(&past_key(id, seq, item::CHUNK, rest), v.clone())?;
        }
        if let Some(v) = &inline {
            self.obj_put(&past_key(id, seq, item::INLINE, &[]), v.clone())?;
        }
        if relocate {
            for (k, _) in &chunks {
                self.obj_delete(k)?;
            }
            if inline.is_some() {
                self.obj_delete(&object_key(id, item::INLINE, &[]))?;
            }
        }
        Ok(blocks)
    }

    /// The current version does not store the bytes. Copy the owner's items
    /// onto the current keys so the new version, which will, has them.
    fn adopt_content(&mut self, id: u64, owner: u64, changed: u64) -> Result<(), Error> {
        if owner == changed {
            return Ok(());
        }
        let low = past_key(id, owner, item::CHUNK, &[]);
        let high = past_key(id, owner, item::INLINE + 1, &[]);
        let items = self.obj_range(&low, &high)?;
        for (k, v) in items {
            let (_, _, kind, rest) = past_parts(&k)?;
            if kind == item::CHUNK || kind == item::INLINE {
                self.obj_put(&object_key(id, kind, rest), v)?;
            }
        }
        Ok(())
    }

    fn take_past_content(&mut self, id: u64) -> Result<Vec<Pointer>, Error> {
        let items = self.obj_range(&object_key(id, item::PAST, &[]), &object_key(id, item::PAST + 1, &[]))?;
        let mut pointers = Vec::new();
        let mut keys = Vec::new();
        for (k, v) in items {
            let (_, _, kind, _) = past_parts(&k)?;
            if kind == item::CHUNK {
                pointers.push(Pointer::decode(&v)?);
                keys.push(k);
            } else if kind == item::INLINE {
                keys.push(k);
            }
        }
        for k in keys {
            self.obj_delete(&k)?;
        }
        Ok(pointers)
    }

    fn delete_held_for(&mut self, id: u64) -> Result<(), Error> {
        let rows = self.pool.range(
            &mut self.st,
            &key(table::HELD, &[VOLUME], &[]),
            Some(&key(table::HELD, &[VOLUME + 1], &[])),
        )?;
        for (k, _) in rows {
            let ([_, _, _, object], _) = key_numbers::<4>(&k)?;
            if object == id {
                self.pool.delete(&mut self.st, &k)?;
            }
        }
        Ok(())
    }

    fn put_held(&mut self, death: u64, birth: u64, id: u64, blocks: u64) -> Result<(), Error> {
        self.pool
            .put(&mut self.st, &key(table::HELD, &[VOLUME, death, birth, id], &[]), blocks.to_le_bytes().to_vec())?;
        Ok(())
    }

    /// Frees chunk runs `id` no longer stores. A run still named by a version
    /// of this file stays. `head_blocks` is not changed: version 2 does not
    /// count chunk blocks there.
    fn defer_runs(&mut self, id: u64, pointers: &[Pointer]) -> Result<(), Error> {
        let birth = self.next();
        let mut seen = BTreeSet::new();
        for pointer in pointers {
            if !seen.insert(pointer.address) {
                continue;
            }
            if self.file_stores(id, pointer.address)? || self.st.space.is_available(pointer.address) {
                continue;
            }
            self.st.space.defer(birth, pointer.address, pointer.blocks())?;
        }
        Ok(())
    }

    fn file_stores(&mut self, id: u64, address: u64) -> Result<bool, Error> {
        let mut found = false;
        let current = self.obj_range(&object_key(id, item::CHUNK, &[]), &object_key(id, item::CHUNK + 1, &[]))?;
        for (_, v) in &current {
            if Pointer::decode(v)?.address == address {
                found = true;
            }
        }
        if found {
            return Ok(true);
        }
        let past = self.obj_range(&object_key(id, item::PAST, &[]), &object_key(id, item::PAST + 1, &[]))?;
        for (k, v) in &past {
            let (_, _, kind, _) = past_parts(k)?;
            if kind == item::CHUNK && Pointer::decode(v)?.address == address {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn dead_only_held_by(&mut self, sequence: u64) -> Result<Vec<(Vec<u8>, u64, u64)>, Error> {
        let before = self.commits.range(..sequence).next_back().copied().unwrap_or(0);
        let after = self.commits.range(sequence + 1..).next().copied().ok_or(Error::Pinned)?;
        let low = key(table::DEAD, &[VOLUME, sequence + 1], &[]);
        let high = key(table::DEAD, &[VOLUME, after + 1], &[]);
        let mut out = Vec::new();
        for (k, v) in self.pool.range(&mut self.st, &low, Some(&high))? {
            let ([_, _, birth, address], rest) = key_numbers::<4>(&k)?;
            let count = <[u8; 4]>::try_from(v.as_slice()).map_err(|_| Error::Corrupt("dead list"))?;
            if !rest.is_empty() {
                return Err(Error::Corrupt("dead list"));
            }
            if before < birth && birth <= sequence {
                out.push((k, address, u64::from(u32::from_le_bytes(count))));
            }
        }
        Ok(out)
    }

    fn scan_files(&mut self) -> Result<BTreeMap<u64, FileInfo>, Error> {
        let tree = self.objects.as_ref().ok_or(Error::Corrupt("no object tree"))?;
        let items = tree.range(&mut self.st, &[], None)?;
        let mut files: BTreeMap<u64, FileInfo> = BTreeMap::new();
        for (k, v) in items {
            let (id, kind, _) = object_key_parts(&k)?;
            let info = files.entry(id).or_insert(FileInfo {
                current: None,
                past: BTreeMap::new(),
                forgot: false,
            });
            if kind == item::RECORD {
                info.current = Some(ObjectRecord::decode_file(&v)?);
            } else if kind == item::FORGOT {
                info.forgot = true;
            } else if kind == item::PAST {
                let (_, seq, inner, _) = past_parts(&k)?;
                if inner == item::RECORD {
                    info.past.insert(seq, ObjectRecord::decode_file(&v)?);
                }
            }
        }
        Ok(files)
    }

    fn plan_drop(&mut self, sequence: u64) -> Result<DropPlan, Error> {
        let before = self.commits.range(..sequence).next_back().copied().unwrap_or(0);
        let after = self.commits.range(sequence + 1..).next().copied().ok_or(Error::Pinned)?;
        let rows = self.pool.range(
            &mut self.st,
            &key(table::HELD, &[VOLUME], &[]),
            Some(&key(table::HELD, &[VOLUME + 1], &[])),
        )?;
        let mut parsed = Vec::new();
        for (k, _) in &rows {
            let ([id, death, birth, object], rest) = key_numbers::<4>(k)?;
            if id != VOLUME || !rest.is_empty() {
                return Err(Error::Corrupt("held table"));
            }
            parsed.push((k.clone(), death, birth, object));
        }
        let files = self.scan_files()?;
        let mut held: BTreeSet<(u64, u64)> = BTreeSet::new();
        let mut selected = Vec::new();
        for (k, death, birth, object) in &parsed {
            let chosen = before < *birth && *birth <= sequence && sequence < *death && *death <= after;
            if chosen {
                selected.push(k.clone());
            } else if files.get(object).is_some_and(|info| !info.withheld()) {
                held.insert((*object, *birth));
            }
        }
        for (id, info) in &files {
            if info.withheld() {
                continue;
            }
            if let Some(record) = &info.current {
                held.insert((*id, record.changed));
            }
            // Every version of a file that is kept now, and no other.
            let kept = info.current.as_ref().is_some_and(|r| r.never_purge());
            for (seq, _) in &info.past {
                if kept {
                    held.insert((*id, *seq));
                }
            }
        }
        loop {
            let mut added = Vec::new();
            for &(id, seq) in &held {
                let Some(info) = files.get(&id) else { continue };
                let record = if info.current.as_ref().is_some_and(|r| r.changed == seq) {
                    info.current.as_ref()
                } else {
                    info.past.get(&seq)
                };
                if let Some(record) = record {
                    if record.content != seq && !held.contains(&(id, record.content)) {
                        added.push((id, record.content));
                    }
                }
            }
            if added.is_empty() {
                break;
            }
            held.extend(added);
        }
        let mut drop_seqs = BTreeSet::new();
        for (_, death, birth, object) in &parsed {
            let chosen = before < *birth && *birth <= sequence && sequence < *death && *death <= after;
            if chosen && !held.contains(&(*object, *birth)) {
                enqueue_drop(&files, *object, *birth, &held, &mut drop_seqs);
            }
        }
        // A version held only because its file was kept, or as another's
        // content, lost its row when the commit that named it was dropped:
        // nothing would come back to it. Once nothing holds it, record and
        // content go here together, never one without the other.
        for (id, info) in &files {
            if info.withheld() {
                continue;
            }
            drop_seqs.extend(info.past.keys().filter(|seq| !held.contains(&(*id, **seq))).map(|seq| (*id, *seq)));
        }
        Ok(DropPlan { held_keys: selected, drop_seqs: drop_seqs.into_iter().collect() })
    }

    fn take_version(&mut self, id: u64, seq: u64) -> Result<Vec<(u64, Pointer)>, Error> {
        if self.current_file(id)?.is_some_and(|record| record.changed == seq) {
            return Ok(Vec::new());
        }
        let low = past_key(id, seq, 0, &[]);
        let high = if seq == u64::MAX {
            object_key(id, item::PAST + 1, &[])
        } else {
            past_key(id, seq + 1, 0, &[])
        };
        let items = self.obj_range(&low, &high)?;
        let mut pointers = Vec::new();
        for (k, v) in &items {
            let (_, _, kind, _) = past_parts(k)?;
            if kind == item::CHUNK {
                pointers.push((*&id, Pointer::decode(v)?));
            }
        }
        for (k, _) in &items {
            self.obj_delete(k)?;
        }
        Ok(pointers)
    }

    fn conversion_nodes(&self, gather: &Gather) -> u64 {
        let snap = gather.nodes.len() as u64;
        let object = (gather.item_bytes / (NODE as u64 / 2)).max(1) + 8;
        let pool = 8 * (self.pool.height() + 3) + snap / 8 + 8;
        snap + object + pool
    }

    fn gather_v1(&mut self) -> Result<Gather, Error> {
        let mut gather = Gather {
            vers: BTreeMap::new(),
            kinds: BTreeMap::new(),
            head: BTreeMap::new(),
            nodes: BTreeSet::new(),
            chunk_runs: BTreeMap::new(),
            dead: Vec::new(),
            commits: self.commits.iter().copied().collect(),
            item_bytes: 0,
        };
        let head = self.vol.head;
        for &seq in &gather.commits.clone() {
            let root = self.commit_record(seq)?.tree;
            self.collect_nodes(&root, &mut gather.nodes)?;
            self.st.key_max = KEY_MAX;
            let items = Tree::open(root, TREE_VOLUME).range(&mut self.st, &[], None)?;
            let mut here: BTreeMap<u64, u64> = BTreeMap::new();
            for (k, v) in items {
                let (id, kind, rest) = object_key_parts(&k)?;
                match kind {
                    item::RECORD => {
                        let record = ObjectRecord::decode(&v)?;
                        gather.kinds.insert(id, record.kind);
                        if record.kind != Kind::File {
                            continue;
                        }
                        here.insert(id, record.changed);
                        if seq == head {
                            gather.head.insert(id, record.changed);
                        }
                        gather.vers.entry((id, record.changed)).and_modify(|ver| ver.named.push(seq)).or_insert(Ver {
                            record,
                            attrs: Vec::new(),
                            chunks: Vec::new(),
                            inline: None,
                            origin: seq,
                            named: alloc::vec![seq],
                            store: false,
                        });
                    }
                    item::ATTR | item::CHUNK | item::INLINE => {
                        let Some(&changed) = here.get(&id) else {
                            return Err(Error::Corrupt("an item of no object"));
                        };
                        let Some(ver) = gather.vers.get_mut(&(id, changed)) else {
                            return Err(Error::Corrupt("an item of no object"));
                        };
                        if ver.origin != seq {
                            continue;
                        }
                        match kind {
                            item::ATTR => ver.attrs.push((rest.to_vec(), v)),
                            item::CHUNK => {
                                let offset = chunk_offset(rest)?;
                                let pointer = Pointer::decode(&v)?;
                                gather.chunk_runs.insert(pointer.address, pointer.blocks());
                                ver.chunks.push((offset, v));
                            }
                            _ => ver.inline = Some(v),
                        }
                    }
                    _ => {}
                }
            }
        }
        let dead = self.pool.range(
            &mut self.st,
            &key(table::DEAD, &[VOLUME], &[]),
            Some(&key(table::DEAD, &[VOLUME + 1], &[])),
        )?;
        for (k, v) in dead {
            let ([_, _, _, address], rest) = key_numbers::<4>(&k)?;
            let count = u64::from(u32::from_le_bytes(<[u8; 4]>::try_from(v.as_slice()).map_err(|_| Error::Corrupt("dead list"))?));
            if !rest.is_empty() {
                return Err(Error::Corrupt("dead list"));
            }
            gather.dead.push((k, address, count));
        }
        assign_content(&mut gather);
        for ver in gather.vers.values() {
            gather.item_bytes += 80;
            for (name, value) in &ver.attrs {
                gather.item_bytes += (name.len() + value.len() + 16) as u64;
            }
            for (_, value) in &ver.chunks {
                gather.item_bytes += (value.len() + 24) as u64;
            }
            if let Some(bytes) = &ver.inline {
                gather.item_bytes += (bytes.len() + 16) as u64;
            }
        }
        Ok(gather)
    }

    fn collect_nodes(&mut self, pointer: &Pointer, out: &mut BTreeSet<u64>) -> Result<(), Error> {
        if !out.insert(pointer.address) {
            return Ok(());
        }
        self.st.key_max = KEY_MAX;
        let node = self.st.load(pointer, TREE_VOLUME)?;
        let children: Vec<Pointer> = match &node.body {
            Body::Inner(children) => children
                .iter()
                .filter_map(|(_, link)| match link {
                    Link::Disk(pointer) => Some(*pointer),
                    Link::Mem(_) => None,
                })
                .collect(),
            Body::Leaf(_) => Vec::new(),
        };
        for child in children {
            self.collect_nodes(&child, out)?;
        }
        Ok(())
    }

    fn install(&mut self, gather: Gather) -> Result<(), Error> {
        let k = self.next();
        let mut objects = Tree::empty(&mut self.st, TREE_VOLUME)?;
        objects.key_max = KEY_MAX_V2;
        self.objects = Some(objects);
        let mut stored_runs = BTreeSet::new();
        for (&(id, changed), ver) in &gather.vers {
            let current = gather.head.get(&id) == Some(&changed);
            let record = ver.record.encode();
            let rec_key = if current {
                object_key(id, item::RECORD, &[])
            } else {
                past_key(id, changed, item::RECORD, &[])
            };
            self.obj_put(&rec_key, record)?;
            for (name, value) in &ver.attrs {
                let at = if current {
                    object_key(id, item::ATTR, name)
                } else {
                    past_key(id, changed, item::ATTR, name)
                };
                self.obj_put(&at, value.clone())?;
            }
            if !ver.store {
                continue;
            }
            for (offset, value) in &ver.chunks {
                stored_runs.insert(Pointer::decode(value)?.address);
                let at = if current {
                    format::chunk_key(id, *offset)
                } else {
                    past_key(id, changed, item::CHUNK, &offset.to_be_bytes())
                };
                self.obj_put(&at, value.clone())?;
            }
            if let Some(bytes) = &ver.inline {
                let at = if current {
                    object_key(id, item::INLINE, &[])
                } else {
                    past_key(id, changed, item::INLINE, &[])
                };
                self.obj_put(&at, bytes.clone())?;
            }
        }

        let mut roots: BTreeMap<u64, Pointer> = BTreeMap::new();
        let mut memo: BTreeMap<u64, Vec<(Vec<u8>, Pointer)>> = BTreeMap::new();
        for &seq in &gather.commits {
            let old = self.commit_record(seq)?.tree;
            let parts = self.copy_snapshot(&old, &gather, &mut memo)?;
            roots.insert(seq, self.one_root(parts, k)?);
        }

        let mut reach: BTreeMap<u64, (u64, u64, usize, usize)> = BTreeMap::new();
        for (index, &seq) in gather.commits.iter().enumerate() {
            let root = roots[&seq];
            self.mark_reach(&root, index, &mut reach)?;
        }
        let head_index = gather.commits.len().saturating_sub(1);
        let mut head_blocks = 0;
        let mut dead_blocks = 0;
        let mut new_dead = Vec::new();
        for (&address, &(blocks, birth, first, last)) in &reach {
            if last == head_index {
                head_blocks += blocks;
                let _ = (first, birth);
            } else {
                dead_blocks += blocks;
                let next = gather.commits[last + 1];
                new_dead.push((address, birth, next, blocks));
            }
        }

        for (at, _, _) in &gather.dead {
            self.pool.delete(&mut self.st, at)?;
        }
        for (address, birth, death, blocks) in &new_dead {
            let at = key(table::DEAD, &[VOLUME, *death, *birth, *address], &[]);
            self.pool.put(&mut self.st, &at, (*blocks as u32).to_le_bytes().to_vec())?;
        }
        self.write_held_table(&gather)?;

        let mut new_ids: BTreeMap<u64, crate::format::Hash> = BTreeMap::new();
        for &seq in &gather.commits {
            let mut record = self.commit_record(seq)?;
            record.tree = roots[&seq];
            if let Some(id) = new_ids.get(&record.parent) {
                record.parent_id = *id;
            }
            let id = record.id();
            new_ids.insert(seq, id);
            self.pool.put(&mut self.st, &key(table::COMMIT, &[VOLUME, seq], &[]), record.encode())?;
        }

        let mut deferred = BTreeSet::new();
        for &address in &gather.nodes {
            if deferred.insert(address) && !self.st.space.is_available(address) {
                self.st.space.defer(k, address, NODE_BLOCKS)?;
            }
        }
        for (_, address, blocks) in &gather.dead {
            if stored_runs.contains(address) || !deferred.insert(*address) || self.st.space.is_available(*address) {
                continue;
            }
            self.st.space.defer(k, *address, *blocks)?;
        }
        for (&address, &blocks) in &gather.chunk_runs {
            if stored_runs.contains(&address) || !deferred.insert(address) || self.st.space.is_available(address) {
                continue;
            }
            self.st.space.defer(k, address, blocks)?;
        }

        let head_seq = self.vol.head;
        self.version = VERSION_2;
        self.tree = Tree::open(roots[&head_seq], TREE_SNAPSHOT);
        self.vol.head_blocks = head_blocks;
        self.vol.dead_blocks = dead_blocks;
        self.head_id = new_ids[&head_seq];
        self.vol_dirty = false;
        self.pool_dirty = true;
        Ok(())
    }

    fn write_held_table(&mut self, gather: &Gather) -> Result<(), Error> {
        let mut by_file: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for &(id, changed) in gather.vers.keys() {
            by_file.entry(id).or_default().push(changed);
        }
        for (id, seqs) in by_file {
            if gather.vers.get(&(id, seqs[0])).is_some_and(|ver| ver.record.no_history()) {
                continue;
            }
            let head = gather.head.get(&id).copied();
            for (i, changed) in seqs.iter().copied().enumerate() {
                if head == Some(changed) {
                    continue;
                }
                let ver = &gather.vers[&(id, changed)];
                let death = if let Some(&next) = seqs.get(i + 1) {
                    next
                } else {
                    let last = ver.named.iter().copied().max().unwrap_or(changed);
                    match gather.commits.iter().copied().find(|seq| *seq > last) {
                        Some(next) => next,
                        None => continue,
                    }
                };
                let named = gather.commits.iter().any(|seq| changed <= *seq && *seq < death);
                if !named {
                    continue;
                }
                let blocks = if ver.store {
                    ver.chunks.iter().map(|(_, value)| Pointer::decode(value).map(|p| p.blocks()).unwrap_or(0)).sum()
                } else {
                    0
                };
                self.put_held(death, changed, id, blocks)?;
            }
        }
        Ok(())
    }

    fn copy_snapshot(
        &mut self,
        old: &Pointer,
        gather: &Gather,
        memo: &mut BTreeMap<u64, Vec<(Vec<u8>, Pointer)>>,
    ) -> Result<Vec<(Vec<u8>, Pointer)>, Error> {
        if let Some(hit) = memo.get(&old.address) {
            return Ok(hit.clone());
        }
        self.st.key_max = KEY_MAX;
        let node = self.st.load(old, TREE_VOLUME)?;
        let level = node.level;
        let birth = node.body_birth(old.birth);
        let body = node.body.clone();
        drop(node);
        let built = match body {
            Body::Leaf(items) => {
                let kept = filter_leaf(&items, gather)?;
                if kept.is_empty() {
                    Vec::new()
                } else {
                    let key = kept[0].0.clone();
                    let image = NodeImage {
                        level: 0,
                        tree: TREE_SNAPSHOT,
                        birth,
                        items: Items::Leaf(kept),
                    };
                    vec![(key, self.write_node(image)?)]
                }
            }
            Body::Inner(children) => {
                let mut kids = Vec::new();
                for (_, link) in children {
                    let Link::Disk(child) = link else {
                        return Err(Error::Corrupt("tree"));
                    };
                    kids.extend(self.copy_snapshot(&child, gather, memo)?);
                }
                if kids.is_empty() {
                    Vec::new()
                } else {
                    self.write_parts(level, birth, kids)?
                }
            }
        };
        memo.insert(old.address, built.clone());
        Ok(built)
    }

    fn write_parts(&mut self, level: u8, birth: u64, mut children: Vec<(Vec<u8>, Pointer)>) -> Result<Vec<(Vec<u8>, Pointer)>, Error> {
        if children.is_empty() {
            return Ok(Vec::new());
        }
        let image = NodeImage {
            level,
            tree: TREE_SNAPSHOT,
            birth,
            items: Items::Inner(children.clone()),
        };
        if image.encode_for(KEY_MAX).is_some() {
            let key = children[0].0.clone();
            return Ok(vec![(key, self.write_node(image)?)]);
        }
        if children.len() == 1 {
            return Err(Error::Corrupt("a node does not fit"));
        }
        let mid = children.len() / 2;
        let right = children.split_off(mid);
        let mut out = self.write_parts(level, birth, children)?;
        out.extend(self.write_parts(level, birth, right)?);
        Ok(out)
    }

    fn write_node(&mut self, image: NodeImage) -> Result<Pointer, Error> {
        let bytes = image.encode_for(KEY_MAX).ok_or(Error::Corrupt("a node does not fit"))?;
        let address = self.st.alloc_node()?;
        let hash = self.st.write_run(address, &bytes)?;
        let pointer = Pointer {
            address,
            length: NODE as u32,
            hash,
            birth: image.birth,
            kind: KIND_NODE,
            level: image.level,
        };
        self.st.remember(&pointer, Arc::new(Node::from_image(image, address)));
        self.st.written.volume_node_bytes += NODE as u64;
        Ok(pointer)
    }

    fn one_root(&mut self, mut parts: Vec<(Vec<u8>, Pointer)>, birth: u64) -> Result<Pointer, Error> {
        if parts.is_empty() {
            return Err(Error::Corrupt("snapshot vanished"));
        }
        let mut level = parts[0].1.level;
        while parts.len() != 1 {
            level = level.checked_add(1).filter(|level| *level <= LEVEL_MAX).ok_or(Error::TooLarge)?;
            parts = self.write_parts(level, birth, parts)?;
        }
        Ok(parts.pop().ok_or(Error::Corrupt("snapshot vanished"))?.1)
    }

    fn mark_reach(&mut self, pointer: &Pointer, index: usize, reach: &mut BTreeMap<u64, (u64, u64, usize, usize)>) -> Result<(), Error> {
        if let Some(entry) = reach.get_mut(&pointer.address) {
            entry.3 = index;
        } else {
            reach.insert(pointer.address, (pointer.blocks(), pointer.birth, index, index));
        }
        self.st.key_max = KEY_MAX;
        let node = self.st.load(pointer, TREE_SNAPSHOT)?;
        let children: Vec<Pointer> = match &node.body {
            Body::Inner(children) => children
                .iter()
                .filter_map(|(_, link)| match link {
                    Link::Disk(pointer) => Some(*pointer),
                    Link::Mem(_) => None,
                })
                .collect(),
            Body::Leaf(_) => return Ok(()),
        };
        // The first visit walks children. A later visit still walks them so
        // `last` follows every commit that reaches the node.
        let first = reach.get(&pointer.address).map(|entry| entry.2);
        if first == Some(index) || pointer.level > 0 {
            for child in children {
                self.mark_reach(&child, index, reach)?;
            }
        }
        Ok(())
    }
}

pub(crate) struct Place {
    owner: u64,
    current: bool,
}

struct DropPlan {
    held_keys: Vec<Vec<u8>>,
    drop_seqs: Vec<(u64, u64)>,
}

fn chunk_phys(object: u64, place: &Place, offset: u64) -> Vec<u8> {
    if place.current {
        format::chunk_key(object, offset)
    } else {
        past_key(object, place.owner, item::CHUNK, &offset.to_be_bytes())
    }
}

fn logical_key(key: &[u8]) -> Result<Vec<u8>, Error> {
    match past_parts(key) {
        Ok((object, _, kind, rest)) => Ok(object_key(object, kind, rest)),
        Err(_) => Ok(key.to_vec()),
    }
}

/// Marks version `seq` of file `id` for dropping, and every one whose content
/// it goes back to. A loop: a file can have any number of versions, and a
/// service's stack is small.
fn enqueue_drop(files: &BTreeMap<u64, FileInfo>, id: u64, mut seq: u64, held: &BTreeSet<(u64, u64)>, out: &mut BTreeSet<(u64, u64)>) {
    while !held.contains(&(id, seq)) && out.insert((id, seq)) {
        let Some(info) = files.get(&id) else { return };
        if info.current.as_ref().is_some_and(|record| record.changed == seq) {
            out.remove(&(id, seq));
            return;
        }
        match info.past.get(&seq) {
            Some(record) if record.content != seq => seq = record.content,
            _ => return,
        }
    }
}

fn assign_content(gather: &mut Gather) {
    let mut by_file: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for &(id, changed) in gather.vers.keys() {
        by_file.entry(id).or_default().push(changed);
    }
    for (id, seqs) in by_file {
        let no_history = seqs.iter().any(|seq| gather.vers[&(id, *seq)].record.no_history());
        let head = gather.head.get(&id).copied();
        if no_history {
            for seq in seqs {
                let ver = gather.vers.get_mut(&(id, seq)).expect("version");
                ver.record.content = ver.record.changed;
                ver.store = head == Some(seq);
                if !ver.store {
                    ver.chunks.clear();
                    ver.inline = None;
                }
            }
            continue;
        }
        let mut seen: Vec<(u64, u8, bool, Vec<u8>, u64)> = Vec::new();
        for seq in seqs {
            let ver = gather.vers.get_mut(&(id, seq)).expect("version");
            let mut body = Vec::new();
            if let Some(bytes) = &ver.inline {
                body.extend_from_slice(bytes);
            }
            for (offset, value) in &ver.chunks {
                body.extend_from_slice(&offset.to_be_bytes());
                body.extend_from_slice(value);
            }
            let print = (ver.record.size, ver.record.chunk_shift, ver.record.inline(), body);
            if let Some((_, _, _, _, owner)) = seen.iter().find(|item| (item.0, item.1, item.2, &item.3) == (print.0, print.1, print.2, &print.3)) {
                ver.record.content = *owner;
                ver.store = false;
                ver.chunks.clear();
                ver.inline = None;
            } else {
                let owner = ver.record.changed;
                ver.record.content = owner;
                ver.store = true;
                seen.push((print.0, print.1, print.2, print.3, owner));
            }
        }
    }
}

fn filter_leaf(items: &[(Vec<u8>, Vec<u8>)], gather: &Gather) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
    let mut out = Vec::new();
    for (k, v) in items {
        let (id, kind, _) = object_key_parts(k)?;
        let file = gather.kinds.get(&id) == Some(&Kind::File);
        match kind {
            item::RECORD if file => {
                let record = ObjectRecord::decode(v)?;
                let ver = gather.vers.get(&(id, record.changed)).ok_or(Error::Corrupt("snapshot file"))?;
                out.push((k.clone(), ver.record.encode()));
            }
            item::RECORD | item::ENTRY => out.push((k.clone(), v.clone())),
            item::ATTR if !file => out.push((k.clone(), v.clone())),
            item::ATTR | item::CHUNK | item::INLINE => {}
            _ => {}
        }
    }
    Ok(out)
}

trait Birth {
    fn body_birth(&self, fallback: u64) -> u64;
}

impl Birth for Node {
    fn body_birth(&self, fallback: u64) -> u64 {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::{BTreeMap, BTreeSet};

    use super::{FileInfo, enqueue_drop};
    use crate::device::MemDevice;
    use crate::format::{Kind, ObjectRecord, Pointer, chunk_key, past_key};
    use crate::fs::{Durability, FormatOptions, Fs};
    use crate::ops::FileFlags;

    fn pool() -> Fs<MemDevice> {
        let mut options = FormatOptions::default();
        options.version = 2;
        Fs::format(MemDevice::new(2048), options).unwrap()
    }

    #[test]
    fn a_long_chain_of_versions_is_marked_without_recursion() {
        const CHAIN: u64 = 200_000;
        let past = (1..=CHAIN)
            .map(|seq| {
                let record = ObjectRecord {
                    kind: Kind::File,
                    chunk_shift: 12,
                    flags: 0,
                    links: 1,
                    size: 0,
                    created: 1,
                    changed: seq,
                    parent: 0,
                    content: seq.saturating_sub(1).max(1),
                };
                (seq, record)
            })
            .collect();
        let files = BTreeMap::from([(7, FileInfo { current: None, past, forgot: false })]);
        let mut out = BTreeSet::new();
        enqueue_drop(&files, 7, CHAIN, &BTreeSet::new(), &mut out);
        assert_eq!(out.len() as u64, CHAIN);
    }

    #[test]
    fn an_unchanged_chunk_keeps_its_address() {
        let mut fs = pool();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_with(&mut txn, &root, "f", 12).unwrap();
        let mut bytes = alloc::vec![1u8; 8192];
        bytes[4096..].fill(2);
        fs.write(&mut txn, &file, 0, &bytes).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let first = fs.head();
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &[9u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();

        let id = file.id();
        let now = fs.obj_get(&chunk_key(id, 4096)).unwrap().expect("current chunk");
        let then = fs.obj_get(&past_key(id, first, crate::format::item::CHUNK, &4096u64.to_be_bytes())).unwrap().expect("past chunk");
        let shared = Pointer::decode(&now).unwrap().address;
        assert_eq!(shared, Pointer::decode(&then).unwrap().address);
        let replaced = fs.obj_get(&chunk_key(id, 0)).unwrap().expect("replaced chunk");
        assert_ne!(Pointer::decode(&replaced).unwrap().address, shared);
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
    }

    #[test]
    fn a_never_purge_version_remains_after_its_snapshot_is_dropped() {
        let mut fs = pool();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NEVER_PURGE).unwrap();
        fs.write(&mut txn, &file, 0, &[1u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let first = fs.head();
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &[2u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.drop_commit(first).unwrap();
        fs.checkpoint().unwrap();

        let id = file.id();
        let record = fs.obj_get(&past_key(id, first, crate::format::item::RECORD, &[])).unwrap().expect("past record");
        let record = crate::format::ObjectRecord::decode_file(&record).unwrap();
        assert!(record.never_purge());
        assert_eq!(record.size, 4096);
        assert!(fs.obj_get(&past_key(id, first, crate::format::item::CHUNK, &0u64.to_be_bytes())).unwrap().is_some());
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
    }

    #[test]
    fn a_version_from_before_the_mark_remains_too() {
        let mut fs = pool();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NONE).unwrap();
        fs.write(&mut txn, &file, 0, &[1u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let first = fs.head();
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &[2u8; 4096]).unwrap();
        fs.set_never_purge(&mut txn, &file, true).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.drop_commit(first).unwrap();
        fs.checkpoint().unwrap();
        assert!(fs.obj_get(&past_key(file.id(), first, crate::format::item::CHUNK, &0u64.to_be_bytes())).unwrap().is_some());
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
    }

    /// Seed 59 of `full_pools`, small: a version made while the file was
    /// kept outlived its commit, and once the mark was cleared the content it
    /// goes back to was dropped under it.
    #[test]
    fn a_released_version_goes_with_its_content() {
        let mut fs = pool();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NONE).unwrap();
        fs.write(&mut txn, &file, 0, &[1u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let written = fs.head();
        // A change of the record alone: it goes back to the bytes of `written`.
        let mut txn = fs.begin();
        fs.set_never_purge(&mut txn, &file, true).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let marked = fs.head();
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &[2u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.drop_commit(marked).unwrap();
        fs.checkpoint().unwrap();
        let record = past_key(file.id(), marked, crate::format::item::RECORD, &[]);
        assert!(fs.obj_get(&record).unwrap().is_some(), "a kept file's version stays");
        let mut txn = fs.begin();
        fs.set_never_purge(&mut txn, &file, false).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.drop_commit(written).unwrap();
        fs.checkpoint().unwrap();
        assert!(fs.obj_get(&record).unwrap().is_none(), "the record stayed without its content");
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
    }

    #[test]
    fn a_drop_after_the_mark_keeps_what_other_commits_name() {
        let mut fs = pool();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NEVER_PURGE).unwrap();
        fs.write(&mut txn, &file, 0, &[1u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let first = fs.head();
        // The record alone: it goes back to the bytes of `first`.
        let mut txn = fs.begin();
        fs.set_attr(&mut txn, &file, "user.a", Some(b"x")).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let second = fs.head();
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &[2u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let third = fs.head();
        let mut txn = fs.begin();
        fs.set_never_purge(&mut txn, &file, false).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        fs.drop_commit(first).unwrap();
        fs.checkpoint().unwrap();
        for (commit, byte) in [(second, 1u8), (third, 2u8)] {
            let dir = fs.open_at(&root, commit).unwrap();
            let then = fs.lookup(None, &dir, "f").unwrap();
            assert_eq!(fs.read(None, &then, 0, 4096).unwrap(), [byte; 4096]);
        }
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
    }

    /// A file converted with `NO_HISTORY` has past records and no rows: a
    /// drop must not take them, whether it was removed before or after.
    #[test]
    fn a_converted_file_without_history_keeps_its_past_attributes() {
        for removed_first in [false, true] {
            let mut fs = Fs::format(MemDevice::new(2048), FormatOptions::default()).unwrap();
            let root = fs.root();
            let mut txn = fs.begin();
            let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NO_HISTORY).unwrap();
            fs.set_attr(&mut txn, &file, "user.a", Some(b"x")).unwrap();
            fs.write(&mut txn, &file, 0, &[1u8; 4096]).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
            let first = fs.head();
            let mut txn = fs.begin();
            fs.write(&mut txn, &file, 0, &[2u8; 4096]).unwrap();
            fs.commit(txn, Durability::Durable).unwrap();
            let second = fs.head();
            let remove = |fs: &mut Fs<MemDevice>| {
                let mut txn = fs.begin();
                fs.remove(&mut txn, &root, "f").unwrap();
                fs.commit(txn, Durability::Durable).unwrap();
            };
            if removed_first {
                remove(&mut fs);
                fs.convert().unwrap();
            } else {
                fs.convert().unwrap();
                remove(&mut fs);
            }
            fs.drop_commit(second).unwrap();
            fs.checkpoint().unwrap();
            let dir = fs.open_at(&root, first).unwrap();
            let then = fs.lookup(None, &dir, "f").unwrap();
            assert_eq!(fs.get_attr(None, &then, "user.a").unwrap(), Some(b"x".to_vec()), "removed first: {removed_first}");
            let report = fs.check().unwrap();
            assert!(report.ok(), "{:?}", report.errors);
        }
    }

    #[test]
    fn a_removed_file_holds_nothing_once_the_mark_was_taken_away() {
        let mut fs = pool();
        let root = fs.root();
        let mut txn = fs.begin();
        let file = fs.create_file_flagged(&mut txn, &root, "f", 12, FileFlags::NEVER_PURGE).unwrap();
        fs.write(&mut txn, &file, 0, &[1u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let first = fs.head();
        let mut txn = fs.begin();
        fs.write(&mut txn, &file, 0, &[2u8; 4096]).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let second = fs.head();
        let mut txn = fs.begin();
        fs.set_never_purge(&mut txn, &file, false).unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        let off = fs.head();
        let mut txn = fs.begin();
        fs.remove(&mut txn, &root, "f").unwrap();
        fs.commit(txn, Durability::Durable).unwrap();
        for commit in [off, first, second] {
            fs.drop_commit(commit).unwrap();
        }
        fs.checkpoint().unwrap();
        assert!(fs.obj_get(&past_key(file.id(), first, crate::format::item::CHUNK, &0u64.to_be_bytes())).unwrap().is_none());
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:?}", report.errors);
    }
}
