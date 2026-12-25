//! The vectored calls, `READV` and `WRITEV` (`docs/design-storage-perf.md` 4.3
//! and section 9): one call, a list of extents.
//!
//! The list is the first page of the session's buffer: up to [`MAX_EXTENTS`]
//! entries of [`EXTENT_BYTES`] (buffer offset in bytes, first logical block,
//! logical blocks; three little-endian `u64`). The client's memory is hostile
//! and changes under the driver, so the driver **copies the list out once**
//! and this module admits the copy, whole, before anything is posted: a
//! refused list refuses the call and nothing is sent. The data of extent `i`
//! is in the buffer from its offset, past the list page.
//!
//! Extents are independent of one another by construction: pairwise disjoint
//! in the buffer (reads and writes) and on the device (writes), so a driver
//! may post them one after the other, as virtio-blk does, or several at once, as
//! NVMe does (`docs/design-storage-perf.md` 4.4). Nothing here makes a system
//! call.

use crate::call::{transfer, Limits};
use crate::service::Status;
use crate::virtio::MAX_TRANSFER;

/// Bytes of one entry of the list.
pub const EXTENT_BYTES: usize = 24;
/// Bytes the list may take: the first page of the buffer. No extent's data
/// starts below it.
pub const LIST_BYTES: u64 = 4096;
/// The most extents one call carries (`docs/design-storage-perf.md` 4.12).
pub const MAX_EXTENTS: usize = 64;

/// One extent, admitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extent {
    /// Where its data is in the session buffer, in bytes: a multiple of 4096,
    /// at least [`LIST_BYTES`].
    pub offset: u64,
    /// The first logical block, relative to the range the caller presented
    /// (or the session's), already checked against it.
    pub block: u64,
    /// How many logical blocks.
    pub count: u64,
    /// The bytes, `count` logical blocks: at most [`MAX_TRANSFER`].
    pub bytes: u32,
}

/// An admitted list: `len` extents, in the order the client gave them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// How many of `extents` are in the call.
    pub len: usize,
    /// The first `len` are the call's.
    pub extents: [Extent; MAX_EXTENTS],
}

impl Plan {
    /// The extents of the call.
    pub fn list(&self) -> &[Extent] {
        &self.extents[..self.len]
    }
}

/// How many bytes of the list `count` extents occupy, `None` if `count` is not
/// one a call may carry.
pub fn list_bytes(count: u64) -> Option<usize> {
    if count == 0 || count > MAX_EXTENTS as u64 {
        return None;
    }
    Some(count as usize * EXTENT_BYTES)
}

/// The entry for one extent, as a client writes it.
pub fn entry(offset: u64, block: u64, count: u64) -> [u8; EXTENT_BYTES] {
    let mut bytes = [0; EXTENT_BYTES];
    bytes[..8].copy_from_slice(&offset.to_le_bytes());
    bytes[8..16].copy_from_slice(&block.to_le_bytes());
    bytes[16..].copy_from_slice(&count.to_le_bytes());
    bytes
}

fn word(list: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&list[at..at + 8]);
    u64::from_le_bytes(word)
}

/// Whether `[a, a + a_len)` and `[b, b + b_len)` share a position. Both are
/// known not to overflow.
const fn meet(a: u64, a_len: u64, b: u64, b_len: u64) -> bool {
    a < b + b_len && b < a + a_len
}

/// Admits `count` extents of `list` (the copy the driver took of the client's
/// first page: at least [`list_bytes`] long) against `limits`, for a write or
/// for a read. All or nothing: the first extent that fails any rule makes the
/// whole call `Err`, and the driver posts nothing.
///
/// For every extent: not empty, a whole number of logical blocks that fits
/// [`MAX_TRANSFER`], its data in the window and past the list page, on a page
/// boundary, and its blocks inside the range. Pairwise: no two extents' data
/// share a byte of the buffer, and, for a write, no two extents' blocks share
/// a block of the device (a client that writes one block twice in one call
/// has not said which lands; nor does the engine ever mean that).
pub fn plan(limits: &Limits, write: bool, count: u64, list: &[u8]) -> Result<Plan, Status> {
    if limits.gone {
        return Err(Status::Gone);
    }
    if !limits.open {
        return Err(Status::Invalid);
    }
    if write && (limits.writes_refused || !limits.range_write) {
        return Err(Status::ReadOnly);
    }
    let Some(needed) = list_bytes(count) else {
        return Err(Status::BadList);
    };
    if list.len() < needed {
        return Err(Status::BadList);
    }
    let mut plan = Plan { len: count as usize, extents: [Extent::default(); MAX_EXTENTS] };
    for i in 0..plan.len {
        let at = i * EXTENT_BYTES;
        let (offset, block, blocks) = (word(list, at), word(list, at + 8), word(list, at + 16));
        // The range, the window as a byte count, and the overflow of the
        // byte count are one rule with a plain `READ`.
        let (_, bytes) = transfer(limits, block, blocks).map_err(|why| if why == Status::Invalid { Status::BadList } else { why })?;
        if u64::from(bytes) > MAX_TRANSFER || offset % 4096 != 0 || offset < LIST_BYTES {
            return Err(Status::BadList);
        }
        let Some(end) = offset.checked_add(u64::from(bytes)) else {
            return Err(Status::BadList);
        };
        if end > limits.window {
            return Err(Status::BadList);
        }
        plan.extents[i] = Extent { offset, block, count: blocks, bytes };
    }
    for i in 0..plan.len {
        for j in 0..i {
            let (a, b) = (&plan.extents[i], &plan.extents[j]);
            if meet(a.offset, u64::from(a.bytes), b.offset, u64::from(b.bytes)) {
                return Err(Status::BadList);
            }
            if write && meet(a.block, a.count, b.block, b.count) {
                return Err(Status::BadList);
            }
        }
    }
    Ok(plan)
}


/// What a client sends of one batch: extents gathered into the session buffer.
/// Pure bookkeeping, no memory of the buffer: the client copies the data where
/// [`Pack::add`] says, writes [`Pack::entries`] to the list page, and sends.
#[derive(Clone, Debug)]
pub struct Pack {
    /// Bytes of data the buffer holds past the list page.
    capacity: usize,
    n: usize,
    used: usize,
    entries: [[u8; EXTENT_BYTES]; MAX_EXTENTS],
    /// Where each part comes from: (extent index, offset in the extent,
    /// offset in the buffer, bytes).
    parts: [(usize, usize, usize, usize); MAX_EXTENTS],
}

impl Pack {
    /// An empty pack for a buffer with `capacity` bytes of data (a multiple of 4096).
    pub fn new(capacity: usize) -> Self {
        Self { capacity, n: 0, used: 0, entries: [[0; EXTENT_BYTES]; MAX_EXTENTS], parts: [(0, 0, 0, 0); MAX_EXTENTS] }
    }

    /// No more fits: 64 extents, or the data area is taken.
    pub fn full(&self) -> bool {
        self.n == MAX_EXTENTS || self.used == self.capacity
    }

    /// How many extents are in the pack.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Whether the pack is empty.
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Bytes of the data area left.
    pub fn room(&self) -> usize {
        self.capacity - self.used
    }

    /// Takes `bytes` (a whole number of pages) as extent `index`'s bytes from
    /// `within`, for `blocks` logical blocks from `block`. Returns the offset in
    /// the buffer of its data. The pack must not be [`full`](Pack::full).
    pub fn add(&mut self, index: usize, within: usize, bytes: usize, block: u64, blocks: u64) -> usize {
        assert!(!self.full() && bytes != 0 && bytes <= self.room() && bytes % 4096 == 0);
        let offset = LIST_BYTES as usize + self.used;
        self.entries[self.n] = entry(offset as u64, block, blocks);
        self.parts[self.n] = (index, within, offset, bytes);
        self.n += 1;
        self.used += bytes;
        offset
    }

    /// The list of the extents in the pack.
    pub fn entries(&self) -> &[[u8; EXTENT_BYTES]] {
        &self.entries[..self.n]
    }

    /// Where each part of the pack comes from (see the field).
    pub fn parts(&self) -> &[(usize, usize, usize, usize)] {
        &self.parts[..self.n]
    }

    /// Empties the pack.
    pub fn clear(&mut self) {
        self.n = 0;
        self.used = 0;
    }
}

/// Splits `extents` (device block in filesystem blocks, bytes: whole pages)
/// into calls: each extent is cut to what the pack holds, and a full pack is
/// handed to `send` (which sends it and, for a write, may reuse the buffer after).
/// `unit` is logical blocks to a block of 4096 bytes. `place(index, within,
/// offset, bytes)` is called for each part as it is added (a write copies
/// its data there). The last, partly filled pack is sent too.
pub fn gather<E>(
    extents: &[(u64, usize)],
    unit: u64,
    capacity: usize,
    mut place: impl FnMut(usize, usize, usize, usize),
    mut send: impl FnMut(&mut Pack) -> Result<(), E>,
) -> Result<(), E> {
    let mut pack = Pack::new(capacity);
    for (index, &(block, bytes)) in extents.iter().enumerate() {
        let mut done = 0;
        while done < bytes {
            if pack.full() {
                send(&mut pack)?;
                pack.clear();
            }
            let take = (bytes - done).min(pack.room());
            let at = block + (done / 4096) as u64;
            let offset = pack.add(index, done, take, at * unit, (take / 4096) as u64 * unit);
            place(index, done, offset, take);
            done += take;
        }
    }
    if !pack.is_empty() {
        send(&mut pack)?;
        pack.clear();
    }
    Ok(())
}

/// Sends `pack` as calls, resuming after a budget stop. `call` makes one
/// call for the extents it is given (it writes them to the list page) and
/// returns the answer's label and word 1. [`answer::AGAIN`] names the first
/// extent not posted: the extents before it completed, so the rest is sent as
/// a new call (they were never posted, and the extents are disjoint).
/// After [`crate::VECTOR_RESUMES`] resumes, or an `AGAIN` that makes no
/// progress (the driver always posts the first extent), the call is given up
/// as `TIMEOUT`. `Err` is the label of the answer that failed.
pub fn send(pack: &Pack, mut call: impl FnMut(&[[u8; EXTENT_BYTES]]) -> (u32, u64)) -> Result<(), u32> {
    use crate::call::answer;
    let mut rest = pack.entries();
    let mut resumes = 0;
    loop {
        let (label, index) = call(rest);
        match label {
            answer::OK => return Ok(()),
            answer::AGAIN => {
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                resumes += 1;
                if index == 0 || index >= rest.len() || resumes > crate::call::VECTOR_RESUMES {
                    return Err(answer::TIMEOUT);
                }
                rest = &rest[index..];
            }
            other => return Err(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn limits() -> Limits {
        Limits {
            logical: 4096,
            blocks: 1000,
            window: 512 << 10,
            max_transfer: MAX_TRANSFER,
            writes_refused: false,
            flush: true,
            open: true,
            gone: false,
            range_start: 100,
            range_blocks: 200,
            range_write: true,
        }
    }

    fn list(entries: &[(u64, u64, u64)]) -> Vec<u8> {
        entries.iter().flat_map(|&(o, b, c)| entry(o, b, c)).collect()
    }

    fn admit(write: bool, entries: &[(u64, u64, u64)]) -> Result<Plan, Status> {
        plan(&limits(), write, entries.len() as u64, &list(entries))
    }

    #[test]
    fn an_honest_list_is_admitted_whole() {
        let p = admit(true, &[(4096, 100, 2), (4096 + 8192, 150, 1), (4096 + 12288, 299, 1)]).unwrap();
        assert_eq!(p.len, 3);
        assert_eq!(p.list()[0], Extent { offset: 4096, block: 100, count: 2, bytes: 8192 });
        assert_eq!(p.list()[2].block, 299);
        // The same list is a fine read, and a read may name one block twice.
        assert!(admit(false, &[(4096, 100, 1), (8192, 100, 1)]).is_ok());
    }

    #[test]
    fn counts_the_list_cannot_carry() {
        let l = list(&[(4096, 100, 1)]);
        assert_eq!(plan(&limits(), true, 0, &l), Err(Status::BadList));
        assert_eq!(plan(&limits(), true, MAX_EXTENTS as u64 + 1, &l), Err(Status::BadList));
        assert_eq!(plan(&limits(), true, u64::MAX, &l), Err(Status::BadList));
        // Claims two, and the copy holds one.
        assert_eq!(plan(&limits(), true, 2, &l), Err(Status::BadList));
        // The most is fine when the list is whole.
        let many: Vec<_> = (0..MAX_EXTENTS as u64).map(|i| (4096 + i * 4096, 100 + i, 1)).collect();
        assert_eq!(admit(true, &many).unwrap().len, MAX_EXTENTS);
    }

    #[test]
    fn extents_that_leave_their_range_or_overflow() {
        for bad in [
            (4096, 99, 1),
            (4096, 300, 1),
            (4096, 299, 2),
            (4096, 100, 201),
            (4096, u64::MAX, 2),
            (4096, 100, u64::MAX),
            (4096, 0, 1),
            (u64::MAX - 4095, 100, 1),
            (u64::MAX & !4095, 100, 1),
        ] {
            // Behind an honest extent: the whole call is refused.
            assert_eq!(admit(true, &[(8192, 150, 1), bad]), Err(Status::BadList), "{bad:?}");
            assert_eq!(admit(false, &[bad]), Err(Status::BadList), "{bad:?}");
        }
    }

    #[test]
    fn zero_length_unaligned_and_outside_the_buffer() {
        for bad in [
            (4096, 100, 0),
            (4097, 100, 1),
            (4096 + 512, 100, 1),
            (0, 100, 1),
            (4095, 100, 1),
            // The data would end past the window (512 KiB).
            ((512 << 10) - 4096 + 4096, 100, 1),
            ((512 << 10) - 4096, 100, 2),
            (4096, 100, 129),
        ] {
            assert_eq!(admit(true, &[bad]), Err(Status::BadList), "{bad:?}");
        }
        // The last page of the window is fine.
        assert!(admit(true, &[((512 << 10) - 4096, 100, 1)]).is_ok());
    }

    #[test]
    fn overlap_is_refused() {
        // Data over data.
        assert_eq!(admit(true, &[(4096, 100, 2), (8192, 110, 1)]), Err(Status::BadList));
        assert_eq!(admit(false, &[(4096, 100, 2), (8192, 110, 1)]), Err(Status::BadList));
        // The same extent twice.
        assert_eq!(admit(true, &[(4096, 100, 1), (4096, 100, 1)]), Err(Status::BadList));
        // Blocks over blocks, for a write only.
        assert_eq!(admit(true, &[(4096, 100, 4), (4096 + 16384, 103, 1)]), Err(Status::BadList));
        assert!(admit(false, &[(4096, 100, 4), (4096 + 16384, 103, 1)]).is_ok());
        // Adjacent is not overlapping, in either order.
        assert!(admit(true, &[(4096 + 4096, 101, 1), (4096, 100, 1)]).is_ok());
    }

    #[test]
    fn a_session_state_that_refuses_refuses() {
        let l = list(&[(4096, 100, 1)]);
        let mut s = limits();
        s.open = false;
        assert_eq!(plan(&s, false, 1, &l), Err(Status::Invalid));
        let mut s = limits();
        s.gone = true;
        assert_eq!(plan(&s, false, 1, &l), Err(Status::Gone));
        let mut s = limits();
        s.range_write = false;
        assert_eq!(plan(&s, true, 1, &l), Err(Status::ReadOnly));
        assert!(plan(&s, false, 1, &l).is_ok());
        let mut s = limits();
        s.writes_refused = true;
        assert_eq!(plan(&s, true, 1, &l), Err(Status::ReadOnly));
    }

    #[test]
    fn small_logical_blocks_count_in_their_own_units() {
        let mut s = limits();
        s.logical = 512;
        // 8 blocks of 512 is one page; a page-aligned offset, 4096 bytes.
        let l = list(&[(4096, 100, 8), (8192, 108, 16)]);
        let p = plan(&s, true, 2, &l).unwrap();
        assert_eq!(p.list()[1].bytes, 8192);
        // Window as bytes, not blocks.
        let l = list(&[(4096, 100, (512 << 10) / 512)]);
        assert_eq!(plan(&s, true, 1, &l), Err(Status::BadList));
    }
}
