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
    /// (count of extents). The first page of the buffer lists the extents
    /// ([`crate::EXTENT_BYTES`] each), the device reads each into its place in
    /// the buffer. The list is admitted whole before any extent is posted (a
    /// refusal posts nothing); then the driver posts them, one after the other or
    /// several at once, and answers when none is in flight. Never mixed with
    /// writes. A failure answers the first failing extent's index `i` in word 1:
    /// `0..i` are done, and those after `i` may be (`docs/design-storage-perf.md` section 9).
    pub const READV: u32 = 12;
    /// (count of extents, 0, 0 for no `FUA`). As [`READV`], the device
    /// writes each extent from its place in the buffer. The extents' blocks
    /// are pairwise disjoint. Durable only after a later [`FLUSH`], as a `WRITE`.
    pub const WRITEV: u32 = 13;
    /// (badge, start, blocks, 1 to keep write). Only on the endpoint badged [`super::SHUTDOWN_BADGE`]: the driver
    /// notes that the session `badge` opens is bound to blocks `start..start + blocks`, and to reading unless the
    /// last word is 1 and the driver and the build write. Only a badge that [`super::needs_pin`] takes one. The bound only narrows what the driver and the
    /// build allow, is refused while the badge holds a session, and ends with [`RELEASE`] of the badge or with the
    /// driver.
    pub const PIN: u32 = 14;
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

/// The most parts a volume has, and so the most sessions one instance of the
/// file service holds (`nacre_fs`'s `PARTS_MOST`; the program `files` does not build unless they agree).
pub const PARTS_MOST: u32 = 4;
/// Where a badge says which part its session is for.
const PART_SHIFT: u32 = 8;
const PART_BITS: u64 = 0xff << PART_SHIFT;

/// The badge of the session for part `part` of the volume that the file service
/// with the badge `client` serves: each part has a session of its own, bound to
/// its own blocks, so that none is ever widened (`docs/design-strands.md` 7.1).
/// Part 0's is `client` itself.
pub const fn part_badge(client: u64, part: u32) -> u64 {
    assert!(part < PARTS_MOST && client & 0xffff_ffff == CLIENT_BADGE);
    client | (part as u64) << PART_SHIFT
}

/// Whose session it is: the [`client_badge`] of which `badge` is a part's, or
/// the badge itself. What a client is to be told of a failed flush is told once,
/// on whichever of its sessions it asks first.
///
/// A write that fails is answered on its own session only, and the client's
/// other sessions are owed nothing. That is right because the file service
/// fails the whole volume on an error of any part (`docs/design-strands.md` 6,
/// "While running"), and a client with several sessions has to.
pub const fn client_of(badge: u64) -> u64 {
    if (badge & 0xffff_ffff) & !PART_BITS == CLIENT_BADGE { badge & !PART_BITS } else { badge }
}

/// The badge of the file service's first start, which has the driver's data
/// path from `store`'s handoff (`docs/design-storage-perf.md` S2): not
/// [`CLIENT_BADGE`], which `store` and the range client hold, and not any
/// [`client_badge`] of a supervised instance (those are small numbers).
pub const FIRST_FILES_BADGE: u64 = client_badge(0x7fff_ffff);

/// The badge of the range client's second session, which it holds beside its
/// first to show that two sessions at once do not see each other's buffer or
/// narrowed range. No other client has it.
pub const PROBE_BADGE: u64 = client_badge(0x7fff_fffe);

/// The badges of the first start's sessions (`store`'s and the range client's,
/// the file service's first start, the range client's second), which the root
/// task releases when the range client has ended: none of them lives longer,
/// and each holds one of the driver's places until released.
pub const FIRST_START_BADGES: [u64; 3] = [CLIENT_BADGE, FIRST_FILES_BADGE, PROBE_BADGE];

/// The badge of the one client of `usbdisk` that may write
/// (`docs/design-usb.md` 7.6): the report saver's, `usbfat`'s. Only the root
/// task can make a capability that carries it, and gives it to one client at
/// a time.
pub const WRITER_BADGE: u64 = client_badge(0x7fff_fffd);

/// Whether a call uses the session's buffer, and so only the client that
/// opened the session may make it. `INFO`, `RANGE` and the rest name no
/// buffer: a client reads the disk's size before it opens its session.
pub const fn uses_session(label: u32) -> bool {
    matches!(label, op::READ | op::WRITE | op::FLUSH | op::DISCARD | op::DERIVE | op::READV | op::WRITEV)
}

/// The most sessions a driver holds at once: one per client badge, each with
/// a buffer window of its own (`docs/design-storage-perf.md` 4.2). The file
/// service has one for each part of its volume ([`PARTS_MOST`]), and a successor
/// as many before the root task has released its predecessor. In the first
/// start there is no successor: the file service's, the storage manager's and
/// the range client's two are seven at most.
pub const MAX_SESSIONS: usize = 2 * PARTS_MOST as usize;

/// The distance between two sessions' windows, in the driver's memory and in
/// the device's DMA space: the most a buffer may be (2 MiB, `MAX_TRANSFER`), so
/// a window never reaches the next.
pub const STRIDE: usize = 2 << 20;

/// Where session `place`'s window is, as an offset from the first one's.
pub const fn window_offset(place: usize) -> usize {
    place * STRIDE
}

/// Whether a call with `badge` may end another's session ([`op::RELEASE`]) or
/// shut the driver down ([`op::SHUTDOWN`]): only the supervisor's.
pub const fn supervisor_only(badge: u64) -> bool {
    badge == SHUTDOWN_BADGE
}

/// Who holds which of the driver's places. A call with a badge uses the place
/// its badge opened, and no other, so a client of one badge never reaches the
/// buffer, the device address or the narrowed range of another's. The driver
/// keeps its per-place resources beside this, indexed by place, and changes
/// both together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Sessions {
    owners: [Option<u64>; MAX_SESSIONS],
}

/// The session a call with `badge` uses: the one that badge opened, and no
/// other. A call whose badge opened none has no session (it is answered
/// `INVALID` for a call that needs one).
pub fn session_of(owners: &[Option<u64>], badge: u64) -> Option<usize> {
    owners.iter().position(|owner| *owner == Some(badge))
}

/// Where an `OPEN` with `badge` puts its session: the badge's own place if it
/// holds one (it opens again, and replaces it), else the first free place;
/// `None` when every place is another badge's: answered [`answer::FULL`], no
/// session touched. A client cannot take a live client's session; the
/// supervisor releases a dead one's with [`op::RELEASE`].
pub fn open_place(owners: &[Option<u64>], badge: u64) -> Option<usize> {
    session_of(owners, badge).or_else(|| owners.iter().position(Option::is_none))
}

impl Sessions {
    pub const fn new() -> Self {
        Self { owners: [None; MAX_SESSIONS] }
    }

    /// The session a call with `badge` uses.
    pub fn place_of(&self, badge: u64) -> Option<usize> {
        session_of(&self.owners, badge)
    }

    /// Where an `OPEN` with `badge` goes: its own place (replacing its session)
    /// or the first free one; `None` is [`answer::FULL`], and nothing changes.
    pub fn place_for_open(&self, badge: u64) -> Option<usize> {
        open_place(&self.owners, badge)
    }

    /// `badge` holds `place` from now on. The place must be free.
    pub fn assign(&mut self, place: usize, badge: u64) {
        debug_assert!(self.owners[place].is_none());
        self.owners[place] = Some(badge);
    }

    /// Ends the session at `place`.
    pub fn clear(&mut self, place: usize) {
        self.owners[place] = None;
    }

    /// [`op::RELEASE`] of `badge`: the place its session held, now free. Only
    /// the supervisor's badge may ask (`supervisor_only`, checked by the caller).
    pub fn release(&mut self, badge: u64) -> Option<usize> {
        let place = self.place_of(badge)?;
        self.owners[place] = None;
        Some(place)
    }

    /// Whether `client` holds a session for any part ([`client_of`]).
    pub fn has_client(&self, client: u64) -> bool {
        self.owners.iter().flatten().any(|&badge| client_of(badge) == client)
    }

    /// How many sessions are open.
    pub fn count(&self) -> usize {
        self.owners.iter().flatten().count()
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
    if client_of(badge) == PINNED_BADGE {
        // A bound session reads, or writes where its bound says so; it mints no range, releases nothing, pins nothing.
        return matches!(label, op::OPEN | op::INFO | op::READ | op::WRITE | op::FLUSH | op::DERIVE | op::READV | op::WRITEV);
    }
    badge != RANGE_BADGE || label == op::RANGE
}

/// The badge of the file service of a stick's Pearl partition, one of the badges whose session is bound to a range before it
/// opens ([`needs_pin`], [`op::PIN`]). An `OPEN` with it and no pin is refused, never answered with the whole
/// disk. Not a [`client_badge`] of any instance (it is the last but three of the top numbers).
pub const PINNED_BADGE: u64 = client_badge(0x7fff_fffc);

/// The first of the badges of sessions that read the whole disk on purpose and are never bound: the range client's and the
/// other tests' clients, and `usbdisk`'s reader of a whole stick ([`whole_badge`]). Every [`client_badge`] of an instance
/// below it is a file service's, and is bound ([`needs_pin`]).
pub const WHOLE_FIRST: u32 = 0x7fff_fff0;

/// The badge of the `n`th (below 8) session that reads the whole disk on purpose: not a file service's, never bound.
pub const fn whole_badge(n: u32) -> u64 {
    assert!(n < 8);
    client_badge(WHOLE_FIRST + n)
}

/// Whether the session a call with `badge` opens must be bound first ([`op::PIN`]): the file service's of a stick's Pearl
/// partition, the first start of the internal file service, and every supervised instance of it (a [`client_badge`] of
/// an instance from 1 to below [`WHOLE_FIRST`]). It is so by default, in every driver and every build: a badge
/// that is not listed here (`store`'s, the range client's, the writer's, [`whole_badge`]) opens the whole disk, and
/// nothing a caller leaves out can make one of these do so.
pub const fn needs_pin(badge: u64) -> bool {
    // Any part's, whoever the client is: nothing else has a part.
    if client_of(badge) != badge {
        return true;
    }
    if badge == PINNED_BADGE || badge == FIRST_FILES_BADGE {
        return true;
    }
    let instance = badge >> 32;
    badge & 0xffff_ffff == CLIENT_BADGE && instance >= 1 && instance < WHOLE_FIRST as u64
}

/// Whether a driver built with `pearl-writes` lets a client with `badge` write at all: the stick's own file service's ([`PINNED_BADGE`]),
/// and only inside what its pin allows and only where its pin's `write` word is set. The whole-disk writer ([`WRITER_BADGE`]) and every
/// other badge stay refused in that build (`docs/design-pearl-sticks.md` 7.1, (a) 1). It cannot be `false` for all: the answer to `INFO`
/// and the session's write flag at `OPEN` follow it, before the pin's `write` narrows.
pub const fn pearl_may_write(badge: u64) -> bool {
    badge == PINNED_BADGE
}

/// One entry of [`Pins`]: the blocks a badge's session is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    pub badge: u64,
    pub start: u64,
    pub blocks: u64,
    /// Writes inside it are admitted: only where the driver and the build admit them too.
    pub write: bool,
}

/// The driver's bindings: a fixed number, [`PINS_MAX`]. A stick has one file service at a time; the internal pool's driver
/// has one instance and, for the time its predecessor's release is retried, a second, each with a binding for every part of its
/// volume. A binding ends with its badge's `RELEASE`; a full table refuses a new one (`FULL`) and drops none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Pins {
    held: [Option<Pin>; PINS_MAX],
}

/// How many bindings a driver holds.
pub const PINS_MAX: usize = 2 * PARTS_MOST as usize;

impl Pins {
    pub const fn new() -> Self {
        Self { held: [None; PINS_MAX] }
    }

    /// What `badge` is bound to, if anything.
    pub fn get(&self, badge: u64) -> Option<Pin> {
        self.held.iter().flatten().find(|pin| pin.badge == badge).copied()
    }

    /// [`op::PIN`]: `Err` is the answer's label and nothing changed. The badge must be one that takes a pin; the range must be
    /// inside the disk (`disk_blocks`, no overflow, not empty); `write` needs a disk that is written
    /// (`disk_writes`); a badge that holds a session is refused, so that a live session is never widened; and so is a range with
    /// a block that another part of the same client is bound to.
    pub fn pin(&mut self, sessions: &Sessions, badge: u64, start: u64, blocks: u64, write: bool, disk_blocks: u64, disk_writes: bool) -> Result<(), u32> {
        let part = (badge & PART_BITS) >> PART_SHIFT;
        if !needs_pin(badge) || client_of(badge) != badge && part >= u64::from(PARTS_MOST) || blocks == 0 {
            return Err(answer::INVALID);
        }
        match start.checked_add(blocks) {
            Some(end) if end <= disk_blocks => {}
            _ => return Err(answer::INVALID),
        }
        if write && !disk_writes {
            return Err(answer::READ_ONLY);
        }
        if sessions.place_of(badge).is_some() {
            return Err(answer::INVALID);
        }
        let meets = |pin: &Pin| {
            pin.badge != badge && client_of(pin.badge) == client_of(badge) && start < pin.start + pin.blocks && pin.start < start + blocks
        };
        if self.held.iter().flatten().any(meets) {
            return Err(answer::INVALID);
        }
        let pin = Pin { badge, start, blocks, write };
        let at = self.held.iter().position(|held| held.is_some_and(|p| p.badge == badge)).or_else(|| self.held.iter().position(Option::is_none));
        match at {
            Some(at) => {
                self.held[at] = Some(pin);
                Ok(())
            }
            None => Err(answer::FULL),
        }
    }

    /// `badge`'s binding is gone: [`op::RELEASE`].
    pub fn clear(&mut self, badge: u64) {
        for held in &mut self.held {
            if held.is_some_and(|p| p.badge == badge) {
                *held = None;
            }
        }
    }

    /// Whether a part of `client` is bound ([`client_of`]).
    pub fn has_client(&self, client: u64) -> bool {
        self.held.iter().flatten().any(|pin| client_of(pin.badge) == client)
    }

    /// Whether a presented range (its first block and blocks) lies inside what `badge` is bound to; a badge with no
    /// binding is not bound here.
    pub fn allows_presented(&self, badge: u64, start: u64, blocks: u64) -> bool {
        match self.get(badge) {
            Some(pin) => inside(pin.start, pin.blocks, start, blocks),
            None => true,
        }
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
    /// A vectored call ran out of its budget (`VECTOR_BUDGET_NS`) between
    /// extents. Word 1 is the index of the first extent **not posted**: those
    /// before it completed, none after it was started, nothing is in flight and
    /// the device is healthy. The client may send the rest as a new call. Unlike
    /// [`TIMEOUT`], which retires the device.
    pub const AGAIN: u32 = 9;
    /// A vectored call's list or words were refused, with a session open:
    /// nothing was posted. Not [`INVALID`], which a driver with no session of
    /// the caller's also answers, and which `instance_lost` takes for a replaced
    /// driver.
    pub const BAD_LIST: u32 = 10;
    /// A read was not done for a reason that is not the medium's: the transport
    /// got out of step, a command was not answered in time, less came than was
    /// asked for. The device stands, and the same read may pass the next time.
    /// Not [`MEDIUM`], which says that the block itself does not read.
    pub const FAILED: u32 = 11;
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

/// Whether a failed **read** says that the block itself does not read, on a
/// device that answers. Only then is it damage of what the block holds, and to
/// be told as that; anything else may pass the next time.
pub const fn unread(ended: Ended) -> bool {
    matches!(ended, Ended::Answered(answer::MEDIUM))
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
/// The longest a retire waits for the controller to report `CSTS.RDY` = 0
/// after `CC.EN` is cleared (it is `CAP.TO` if that is less). Added to every
/// other wait of the NVMe driver, it still leaves them under
/// [`DRIVER_CALL_WAIT_NS`]: a retire is answered before the client gives up,
/// so the client never reuses its buffer while the controller may master it.
pub const NVME_RETIRE_PATIENCE_NS: u64 = 3_000_000_000;
/// The longest the driver spends on the extents of one vectored call before it
/// starts the next: past it the call is answered [`answer::AGAIN`] with the
/// index of the extent not started, and nothing is in flight (the device is
/// not retired for it). A batch is then at most this plus the
/// worst of what is in flight (NVMe: its transfer budget; virtio-blk:
/// [`crate::DEPTH_WANT`] completions, each just in time) and a retire, so the sums of
/// [`DRIVER_CALL_WAIT_NS`] hold for it too (`wait_order_tests`).
pub const VECTOR_BUDGET_NS: u64 = 5_000_000_000;
/// How many times a client sends the rest of a vectored call after
/// [`answer::AGAIN`] before it gives the call up as timed out.
pub const VECTOR_RESUMES: usize = 16;
/// The longest the virtio-blk driver waits for the next request to complete, with
/// up to [`crate::DEPTH_WANT`] of them in flight.
pub const VIRTIO_PATIENCE_NS: u64 = 2_000_000_000;
/// The longest the virtio-blk driver waits for a flush, which is alone in flight:
/// the host's own flush is behind it, and takes seconds when others write there
/// (as [`NVME_FLUSH_PATIENCE_NS`]).
pub const VIRTIO_FLUSH_PATIENCE_NS: u64 = NVME_FLUSH_PATIENCE_NS;
/// The longest the virtio-blk driver waits for the reset that retires the
/// device after a request that did not finish.
pub const VIRTIO_RETIRE_PATIENCE_NS: u64 = 1_000_000_000;
/// How long a client waits for the driver to answer one call. It must be
/// strictly longer than every bounded wait the driver makes, so a driver
/// that ends in a `TIMEOUT` answer is always heard, and a failed call ends
/// as an error rather than as a client that gave up while the driver waits.
/// (A data call split into several NVMe commands is held to
/// `NVME_TRANSFER_BUDGET_NS` in all.) Each of those ends, at worst, in a
/// retire: a Flush or the budget plus `NVME_RETIRE_PATIENCE_NS`, a shutdown
/// (Flush, `SHST`, retire) the three. The sums stay under this
/// (`wait_order_tests`).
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
    /// The most bytes one transfer may move, where the driver's device takes
    /// less than [`MAX_TRANSFER`]; `MAX_TRANSFER` where it does not say.
    pub max_transfer: u64,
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
    /// A vectored read or write of `count` extents, listed in the buffer. The
    /// list has not been read: the driver copies it out and [`crate::plan`]s it.
    Vector {
        /// A write ([`op::WRITEV`]).
        write: bool,
        /// Extents the call says it carries.
        count: u64,
    },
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
        Status::BadList => answer::BAD_LIST,
        Status::Failed => answer::FAILED,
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
        op::READV | op::WRITEV => {
            let write = label == op::WRITEV;
            // No session of the caller's: `INVALID`, as for every data call.
            if !limits.open {
                return Err(Status::Invalid);
            }
            if words[1] != 0 || words[3] != 0 || (!write && words[2] != 0) {
                return Err(Status::BadList);
            }
            if write && words[2] != 0 {
                return Err(Status::Unsupported);
            }
            if write && (limits.writes_refused || !limits.range_write) {
                return Err(Status::ReadOnly);
            }
            if crate::vector::list_bytes(words[0]).is_none() {
                return Err(Status::BadList);
            }
            Ok(Action::Vector { write, count: words[0] })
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

/// Whether the `length` bytes at `offset` lie inside a buffer of `window`
/// bytes: the bound of a copy to or from a client's buffer.
pub fn in_buffer(window: u64, offset: u64, length: u64) -> bool {
    offset.checked_add(length).is_some_and(|end| end <= window)
}

pub(crate) fn transfer(limits: &Limits, block: u64, count: u64) -> Result<(u64, u32), Status> {
    if !limits.open {
        return Err(Status::Invalid);
    }
    let logical = u64::from(limits.logical);
    let Some(bytes) = count.checked_mul(logical) else {
        return Err(Status::Invalid);
    };
    if count == 0 || bytes > limits.window || bytes > MAX_TRANSFER || bytes > limits.max_transfer {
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
    use super::{in_buffer, inside};

    #[test]
    fn a_transfer_stays_within_the_drivers_maximum() {
        use super::{admit, Limits, MAX_TRANSFER};
        use super::op;
        use crate::Status;
        let small = Limits {
            logical: 512,
            blocks: 1 << 20,
            window: MAX_TRANSFER,
            max_transfer: 8192,
            writes_refused: false,
            flush: true,
            open: true,
            gone: false,
            range_start: 0,
            range_blocks: 1 << 20,
            range_write: true,
        };
        assert!(admit(&small, op::READ, [0, 16, 0, 0]).is_ok());
        assert!(admit(&small, op::WRITE, [0, 16, 0, 0]).is_ok());
        assert_eq!(admit(&small, op::READ, [0, 17, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&small, op::WRITE, [0, 17, 0, 0]), Err(Status::Invalid));
        let list = crate::entry(4096, 0, 17);
        assert_eq!(crate::plan(&small, false, 1, &list), Err(Status::BadList));
        assert!(crate::plan(&Limits { max_transfer: MAX_TRANSFER, ..small }, false, 1, &list).is_ok());
    }

    #[test]
    fn a_copy_stays_inside_the_buffer() {
        assert!(in_buffer(4096, 0, 4096));
        assert!(in_buffer(4096, 4095, 1));
        assert!(in_buffer(4096, 4096, 0));
        assert!(!in_buffer(4096, 0, 4097));
        assert!(!in_buffer(4096, 4095, 2));
        assert!(!in_buffer(4096, 4097, 0));
        assert!(!in_buffer(4096, u64::MAX, 2));
        assert!(!in_buffer(4096, 1, u64::MAX));
        assert!(!in_buffer(0, 0, 1));
    }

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
        assert_ne!(FIRST_FILES_BADGE, CLIENT_BADGE);
        assert_ne!(FIRST_FILES_BADGE, SHUTDOWN_BADGE);
        assert_ne!(FIRST_FILES_BADGE, RANGE_BADGE);
        assert_ne!(PROBE_BADGE, FIRST_FILES_BADGE);
        assert_ne!(PROBE_BADGE, CLIENT_BADGE);
        assert_ne!(PROBE_BADGE, SHUTDOWN_BADGE);
        assert_ne!(PROBE_BADGE, RANGE_BADGE);
        assert!((0..1000).all(|i| client_badge(i) != FIRST_FILES_BADGE));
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
        let (old, new) = (client_badge(1), client_badge(2));
        let owners = [Some(old), None, None, None];
        assert_eq!(session_of(&owners, old), Some(0));
        // Another badge has no session of its own, whatever is open.
        assert_eq!(session_of(&owners, new), None);
        assert_eq!(session_of(&[None; MAX_SESSIONS], new), None);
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
    fn a_badge_opens_again_in_its_own_place() {
        let (a, b) = (client_badge(1), client_badge(2));
        let owners = [None, Some(a), Some(b), None];
        assert_eq!(open_place(&owners, a), Some(1));
        assert_eq!(open_place(&owners, b), Some(2));
        // A new badge takes the first free place, below the others' too.
        assert_eq!(open_place(&owners, client_badge(3)), Some(0));
    }

    #[test]
    fn there_are_so_many_sessions_and_the_next_badge_is_full() {
        let mut owners = [None; MAX_SESSIONS];
        for n in 0..MAX_SESSIONS {
            let badge = client_badge(n as u32 + 1);
            let place = open_place(&owners, badge).expect("a free place");
            assert_eq!(place, n);
            owners[place] = Some(badge);
        }
        // Every place is taken: one badge more gets none, and nobody's goes.
        assert_eq!(open_place(&owners, client_badge(MAX_SESSIONS as u32 + 1)), None);
        // The owners still open again.
        for n in 0..MAX_SESSIONS {
            assert_eq!(open_place(&owners, client_badge(n as u32 + 1)), Some(n));
        }
    }

    #[test]
    fn a_release_frees_the_place_for_a_successor() {
        let (old, new) = (client_badge(1), client_badge(2));
        let mut owners = [Some(client_badge(7)), Some(old), Some(client_badge(8)), Some(client_badge(9))];
        // Full: the successor waits.
        assert_eq!(open_place(&owners, new), None);
        // The release names the dead owner's badge, and nobody else's.
        assert_eq!(session_of(&owners, new), None);
        let at = session_of(&owners, old).expect("the dead one's session");
        owners[at] = None;
        assert_eq!(open_place(&owners, new), Some(at));
        // The others' sessions stand.
        assert_eq!(session_of(&owners, client_badge(7)), Some(0));
        assert_eq!(op::RELEASE, 11);
    }

    fn pinned_limits(pin: Pin) -> Limits {
        Limits {
            logical: 512,
            blocks: 1 << 20,
            window: 4096,
            max_transfer: MAX_TRANSFER,
            writes_refused: false,
            flush: true,
            open: true,
            gone: false,
            range_start: pin.start,
            range_blocks: pin.blocks,
            range_write: pin.write,
        }
    }

    #[test]
    fn a_pin_binds_only_the_stick_files_badge_and_only_inside_the_disk() {
        let none = Sessions::new();
        let mut pins = Pins::new();
        let disk = 1 << 20;
        // Not a badge that takes one.
        assert_eq!(pins.pin(&none, CLIENT_BADGE, 0, 10, false, disk, true), Err(answer::INVALID));
        assert_eq!(pins.pin(&none, RANGE_BADGE, 0, 10, false, disk, true), Err(answer::INVALID));
        // Empty, past the end, overflowing.
        assert_eq!(pins.pin(&none, PINNED_BADGE, 0, 0, false, disk, true), Err(answer::INVALID));
        assert_eq!(pins.pin(&none, PINNED_BADGE, disk - 1, 2, false, disk, true), Err(answer::INVALID));
        assert_eq!(pins.pin(&none, PINNED_BADGE, u64::MAX, 2, false, disk, true), Err(answer::INVALID));
        assert_eq!(pins.pin(&none, PINNED_BADGE, 1, u64::MAX, false, disk, true), Err(answer::INVALID));
        assert_eq!(pins.get(PINNED_BADGE), None);
        // A write bound is refused where the disk is not written: it only narrows.
        assert_eq!(pins.pin(&none, PINNED_BADGE, 0, 10, true, disk, false), Err(answer::READ_ONLY));
        assert_eq!(pins.get(PINNED_BADGE), None);
        assert_eq!(pins.pin(&none, PINNED_BADGE, 100, 50, false, disk, false), Ok(()));
        assert_eq!(pins.get(PINNED_BADGE), Some(Pin { badge: PINNED_BADGE, start: 100, blocks: 50, write: false }));
        // The last block of the disk is inside.
        assert_eq!(pins.pin(&none, PINNED_BADGE, disk - 1, 1, false, disk, false), Ok(()));
    }

    /// Each part of a volume has a session and a binding of its own, and nothing
    /// reaches from one to another or to the whole disk.
    #[test]
    fn a_part_is_bound_by_itself_and_never_opens_the_whole_disk() {
        let none = Sessions::new();
        let mut pins = Pins::new();
        let disk = 1 << 20;
        for client in [FIRST_FILES_BADGE, client_badge(1), client_badge(9)] {
            let mut seen = [0; PARTS_MOST as usize];
            for part in 0..PARTS_MOST {
                let badge = part_badge(client, part);
                assert!(needs_pin(badge) && client_of(badge) == client && !seen.contains(&badge));
                assert!(badge != SHUTDOWN_BADGE && badge != RANGE_BADGE && !range_allowed(badge) && !supervisor_only(badge));
                seen[part as usize] = badge;
            }
        }
        // Also of one that opens the whole disk otherwise, and with a part too many.
        assert!(needs_pin(part_badge(CLIENT_BADGE, 1)) && needs_pin(CLIENT_BADGE | 9 << 8));
        assert_eq!(pins.pin(&none, client_badge(1) | 4 << 8, 0, 10, false, disk, true), Err(answer::INVALID));
        for other in [SHUTDOWN_BADGE, RANGE_BADGE, PINNED_BADGE, WRITER_BADGE, CLIENT_BADGE, PROBE_BADGE, whole_badge(3)] {
            assert_eq!(client_of(other), other);
        }

        let part = |n| part_badge(client_badge(1), n);
        assert_eq!(pins.pin(&none, part(0), 100, 50, true, disk, true), Ok(()));
        // Two parts never have a block in common; neighbours may touch.
        for (start, blocks) in [(100, 50), (149, 1), (99, 2), (0, disk), (120, 5)] {
            assert_eq!(pins.pin(&none, part(1), start, blocks, true, disk, true), Err(answer::INVALID), "{start} {blocks}");
        }
        assert_eq!(pins.pin(&none, part(1), 150, 50, true, disk, true), Ok(()));
        // The successor's parts are the same blocks.
        assert_eq!(pins.pin(&none, part_badge(client_badge(2), 0), 100, 50, true, disk, true), Ok(()));
        assert!(!pins.allows_presented(part(0), 150, 1) && pins.allows_presented(part(1), 150, 1));
        assert_eq!(pins.get(part(2)), None);
    }

    /// An instance and its successor, each with every part, find places.
    #[test]
    fn two_instances_with_every_part_fit_and_a_client_ends_with_its_last_part() {
        let (mut sessions, mut pins) = (Sessions::new(), Pins::new());
        let badges = [1, 2].map(client_badge).into_iter().flat_map(|client| (0..PARTS_MOST).map(move |part| part_badge(client, part)));
        for badge in badges {
            let start = u64::from(badge as u32 >> 8) * 100;
            assert_eq!(pins.pin(&sessions, badge, start, 100, true, 1 << 20, true), Ok(()));
            let place = sessions.place_for_open(badge).unwrap();
            sessions.assign(place, badge);
        }
        assert_eq!(pins.pin(&sessions, client_badge(3), 0, 1, true, 1 << 20, true), Err(answer::FULL));
        for part in (0..PARTS_MOST).rev() {
            assert!(sessions.has_client(client_badge(1)) && pins.has_client(client_badge(1)), "{part}");
            let badge = part_badge(client_badge(1), part);
            assert!(sessions.release(badge).is_some());
            pins.clear(badge);
        }
        assert!(!sessions.has_client(client_badge(1)) && !pins.has_client(client_badge(1)));
        assert!(sessions.has_client(client_badge(2)) && sessions.count() == PARTS_MOST as usize);
    }

    #[test]
    fn a_pin_is_never_widened_under_a_session_and_is_gone_with_its_release() {
        let mut sessions = Sessions::new();
        let mut pins = Pins::new();
        assert_eq!(pins.pin(&sessions, PINNED_BADGE, 100, 50, false, 1 << 20, true), Ok(()));
        sessions.assign(0, PINNED_BADGE);
        // A second pin, wider or not, while the session lives.
        assert_eq!(pins.pin(&sessions, PINNED_BADGE, 0, 1 << 20, false, 1 << 20, true), Err(answer::INVALID));
        assert_eq!(pins.pin(&sessions, PINNED_BADGE, 100, 10, false, 1 << 20, true), Err(answer::INVALID));
        assert_eq!(pins.get(PINNED_BADGE).map(|p| (p.start, p.blocks)), Some((100, 50)));
        // The supervisor's `RELEASE` ends the session and the pin; the next stick starts with none.
        assert!(sessions.release(PINNED_BADGE).is_some());
        pins.clear(PINNED_BADGE);
        assert_eq!(pins.get(PINNED_BADGE), None);
        assert!(needs_pin(PINNED_BADGE) && !needs_pin(CLIENT_BADGE));
        // Without a session a new pin replaces the old, and nothing else holds its place.
        assert_eq!(pins.pin(&sessions, PINNED_BADGE, 5, 5, false, 1 << 20, true), Ok(()));
        assert_eq!(pins.pin(&sessions, PINNED_BADGE, 7, 5, false, 1 << 20, true), Ok(()));
        assert_eq!(pins.get(PINNED_BADGE).map(|p| p.start), Some(7));
    }

    #[test]
    fn a_pearl_writes_driver_lets_only_the_stick_files_badge_write_and_the_pin_narrows_it() {
        assert!(pearl_may_write(PINNED_BADGE));
        assert!(!pearl_may_write(WRITER_BADGE));
        for other in [CLIENT_BADGE, FIRST_FILES_BADGE, RANGE_BADGE, SHUTDOWN_BADGE, whole_badge(0), client_badge(7)] {
            assert!(!pearl_may_write(other));
        }
        // A pin with write 0: every write answers ReadOnly; with write 1, inside it only.
        let none = Sessions::new();
        let mut pins = Pins::new();
        assert_eq!(pins.pin(&none, PINNED_BADGE, 100, 50, false, 1 << 20, true), Ok(()));
        let read_only = pinned_limits(pins.get(PINNED_BADGE).unwrap());
        assert_eq!(admit(&read_only, op::WRITE, [100, 1, 0, 0]), Err(Status::ReadOnly));
        assert_eq!(admit(&read_only, op::FLUSH, [0, 0, 0, 0]), Err(Status::ReadOnly));
        assert_eq!(pins.pin(&none, PINNED_BADGE, 100, 50, true, 1 << 20, true), Ok(()));
        let writes = pinned_limits(pins.get(PINNED_BADGE).unwrap());
        assert!(admit(&writes, op::WRITE, [100, 1, 0, 0]).is_ok());
        assert!(admit(&writes, op::WRITE, [149, 1, 0, 0]).is_ok());
        assert_eq!(admit(&writes, op::WRITE, [150, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&writes, op::WRITE, [99, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&writes, op::WRITE, [0, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&writes, op::WRITE, [u64::MAX, 1, 0, 0]), Err(Status::Invalid));
        // A disk that takes no writes refuses a write pin.
        assert_eq!(pins.pin(&none, PINNED_BADGE, 100, 50, true, 1 << 20, false), Err(answer::READ_ONLY));
    }

    #[test]
    fn every_file_service_badge_needs_a_pin_and_no_other_does() {
        // By default, in every driver: the first start, each supervised instance, the stick's.
        assert!(needs_pin(FIRST_FILES_BADGE) && needs_pin(PINNED_BADGE));
        for instance in [1, 2, 3, 1000, WHOLE_FIRST - 1] {
            assert!(needs_pin(client_badge(instance)), "{instance}");
        }
        // The sessions that read the whole disk on purpose.
        assert!(!needs_pin(CLIENT_BADGE) && !needs_pin(PROBE_BADGE) && !needs_pin(WRITER_BADGE));
        assert!(!needs_pin(SHUTDOWN_BADGE) && !needs_pin(RANGE_BADGE));
        for n in 0..8 {
            assert!(!needs_pin(whole_badge(n)), "{n}");
            assert_ne!(whole_badge(n), PINNED_BADGE);
            assert_ne!(whole_badge(n), WRITER_BADGE);
            assert_ne!(whole_badge(n), PROBE_BADGE);
            assert_ne!(whole_badge(n), FIRST_FILES_BADGE);
        }
        // A badge of another kind (a low word that is not the client's) is not one of these.
        assert!(!needs_pin(0x5348_5554 | 1 << 32));
    }

    #[test]
    fn a_pin_whose_start_failed_is_released_and_failed_starts_never_fill_the_table() {
        // `start_files` takes a pin back when the start after it fails (a `RELEASE` of the badge with no session).
        let sessions = Sessions::new();
        let mut pins = Pins::new();
        for instance in 1..=50u32 {
            let badge = client_badge(instance);
            assert_eq!(pins.pin(&sessions, badge, 100, 50, false, 1 << 20, true), Ok(()), "{instance}");
            pins.clear(badge);
        }
        // Without the release failures fill it, and every later pin is refused.
        let most = PINS_MAX as u32;
        for instance in 51..51 + most {
            assert_eq!(pins.pin(&sessions, client_badge(instance), 100, 50, false, 1 << 20, true), Ok(()));
        }
        assert_eq!(pins.pin(&sessions, client_badge(51 + most), 100, 50, false, 1 << 20, true), Err(answer::FULL));
        pins.clear(client_badge(51));
        assert_eq!(pins.pin(&sessions, client_badge(51 + most), 100, 50, false, 1 << 20, true), Ok(()));
    }

    #[test]
    fn a_pin_ends_with_its_instance_and_a_full_table_refuses_the_next_and_drops_none() {
        let mut sessions = Sessions::new();
        let mut pins = Pins::new();
        let disk = 1 << 20;
        // Restart after restart: each instance is pinned, has its session, is released, and the next one comes.
        for instance in 1..=10u32 {
            let badge = client_badge(instance);
            assert_eq!(pins.pin(&sessions, badge, 100, 50, instance % 2 == 0, disk, true), Ok(()), "{instance}");
            sessions.assign(0, badge);
            assert_eq!(pins.get(badge).map(|p| p.write), Some(instance % 2 == 0));
            assert!(sessions.release(badge).is_some());
            pins.clear(badge);
            assert_eq!(pins.get(badge), None);
        }
        // As many at once as there are places; one more is refused, and nothing is dropped.
        let next = 11 + PINS_MAX as u32;
        for instance in 11..next {
            assert_eq!(pins.pin(&sessions, client_badge(instance), 100, 50, false, disk, true), Ok(()));
        }
        assert_eq!(pins.pin(&sessions, client_badge(next), 100, 50, false, disk, true), Err(answer::FULL));
        assert!((11..next).all(|instance| pins.get(client_badge(instance)).is_some()));
        assert_eq!(pins.get(client_badge(next)), None);
        // When the old one is taken back, the next fits.
        pins.clear(client_badge(11));
        assert_eq!(pins.pin(&sessions, client_badge(next), 100, 50, false, disk, true), Ok(()));
        assert!(pins.get(client_badge(12)).is_some());
    }

    #[test]
    fn a_presented_range_must_lie_inside_the_pin() {
        let mut pins = Pins::new();
        assert_eq!(pins.pin(&Sessions::new(), PINNED_BADGE, 100, 50, false, 1 << 20, true), Ok(()));
        assert!(pins.allows_presented(PINNED_BADGE, 100, 50));
        assert!(pins.allows_presented(PINNED_BADGE, 120, 10));
        assert!(!pins.allows_presented(PINNED_BADGE, 99, 10));
        assert!(!pins.allows_presented(PINNED_BADGE, 100, 51));
        assert!(!pins.allows_presented(PINNED_BADGE, 0, 1 << 20));
        assert!(!pins.allows_presented(PINNED_BADGE, u64::MAX, 2));
    }

    #[test]
    fn the_pinned_badge_reads_inside_its_pin_and_nothing_gets_past_it() {
        let pin = Pin { badge: PINNED_BADGE, start: 100, blocks: 50, write: false };
        let l = pinned_limits(pin);
        // A read with no range, inside: what the session is bound to, in the device's own blocks.
        assert!(admit(&l, op::READ, [100, 1, 0, 0]).is_ok());
        assert!(admit(&l, op::READ, [149, 1, 0, 0]).is_ok());
        assert_eq!(admit(&l, op::READ, [99, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&l, op::READ, [150, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&l, op::READ, [0, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&l, op::READ, [149, 2, 0, 0]), Err(Status::Invalid));
        // DERIVE narrows and never widens.
        assert!(admit(&l, op::DERIVE, [110, 10, 0, 0]).is_ok());
        assert_eq!(admit(&l, op::DERIVE, [90, 10, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&l, op::DERIVE, [100, 51, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&l, op::DERIVE, [0, 1 << 20, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&l, op::DERIVE, [110, 10, 1, 0]), Err(Status::ReadOnly));
        // No write where the pin does not keep write.
        assert_eq!(admit(&l, op::WRITE, [100, 1, 0, 0]), Err(Status::ReadOnly));
        // A pin that keeps write writes inside it alone.
        let w = pinned_limits(Pin { write: true, ..pin });
        assert!(admit(&w, op::WRITE, [100, 1, 0, 0]).is_ok());
        assert_eq!(admit(&w, op::WRITE, [150, 1, 0, 0]), Err(Status::Invalid));
    }

    #[test]
    fn the_pinned_badge_makes_the_calls_of_a_reader_and_no_others() {
        for label in [op::OPEN, op::INFO, op::READ, op::WRITE, op::FLUSH, op::DERIVE, op::READV, op::WRITEV] {
            assert!(badge_allows(PINNED_BADGE, label), "{label}");
        }
        // It asks for no range, releases nothing, shuts nothing down, pins nothing, and is not the supervisor's.
        for label in [op::RANGE, op::HANDOFF, op::SHUTDOWN, op::RELEASE, op::PIN, op::DISCARD] {
            assert!(!badge_allows(PINNED_BADGE, label), "{label}");
            assert!(!badge_allows(part_badge(PINNED_BADGE, 1), label), "a part of it: {label}");
        }
        assert!(!range_allowed(PINNED_BADGE) && !supervisor_only(PINNED_BADGE));
        // Only the supervisor's badge may pin, and the pinned badge is no other's.
        assert!(supervisor_only(SHUTDOWN_BADGE));
        for other in [CLIENT_BADGE, FIRST_FILES_BADGE, PROBE_BADGE, WRITER_BADGE, RANGE_BADGE, SHUTDOWN_BADGE, client_badge(0), client_badge(1)] {
            assert_ne!(PINNED_BADGE, other);
        }
        assert_eq!(op::PIN, 14);
    }

    #[test]
    fn two_sessions_keep_their_own_ranges_apart() {
        // Each session's call is admitted against its own limits: a block that
        // one range covers is refused in the other's.
        let base = Limits {
            logical: 512,
            blocks: 1 << 20,
            window: 4096,
            max_transfer: MAX_TRANSFER,
            writes_refused: false,
            flush: true,
            open: true,
            gone: false,
            range_start: 0,
            range_blocks: 100,
            range_write: true,
        };
        let a = base;
        let b = Limits { range_blocks: 50, range_write: false, ..base };
        assert!(admit(&a, op::READ, [99, 1, 0, 0]).is_ok());
        assert!(admit(&b, op::READ, [49, 1, 0, 0]).is_ok());
        assert_eq!(admit(&b, op::READ, [50, 1, 0, 0]), Err(Status::Invalid));
        assert_eq!(admit(&b, op::WRITE, [0, 1, 0, 0]), Err(Status::ReadOnly));
        assert!(admit(&a, op::WRITE, [0, 1, 0, 0]).is_ok());
    }
}

#[cfg(test)]
mod loss_tests {
    use super::*;

    #[test]
    fn only_a_replaced_driver_is_a_lost_instance() {
        assert!(instance_lost(Ended::Gone));
        assert!(instance_lost(Ended::Answered(answer::INVALID)));
        for label in [answer::OK, answer::UNSUPPORTED, answer::FULL, answer::READ_ONLY, answer::MEDIUM, answer::GONE, answer::TIMEOUT, answer::NOT_PERMITTED, answer::FAILED] {
            assert!(!instance_lost(Ended::Answered(label)), "{label}");
        }
        assert!(!instance_lost(Ended::TimedOut));
        assert!(!instance_lost(Ended::Other));
    }

    /// Nobody is told that their data is damaged for trouble that may pass.
    #[test]
    fn only_the_medium_says_that_a_block_does_not_read() {
        assert!(unread(Ended::Answered(reply_of(Status::Medium(7)).0)));
        for status in [Status::Failed, Status::Gone, Status::Invalid, Status::Unsupported, Status::Full, Status::ReadOnly, Status::BadList] {
            assert!(!unread(Ended::Answered(reply_of(status).0)), "{status:?}");
        }
        for ended in [Ended::Answered(answer::TIMEOUT), Ended::Answered(answer::AGAIN), Ended::Gone, Ended::TimedOut, Ended::Other] {
            assert!(!unread(ended), "{ended:?}");
        }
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
        // A call that ends in a retire is answered after it: the retire waits
        // for the controller to stop, and the client still hears the answer.
        assert!(DRIVER_CALL_WAIT_NS > NVME_FLUSH_PATIENCE_NS + NVME_RETIRE_PATIENCE_NS);
        assert!(DRIVER_CALL_WAIT_NS > NVME_TRANSFER_BUDGET_NS + NVME_COMMAND_PATIENCE_NS + NVME_RETIRE_PATIENCE_NS);
        assert!(DRIVER_CALL_WAIT_NS > NVME_FLUSH_PATIENCE_NS + NVME_SHUTDOWN_PATIENCE_NS + NVME_RETIRE_PATIENCE_NS);
        assert!(DRIVER_CALL_WAIT_NS > VIRTIO_PATIENCE_NS + VIRTIO_RETIRE_PATIENCE_NS);
        assert!(DRIVER_CALL_WAIT_NS > VIRTIO_FLUSH_PATIENCE_NS + VIRTIO_RETIRE_PATIENCE_NS);
        // A vectored call starts no extent after its budget, and the one it
        // started may take its own worst, retire included.
        assert!(DRIVER_CALL_WAIT_NS > VECTOR_BUDGET_NS + NVME_TRANSFER_BUDGET_NS + NVME_COMMAND_PATIENCE_NS + NVME_RETIRE_PATIENCE_NS);
        // Virtio: those in flight when the budget ends complete one by one, each
        // just in time.
        let drain = crate::DEPTH_WANT as u64 * VIRTIO_PATIENCE_NS;
        assert!(DRIVER_CALL_WAIT_NS > VECTOR_BUDGET_NS + drain + VIRTIO_RETIRE_PATIENCE_NS);
        // Every caller of those waits more than the driver does: `files`
        // (`STORE_CALL_WAIT_NS`) and `esp` outwait the whole of it.
        assert!(STORE_CALL_WAIT_NS > NVME_FLUSH_PATIENCE_NS + NVME_SHUTDOWN_PATIENCE_NS + NVME_RETIRE_PATIENCE_NS);
        assert!(ESP_CALL_WAIT_NS > NVME_FLUSH_PATIENCE_NS + NVME_SHUTDOWN_PATIENCE_NS + NVME_RETIRE_PATIENCE_NS);        // esp calls store, as files does.
        assert!(ESP_CALL_WAIT_NS > DRIVER_CALL_WAIT_NS);
    }
}

#[cfg(test)]
mod table_tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Clone, Debug)]
    enum Step {
        Open(u8),
        Release(u8),
        /// A client's own `RELEASE`, which is refused.
        ReleaseBy(u8, u8),
        Read(u8),
    }

    fn badge(n: u8) -> u64 {
        client_badge(u32::from(n) + 1)
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            // More badges than places.
            3 => (0u8..12).prop_map(Step::Open),
            1 => (0u8..12).prop_map(Step::Release),
            1 => (0u8..12, 0u8..12).prop_map(|(a, b)| Step::ReleaseBy(a, b)),
            1 => (0u8..12).prop_map(Step::Read),
        ]
    }

    proptest! {
        /// Over any sequence of opens, releases and calls: no more places than
        /// there are; a badge's calls go to its own place's window and range and
        /// nobody else's; one badge more is full and nothing moves; a release names one
        /// badge and ends that one; a client cannot release.
        #[test]
        fn no_badge_reaches_another_session(steps in proptest::collection::vec(step(), 0..200)) {
            let mut table = Sessions::new();
            // The model: the badge each place was given, and the window offset
            // each live session was told.
            let mut told: [Option<(u64, usize)>; MAX_SESSIONS] = [None; MAX_SESSIONS];
            for step in steps {
                match step {
                    Step::Open(n) => {
                        let before = table;
                        match table.place_for_open(badge(n)) {
                            None => {
                                prop_assert_eq!(before.count(), MAX_SESSIONS);
                                prop_assert!(before.place_of(badge(n)).is_none());
                                prop_assert_eq!(table, before, "a refused open changed a session");
                            }
                            Some(place) => {
                                // The old session of the same badge goes first.
                                if table.place_of(badge(n)) == Some(place) {
                                    table.clear(place);
                                }
                                prop_assert!(place < MAX_SESSIONS);
                                table.assign(place, badge(n));
                                // The others are untouched.
                                for other in 0..MAX_SESSIONS {
                                    if other != place {
                                        prop_assert_eq!(table.owners[other], before.owners[other]);
                                    }
                                }
                                told[place] = Some((badge(n), window_offset(place)));
                            }
                        }
                    }
                    Step::Release(n) => {
                        let at = table.release(badge(n));
                        if let Some(place) = at {
                            told[place] = None;
                        }
                    }
                    Step::ReleaseBy(who, n) => {
                        // Not the supervisor's badge: refused, nothing ends.
                        prop_assert!(!supervisor_only(badge(who)));
                        let _ = n;
                    }
                    Step::Read(n) => {
                        // The call lands in its own badge's window only.
                        if let Some(place) = table.place_of(badge(n)) {
                            let (owner, offset) = told[place].expect("a live place has a window");
                            prop_assert_eq!(owner, badge(n));
                            prop_assert_eq!(offset, window_offset(place));
                            for (other, t) in told.iter().enumerate() {
                                if let Some((o, off)) = t && other != place {
                                    prop_assert_ne!(*o, badge(n));
                                    prop_assert_ne!(*off, offset);
                                    // Windows do not overlap.
                                    prop_assert!(off.abs_diff(offset) >= STRIDE);
                                }
                            }
                        }
                    }
                }
                prop_assert!(table.count() <= MAX_SESSIONS);
                // Every live place has exactly one badge, and no badge two.
                for a in 0..MAX_SESSIONS {
                    prop_assert_eq!(table.place_of(told[a].map_or(0, |t| t.0)).is_some(), told[a].is_some());
                }
            }
        }
    }

    #[test]
    fn a_reopen_lands_in_a_free_place_with_its_own_window() {
        let mut table = Sessions::new();
        for n in 0..3 {
            let place = table.place_for_open(badge(n)).unwrap();
            table.assign(place, badge(n));
        }
        // The first badge opens again: its own place, closed first.
        let again = table.place_for_open(badge(0)).unwrap();
        assert_eq!(again, 0);
        table.clear(again);
        // Release of the second frees place 1; a successor takes it, and its
        // window is place 1's, not the dead one's neighbours'.
        assert_eq!(table.release(badge(1)), Some(1));
        table.assign(again, badge(0));
        let successor = table.place_for_open(badge(9)).unwrap();
        assert_eq!(successor, 1);
        table.assign(successor, badge(9));
        assert_eq!(window_offset(successor), STRIDE);
        assert_ne!(window_offset(successor), window_offset(2));
    }

    #[test]
    fn only_the_supervisor_shuts_down_or_releases_with_several_sessions_open() {
        let mut table = Sessions::new();
        for n in 0..MAX_SESSIONS as u8 {
            let place = table.place_for_open(badge(n)).unwrap();
            table.assign(place, badge(n));
        }
        // A client's RELEASE or SHUTDOWN is refused by the badge check, and the
        // table is as it was.
        let before = table;
        for n in 0..MAX_SESSIONS as u8 {
            assert!(!supervisor_only(badge(n)));
        }
        assert!(!supervisor_only(RANGE_BADGE));
        assert!(!supervisor_only(FIRST_FILES_BADGE));
        assert_eq!(table, before);
        // The supervisor's release ends one badge's session; the rest stay,
        // and releasing it again, or an unknown badge, changes nothing.
        assert!(supervisor_only(SHUTDOWN_BADGE));
        assert_eq!(table.release(badge(2)), Some(2));
        assert_eq!(table.release(badge(2)), None);
        assert_eq!(table.release(badge(77)), None);
        assert_eq!(table.count(), MAX_SESSIONS - 1);
        for n in (0..MAX_SESSIONS as u8).filter(|&n| n != 2) {
            assert!(table.place_of(badge(n)).is_some());
        }
        // A shutdown ends the loop and no session's place is given to another.
        assert_eq!(table.place_for_open(badge(99)), Some(2));
    }
}
