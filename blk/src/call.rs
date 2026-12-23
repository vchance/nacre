//! One `CALL` per request (`docs/virtio-blk.md` section 5).
//!
//! The label is the operation. The four words are what a ring descriptor
//! would carry. The session's buffer is the client's memory object: a
//! transfer names a range at its start, and the driver does not copy the
//! payload.

use crate::service::Status;
use crate::virtio::{sector_of, MAX_TRANSFER};

/// Bytes of the record [`info_record`] writes at the start of the buffer.
pub const INFO_BYTES: usize = 58;

/// A page, and the unit of the count in `OPEN`.
const PAGE: u64 = 4096;

/// Operations. `OPEN` is the one that brings the buffer.
pub mod op {
    /// (pages) and the memory capability. A second open is [`super::answer::FULL`].
    pub const OPEN: u32 = 1;
    /// () -> the four words below. The record is written when the buffer is open.
    pub const INFO: u32 = 2;
    /// (block, count). The device writes `count` logical blocks at the start of the buffer.
    pub const READ: u32 = 3;
    /// (block, count, 1 to ask for `FUA`). The device reads them from the buffer.
    pub const WRITE: u32 = 4;
    /// (). Durable when it completes, for writes that completed before it was submitted.
    pub const FLUSH: u32 = 5;
    /// Not negotiated.
    pub const DISCARD: u32 = 6;
    /// (start, count, 1 to keep write). Narrows the session's range.
    pub const DERIVE: u32 = 7;
    /// (start, count, 1 to keep write). The program derives a kernel range
    /// inside the device and moves that capability to the caller. The
    /// in-memory service does not: this needs the kernel.
    pub const RANGE: u32 = 8;
    /// (). The storage manager moves the caller's partition range to the
    /// caller. The driver answers [`super::answer::UNSUPPORTED`].
    pub const HANDOFF: u32 = 9;
    /// (). Only on the endpoint badged [`super::SHUTDOWN_BADGE`]: the driver
    /// flushes, shuts its drive down cleanly and ends its session loop. A
    /// driver that has nothing to shut down answers
    /// [`super::answer::UNSUPPORTED`] and goes on.
    pub const SHUTDOWN: u32 = 10;
    /// (badge). Only on the endpoint badged [`super::SHUTDOWN_BADGE`] (the
    /// supervisor's): the driver ends the open session if a call with that
    /// badge opened it, and answers [`super::answer::OK`] either way. The
    /// supervisor sends it after an instance of a client has ended and before
    /// the next starts, so the driver never holds the session of a dead client
    /// against its successor (`docs/restart-r5.md`).
    pub const RELEASE: u32 = 11;
}

/// The badge every client's capability to the driver carries. A badge is set
/// once, so a holder of one cannot derive [`SHUTDOWN_BADGE`] from it.
pub const CLIENT_BADGE: u64 = 1;

/// The badge of the capability the supervisor gives the file service's
/// `instance`th instance (`docs/design-restart.md` 6.4): [`CLIENT_BADGE`] for
/// instance 0, and the instance number above bit 31 for the others, so that
/// no two instances of a client share one and none equals [`SHUTDOWN_BADGE`].
pub const fn client_badge(instance: u32) -> u64 {
    CLIENT_BADGE | (instance as u64) << 32
}

/// Whether a call uses the session's buffer, and so only the client that
/// opened the session may make it. `INFO`, `RANGE` and the rest name no
/// buffer: a client reads the disk's size before it opens its session.
pub const fn uses_session(label: u32) -> bool {
    matches!(label, op::READ | op::WRITE | op::FLUSH | op::DISCARD | op::DERIVE)
}

/// Whether a call with `badge` may use the session that `opened` (the badge
/// of the open call; `None` for no session) holds: only its opener's badge
/// may, a later `OPEN` replaces it, and a call that needs no session is not
/// bound.
pub const fn session_allows(opened: Option<u64>, label: u32, badge: u64) -> bool {
    match opened {
        Some(owner) if uses_session(label) => owner == badge,
        _ => true,
    }
}

/// Whether a call with `badge` may ask for [`op::RANGE`]: only the
/// supervisor's ([`SHUTDOWN_BADGE`]) and [`RANGE_BADGE`], which root lends the
/// storage manager. A range reaches any extent the driver's roots allow, so a
/// client must not mint one for itself.
pub const fn range_allowed(badge: u64) -> bool {
    badge == SHUTDOWN_BADGE || badge == RANGE_BADGE
}

/// Whether a call with `badge` may make the call `label` at all.
/// [`RANGE_BADGE`] makes [`op::RANGE`] and nothing else: it cannot shut the
/// driver down, release a session, or open one.
pub const fn badge_allows(badge: u64, label: u32) -> bool {
    badge != RANGE_BADGE || label == op::RANGE
}

/// Whether an `OPEN` with `badge` may take the place of the open session
/// (`opened`: the badge that opened it, `None` for no session): only the
/// session's own badge may. Another badge is answered [`answer::FULL`] and
/// the session stays: a client cannot take a live client's session, and the
/// supervisor releases a dead one's with [`op::RELEASE`].
pub const fn open_allowed(opened: Option<u64>, badge: u64) -> bool {
    match opened {
        Some(owner) => owner == badge,
        None => true,
    }
}

/// Whether [`op::RELEASE`] of `badge` ends the session that `opened` holds.
pub const fn release_ends(opened: Option<u64>, badge: u64) -> bool {
    match opened {
        Some(owner) => owner == badge,
        None => false,
    }
}

/// What went wrong under a call, for what it retires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The client's buffer is not there any more (its budget was destroyed):
    /// the client's trouble.
    ClientBuffer,
    /// The device did not answer in time, or reported itself dead.
    Device,
}

impl Fault {
    /// Whether the fault ends the caller's session.
    pub const fn ends_session(self) -> bool {
        matches!(self, Fault::ClientBuffer)
    }
}

/// Whether the fault retires the whole device, for every later client. Only a
/// device fault does: a dead client must not cost its successors the disk
/// (`docs/restart-r3.md`).
pub const fn retires_device(fault: Fault) -> bool {
    matches!(fault, Fault::Device)
}

/// The badge of the one capability to the driver that may send
/// [`op::SHUTDOWN`]: the root task's.
pub const SHUTDOWN_BADGE: u64 = 0x5348_5554;

/// The badge of the capability the storage manager holds to ask for
/// partitions' ranges ([`op::RANGE`]), and nothing else: not `SHUTDOWN`, not
/// `RELEASE`, no session. Root derives it from the unbadged endpoint, as it
/// does [`SHUTDOWN_BADGE`]. Distinct from every [`client_badge`] (their low
/// 32 bits are 1, this one's are not).
pub const RANGE_BADGE: u64 = 0x5247_4e47;

/// What an answer's label says. A medium error also names the block in word 0.
pub mod answer {
    /// Done.
    pub const OK: u32 = 0;
    /// The request is malformed. Nothing was done.
    pub const INVALID: u32 = 1;
    /// Discard, and a write that asks for `FUA`. Virtio 1.2 has no such flag.
    pub const UNSUPPORTED: u32 = 2;
    /// A second session.
    pub const FULL: u32 = 3;
    /// The device is read-only, or it has a volatile cache and no flush.
    pub const READ_ONLY: u32 = 4;
    /// The medium failed the request. Word 0 is the logical block.
    pub const MEDIUM: u32 = 5;
    /// The device is gone.
    pub const GONE: u32 = 6;
    /// The device did not finish before the deadline. It is then gone.
    pub const TIMEOUT: u32 = 7;
    /// The badge of the call may not make it: `RANGE` from anyone but the
    /// supervisor. Nothing was done.
    pub const NOT_PERMITTED: u32 = 8;
}

/// How a client's call to the driver ended when it did not succeed, as far
/// as telling a replaced driver from a failing device needs
/// (`docs/restart-w2.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The call itself failed: the driver's endpoint went, or the capability
    /// the call carried (the range) or used was revoked. The driver instance
    /// the call was made to is gone.
    Gone,
    /// The call's own deadline passed.
    TimedOut,
    /// The driver answered with this label.
    Answered(u32),
    /// Anything else (a refused message, a full table).
    Other,
}

/// Whether a failed data call says that the **driver instance** the caller
/// was served by has been replaced: the call died with it, or a new driver
/// received it with no session and no range of its own to honour
/// ([`answer::INVALID`]). A client may then wait for the supervisor to tell it
/// where the new one is, instead of treating the pool as failed. A medium
/// error, a read-only or retired device ([`answer::GONE`],
/// [`answer::TIMEOUT`]) and a call that merely ran out of time are the
/// device's own: never a reason to wait, and never to go on writing.
pub const fn instance_lost(ended: Ended) -> bool {
    matches!(ended, Ended::Gone | Ended::Answered(answer::INVALID))
}

/// The pages of the session buffer `files` and `store` open: 512 KiB, one NVMe
/// command on a drive whose MDTS is that large.
pub const SESSION_PAGES: u64 = 128;
/// The longest the NVMe driver waits for one command other than a Flush.
pub const NVME_COMMAND_PATIENCE_NS: u64 = 5_000_000_000;
/// The longest the NVMe driver waits for a Flush: a drive with a large
/// volatile cache may need longer than any other command.
pub const NVME_FLUSH_PATIENCE_NS: u64 = 30_000_000_000;
/// The longest the drive may take to finish a shutdown (`CSTS.SHST`).
pub const NVME_SHUTDOWN_PATIENCE_NS: u64 = 10_000_000_000;
/// The most an NVMe driver spends on all the commands one read or write call
/// splits into (MDTS may be small). Past it the call fails and the controller
/// is retired, so the driver always answers within this and one command more.
pub const NVME_TRANSFER_BUDGET_NS: u64 = 30_000_000_000;
/// The longest the virtio-blk driver waits for one request.
pub const VIRTIO_PATIENCE_NS: u64 = 2_000_000_000;
/// How long a client waits for the driver to answer one call. It must be
/// strictly longer than every bounded wait the driver makes, so a driver
/// that ends in a `TIMEOUT` answer is always heard, and a failed call ends
/// as an error rather than as a client that gave up while the driver waits.
/// (A data call split into several NVMe commands is held to
/// `NVME_TRANSFER_BUDGET_NS` in all.)
pub const DRIVER_CALL_WAIT_NS: u64 = NVME_FLUSH_PATIENCE_NS + 15_000_000_000;
/// How long a client of `store` waits: strictly longer than the call `store`
/// itself makes to the driver.
pub const STORE_CALL_WAIT_NS: u64 = DRIVER_CALL_WAIT_NS + 15_000_000_000;
/// The same wait for the ESP installer, which also calls `store`.
pub const ESP_CALL_WAIT_NS: u64 = STORE_CALL_WAIT_NS;

/// Word 3 of an `INFO` answer, above the queue depth in the low 16 bits.
pub mod info_flag {
    /// A volatile write cache is present.
    pub const VOLATILE: u64 = 1 << 16;
    /// `FLUSH` was negotiated.
    pub const FLUSH: u64 = 1 << 17;
    /// `FUA` is supported. This driver never sets it.
    pub const FUA: u64 = 1 << 18;
    /// The device is read-only.
    pub const READ_ONLY: u64 = 1 << 19;
    /// Writes and flushes are refused.
    pub const WRITES_REFUSED: u64 = 1 << 20;
    /// The kernel's mark (`abi::dma::quality`), shifted up from bit 24.
    pub const MARK_SHIFT: u32 = 24;
}

/// What the device will still accept. The program and the fake disk both ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// 512 or 4096.
    pub logical: u32,
    /// Capacity in logical blocks.
    pub blocks: u64,
    /// Bytes of the open buffer. Zero when no session is open.
    pub window: u64,
    /// [`crate::Negotiated::writes_refused`].
    pub writes_refused: bool,
    /// `FLUSH` was negotiated.
    pub flush: bool,
    /// A session is open.
    pub open: bool,
    /// A timeout or a lost device. Later requests answer [`Status::Gone`].
    pub gone: bool,
    /// First logical block of the session's range. The whole device at first.
    pub range_start: u64,
    /// Logical blocks in the session's range.
    pub range_blocks: u64,
    /// Writes inside the range are admitted.
    pub range_write: bool,
}

/// A request the device should perform. `Open` has not been applied yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The buffer is this many bytes, already checked against the 2 MiB limit.
    Open {
        /// Pages times 4096.
        bytes: u64,
    },
    /// Report the device. No session is required.
    Info,
    /// Read `bytes` at `sector`.
    Read {
        /// The logical block the caller named.
        block: u64,
        /// The 512-byte sector field.
        sector: u64,
        /// Bytes to move.
        bytes: u32,
    },
    /// Write `bytes` at `sector`.
    Write {
        /// The logical block the caller named.
        block: u64,
        /// The 512-byte sector field.
        sector: u64,
        /// Bytes to move.
        bytes: u32,
    },
    /// A flush with no payload.
    Flush,
    /// The session's range is now this.
    Narrow {
        /// First logical block.
        start: u64,
        /// How many.
        blocks: u64,
        /// Writes stay admitted.
        write: bool,
    },
}

/// The label and the four words of an answer.
pub fn reply_of(status: Status) -> (u32, [u64; 4]) {
    let mut words = [0; 4];
    let label = match status {
        Status::Ok => answer::OK,
        Status::Invalid => answer::INVALID,
        Status::Unsupported => answer::UNSUPPORTED,
        Status::Full => answer::FULL,
        Status::ReadOnly => answer::READ_ONLY,
        Status::Medium(block) => {
            words[0] = block;
            answer::MEDIUM
        }
        Status::Gone => answer::GONE,
    };
    (label, words)
}

/// Whether this call may be posted. `Err` is the answer, and nothing is posted.
pub fn admit(limits: &Limits, label: u32, words: [u64; 4]) -> Result<Action, Status> {
    if limits.gone {
        return Err(Status::Gone);
    }
    match label {
        op::OPEN => {
            if limits.open {
                return Err(Status::Full);
            }
            let pages = words[0];
            let Some(bytes) = pages.checked_mul(PAGE) else {
                return Err(Status::Invalid);
            };
            if pages == 0 || bytes > MAX_TRANSFER {
                return Err(Status::Invalid);
            }
            Ok(Action::Open { bytes })
        }
        op::INFO => Ok(Action::Info),
        op::READ => {
            let (sector, bytes) = transfer(limits, words[0], words[1])?;
            Ok(Action::Read { block: words[0], sector, bytes })
        }
        op::WRITE => {
            if words[2] != 0 {
                return Err(Status::Unsupported);
            }
            if limits.writes_refused || !limits.range_write {
                return Err(Status::ReadOnly);
            }
            let (sector, bytes) = transfer(limits, words[0], words[1])?;
            Ok(Action::Write { block: words[0], sector, bytes })
        }
        op::FLUSH => {
            if !limits.open {
                return Err(Status::Invalid);
            }
            if limits.writes_refused || !limits.range_write {
                return Err(Status::ReadOnly);
            }
            if !limits.flush {
                return Err(Status::Unsupported);
            }
            Ok(Action::Flush)
        }
        op::DISCARD => Err(Status::Unsupported),
        op::DERIVE => {
            let start = words[0];
            let count = words[1];
            let write = words[2] != 0;
            if count == 0 {
                return Err(Status::Invalid);
            }
            if write && !limits.range_write {
                return Err(Status::ReadOnly);
            }
            let Some(end) = start.checked_add(count) else {
                return Err(Status::Invalid);
            };
            let Some(parent) = limits.range_start.checked_add(limits.range_blocks) else {
                return Err(Status::Invalid);
            };
            if start < limits.range_start || end > parent {
                return Err(Status::Invalid);
            }
            Ok(Action::Narrow { start, blocks: count, write })
        }
        _ => Err(Status::Unsupported),
    }
}

/// Whether `count` blocks from `start` lie inside the `blocks` blocks from
/// `first`: the window a write must stay in.
pub fn inside(first: u64, blocks: u64, start: u64, count: u64) -> bool {
    let (Some(end), Some(window_end)) = (start.checked_add(count), first.checked_add(blocks)) else {
        return false;
    };
    count != 0 && start >= first && end <= window_end
}

fn transfer(limits: &Limits, block: u64, count: u64) -> Result<(u64, u32), Status> {
    if !limits.open {
        return Err(Status::Invalid);
    }
    let logical = u64::from(limits.logical);
    let Some(bytes) = count.checked_mul(logical) else {
        return Err(Status::Invalid);
    };
    if count == 0 || bytes > limits.window || bytes > MAX_TRANSFER {
        return Err(Status::Invalid);
    }
    let Some(parent) = limits.range_start.checked_add(limits.range_blocks) else {
        return Err(Status::Invalid);
    };
    if block < limits.range_start || block.checked_add(count).is_none_or(|end| end > parent) {
        return Err(Status::Invalid);
    }
    let Some(sector) = sector_of(block, limits.logical) else {
        return Err(Status::Invalid);
    };
    let Ok(bytes) = u32::try_from(bytes) else {
        return Err(Status::Invalid);
    };
    Ok((sector, bytes))
}

/// The four words of `INFO`: logical and physical, capacity, the largest
/// transfer, then depth and the flags.
pub fn info_words(info: &crate::Info) -> [u64; 4] {
    let mut flags = u64::from(info.depth);
    if info.volatile_cache {
        flags |= info_flag::VOLATILE;
    }
    if info.flush {
        flags |= info_flag::FLUSH;
    }
    if info.fua {
        flags |= info_flag::FUA;
    }
    if info.read_only {
        flags |= info_flag::READ_ONLY;
    }
    if info.writes_refused {
        flags |= info_flag::WRITES_REFUSED;
    }
    flags |= mark_bits(info.mark) << info_flag::MARK_SHIFT;
    [
        u64::from(info.logical) | u64::from(info.physical) << 32,
        info.blocks,
        info.max_transfer,
        flags,
    ]
}

/// The same facts, in the buffer, plus the identity and the absent fields.
///
/// Discard, zones and the power-fail atomic size are zero.
pub fn info_record(info: &crate::Info) -> [u8; INFO_BYTES] {
    let mut bytes = [0; INFO_BYTES];
    bytes[..4].copy_from_slice(&info.logical.to_le_bytes());
    bytes[4..8].copy_from_slice(&info.physical.to_le_bytes());
    bytes[8..16].copy_from_slice(&info.blocks.to_le_bytes());
    bytes[16..24].copy_from_slice(&info.max_transfer.to_le_bytes());
    bytes[24..26].copy_from_slice(&info.depth.to_le_bytes());
    bytes[26] = u8::from(info.volatile_cache);
    bytes[27] = u8::from(info.flush);
    bytes[28] = u8::from(info.fua);
    bytes[29] = u8::from(info.read_only);
    bytes[30] = u8::from(info.writes_refused);
    bytes[31] = mark_bits(info.mark) as u8;
    bytes[32..52].copy_from_slice(&info.identity);
    bytes
}

fn mark_bits(mark: crate::Mark) -> u64 {
    match mark {
        crate::Mark::Confined => 1,
        crate::Mark::Weaker => 1 | 2,
        crate::Mark::Trusted => 4,
    }
}

#[cfg(test)]
mod window_tests {
    use super::inside;

    #[test]
    fn a_write_stays_in_its_window() {
        // A window of blocks 100..150.
        assert!(inside(100, 50, 100, 50));
        assert!(inside(100, 50, 149, 1));
        assert!(!inside(100, 50, 99, 1));
        assert!(!inside(100, 50, 99, 2));
        assert!(!inside(100, 50, 149, 2));
        assert!(!inside(100, 50, 150, 1));
        assert!(!inside(100, 50, 0, 1));
        assert!(!inside(100, 50, 100, 0));
        assert!(!inside(100, 50, u64::MAX, 2));
        assert!(!inside(100, 50, 100, u64::MAX));
    }
}

#[cfg(test)]
mod badge_tests {
    use super::*;

    #[test]
    fn instance_badges_differ_and_never_name_shutdown() {
        assert_eq!(client_badge(0), CLIENT_BADGE);
        let mut seen = [0u64; 64];
        for (i, slot) in seen.iter_mut().enumerate() {
            *slot = client_badge(i as u32);
            assert_ne!(*slot, SHUTDOWN_BADGE);
        }
        for i in 0..seen.len() {
            for j in 0..i {
                assert_ne!(seen[i], seen[j]);
            }
        }
        assert_ne!(client_badge(u32::MAX), SHUTDOWN_BADGE);
    }

    #[test]
    fn a_client_fault_ends_its_session_and_not_the_device() {
        assert!(Fault::ClientBuffer.ends_session());
        assert!(!retires_device(Fault::ClientBuffer));
        assert!(retires_device(Fault::Device));
        assert!(!Fault::Device.ends_session());
    }

    #[test]
    fn only_the_opener_uses_the_session() {
        let old = client_badge(1);
        let new = client_badge(2);
        for label in [op::READ, op::WRITE, op::FLUSH, op::DISCARD, op::DERIVE] {
            assert!(session_allows(Some(old), label, old));
            assert!(!session_allows(Some(old), label, new));
            assert!(session_allows(None, label, new));
        }
        for label in [op::INFO, op::OPEN, op::RANGE, op::HANDOFF, op::SHUTDOWN, op::RELEASE] {
            assert!(session_allows(Some(old), label, new), "{label}");
        }
    }

    #[test]
    fn only_the_supervisor_asks_for_a_range() {
        assert!(range_allowed(SHUTDOWN_BADGE));
        assert!(!range_allowed(0));
        assert!(!range_allowed(CLIENT_BADGE));
        assert!(!range_allowed(client_badge(1)));
        assert!(!range_allowed(client_badge(7)));
        assert!(range_allowed(RANGE_BADGE));
    }

    #[test]
    fn the_range_badge_ranges_and_does_nothing_else() {
        assert!(badge_allows(RANGE_BADGE, op::RANGE));
        for label in [op::INFO, op::OPEN, op::READ, op::WRITE, op::FLUSH, op::DERIVE, op::HANDOFF, op::SHUTDOWN, op::RELEASE] {
            assert!(!badge_allows(RANGE_BADGE, label), "{label}");
        }
        // The other badges are not narrowed.
        for label in [op::INFO, op::OPEN, op::SHUTDOWN, op::RELEASE, op::RANGE] {
            assert!(badge_allows(SHUTDOWN_BADGE, label));
            assert!(badge_allows(CLIENT_BADGE, label));
        }
        // It is not the supervisor's, and no client's.
        assert_ne!(RANGE_BADGE, SHUTDOWN_BADGE);
        assert!((0..64).all(|i| client_badge(i) != RANGE_BADGE));
        assert_eq!(answer::NOT_PERMITTED, 8);
    }

    #[test]
    fn only_the_owner_reopens_and_the_supervisor_releases() {
        let (old, new) = (client_badge(1), client_badge(2));
        assert!(open_allowed(None, new));
        assert!(open_allowed(Some(old), old));
        assert!(!open_allowed(Some(old), new));
        // A release names the owner's badge, and nobody else's.
        assert!(release_ends(Some(old), old));
        assert!(!release_ends(Some(old), new));
        assert!(!release_ends(None, old));
        // After the release the successor opens.
        let after = if release_ends(Some(old), old) { None } else { Some(old) };
        assert!(open_allowed(after, new));
        assert_eq!(op::RELEASE, 11);
    }
}

#[cfg(test)]
mod loss_tests {
    use super::*;

    #[test]
    fn only_a_replaced_driver_is_a_lost_instance() {
        assert!(instance_lost(Ended::Gone));
        assert!(instance_lost(Ended::Answered(answer::INVALID)));
        for label in [answer::OK, answer::UNSUPPORTED, answer::FULL, answer::READ_ONLY, answer::MEDIUM, answer::GONE, answer::TIMEOUT, answer::NOT_PERMITTED] {
            assert!(!instance_lost(Ended::Answered(label)), "{label}");
        }
        assert!(!instance_lost(Ended::TimedOut));
        assert!(!instance_lost(Ended::Other));
    }
}

#[cfg(test)]
mod wait_order_tests {
    use super::*;

    #[test]
    fn a_client_outwaits_what_it_calls() {
        for driver in [NVME_FLUSH_PATIENCE_NS, NVME_COMMAND_PATIENCE_NS, NVME_TRANSFER_BUDGET_NS, VIRTIO_PATIENCE_NS] {
            assert!(DRIVER_CALL_WAIT_NS > driver);
        }
        assert!(STORE_CALL_WAIT_NS > DRIVER_CALL_WAIT_NS);
        // A shutdown call flushes, then waits for the drive to say it is done.
        assert!(DRIVER_CALL_WAIT_NS > NVME_FLUSH_PATIENCE_NS + NVME_SHUTDOWN_PATIENCE_NS);
        // esp calls store, as files does.
        assert!(ESP_CALL_WAIT_NS > DRIVER_CALL_WAIT_NS);
    }
}
