//! The session loop of a block driver (`docs/virtio-blk.md` section 5,
//! `docs/design-nvme.md` section 4.1): one protocol, one copy, for `block` and
//! `nvme`. The driver is a [`Device`], whose device reaches the client's
//! buffer itself ([`serve`]), or a [`CopyDevice`], which has no DMA space and
//! copies ([`serve_copying`], `docs/design-usb.md` 4.1). Ranges, the client's
//! buffer and the admission of each call are here, the same for both.

use crate::mapping::Spot;
use nacre_blk::{
    admit, answer, info_record, info_words, op, reply_of, supervisor_only, window_offset, Action, Info, Limits, Sessions,
    Status, Unflushed, MAX_SESSIONS, MAX_TRANSFER, STRIDE,
};

use crate::{
    create_reply, delete, dma_map, dma_unmap, guarded, map, range_derive, range_info, receive,
    reply, Error, Message, BUDGET, NEVER, NO_SLOT,
};

/// Whether writes and flushes are traced (`nacre_blk::driver::TRACE`).
static TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The number of the next traced request.
static TRACED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Turns the trace of writes and flushes on or off: a line `drv: begin ...`
/// before the device is asked and `drv: done N` after, so that an end of the
/// driver that lands in the middle of one shows as a `begin` with no `done`.
pub fn set_trace(on: bool) {
    TRACE.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// The write or flush number (from 1) at which the driver ends itself as it
/// does for a device that will not stop, and how many have been asked. Test
/// kernels only: the argument carries it only with the trace
/// (`nacre_blk::driver::stuck_at`).
static STUCK_AT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static STUCK_SEEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Asks for the end at write or flush number `request` (0: never).
pub fn set_stuck_at(request: u16) {
    STUCK_AT.store(u64::from(request), core::sync::atomic::Ordering::Relaxed);
}

/// Called before each write and flush is posted: `true` once, at the request
/// number [`set_stuck_at`] named. The caller then ends the program the way it
/// does when its device does not stop, before the request is posted.
pub fn stuck_now() -> bool {
    use core::sync::atomic::Ordering::Relaxed;
    let at = STUCK_AT.load(Relaxed);
    if at == 0 {
        return false;
    }
    // With an arming notification, the count starts when the supervisor has
    // signalled it (the client's churn has begun), not at the driver's start:
    // the end is tied to the churn, not to the boot's timing.
    let arm = STUCK_ARM.load(Relaxed);
    if arm != 0 && !STUCK_ARMED.load(Relaxed) {
        if crate::wait_until(arm, 1, 0).is_err() {
            return false;
        }
        STUCK_ARMED.store(true, Relaxed);
    }
    STUCK_SEEN.fetch_add(1, Relaxed) + 1 == at
}

/// The slot of the notification that arms the end (0: counted from the start).
static STUCK_ARM: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static STUCK_ARMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Names the notification whose signal starts the count of [`set_stuck_at`].
pub fn set_stuck_arm(slot: u64) {
    STUCK_ARM.store(slot, core::sync::atomic::Ordering::Relaxed);
}

/// The slot of a signal the supervisor gave a traced driver (0 when there is
/// none): every `ARM_EVERY`th traced request signals it and then holds for
/// `HOLD_NS`, so that a supervisor that ends the driver on the signal lands in
/// the middle of a request every time, not by luck (`docs/restart-r5.md`).
static INFLIGHT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// A checkpoint is four requests (nodes, flush, roots, flush), so this shares no
/// factor with four: every one of them gets its turn.
const ARM_EVERY: u64 = 7;
const HOLD_NS: u64 = 40_000_000;

/// Gives the in-flight signal's slot (see `INFLIGHT`).
pub fn set_inflight(slot: u64) {
    INFLIGHT.store(slot, core::sync::atomic::Ordering::Relaxed);
}

/// Waits `HOLD_NS` on a notification nothing signals.
fn hold() {
    if let Ok(never) = crate::create_notification(BUDGET) {
        let _ = crate::wait_until(never, u64::MAX, crate::clock().saturating_add(HOLD_NS));
        let _ = delete(never);
    }
}

/// What the device made of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// The medium failed it.
    Medium,
    /// A read was not done, and it is not said that the medium is why
    /// (`nacre_blk::answer::FAILED`).
    Failed,
    Unsupported,
    /// The device, or the driver's own gate, does not take writes there.
    ReadOnly,
    Invalid,
    /// It did not finish. The device is retired.
    Dead,
    /// The device is not there any more: the call is answered `GONE` and the
    /// loop returns ([`Ended::Gone`]).
    Gone,
}

/// The shortest [`CopyDevice::poll_ns`].
pub const POLL_LEAST_NS: u64 = 10_000_000;

/// Why [`serve_copying`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The supervisor asked, and the device took it.
    ShutDown,
    /// The device left ([`Outcome::Gone`], [`CopyDevice::departed`]). No
    /// session is left.
    ///
    /// A caller that is queued is answered `GONE` by the kernel only when the
    /// last capability with `RECEIVE` on the endpoint goes. So the driver ends
    /// after this, and whoever started it keeps no such capability (or deletes
    /// it when the driver ends): else clients wait out their own deadlines.
    Gone,
}

/// One extent of a vectored call: where the device reaches its data, its first
/// block on the device, and its bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Part {
    pub iova: u64,
    pub block: u64,
    pub bytes: u32,
}

/// What the device made of a vectored call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Batch {
    Done,
    /// The time ran out: the extents before this one are done, and it and those
    /// after it were not begun.
    Stopped(usize),
    /// This is the first extent that failed. Those before it are done, unless
    /// the device is [`Outcome::Dead`]; those after it may be.
    Failed(usize, Outcome),
}

/// One block device. Blocks are logical blocks of the whole device, and a
/// transfer is between the device and the start of the client's buffer, which
/// the device reaches at `iova`: the address of the calling session's window
/// in the device's DMA space (each session has its own, [`Buffers`]). The loop
/// has admitted each request before it calls.
pub trait Device {
    fn read(&mut self, iova: u64, block: u64, bytes: u32) -> Outcome;
    fn write(&mut self, iova: u64, block: u64, bytes: u32) -> Outcome;
    fn flush(&mut self) -> Outcome;
    /// The extents of a vectored call, at most [`nacre_blk::MAX_EXTENTS`], each
    /// admitted and no two of them sharing a byte of the buffer or, for a write, a
    /// block. It returns only when the device is done with all it was given, or
    /// retired. The time is bounded ([`nacre_blk::VECTOR_BUDGET_NS`]): past it no
    /// further extent is begun, so that the client's own wait is always longer.
    fn many(&mut self, write: bool, parts: &[Part]) -> Batch;
    /// Flushes and shuts the device down so that power may be removed. A
    /// device with nothing to shut down says [`Outcome::Unsupported`], and
    /// the loop goes on.
    fn shutdown(&mut self) -> Outcome {
        Outcome::Unsupported
    }
    /// How often the device was given a write or a flush that it did not report
    /// as done. A call that moves it may have lost writes of other clients
    /// ([`Unflushed`]), and after any, a shutdown that succeeds is answered as a
    /// failure, as nobody may be told that the power can go. What did not reach
    /// the device is not such a one, nor is a client whose buffer went away.
    /// There is no default: a driver that keeps no count has to say why it needs
    /// none.
    fn doubts(&self) -> u64;
}

/// A block device that cannot reach a client's buffer itself: it gets its
/// data some other way (`usbdisk`, through a pipe session) and copies it, once,
/// through the [`ClientBuffer`] of the call. A transfer is between the device
/// and the start of that buffer. The loop has admitted each request before it
/// calls.
///
/// A copy that answers [`CopyError::Lost`] has ended the session: whatever the
/// method then returns, the client is answered `GONE` (only [`Outcome::Dead`]
/// still retires the device). A write must not put on the medium what a failed
/// copy left behind.
pub trait CopyDevice {
    fn read(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome;
    fn write(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome;
    fn flush(&mut self) -> Outcome;
    /// As [`Device::many`].
    fn many(&mut self, buffer: &mut ClientBuffer, write: bool, extents: &[Extent]) -> Batch;
    /// As [`Device::shutdown`].
    fn shutdown(&mut self) -> Outcome {
        Outcome::Unsupported
    }
    /// As [`Device::doubts`].
    fn doubts(&self) -> u64;
    /// How often to ask [`CopyDevice::departed`] while no client calls; `None`,
    /// never. A driver whose device can leave says how long it may go unnoticed.
    /// Less than [`POLL_LEAST_NS`], 0 too, is taken as that: the loop does not
    /// spin.
    fn poll_ns(&self) -> Option<u64> {
        None
    }
    /// Whether the device has left since the loop last looked: asked before
    /// each receive, so after every call and every [`CopyDevice::poll_ns`].
    fn departed(&mut self) -> bool {
        false
    }
    /// Whether the client of `badge` may write, where the disk takes writes at
    /// all. One that may not has a read-only disk: the same refusal of
    /// `WRITE`, `WRITEV` and `FLUSH`, and the same `INFO`.
    fn may_write(&self, _badge: u64) -> bool {
        true
    }
}

/// One extent of a vectored call of a [`CopyDevice`]: where its data is in the
/// client's buffer, its first block on the device, and its bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub block: u64,
    pub bytes: u32,
}

/// Why a copy to or from a client's buffer was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyError {
    /// It would leave the buffer: the driver's mistake. Nothing was copied.
    Range,
    /// The buffer is gone (its client's budget was destroyed, or the client
    /// revoked it), or may no longer be written. A part may have been copied.
    Lost,
}

/// The client's buffer for one call of a [`CopyDevice`]. It is the client's
/// memory: the client may change it, or take it away, at any moment. So it is
/// only ever copied, never borrowed, and a driver copies each byte once and
/// judges its own copy. It lives no longer than the call it came with.
pub struct ClientBuffer {
    at: usize,
    bytes: u64,
    lost: bool,
}

impl ClientBuffer {
    /// The bytes the client's `OPEN` claimed.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Copies `length` bytes at `offset` of the client's buffer to `to`.
    ///
    /// # Safety
    /// `to` is `length` bytes the caller may write, mapped for the whole call,
    /// and no part of a client's buffer.
    pub unsafe fn copy_in(&mut self, offset: u64, to: *mut u8, length: usize) -> Result<(), CopyError> {
        let from = self.span(offset, length)? as *const u8;
        // SAFETY: `from` is `length` bytes of this session's mapping (`span`),
        // which may go at any moment: the copy is the guarded one. `to` is the
        // caller's promise.
        let done = unsafe { guarded::copy(to, from, length) };
        self.done(done)
    }

    /// Copies `length` bytes from `from` to `offset` of the client's buffer.
    ///
    /// # Safety
    /// `from` is `length` bytes the caller may read, mapped for the whole call,
    /// and no part of a client's buffer.
    pub unsafe fn copy_out(&mut self, offset: u64, from: *const u8, length: usize) -> Result<(), CopyError> {
        let to = self.span(offset, length)? as *mut u8;
        // SAFETY: as in `copy_in`, the other way round.
        let done = unsafe { guarded::copy(to, from, length) };
        self.done(done)
    }

    /// The address of `length` bytes at `offset`, when the buffer has them.
    fn span(&self, offset: u64, length: usize) -> Result<usize, CopyError> {
        if self.lost {
            return Err(CopyError::Lost);
        }
        if !nacre_blk::in_buffer(self.bytes, offset, length as u64) {
            return Err(CopyError::Range);
        }
        Ok(self.at + offset as usize)
    }

    fn done(&mut self, copied: Result<(), guarded::Lost>) -> Result<(), CopyError> {
        let Err(lost) = copied else {
            return Ok(());
        };
        // A fault outside the client's buffer is this program's own mistake,
        // which the recovery must not hide (`guarded`, rule 1).
        assert!(lost.within(self.at, self.bytes as usize), "a copy faulted outside the client's buffer");
        self.lost = true;
        Err(CopyError::Lost)
    }
}

/// The part of one session's buffer a call is about.
#[derive(Clone, Copy)]
struct Window {
    place: usize,
    at: usize,
    bytes: u64,
}

/// What differs between the two kinds of driver: how the data of a call gets
/// to the client's buffer.
trait Backing {
    /// One extent, as this kind's device takes it.
    type Part: Copy;
    /// From the start of one place's window to the start of the next.
    fn stride(&self) -> usize {
        STRIDE
    }
    /// The most bytes one transfer may move.
    fn largest(&self, _info: &Info) -> u64 {
        MAX_TRANSFER
    }
    /// The extent at `offset` of the buffer in `window`.
    fn part(&self, window: Window, offset: u64, block: u64, bytes: u32) -> Self::Part;
    /// What the kind adds to a buffer just mapped at `at`, `bytes` long,
    /// whose last byte reads `last`. `false`: it cannot be used.
    fn attach(&mut self, slot: u64, place: usize, at: usize, bytes: u64, last: u8) -> bool;
    /// Undoes `attach`, before the capability is deleted.
    fn detach(&mut self, place: usize);
    fn read(&mut self, window: Window, block: u64, bytes: u32) -> Outcome;
    fn write(&mut self, window: Window, block: u64, bytes: u32) -> Outcome;
    fn flush(&mut self) -> Outcome;
    fn many(&mut self, window: Window, write: bool, parts: &[Self::Part]) -> Batch;
    fn shutdown(&mut self) -> Outcome;
    /// As [`Device::doubts`].
    fn doubts(&self) -> u64;
    /// Whether the buffer was found gone since this was last asked.
    fn lost(&mut self) -> bool {
        false
    }
    fn poll_ns(&self) -> Option<u64> {
        None
    }
    fn departed(&mut self) -> bool {
        false
    }
    /// As [`CopyDevice::may_write`].
    fn may_write(&self, _badge: u64) -> bool {
        true
    }
}

/// The buffer is mapped into the device's DMA space: session `n`'s at `iova +
/// n * STRIDE`.
struct Mapped<'a, D> {
    device: &'a mut D,
    space: u64,
    iova: u64,
}

impl<D> Mapped<'_, D> {
    fn at_device(&self, place: usize) -> u64 {
        self.iova + window_offset(place) as u64
    }
}

impl<D: Device> Backing for Mapped<'_, D> {
    type Part = Part;

    fn part(&self, window: Window, offset: u64, block: u64, bytes: u32) -> Part {
        Part { iova: self.at_device(window.place) + offset, block, bytes }
    }

    fn attach(&mut self, slot: u64, place: usize, _at: usize, _bytes: u64, _last: u8) -> bool {
        dma_map(self.space, slot, self.at_device(place), true).is_ok()
    }

    fn detach(&mut self, place: usize) {
        let _ = dma_unmap(self.space, self.at_device(place));
    }

    fn read(&mut self, window: Window, block: u64, bytes: u32) -> Outcome {
        let iova = self.at_device(window.place);
        self.device.read(iova, block, bytes)
    }

    fn write(&mut self, window: Window, block: u64, bytes: u32) -> Outcome {
        let iova = self.at_device(window.place);
        self.device.write(iova, block, bytes)
    }

    fn flush(&mut self) -> Outcome {
        self.device.flush()
    }

    fn many(&mut self, _window: Window, write: bool, parts: &[Part]) -> Batch {
        self.device.many(write, parts)
    }

    fn shutdown(&mut self) -> Outcome {
        self.device.shutdown()
    }

    fn doubts(&self) -> u64 {
        self.device.doubts()
    }
}

/// The buffer is mapped in this program alone, and the driver copies.
struct Copied<'a, D> {
    device: &'a mut D,
    lost: bool,
}

impl<D: CopyDevice> Copied<'_, D> {
    fn with<T>(&mut self, window: Window, call: impl FnOnce(&mut D, &mut ClientBuffer) -> T) -> T {
        let mut buffer = ClientBuffer { at: window.at, bytes: window.bytes, lost: false };
        let done = call(self.device, &mut buffer);
        self.lost |= buffer.lost;
        done
    }
}

impl<D: CopyDevice> Backing for Copied<'_, D> {
    type Part = Extent;

    /// A window, and after it as much that is never used: what an object
    /// larger than a window would lie over (`attach`).
    fn stride(&self) -> usize {
        2 * STRIDE
    }

    fn largest(&self, info: &Info) -> u64 {
        info.max_transfer.min(MAX_TRANSFER)
    }

    fn part(&self, _window: Window, offset: u64, block: u64, bytes: u32) -> Extent {
        Extent { offset, block, bytes }
    }

    fn poll_ns(&self) -> Option<u64> {
        self.device.poll_ns()
    }

    fn departed(&mut self) -> bool {
        self.device.departed()
    }

    fn may_write(&self, badge: u64) -> bool {
        self.device.may_write(badge)
    }

    /// A buffer handed over without the right to write is refused at `OPEN`,
    /// as the DMA space refuses it for the other kind, not at the first read:
    /// the last byte is written back as it was.
    ///
    /// An object larger than a window is refused, as the DMA space refuses it
    /// (`guarded::reaches_past`).
    fn attach(&mut self, _slot: u64, _place: usize, at: usize, bytes: u64, last: u8) -> bool {
        // SAFETY: after this place's window nothing is mapped but the rest of
        // this object, if it has one.
        if unsafe { guarded::reaches_past(at, STRIDE) } {
            return false;
        }
        // SAFETY: the byte just read of the client's mapping, which is the
        // client's to change anyway; the copy is the guarded one.
        unsafe { guarded::copy_out(&[last], (at + bytes as usize - 1) as *mut u8) }.is_ok()
    }

    /// Deleting the capability removes the one mapping.
    fn detach(&mut self, _place: usize) {}

    fn read(&mut self, window: Window, block: u64, bytes: u32) -> Outcome {
        self.with(window, |device, buffer| device.read(buffer, block, bytes))
    }

    fn write(&mut self, window: Window, block: u64, bytes: u32) -> Outcome {
        self.with(window, |device, buffer| device.write(buffer, block, bytes))
    }

    fn flush(&mut self) -> Outcome {
        self.device.flush()
    }

    fn many(&mut self, window: Window, write: bool, parts: &[Extent]) -> Batch {
        self.with(window, |device, buffer| device.many(buffer, write, parts))
    }

    fn shutdown(&mut self) -> Outcome {
        self.device.shutdown()
    }

    fn doubts(&self) -> u64 {
        self.device.doubts()
    }

    fn lost(&mut self) -> bool {
        core::mem::take(&mut self.lost)
    }
}

/// A kernel range of the device and its origin (what [`range_info`] says of a
/// range derived from it).
#[derive(Clone, Copy)]
pub struct Root {
    pub slot: u64,
    pub origin: u64,
    /// The blocks it covers.
    pub start: u64,
    pub blocks: u64,
}

/// The ranges ranges are derived from. `read` is the whole device. Where
/// writes are allowed only on part of it, `write` is a root over that part
/// alone, and every writable range is derived from it; the whole-device root
/// is then read-only, and no range derived from it can take writes.
#[derive(Clone, Copy)]
pub struct Roots {
    pub read: Root,
    pub write: Option<Root>,
}

impl Roots {
    /// The root a range derived with `write` is derived from.
    fn parent(&self, write: bool) -> Root {
        match self.write {
            Some(window) if write => window,
            _ => self.read,
        }
    }

    /// Whether `origin` is one of the roots'.
    fn owns(&self, origin: u64) -> bool {
        self.read.origin == origin || self.write.is_some_and(|w| w.origin == origin)
    }
}

/// Where the sessions' buffers go: in this program and in the device's DMA
/// space. Session `n` has the window at `at + n * STRIDE` and `iova + n *
/// STRIDE`, so that no two overlap and each is mapped and unmapped alone.
#[derive(Clone, Copy)]
pub struct Buffers {
    pub space: u64,
    pub at: Spot,
    pub iova: u64,
}

/// One session: a client badge's buffer, and the range it has narrowed to.
struct Session {
    bytes: u64,
    at: usize,
    /// Which of the windows is its own.
    place: usize,
    /// The buffer capability. A later open of the same badge drops it.
    slot: u64,
    /// The badge of the call that opened it: the only one that may use it, so
    /// that an old instance of a client cannot touch its successor's session
    /// (`docs/design-restart.md` 6.4), and one client cannot touch another's.
    badge: u64,
    /// What `DERIVE` narrowed this session's range to; the whole device at
    /// first, and for this session alone.
    range_start: u64,
    range_blocks: u64,
    range_write: bool,
}

/// Serves `clients` until it is gone, or until the root task has asked for a
/// shutdown the device took. `roots` are the kernel ranges of the device.
/// Up to [`MAX_SESSIONS`] clients hold a session at once, each its own badge's.
pub fn serve(
    device: &mut impl Device,
    clients: u64,
    buffers: Buffers,
    info: Info,
    roots: Roots,
) -> Result<(), &'static str> {
    let backing = Mapped { device, space: buffers.space, iova: buffers.iova };
    run(backing, clients, buffers.at, info, roots).map(drop)
}

/// As [`serve`], for a driver with no DMA space: session `n`'s buffer is mapped
/// in this program alone, at `at + n * 2 * STRIDE`. The program keeps
/// `MAX_SESSIONS * 2 * STRIDE` bytes (32 MiB) from `at` for this and maps
/// nothing else there.
///
/// A client whose capability is for device memory is not told apart from one
/// that brings RAM (no call a program without a DMA space can make says which):
/// the copies then reach the registers that client could already reach itself.
/// Only programs given device control hold such a capability.
pub fn serve_copying(
    device: &mut impl CopyDevice,
    clients: u64,
    at: Spot,
    info: Info,
    roots: Roots,
) -> Result<Ended, &'static str> {
    run(Copied { device, lost: false }, clients, at, info, roots)
}

/// Whether the one `INFO` that `mute-info-test` turns down has been.
#[cfg(feature = "mute-info-test")]
static MUTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn run(mut backing: impl Backing, clients: u64, at: Spot, info: Info, roots: Roots) -> Result<Ended, &'static str> {
    // A fault in the client's buffer is recovered. Without that, `INFO`
    // still answers in the four words and does not write the record.
    let guarded_copy = guarded::arm().is_ok();
    let answer_slot = create_reply(BUDGET).map_err(|_| "the driver could not make a reply")?;
    let mut sessions: [Option<Session>; MAX_SESSIONS] = [const { None }; MAX_SESSIONS];
    // Who holds which place: the one authority, changed with `sessions`.
    let mut table = Sessions::new();
    let mut pins = nacre_blk::Pins::new();
    // Whose writes are not yet durable, and who is to be told of a failure:
    // by badge, so it outlasts a session.
    let mut unflushed = Unflushed::new();
    let mut gone = false;
    // The device has left: nothing more is served.
    let mut left = false;
    loop {
        if left || backing.departed() {
            for (place, session) in sessions.iter_mut().enumerate() {
                close_session(&mut backing, session);
                table.clear(place);
            }
            return Ok(Ended::Gone);
        }
        let deadline =
            backing.poll_ns().map_or(NEVER, |ns| crate::clock().saturating_add(ns.max(POLL_LEAST_NS)));
        let incoming = match receive(clients, answer_slot, 1, deadline) {
            Ok(incoming) => incoming,
            Err(Error::TimedOut) => continue,
            Err(_) => return Err("the client endpoint is gone"),
        };
        let brought = incoming.message.slots[0];
        if !incoming.message.called() {
            drop_slot(brought);
            continue;
        }
        let asked = incoming.message.label;
        // Test only (`full-nvme-mute-test`): the first `INFO` through the
        // endpoint unbadged, which is the root task's alone, is answered
        // `INVALID`, which the root task counts as no answer. A time-out is not
        // tested.
        #[cfg(feature = "mute-info-test")]
        if incoming.badge == 0 && asked == op::INFO && !MUTED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            crate::println!("{}", core::hint::black_box("driver: INFO-MUTE TEST: the root task's INFO is turned down"));
            drop_slot(brought);
            finish(answer_slot, answer::INVALID, [0; 4], None);
            continue;
        }
        // The storage manager's range badge makes `RANGE` and nothing else.
        if !nacre_blk::badge_allows(incoming.badge, asked) {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            finish(answer_slot, answer::NOT_PERMITTED, [0; 4], None);
            continue;
        }
        // A badge that must be bound first has no session until it is: never the whole disk.
        if asked == op::OPEN && nacre_blk::needs_pin(incoming.badge) && pins.get(incoming.badge).is_none() {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            finish(answer_slot, answer::NOT_PERMITTED, [0; 4], None);
            continue;
        }
        // A badge that holds a session opens again (it replaced its own, say
        // after a restart of itself that kept its badge). Another badge takes
        // a free place, and when there is none it is answered `FULL` and every
        // session stays. A dead client's session is ended by the supervisor,
        // which sends `RELEASE` for its badge before it starts the successor
        // (`docs/design-restart.md` 6.1, `docs/restart-r5.md`).
        if asked == op::OPEN {
            match table.place_for_open(incoming.badge) {
                None => {
                    drop_slot(brought);
                    drop_slot(incoming.message.slots[1]);
                    let (label, words) = reply_of(Status::Full);
                    finish(answer_slot, label, words, None);
                    continue;
                }
                Some(place) => {
                    close_session(&mut backing, &mut sessions[place]);
                    table.clear(place);
                }
            }
        }
        if asked == op::RANGE {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            if !nacre_blk::range_allowed(incoming.badge) {
                finish(answer_slot, answer::NOT_PERMITTED, [0; 4], None);
                continue;
            }
            let (label, words, grant) = grant_range(&roots, incoming.message.words);
            finish(answer_slot, label, words, grant);
            continue;
        }
        if asked == op::PIN {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            if !supervisor_only(incoming.badge) {
                finish(answer_slot, answer::INVALID, [0; 4], None);
                continue;
            }
            let w = incoming.message.words;
            if w[3] > 1 {
                finish(answer_slot, answer::INVALID, [0; 4], None);
                continue;
            }
            let label = match pins.pin(&table, w[0], w[1], w[2], w[3] != 0, info.blocks, !info.writes_refused) {
                Ok(()) => answer::OK,
                Err(refused) => refused,
            };
            finish(answer_slot, label, [0; 4], None);
            continue;
        }
        if asked == op::RELEASE {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            if !supervisor_only(incoming.badge) {
                finish(answer_slot, answer::INVALID, [0; 4], None);
                continue;
            }
            // Between two requests: the driver serves one at a time, so none
            // of the dead client's is in flight when this runs.
            let released = incoming.message.words[0];
            pins.clear(released);
            if let Some(place) = table.release(released) {
                close_session(&mut backing, &mut sessions[place]);
            }
            // A client with other parts is still there, and may have a failure
            // to hear of: it would else take for durable what was lost.
            let client = nacre_blk::client_of(released);
            if !table.has_client(client) && !pins.has_client(client) {
                unflushed.release(client);
            }
            finish(answer_slot, answer::OK, [0; 4], None);
            continue;
        }
        if asked == op::SHUTDOWN {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            if !supervisor_only(incoming.badge) {
                finish(answer_slot, answer::INVALID, [0; 4], None);
                continue;
            }
            let before = backing.doubts();
            let outcome = backing.shutdown();
            // Its flush failed and the loop goes on serving.
            if backing.doubts() != before {
                unflushed.flush_failed(incoming.badge);
            }
            let (label, words) = match outcome {
                Outcome::Ok => reply_of(Status::Ok),
                Outcome::Unsupported => reply_of(Status::Unsupported),
                Outcome::Gone => {
                    left = true;
                    reply_of(Status::Gone)
                }
                _ => (answer::TIMEOUT, [0; 4]),
            };
            let (label, words) = if backing.doubts() > 0 && matches!(label, answer::OK | answer::UNSUPPORTED) {
                crate::println!("driver: a write or a flush failed before this shutdown: what is on the disk is in doubt");
                (answer::TIMEOUT, [0; 4])
            } else {
                (label, words)
            };
            finish(answer_slot, label, words, None);
            if outcome == Outcome::Ok {
                return Ok(Ended::ShutDown);
            }
            continue;
        }
        // The caller's own session: the one its badge opened. A call that
        // needs one and whose badge has none is `INVALID`, whatever others hold.
        let mine = table.place_of(incoming.badge);
        let dropped = matches!(asked, op::READ | op::WRITE | op::FLUSH | op::READV | op::WRITEV);
        let shift = if dropped {
            let found = presented(brought, &roots);
            drop_slot(brought);
            let found = found.and_then(|shift| match &shift {
                Some(view) if !pins.allows_presented(incoming.badge, view.start, view.blocks) => Err(Status::Invalid),
                _ => Ok(shift),
            });
            match found {
                Ok(shift) => shift,
                Err(status) => {
                    let (label, words) = reply_of(status);
                    finish(answer_slot, label, words, None);
                    continue;
                }
            }
        } else {
            None
        };
        // The disk as this caller has it.
        let seen = if backing.may_write(incoming.badge) { info } else { info.without_writes() };
        // A client that presents no range has the whole disk to read, or what
        // it narrowed to. Where writes are allowed on a window only, its
        // writes are checked against the window below, whatever it presents.
        let (range_start, range_blocks, range_write) = match mine.and_then(|n| sessions[n].as_ref()) {
            Some(s) => (s.range_start, s.range_blocks, s.range_write),
            None => (0, seen.blocks, !seen.writes_refused),
        };
        let mut limits = Limits {
            logical: info.logical,
            blocks: info.blocks,
            window: mine.and_then(|n| sessions[n].as_ref()).map(|s| s.bytes).unwrap_or(0),
            max_transfer: backing.largest(&info),
            writes_refused: seen.writes_refused,
            flush: seen.flush,
            open: mine.is_some(),
            gone,
            range_start,
            range_blocks,
            range_write,
        };
        if let Some(view) = &shift {
            // The call's block is relative to the presented range.
            limits.range_start = 0;
            limits.range_blocks = view.blocks;
            limits.range_write = view.write && (range_write || !nacre_blk::needs_pin(incoming.badge));
        }
        // Every admitted data call has one (`limits.open`).
        let own_window = mine
            .and_then(|n| sessions[n].as_ref())
            .map(|s| Window { place: s.place, at: s.at, bytes: s.bytes });
        let (mut label, mut words) = match admit(&limits, asked, incoming.message.words) {
            Err(status) => {
                if !dropped {
                    drop_slot(brought);
                }
                reply_of(status)
            }
            Ok(Action::Open { bytes }) => {
                // Its own place was closed above, so the badge has none.
                match table.place_for_open(incoming.badge) {
                    Some(place) => {
                        let reply = open_session(
                            &mut backing,
                            at,
                            &mut sessions[place],
                            place,
                            brought,
                            incoming.message.slots[1],
                            bytes,
                            incoming.badge,
                            seen.blocks,
                            !seen.writes_refused,
                            guarded_copy,
                        );
                        if reply.0 == answer::OK {
                            table.assign(place, incoming.badge);
                            if let Some(pin) = pins.get(incoming.badge)
                                && let Some(s) = sessions[place].as_mut()
                            {
                                s.range_start = pin.start;
                                s.range_blocks = pin.blocks;
                                s.range_write = s.range_write && pin.write;
                            }
                        }
                        reply
                    }
                    None => {
                        drop_slot(brought);
                        reply_of(Status::Full)
                    }
                }
            }
            Ok(Action::Info) => {
                drop_slot(brought);
                // The record goes in the buffer of the caller's own session. A
                // caller with none (a new instance of a client, whose
                // predecessor's session is still here) gets the four words:
                // the old buffer may be gone, and a copy into it must not
                // retire the device.
                let own = mine.and_then(|n| sessions[n].as_ref());
                let (answered, close) = info_answer(own, &seen, guarded_copy);
                if close && let Some(n) = mine {
                    close_session(&mut backing, &mut sessions[n]);
                    table.clear(n);
                }
                answered
            }
            Ok(Action::Read { block, bytes, .. }) => {
                let Some(absolute) = placed(&shift, block) else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                let Some(window) = own_window else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                transfer(&mut gone, &mut left, block, || backing.read(window, absolute, bytes))
            }
            Ok(Action::Write { block, bytes, .. }) => {
                let Some(absolute) = placed(&shift, block) else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                // Where writes are allowed on a window only, none leaves it,
                // for a client that presents no range as for one that does.
                if let Some(window) = roots.write
                    && !nacre_blk::inside(window.start, window.blocks, absolute, u64::from(bytes / info.logical.max(1)))
                {
                    let (label, words) = reply_of(Status::ReadOnly);
                    finish(answer_slot, label, words, None);
                    continue;
                }
                let Some(client) = own_window else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                let before = backing.doubts();
                let answered = transfer(&mut gone, &mut left, block, || traced("write", || backing.write(client, absolute, bytes)));
                let client = nacre_blk::client_of(incoming.badge);
                if answered.0 == answer::OK {
                    unflushed.wrote(client);
                }
                if backing.doubts() != before {
                    unflushed.write_failed(client);
                }
                answered
            }
            Ok(Action::Narrow { start, blocks, write }) => {
                drop_slot(brought);
                match mine.and_then(|n| sessions[n].as_mut()) {
                    Some(s) => {
                        s.range_start = start;
                        s.range_blocks = blocks;
                        s.range_write = write;
                        reply_of(Status::Ok)
                    }
                    None => reply_of(Status::Invalid),
                }
            }
            // Another client's failed write or flush may have lost this one's
            // writes: a failure, once, and the device is not asked.
            Ok(Action::Flush) if !gone && unflushed.take_failure(nacre_blk::client_of(incoming.badge)) => reply_of(Status::Medium(0)),
            Ok(Action::Flush) => {
                let mut made = None;
                let answered = transfer(&mut gone, &mut left, 0, || {
                    *made.insert(traced("flush", || backing.flush()))
                });
                match made {
                    Some(Outcome::Ok) => unflushed.flushed(),
                    Some(_) => unflushed.flush_failed(nacre_blk::client_of(incoming.badge)),
                    None => {}
                }
                answered
            }
            Ok(Action::Vector { write, count }) => {
                let own = mine.and_then(|n| sessions[n].as_ref());
                let (answered, close) = vector(
                    &mut backing, &mut unflushed, &mut gone, &mut left, own, &limits, &roots, &shift, write, count,
                    guarded_copy,
                );
                if close && let Some(n) = mine {
                    close_session(&mut backing, &mut sessions[n]);
                    table.clear(n);
                }
                answered
            }
        };
        // The buffer went under a copy: that session ends and nothing else.
        if backing.lost()
            && let Some(n) = mine
        {
            close_session(&mut backing, &mut sessions[n]);
            table.clear(n);
            (label, words) = (answer::GONE, [0; 4]);
        }
        finish(answer_slot, label, words, None);
    }
}

/// A range the caller presented. Block numbers in the call are relative to `start`.
struct Presented {
    start: u64,
    blocks: u64,
    write: bool,
}

/// `Some` when the caller presented a range whose origin is `origin`.
fn presented(slot: u16, roots: &Roots) -> Result<Option<Presented>, Status> {
    if slot == NO_SLOT {
        return Ok(None);
    }
    match range_info(u64::from(slot)) {
        Ok(info) if roots.owns(info.origin) => Ok(Some(Presented {
            start: info.start,
            blocks: info.blocks,
            write: info.write,
        })),
        _ => Err(Status::Invalid),
    }
}

/// The block on the whole device. A presented range makes the caller's block
/// relative.
fn placed(shift: &Option<Presented>, block: u64) -> Option<u64> {
    match shift {
        Some(view) => view.start.checked_add(block),
        None => Some(block),
    }
}

fn grant_range(roots: &Roots, words: [u64; 4]) -> (u32, [u64; 4], Option<u16>) {
    // A range that may be written comes from the root over what may be
    // written, and from nothing wider.
    let parent = roots.parent(words[2] != 0);
    match range_derive(parent.slot, words[0], words[1], words[2]) {
        Ok(slot) => (answer::OK, [0; 4], Some(slot as u16)),
        Err(Error::NotPermitted) => (answer::READ_ONLY, [0; 4], None),
        Err(_) => (answer::INVALID, [0; 4], None),
    }
}

fn finish(answer_slot: u64, label: u32, words: [u64; 4], grant: Option<u16>) {
    let mut message = Message::new(label, words);
    if let Some(slot) = grant {
        message = message.with_capabilities(&[slot], true);
    }
    if reply(answer_slot, &message).is_err() {
        if let Some(slot) = grant {
            let _ = delete(u64::from(slot));
        }
    }
}

fn close_session(backing: &mut impl Backing, session: &mut Option<Session>) {
    let Some(old) = session.take() else {
        return;
    };
    backing.detach(old.place);
    let _ = delete(old.slot);
}

#[allow(clippy::too_many_arguments)]
fn open_session(
    backing: &mut impl Backing,
    base: Spot,
    session: &mut Option<Session>,
    place: usize,
    brought: u16,
    extra: u16,
    bytes: u64,
    badge: u64,
    blocks: u64,
    write: bool,
    guarded_copy: bool,
) -> (u32, [u64; 4]) {
    let slot = u64::from(brought);
    if brought == NO_SLOT || extra != NO_SLOT {
        drop_slot(brought);
        return reply_of(Status::Invalid);
    }
    // This session's own window, which no other session's reaches.
    let window = base.part(place * backing.stride(), STRIDE);
    if map(slot, window).is_err() {
        let _ = delete(slot);
        return reply_of(Status::Invalid);
    }
    let at = window.get();
    // The object must hold the pages the client claims: a transfer past its end
    // would be a DMA the window does not cover, and a device fault that retires
    // the driver for every client (a copying driver would lose the session in
    // the middle of a transfer). The mapping is the object's pages and nothing
    // after them, so the last claimed byte is there or it faults, guarded.
    let mut last = [0u8; 1];
    // SAFETY: `at + bytes - 1` is in the stride of this place, which nothing
    // else maps; it is the client's memory, read once with the guarded copy
    // (a fault is the answer, not an end of this program). `bytes` is at least
    // one page (`admit`).
    let held = guarded_copy && unsafe { guarded::copy_in((at + bytes as usize - 1) as *const u8, &mut last) }.is_ok();
    if !held || !backing.attach(slot, place, at, bytes, last[0]) {
        let _ = delete(slot);
        return reply_of(Status::Invalid);
    }
    *session = Some(Session { bytes, at, place, slot, badge, range_start: 0, range_blocks: blocks, range_write: write });
    reply_of(Status::Ok)
}

/// The answer to `INFO`, and whether the caller's session is to be closed: a
/// copy into a buffer that went (its client's budget was destroyed) ends that
/// session only. It says nothing of the device (`nacre_blk::retires_device`).
fn info_answer(session: Option<&Session>, info: &Info, guarded_copy: bool) -> ((u32, [u64; 4]), bool) {
    let Some(session) = session else {
        return ((answer::OK, info_words(info)), false);
    };
    if !guarded_copy {
        return ((answer::OK, info_words(info)), false);
    }
    let record = info_record(info);
    // SAFETY: `session.at` is the client's buffer, mapped writable for this
    // session, and the record is its first bytes. The client may write those
    // bytes too. The copy is the guarded one, so a deleted buffer faults
    // here instead of ending the program.
    if unsafe { guarded::copy_out(&record, session.at as *mut u8) }.is_err() {
        return ((answer::GONE, [0; 4]), nacre_blk::Fault::ClientBuffer.ends_session());
    }
    ((answer::OK, info_words(info)), false)
}

/// A vectored call (`docs/design-storage-perf.md` section 9), already admitted
/// as far as its words go. The list is copied out of the client's buffer once
/// (the client may change it under us, or take the buffer away: then its
/// session ends and nothing else does), admitted whole with the window check of
/// every extent, and only then is the first extent posted. In which order they are
/// done is the device's affair ([`Device::many`]): an extent is disjoint from
/// every other in the buffer and, for a write, on the device. The answer names
/// the failing extent in word 1.
/// The second value is whether to close the caller's session.
#[allow(clippy::too_many_arguments)]
fn vector(
    backing: &mut impl Backing,
    unflushed: &mut Unflushed,
    gone: &mut bool,
    left: &mut bool,
    session: Option<&Session>,
    limits: &Limits,
    roots: &Roots,
    shift: &Option<Presented>,
    write: bool,
    count: u64,
    guarded_copy: bool,
) -> ((u32, [u64; 4]), bool) {
    let (Some(session), Some(wanted)) = (session, nacre_blk::list_bytes(count)) else {
        return (reply_of(Status::Invalid), false);
    };
    if !guarded_copy {
        return (reply_of(Status::Invalid), false);
    }
    let mut raw = [0u8; nacre_blk::MAX_EXTENTS * nacre_blk::EXTENT_BYTES];
    // SAFETY: `session.at` is the client's buffer, mapped for this session, of
    // at least a page (`OPEN`), and `wanted` is at most the list page. The copy
    // is the guarded one: a buffer that went (its client's budget was destroyed)
    // faults here and ends that session only, never this program.
    if unsafe { guarded::copy_in(session.at as *const u8, &mut raw[..wanted]) }.is_err() {
        return ((answer::GONE, [0; 4]), nacre_blk::Fault::ClientBuffer.ends_session());
    }
    let plan = match nacre_blk::plan(limits, write, count, &raw[..wanted]) {
        Ok(plan) => plan,
        Err(status) => return (reply_of(status), false),
    };
    // Every extent against the window and the device's own range before the
    // first is posted: all or nothing.
    let mut absolute = [0u64; nacre_blk::MAX_EXTENTS];
    for (slot, extent) in absolute.iter_mut().zip(plan.list()) {
        let Some(at) = placed(shift, extent.block) else {
            return (reply_of(Status::Invalid), false);
        };
        if write
            && let Some(window) = roots.write
            && !nacre_blk::inside(window.start, window.blocks, at, extent.count)
        {
            return (reply_of(Status::ReadOnly), false);
        }
        *slot = at;
    }
    if *gone {
        return (reply_of(Status::Gone), false);
    }
    let window = Window { place: session.place, at: session.at, bytes: session.bytes };
    let mut parts = [backing.part(window, 0, 0, 0); nacre_blk::MAX_EXTENTS];
    for ((part, extent), block) in parts.iter_mut().zip(plan.list()).zip(absolute) {
        *part = backing.part(window, extent.offset, block, extent.bytes);
    }
    let before = backing.doubts();
    let made = backing.many(window, write, &parts[..plan.len]);
    if write {
        let client = nacre_blk::client_of(session.badge);
        // What was done before the extent that stopped or failed is written.
        if !matches!(made, Batch::Stopped(0) | Batch::Failed(0, _)) {
            unflushed.wrote(client);
        }
        // Whichever extent it was: the one named is only the lowest.
        if backing.doubts() != before {
            unflushed.write_failed(client);
        }
    }
    let (index, (label, mut words)) = match made {
        Batch::Done => return (reply_of(Status::Ok), false),
        // `AGAIN`, not `TIMEOUT`: the device is fine, the client sends the rest.
        Batch::Stopped(index) => (index, (answer::AGAIN, [0; 4])),
        Batch::Failed(index, outcome) => (index, match outcome {
            Outcome::Medium => reply_of(Status::Medium(plan.list().get(index).map_or(0, |e| e.block))),
            Outcome::Failed => reply_of(Status::Failed),
            Outcome::Unsupported => reply_of(Status::Unsupported),
            Outcome::ReadOnly => reply_of(Status::ReadOnly),
            Outcome::Ok | Outcome::Invalid => reply_of(Status::Invalid),
            Outcome::Dead => {
                *gone = true;
                (answer::TIMEOUT, [0; 4])
            }
            Outcome::Gone => {
                *left = true;
                reply_of(Status::Gone)
            }
        }),
    };
    words[1] = index as u64;
    ((label, words), false)
}

/// Posts a request the loop admitted against the caller's own session, so
/// `bytes` is within its window.
fn transfer(gone: &mut bool, left: &mut bool, block: u64, post: impl FnOnce() -> Outcome) -> (u32, [u64; 4]) {
    if *gone {
        return reply_of(Status::Gone);
    }
    match post() {
        Outcome::Ok => reply_of(Status::Ok),
        Outcome::Medium => reply_of(Status::Medium(block)),
        Outcome::Failed => reply_of(Status::Failed),
        Outcome::Unsupported => reply_of(Status::Unsupported),
        Outcome::ReadOnly => reply_of(Status::ReadOnly),
        Outcome::Invalid => reply_of(Status::Invalid),
        Outcome::Dead => {
            *gone = true;
            (answer::TIMEOUT, [0; 4])
        }
        Outcome::Gone => {
            *left = true;
            reply_of(Status::Gone)
        }
    }
}

/// As [`traced`], a batch of writes that the device takes at once: one line for all
/// of them. Every third armed batch goes out in two halves with the hold
/// between, so that an end of the driver leaves a part of it on the device.
pub fn traced_batch(parts: &[Part], mut post: impl FnMut(&[Part]) -> Batch) -> Batch {
    use core::sync::atomic::Ordering::Relaxed;
    let (n, signal) = (TRACED.load(Relaxed), INFLIGHT.load(Relaxed));
    let halved = signal != 0 && n % ARM_EVERY == 0 && (n / ARM_EVERY) % 3 == 1 && parts.len() > 1;
    if !TRACE.load(Relaxed) || !halved {
        return traced("write", || post(parts));
    }
    TRACED.fetch_add(1, Relaxed);
    crate::println!("drv: begin write {n}");
    let (first, rest) = parts.split_at(parts.len() / 2);
    let mut done = post(first);
    if done == Batch::Done {
        crate::println!("drv: half {n}");
        let _ = crate::signal(signal);
        hold();
        done = match post(rest) {
            Batch::Done => Batch::Done,
            Batch::Stopped(at) => Batch::Stopped(first.len() + at),
            Batch::Failed(at, why) => Batch::Failed(first.len() + at, why),
        };
    }
    crate::println!("drv: done {n}");
    done
}

/// Posts a write or a flush between the lines of [`set_trace`].
fn traced<T>(what: &str, post: impl FnOnce() -> T) -> T {
    use core::sync::atomic::Ordering::Relaxed;
    if !TRACE.load(Relaxed) {
        return post();
    }
    let n = TRACED.fetch_add(1, Relaxed);
    crate::println!("drv: begin {what} {n}");
    // An armed request tells the supervisor it is in flight and holds, before
    // the device is asked or, every third time, after it has answered.
    let signal = INFLIGHT.load(Relaxed);
    let armed = signal != 0 && n % ARM_EVERY == 0;
    let after = (n / ARM_EVERY) % 3 == 2;
    if armed {
        let _ = crate::signal(signal);
        if !after {
            hold();
        }
    }
    let outcome = post();
    if armed && after {
        hold();
    }
    crate::println!("drv: done {n}");
    outcome
}

fn drop_slot(slot: u16) {
    if slot != NO_SLOT {
        let _ = delete(u64::from(slot));
    }
}
