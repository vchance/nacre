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
//! may post them one after the other, as it does at depth 1, or all at once
//! (`docs/design-storage-perf.md` 4.4) without the answer changing. Nothing
//! here makes a system call.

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
        return Err(Status::Invalid);
    };
    if list.len() < needed {
        return Err(Status::Invalid);
    }
    let mut plan = Plan { len: count as usize, extents: [Extent::default(); MAX_EXTENTS] };
    for i in 0..plan.len {
        let at = i * EXTENT_BYTES;
        let (offset, block, blocks) = (word(list, at), word(list, at + 8), word(list, at + 16));
        // The range, the window as a byte count, and the overflow of the
        // byte count are one rule with a plain `READ`.
        let (_, bytes) = transfer(limits, block, blocks)?;
        if u64::from(bytes) > MAX_TRANSFER || offset % 4096 != 0 || offset < LIST_BYTES {
            return Err(Status::Invalid);
        }
        let Some(end) = offset.checked_add(u64::from(bytes)) else {
            return Err(Status::Invalid);
        };
        if end > limits.window {
            return Err(Status::Invalid);
        }
        plan.extents[i] = Extent { offset, block, count: blocks, bytes };
    }
    for i in 0..plan.len {
        for j in 0..i {
            let (a, b) = (&plan.extents[i], &plan.extents[j]);
            if meet(a.offset, u64::from(a.bytes), b.offset, u64::from(b.bytes)) {
                return Err(Status::Invalid);
            }
            if write && meet(a.block, a.count, b.block, b.count) {
                return Err(Status::Invalid);
            }
        }
    }
    Ok(plan)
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
        assert_eq!(plan(&limits(), true, 0, &l), Err(Status::Invalid));
        assert_eq!(plan(&limits(), true, MAX_EXTENTS as u64 + 1, &l), Err(Status::Invalid));
        assert_eq!(plan(&limits(), true, u64::MAX, &l), Err(Status::Invalid));
        // Claims two, and the copy holds one.
        assert_eq!(plan(&limits(), true, 2, &l), Err(Status::Invalid));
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
            assert_eq!(admit(true, &[(8192, 150, 1), bad]), Err(Status::Invalid), "{bad:?}");
            assert_eq!(admit(false, &[bad]), Err(Status::Invalid), "{bad:?}");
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
            assert_eq!(admit(true, &[bad]), Err(Status::Invalid), "{bad:?}");
        }
        // The last page of the window is fine.
        assert!(admit(true, &[((512 << 10) - 4096, 100, 1)]).is_ok());
    }

    #[test]
    fn overlap_is_refused() {
        // Data over data.
        assert_eq!(admit(true, &[(4096, 100, 2), (8192, 110, 1)]), Err(Status::Invalid));
        assert_eq!(admit(false, &[(4096, 100, 2), (8192, 110, 1)]), Err(Status::Invalid));
        // The same extent twice.
        assert_eq!(admit(true, &[(4096, 100, 1), (4096, 100, 1)]), Err(Status::Invalid));
        // Blocks over blocks, for a write only.
        assert_eq!(admit(true, &[(4096, 100, 4), (4096 + 16384, 103, 1)]), Err(Status::Invalid));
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
        assert_eq!(plan(&s, true, 1, &l), Err(Status::Invalid));
    }
}
