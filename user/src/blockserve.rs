//! The session loop of a block driver (`docs/virtio-blk.md` section 5,
//! `docs/design-nvme.md` section 4.1): one protocol, one copy, for `block` and
//! `nvme`. The driver is a [`Device`]; ranges, the client's buffer and the
//! admission of each call are here.

use nacre_blk::{admit, answer, info_record, info_words, op, reply_of, Action, Info, Limits, Status, SHUTDOWN_BADGE};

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

/// The slot of a signal the supervisor gave a traced driver (0 when there is
/// none): every `ARM_EVERY`th traced request signals it and then holds for
/// `HOLD_NS`, so that a supervisor that ends the driver on the signal lands in
/// the middle of a request every time, not by luck (`docs/restart-r5.md`).
static INFLIGHT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
const ARM_EVERY: u64 = 8;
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
    Unsupported,
    /// The device, or the driver's own gate, does not take writes there.
    ReadOnly,
    Invalid,
    /// It did not finish. The device is retired.
    Dead,
}

/// One block device. Blocks are logical blocks of the whole device, and a
/// transfer is between the device and the start of the client's buffer, which
/// the device reaches at the address [`serve`] was told. The loop has
/// admitted each request before it calls.
pub trait Device {
    fn read(&mut self, block: u64, bytes: u32) -> Outcome;
    fn write(&mut self, block: u64, bytes: u32) -> Outcome;
    fn flush(&mut self) -> Outcome;
    /// Flushes and shuts the device down so that power may be removed. A
    /// device with nothing to shut down says [`Outcome::Unsupported`], and
    /// the loop goes on.
    fn shutdown(&mut self) -> Outcome {
        Outcome::Unsupported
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

/// Where the sessions' buffer goes: in this program and in the device's DMA
/// space.
#[derive(Clone, Copy)]
pub struct Buffers {
    pub space: u64,
    pub at: usize,
    pub iova: u64,
}

/// The one session's buffer.
struct Session {
    bytes: u64,
    at: usize,
    /// The buffer capability. A later open drops it.
    slot: u64,
    /// The badge of the call that opened it: the only one that may use it
    /// (`nacre_blk::session_allows`), so that an old instance of a client
    /// cannot touch its successor's session (`docs/design-restart.md` 6.4).
    badge: u64,
}

/// Serves `clients` until it is gone, or until the root task has asked for a
/// shutdown the device took. `roots` are the kernel ranges of the device.
pub fn serve(
    device: &mut impl Device,
    clients: u64,
    buffers: Buffers,
    info: Info,
    roots: Roots,
) -> Result<(), &'static str> {
    // A fault in the client's buffer is recovered. Without that, `INFO`
    // still answers in the four words and does not write the record.
    let guarded_copy = guarded::arm().is_ok();
    let answer_slot = create_reply(BUDGET).map_err(|_| "the driver could not make a reply")?;
    let mut session: Option<Session> = None;
    let mut gone = false;
    let mut range_start = 0u64;
    let mut range_blocks = info.blocks;
    // A client that presents no range has the whole disk to read. Where writes
    // are allowed on a window only, its writes are checked against the window
    // below, whatever range it presents.
    let mut range_write = !info.writes_refused;
    loop {
        let incoming = match receive(clients, answer_slot, 1, NEVER) {
            Ok(incoming) => incoming,
            Err(_) => return Err("the client endpoint is gone"),
        };
        let brought = incoming.message.slots[0];
        if !incoming.message.called() {
            drop_slot(brought);
            continue;
        }
        let asked = incoming.message.label;
        // The storage manager's range badge makes `RANGE` and nothing else.
        if !nacre_blk::badge_allows(incoming.badge, asked) {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            finish(answer_slot, answer::NOT_PERMITTED, [0; 4], None);
            continue;
        }
        // The session's own client opens again (it replaced its own, say after
        // a restart of itself that kept its badge). Another badge does not
        // take a live session: it is answered `FULL` and the session stays.
        // A dead client's session is ended by the supervisor, which sends
        // `RELEASE` for its badge before it starts the successor
        // (`docs/design-restart.md` 6.1, `docs/restart-r5.md`).
        if asked == op::OPEN && session.is_some() {
            if !nacre_blk::open_allowed(session.as_ref().map(|s| s.badge), incoming.badge) {
                drop_slot(brought);
                drop_slot(incoming.message.slots[1]);
                let (label, words) = reply_of(Status::Full);
                finish(answer_slot, label, words, None);
                continue;
            }
            close_session(buffers, &mut session);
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
        if asked == op::RELEASE {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            if incoming.badge != SHUTDOWN_BADGE {
                finish(answer_slot, answer::INVALID, [0; 4], None);
                continue;
            }
            // Between two requests: the driver serves one at a time, so none
            // of the dead client's is in flight when this runs.
            if nacre_blk::release_ends(session.as_ref().map(|s| s.badge), incoming.message.words[0]) {
                close_session(buffers, &mut session);
            }
            finish(answer_slot, answer::OK, [0; 4], None);
            continue;
        }
        if asked == op::SHUTDOWN {
            drop_slot(brought);
            drop_slot(incoming.message.slots[1]);
            if incoming.badge != SHUTDOWN_BADGE {
                finish(answer_slot, answer::INVALID, [0; 4], None);
                continue;
            }
            let outcome = device.shutdown();
            let (label, words) = match outcome {
                Outcome::Ok => reply_of(Status::Ok),
                Outcome::Unsupported => reply_of(Status::Unsupported),
                _ => (answer::TIMEOUT, [0; 4]),
            };
            finish(answer_slot, label, words, None);
            if outcome == Outcome::Ok {
                return Ok(());
            }
            continue;
        }
        if !nacre_blk::session_allows(session.as_ref().map(|s| s.badge), asked, incoming.badge) {
            drop_slot(brought);
            let (label, words) = reply_of(Status::Invalid);
            finish(answer_slot, label, words, None);
            continue;
        }
        let dropped = matches!(asked, op::READ | op::WRITE | op::FLUSH);
        let shift = if dropped {
            let found = presented(brought, &roots);
            drop_slot(brought);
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
        let mut limits = Limits {
            logical: info.logical,
            blocks: info.blocks,
            window: session.as_ref().map(|s| s.bytes).unwrap_or(0),
            writes_refused: info.writes_refused,
            flush: info.flush,
            open: session.is_some(),
            gone,
            range_start,
            range_blocks,
            range_write,
        };
        if let Some(view) = &shift {
            // The call's block is relative to the presented range.
            limits.range_start = 0;
            limits.range_blocks = view.blocks;
            limits.range_write = view.write;
        }
        let (label, words) = match admit(&limits, asked, incoming.message.words) {
            Err(status) => {
                if !dropped {
                    drop_slot(brought);
                }
                reply_of(status)
            }
            Ok(Action::Open { bytes }) => open_session(
                buffers,
                &mut session,
                brought,
                incoming.message.slots[1],
                bytes,
                incoming.badge,
            ),
            Ok(Action::Info) => {
                drop_slot(brought);
                // The record goes in the buffer of the caller's own session. A
                // caller with none (a new instance of a client, whose
                // predecessor's session is still here) gets the four words:
                // the old buffer may be gone, and a copy into it must not
                // retire the device.
                let (answered, close) =
                    info_answer(session.as_ref().filter(|s| s.badge == incoming.badge), &info, guarded_copy);
                if close {
                    close_session(buffers, &mut session);
                }
                answered
            }
            Ok(Action::Read { block, bytes, .. }) => {
                let Some(absolute) = placed(&shift, block) else {
                    finish(answer_slot, answer::INVALID, [0; 4], None);
                    continue;
                };
                transfer(&mut gone, &session, bytes, block, || device.read(absolute, bytes))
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
                transfer(&mut gone, &session, bytes, block, || traced("write", || device.write(absolute, bytes)))
            }
            Ok(Action::Narrow { start, blocks, write }) => {
                drop_slot(brought);
                range_start = start;
                range_blocks = blocks;
                range_write = write;
                reply_of(Status::Ok)
            }
            Ok(Action::Flush) => transfer(&mut gone, &session, 0, 0, || traced("flush", || device.flush())),
        };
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

fn close_session(buffers: Buffers, session: &mut Option<Session>) {
    let Some(old) = session.take() else {
        return;
    };
    let _ = dma_unmap(buffers.space, buffers.iova);
    let _ = delete(old.slot);
}

fn open_session(
    buffers: Buffers,
    session: &mut Option<Session>,
    brought: u16,
    extra: u16,
    bytes: u64,
    badge: u64,
) -> (u32, [u64; 4]) {
    let slot = u64::from(brought);
    if brought == NO_SLOT || extra != NO_SLOT {
        drop_slot(brought);
        return reply_of(Status::Invalid);
    }
    if map(slot, buffers.at).is_err() || dma_map(buffers.space, slot, buffers.iova, true).is_err() {
        let _ = delete(slot);
        return reply_of(Status::Invalid);
    }
    *session = Some(Session { bytes, at: buffers.at, slot, badge });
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

fn transfer(
    gone: &mut bool,
    session: &Option<Session>,
    bytes: u32,
    block: u64,
    post: impl FnOnce() -> Outcome,
) -> (u32, [u64; 4]) {
    if *gone {
        return reply_of(Status::Gone);
    }
    let Some(session) = session else {
        return reply_of(Status::Invalid);
    };
    if u64::from(bytes) > session.bytes {
        return reply_of(Status::Invalid);
    }
    match post() {
        Outcome::Ok => reply_of(Status::Ok),
        Outcome::Medium => reply_of(Status::Medium(block)),
        Outcome::Unsupported => reply_of(Status::Unsupported),
        Outcome::ReadOnly => reply_of(Status::ReadOnly),
        Outcome::Invalid => reply_of(Status::Invalid),
        Outcome::Dead => {
            *gone = true;
            (answer::TIMEOUT, [0; 4])
        }
    }
}

fn traced(what: &str, post: impl FnOnce() -> Outcome) -> Outcome {
    use core::sync::atomic::Ordering::Relaxed;
    if !TRACE.load(Relaxed) {
        return post();
    }
    let n = TRACED.fetch_add(1, Relaxed);
    crate::println!("drv: begin {what} {n}");
    // An armed request tells the supervisor it is in flight and holds, before
    // the device is asked (even rounds) or after it has answered (odd ones).
    let signal = INFLIGHT.load(Relaxed);
    let armed = signal != 0 && n % ARM_EVERY == 0;
    let after = (n / ARM_EVERY) % 2 == 1;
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
