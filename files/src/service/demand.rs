//! Session-owned fault cache. The transport copies pages, so evicting a
//! clean version needs no shootdown. Private first touches stay until UNMAP:
//! no reload is sure to give the same bytes, so a full cache answers FULL
//! (docs/filesystem-service.md, "The private cache limit").
use super::ledger::Ledger;
use super::*;
use core::ops::Range;

const PAGE: usize = 4096;
pub(super) const LIMIT: usize = 512 * 1024;

#[derive(Default)]
pub(super) struct Maps {
    next: u64,
    active: Vec<Map>,
    chunks: Vec<Chunk>,
}

impl Maps {
    /// The object of the file mapped as `id`.
    pub(super) fn object_of(&self, id: u64) -> Option<u64> {
        self.active.iter().find(|map| map.id == id).map(|map| map.file.id())
    }
}

#[derive(Clone, Copy)]
struct Map {
    id: u64,
    file: Handle,
    start: u64,
    len: u64,
    chunk: u64,
}

struct Chunk {
    map: u64,
    base: u64,
    valid: usize,
    bytes: Vec<u8>,
    // Exact dirty bytes keep a partial write-back from overwriting
    // unrelated changes by a concurrent file writer. Empty on fixed maps.
    dirty: Bits,
}

/// A bit a byte of a chunk.
struct Bits(Vec<u64>);

impl Bits {
    fn new(len: usize) -> Self {
        Bits(vec![0; len.div_ceil(64)])
    }

    fn get(&self, i: usize) -> bool {
        self.0[i / 64] & 1 << (i % 64) != 0
    }

    fn set(&mut self, range: Range<usize>, on: bool) {
        for i in range {
            if on {
                self.0[i / 64] |= 1 << (i % 64);
            } else {
                self.0[i / 64] &= !(1 << (i % 64));
            }
        }
    }

    fn any(&self, range: Range<usize>) -> bool {
        { range }.any(|i| self.get(i))
    }
}

impl Chunk {
    fn cost(&self) -> usize {
        self.bytes.len() + size_of_val(&self.dirty.0[..])
    }

    fn overlap(&self, range: &Range<u64>) -> Range<usize> {
        let index = |off: u64| off.saturating_sub(self.base).min(self.valid as u64) as usize;
        index(range.start)..index(range.end)
    }
}

impl Maps {
    pub(super) fn clear(&mut self) {
        self.active.clear();
        self.chunks.clear();
    }

    fn fault<D: BlockDevice>(
        &mut self,
        fs: &mut Fs<D>,
        map: Map,
        offset: u64,
    ) -> Result<&mut Chunk, Stop> {
        let base = offset / map.chunk * map.chunk;
        if let Some(i) = self
            .chunks
            .iter()
            .position(|ch| ch.map == map.id && ch.base == base)
        {
            // A later NO_HISTORY mark must also withhold resident bytes.
            if map.file.commit().is_some() {
                fs.map_chunk(&map.file, 0, 0)?;
            }
            return Ok(&mut self.chunks[i]);
        }
        let len = map.chunk as usize;
        let private = map.file.commit().is_none();
        let cost = if private {
            len + len.div_ceil(64) * 8
        } else {
            len
        };
        let mut used: usize = self.chunks.iter().map(Chunk::cost).sum();
        while used + cost > LIMIT {
            let Some(i) = self.chunks.iter().position(|ch| ch.dirty.0.is_empty()) else {
                return refuse(status::FULL);
            };
            used -= self.chunks.remove(i).cost();
        }
        let mut bytes = fs.map_chunk(&map.file, base, len)?;
        let valid = bytes.len();
        if offset - base >= valid as u64 {
            return refuse(status::INVALID);
        }
        bytes.resize(len, 0);
        self.chunks.push(Chunk {
            map: map.id,
            base,
            valid,
            bytes,
            dirty: Bits::new(if private { len } else { 0 }),
        });
        Ok(self.chunks.last_mut().unwrap())
    }

    fn write_back<D: BlockDevice>(
        &mut self,
        fs: &mut Fs<D>,
        ledger: &mut Ledger,
        map: Map,
        range: Range<u64>,
        durability: Durability,
    ) -> Result<[u64; 3], Stop> {
        if map.file.commit().is_some() || !map.file.rights().has(Rights::WRITE) {
            return refuse(status::DENIED);
        }
        let mut txn = fs.begin();
        let size = fs.stat(Some(&mut txn), &map.file)?.size;
        let mut count = 0;
        let mut runs = 0;
        for ch in self.chunks.iter().filter(|ch| ch.map == map.id) {
            let part = ch.overlap(&range);
            let mut i = part.start;
            while i < part.end {
                if !ch.dirty.get(i) {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < part.end && ch.dirty.get(i) {
                    i += 1;
                }
                if ch.base + i as u64 > size {
                    return refuse(status::INVALID);
                }
                runs += 1;
                if runs > TXN_ITEMS {
                    return refuse(status::FULL);
                }
                fs.write(
                    &mut txn,
                    &map.file,
                    ch.base + start as u64,
                    &ch.bytes[start..i],
                )?;
                let (items, bytes) = txn.size();
                if items > TXN_ITEMS || bytes > TXN_BYTES {
                    return refuse(status::FULL);
                }
                count += (i - start) as u64;
            }
        }
        if count == 0 {
            return Ok([0; 3]);
        }
        ledger.admit(fs, &mut txn)?;
        let sequence = ledger.commit(fs, txn, durability)?;
        for ch in self.chunks.iter_mut().filter(|ch| ch.map == map.id) {
            let part = ch.overlap(&range);
            ch.dirty.set(part, false);
        }
        Ok([count, 0, sequence])
    }
}

impl Session {
    pub(super) fn demand<D: BlockDevice>(
        &mut self,
        fs: &mut Fs<D>,
        ledger: &mut Ledger,
        label: u32,
        [id, mode, offset, len]: [u64; 4],
        buffer: &mut [u8],
    ) -> Result<([u64; 3], usize), Stop> {
        let op = label & OP_MASK;
        if label != op && label != (op::WRITE_BACK | DURABLE) {
            return refuse(status::INVALID);
        }
        let aligned = |n: u64| n.is_multiple_of(PAGE as u64);
        if op == op::MAP {
            let file = self.handle(id)?;
            if !file.rights().has(Rights::MAP) {
                return refuse(status::DENIED);
            }
            if mode != u64::from(file.commit().is_none())
                || !aligned(offset)
                || !aligned(len)
                || len == 0
                || offset.checked_add(len).is_none()
                || file.kind() != Kind::File
            {
                return refuse(status::INVALID);
            }
            alive(fs, None, &file)?;
            let chunk = fs.stat(None, &file)?.chunk_size;
            if chunk == 0
                || !aligned(chunk)
                || chunk > LIMIT as u64
                || self.maps.active.len() >= HANDLES
            {
                return refuse(status::FULL);
            }
            let id = self
                .maps
                .next
                .checked_add(1)
                .ok_or(Stop::Status(status::FULL))?;
            self.maps.next = id;
            self.maps.active.push(Map {
                id,
                file,
                start: offset,
                len,
                chunk,
            });
            return Ok(([id, 0, 0], 0));
        }
        if mode != 0 {
            return refuse(status::INVALID);
        }
        let maps = &mut self.maps;
        let pos = maps
            .active
            .iter()
            .position(|m| m.id == id)
            .ok_or(Stop::Status(status::BAD_HANDLE))?;
        let map = maps.active[pos];
        if op == op::UNMAP && offset == 0 && len == 0 {
            maps.active.swap_remove(pos);
            maps.chunks.retain(|ch| ch.map != id);
            return Ok(([0; 3], 0));
        }
        alive(fs, None, &map.file)?;
        if op == op::MAP_STAT && offset == 0 && len == 0 {
            let mut stat = [0; 3];
            for ch in maps.chunks.iter().filter(|ch| ch.map == id) {
                let range = ch.overlap(&(map.start..map.start + map.len));
                stat[0] += range.len().div_ceil(PAGE) as u64;
                if !ch.dirty.0.is_empty() {
                    stat[1] += range
                        .clone()
                        .step_by(PAGE)
                        .filter(|&at| ch.dirty.any(at..range.end.min(at + PAGE)))
                        .count() as u64;
                }
            }
            return Ok((stat, 0));
        }
        if offset >= map.len || len > map.len - offset {
            return refuse(status::INVALID);
        }
        let at = map.start + offset;
        if op == op::WRITE_BACK && len != 0 {
            let how = if label & DURABLE != 0 {
                Durability::Durable
            } else {
                Durability::Atomic
            };
            return Ok((maps.write_back(fs, ledger, map, at..at + len, how)?, 0));
        }
        match op {
            op::MAP_PAGE if len == 0 && aligned(offset) => {}
            op::MAP_STORE if map.file.commit().is_some() => return refuse(status::DENIED),
            op::MAP_STORE if len > 0 && len <= PAGE as u64 - at % PAGE as u64 => {}
            _ => return refuse(status::INVALID),
        }
        let ch = maps.fault(fs, map, at)?;
        let start = (at - ch.base) as usize;
        if start >= ch.valid {
            return refuse(status::INVALID);
        }
        if op == op::MAP_PAGE {
            buffer[..PAGE].copy_from_slice(&ch.bytes[start..start + PAGE]);
            return Ok(([PAGE as u64, 0, 0], PAGE));
        }
        let end = start + len as usize;
        if end > ch.valid {
            return refuse(status::INVALID);
        }
        ch.bytes[start..end].copy_from_slice(&buffer[..len as usize]);
        ch.dirty.set(start..end, true);
        Ok(([len, 0, 0], 0))
    }
}
