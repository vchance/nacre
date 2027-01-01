//! The stick on the named port (`docs/design-usb.md`, stage U5): the root task
//! binds its mass storage interface, starts `usbdisk` on it and, as the test's
//! client, reads it through the block session.
//!
//! The boot lines make the stick's image file with a pattern that is computed
//! from the sector's number (`usb_sector` in `scripts/test-matrix.py`), so that
//! a read at any place is checked here, and the CRC-32 of the whole disk is
//! compared with the file's by the script.

use crate::spots::DISK_RAW_LARGE_AT as RAW_LARGE_AT;
use crate::spots::DISK_RAW_AT as RAW_AT;
use crate::spots::DISK_STACK_AT as STACK_AT;
use crate::spots::STACK_BYTES;
use crate::spots::DISK_LARGE_AT as LARGE_AT;
use crate::spots::DISK_OTHER_AT as OTHER_AT;
use crate::spots::DISK_FIRST_AT as FIRST_AT;
use user::mapping::Addr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

use nacre_blk::info_flag;
use nacre_blk::{answer, op, MAX_TRANSFER};
use user::link::usb::{
    disk, doorbell_bit, status, verdict, Record, AGAIN as BIND_AGAIN, ATTACH, BAD, BIND, CLEAR, COMPLETE, CONTROL, DONE, FULL,
    GONE, IN, LIST, OK, POOL_BYTES, POOL_PAGES, RING_PAGES, SESSIONS, SUBMIT, UNBIND,
};
use user::rights::{GRANT, RECEIVE, SEND, SIGNAL};
use user::spawn::DEEP_STACK_PAGES;
use user::{
    allocate, call, clock, create_endpoint, create_notification, create_reply, delete, derive, destroy, domain_info,
    map, println, receive, reply, signal, thread_create, thread_exit, thread_start, thread_stop, wait_until, Error,
    Message, BUDGET, NEVER,
};

use super::super::{give, start_on_kept, Boot};
use super::{saver, Xhci};

#[cfg(feature = "usb-write-test")]
#[path = "usbwrite.rs"]
mod write;

/// The controller's port whose stick is bound: the SuperSpeed port of the
/// second connector. A stick on any other port is listed and never driven.
pub(super) const DISK_PORT: u8 = 2;
/// `usbdisk`'s budget: its image, stack, ring, pools and bounce buffer.
const PAGES: usize = 1024;
/// A client's buffer: 16 pages, the most one request moves.
pub(super) const CLIENT_PAGES: usize = 16;
const BUFFER: usize = CLIENT_PAGES * 4096;
/// How long a call to the disk may take, and `usbdisk` to start.
pub(super) const CALL_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;
const START_NS: u64 = 60_000_000_000;
const GONE_NS: u64 = 10_000_000_000;
/// Times a bind that is told to wait is asked again, and the first wait.
const TRIES: u32 = 6;
const BACK_OFF_NS: u64 = 100_000_000;
/// How long a session may take to be released: a closed one ends within 30 s
/// while the controller answers commands (design 6.4).
const RELEASE_NS: u64 = 30_000_000_000;
/// How long a driver is given to end after its stick left.
const LEFT_NS: u64 = 10_000_000_000;
/// The two clients' badges.
const CLIENT: u64 = nacre_blk::CLIENT_BADGE;
const OTHER: u64 = nacre_blk::PROBE_BADGE;
/// Progress is printed every this many bytes of the whole read, and the other
/// client starts after the first of them.
const PROGRESS: u64 = 4 << 20;
/// The one request of the largest size, its buffer, and its client.
const LARGE_PAGES: usize = 512;
const LARGE: u64 = nacre_blk::whole_badge(0);
/// Its requests, in blocks.
const OTHER_BLOCKS: u64 = 64;
/// How far apart two clients may learn that the disk is gone.
const APART_NS: u64 = 10_000_000_000;

/// The last [`test`] found a drive with no medium, which is no failure.
static EMPTY: AtomicBool = AtomicBool::new(false);

pub(super) fn was_empty() -> bool {
    EMPTY.swap(false, SeqCst)
}

/// A `usbdisk` that runs.
pub(super) struct Running {
    /// The device's generation.
    pub generation: u32,
    /// Where the stick is (`Record::place`), for `usbread` to say.
    #[allow(dead_code)]
    pub place: u32,
    pub domain: u64,
    budget: u64,
    badge: u64,
    /// The first client's endpoint, kept to see that it fails once the disk is
    /// gone.
    pub client: u64,
    other: u64,
    large: u64,
    supervisor: u64,
    /// The write build's: the client that may write.
    #[cfg(feature = "usb-write-test")]
    writer: u64,
    pub blocks: u64,
    pub block_size: u64,
    /// Its client may write: `usbput`'s.
    #[cfg(feature = "stick-save")]
    pub writes: bool,
    /// The `usbfat` that writes this driver's stick, in a kernel that has one.
    pub saver: Option<saver::Saver>,
    /// A copy of `client` kept for the file service of a Pearl partition, which opens the next session
    /// on the driver: `NO_SLOT` when there is none.
    pub handover: u64,
    /// The page `usbread` says where a Pearl partition is in: `NO_SLOT` when there is none.
    pub place_page: u64,
    /// When the stick is served as a Pearl volume: the capability the shell's grants are derived from,
    /// revoked with the stick.
    pub pearl: Option<u64>,
    /// The instance number of that file service (`usbreader`), which its first generation is made from.
    pub pearl_instance: u32,
    /// Why a Pearl partition is not served, which the shell is told when it opens the stick.
    pub refused: Option<nacre_stick::Status>,
}

impl Running {
    /// Whether the driver, or what writes through it, has ended.
    pub(super) fn over(&self) -> bool {
        domain_info(self.domain).map_or(true, |i| i.state == abi::domain::state::ENDED)
            || self.saver.as_ref().is_some_and(|s| s.ended())
    }

    /// The capability of [`Clients::Saver`], for its `usbfat`: the caller's to
    /// delete.
    #[allow(dead_code)]
    pub(super) fn take_writer(&mut self) -> u64 {
        core::mem::replace(&mut self.client, u64::from(user::NO_SLOT))
    }

    /// The root task's capability on the driver (badge `SHUTDOWN_BADGE`), which [`Clients::One`] has for a range and a pin:
    /// the caller's to delete, or `NO_SLOT`.
    pub(super) fn take_ranger(&mut self) -> u64 {
        core::mem::replace(&mut self.supervisor, u64::from(user::NO_SLOT))
    }

    /// The reader of [`Clients::Checked`]: the caller's to delete.
    #[cfg(feature = "usb-save")]
    pub(super) fn take_reader(&mut self) -> u64 {
        core::mem::replace(&mut self.other, u64::from(user::NO_SLOT))
    }
}

fn expect(ok: bool, what: &'static str) -> Result<(), &'static str> {
    if ok { Ok(()) } else { Err(what) }
}

pub(super) fn sleep(ns: u64) {
    if let Ok(never) = create_notification(BUDGET) {
        let _ = wait_until(never, u64::MAX, clock().saturating_add(ns));
        let _ = delete(never);
    }
}

/// Word `k` of the 512-byte sector `sector`, as the script writes it.
fn pattern(sector: u64, k: u64) -> u32 {
    (sector as u32).wrapping_mul(0x9e37_79b1) ^ (k as u32).wrapping_mul(0x0100_0193).wrapping_add((sector >> 7) as u32)
}

/// Whether the `bytes` at `at` are the disk from block `block`.
pub(super) fn holds(at: usize, block: u64, bytes: usize, block_size: u64) -> bool {
    (0..bytes / 4).all(|i| {
        let sector = block * (block_size / 512) + (i / 128) as u64;
        // SAFETY: the caller's own mapping of at least `bytes` bytes at `at`.
        let word = unsafe { ((at + 4 * i) as *const u32).read_volatile() };
        word == pattern(sector, (i % 128) as u64)
    })
}

/// Built with the program: 1 KiB that is not on the stack.
static CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ c >> 1 } else { c >> 1 };
            bit += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

struct Crc {
    value: u32,
}

impl Crc {
    fn new() -> Crc {
        Crc { value: !0 }
    }

    fn take(&mut self, at: usize, bytes: usize) {
        for i in 0..bytes {
            // SAFETY: as in `holds`.
            let byte = unsafe { ((at + i) as *const u8).read_volatile() };
            self.value = CRC_TABLE[usize::from(self.value as u8 ^ byte)] ^ self.value >> 8;
        }
    }
}

/// A read of a disk that is gone, which answers or does not: never `OK`.
fn not_served(to: u64) -> Result<(), &'static str> {
    let deadline = clock().saturating_add(GONE_NS);
    let label = call(to, &Message::new(op::READ, [0, 1, 0, 0]), 0, deadline).map_or(u32::MAX, |answer| answer.label);
    expect(label != answer::OK, "a disk that is gone answered a read")
}

fn ask(to: u64, label: u32, words: [u64; 4]) -> u32 {
    let deadline = clock().saturating_add(CALL_NS);
    call(to, &Message::new(label, words), 0, deadline).map_or(u32::MAX, |answer| answer.label)
}

pub(super) fn open(to: u64, pages: u64, buffer: u64) -> u32 {
    let message = Message::new(op::OPEN, [pages, 0, 0, 0]).with_capabilities(&[buffer as u16], false);
    call(to, &message, 0, clock().saturating_add(CALL_NS)).map_or(u32::MAX, |answer| answer.label)
}

/// The record of the stick on [`DISK_PORT`] that is in the list now.
pub(super) fn stick(xhci: &Xhci) -> Result<Option<Record>, &'static str> {
    stick_on(xhci, u32::from(DISK_PORT))
}

/// The same at any place, as [`Record::place`] names it.
pub(super) fn stick_on(xhci: &Xhci, at: u32) -> Result<Option<Record>, &'static str> {
    storage_on(xhci, |place| place == at)
}

/// The first stick in the list on a port that `wanted` takes.
fn storage_on(xhci: &Xhci, wanted: impl Fn(u32) -> bool) -> Result<Option<Record>, &'static str> {
    for n in 0..super::RECORDS as u64 {
        let answered = xhci.call(LIST, n)?;
        if answered.label != OK {
            break;
        }
        let record = Record::from_words(answered.words);
        if wanted(record.place()) && record.verdict == verdict::STORAGE {
            return Ok(Some(record));
        }
    }
    Ok(None)
}

/// The place `xhci` named, if it is one.
fn place_of(word: u64) -> Result<usize, &'static str> {
    usize::try_from(word).ok().filter(|&n| n < SESSIONS).ok_or("xhci named a place there is not")
}

/// A `usbdisk` that was started and has not reported yet.
pub(super) struct Starting {
    pub running: Running,
    report: u64,
    answer: u64,
    deadline: u64,
    /// Its drive had no medium when it last said.
    pub empty: bool,
}

/// What became of one try to start a driver.
pub(super) enum Begun {
    Starting(Starting),
    /// `xhci` said to bind again later.
    Again,
    /// The stick is not there.
    Gone,
    /// The bind was refused or no driver could be started.
    Failed,
}

/// The clients of a driver whose capabilities are made, beside the first. The
/// root task's slots are few, so a driver gets only those it is used with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Clients {
    /// The first alone: a supervised driver.
    #[allow(dead_code)]
    One,
    /// The one that may write, alone: `usbfat`'s, or `usbput`'s.
    #[allow(dead_code)]
    Saver,
    /// `Saver`, and one that reads, for the root task to see which stick it
    /// is before `usbfat` has the disk.
    #[cfg(feature = "usb-save")]
    Checked,
    /// With the read test's other clients, which there is no room for beside a
    /// restart test.
    Read,
    /// With the one that may write.
    #[cfg(feature = "usb-write-test")]
    Writer,
}

/// The capabilities made for one start. Where one cannot be made, they are
/// deleted and the start counts as a failed one: USB goes on.
#[derive(Default)]
pub(super) struct Made {
    slots: [u64; 12],
    count: usize,
}

impl Made {
    pub(super) fn keep<E>(&mut self, made: Result<u64, E>) -> Option<u64> {
        let slot = made.ok()?;
        *self.slots.get_mut(self.count)? = slot;
        self.count += 1;
        Some(slot)
    }

    pub(super) fn delete(self) -> Result<(), &'static str> {
        self.slots[..self.count].iter().try_for_each(|&slot| delete(slot).map_err(|_| "could not delete"))
    }
}

/// What a start of `usbdisk` needs; a client's capability that is not wanted
/// is `NO_SLOT`.
struct Channels {
    clients: u64,
    report: u64,
    session: u64,
    doorbell: u64,
    client: u64,
    other: u64,
    large: u64,
    supervisor: u64,
    /// [`Clients::One`]: the capability a file service of the stick's Pearl partition has, with the badge whose session
    /// the driver binds to a range first (`nacre_blk::PINNED_BADGE`).
    pinned: u64,
    #[cfg(feature = "usb-write-test")]
    writer: u64,
}

fn channels(made: &mut Made, xhci: &Xhci, place: usize, badge: u64, others: Clients) -> Option<Channels> {
    let clients = made.keep(create_endpoint(BUDGET))?;
    let report = made.keep(create_endpoint(BUDGET))?;
    let session = made.keep(derive(xhci.service, SEND | GRANT, badge))?;
    let doorbell = made.keep(derive(xhci.bell, SIGNAL, doorbell_bit(place)))?;
    #[cfg(feature = "usb-save")]
    let checked = others == Clients::Checked;
    #[cfg(not(feature = "usb-save"))]
    let checked = false;
    let mut badged = |wanted: bool, badge| {
        if wanted { made.keep(derive(clients, SEND | GRANT, badge)) } else { Some(u64::from(user::NO_SLOT)) }
    };
    let read = others == Clients::Read;
    Some(Channels {
        clients,
        report,
        session,
        doorbell,
        client: badged(true, if others == Clients::Saver || checked { saver::BADGE } else { CLIENT })?,
        // Any badge but the writer's reads only (`usbdisk`).
        other: if checked { badged(true, CLIENT)? } else { badged(read, OTHER)? },
        large: badged(read, LARGE)?,
        // [`Clients::One`] has it for a Pearl partition's range and pin (`usbreader`), which only the root task may ask.
        supervisor: badged(read || others == Clients::One, nacre_blk::SHUTDOWN_BADGE)?,
        pinned: badged(others == Clients::One, nacre_blk::PINNED_BADGE)?,
        #[cfg(feature = "usb-write-test")]
        writer: badged(others == Clients::Writer, nacre_blk::WRITER_BADGE)?,
    })
}

/// Binds `record`'s interface and starts `usbdisk` on it, with `flags` in its
/// argument.
pub(super) fn begin(
    boot: &Boot,
    xhci: &Xhci,
    record: &Record,
    badge: u64,
    flags: u64,
    others: Clients,
) -> Result<Begun, &'static str> {
    let device = u64::from(record.place()) | u64::from(record.generation) << 32;
    let answered = xhci.call3(BIND, [badge, device, u64::from(record.interface)])?;
    let place = match answered.label {
        OK => place_of(answered.words[0])?,
        GONE => return Ok(Begun::Gone),
        FULL | BIND_AGAIN => return Ok(Begun::Again),
        _ => {
            println!("root: usb: xhci refused the BIND");
            return Ok(Begun::Failed);
        }
    };
    let mut made = Made::default();
    let Some(channels) = channels(&mut made, xhci, place, badge, others) else {
        println!("root: usb: no capability for the stick's driver could be made");
        made.delete()?;
        unbind(xhci, badge)?;
        return Ok(Begun::Failed);
    };
    let Channels { clients, report, session, doorbell, client, other, large, supervisor, pinned, .. } = channels;
    #[cfg(feature = "usb-write-test")]
    let writer = channels.writer;
    let none = u64::from(user::NO_SLOT);
    let gives = [
        give(clients, disk::BLOCK, RECEIVE, 0),
        give(session, disk::XHCI, SEND | GRANT, 0),
        give(doorbell, disk::DOORBELL, SIGNAL, 0),
        give(report, disk::REPORT, SEND, 0),
        give(xhci.alive, disk::ALIVE, SIGNAL, 1),
    ];
    let argument = u64::from(record.interface) | flags;
    let started = start_on_kept(boot, "usbdisk", argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
    // Nothing but the driver keeps a capability that receives on its endpoint:
    // when it ends, a caller that is queued is told at once.
    for slot in [clients, session, doorbell] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let Some((domain, budget)) = started else {
        for slot in [client, other, large, supervisor, pinned, report].into_iter().filter(|&s| s != none) {
            delete(slot).map_err(|_| "could not delete")?;
        }
        unbind(xhci, badge)?;
        return Ok(Begun::Failed);
    };
    // Made once the start's own places are free again: with it, a start beside
    // a waiting driver would fill this program's table.
    let Ok(answer) = create_reply(BUDGET) else {
        println!("root: usb: no reply object for the stick's driver");
        // Deleted first: unbinding needs a place for its doorbell.
        destroy(budget).map_err(|_| "could not destroy usbdisk's budget")?;
        for slot in [domain, budget, client, other, large, supervisor, pinned, report].into_iter().filter(|&s| s != none) {
            delete(slot).map_err(|_| "could not delete")?;
        }
        unbind(xhci, badge)?;
        return Ok(Begun::Failed);
    };
    let running = Running {
        generation: record.generation,
        place: record.place(),
        domain,
        budget,
        badge,
        client,
        other,
        large,
        supervisor,
        #[cfg(feature = "usb-write-test")]
        writer,
        blocks: 0,
        block_size: 0,
        #[cfg(feature = "stick-save")]
        writes: others == Clients::Saver,
        saver: None,
        handover: pinned,
        place_page: u64::from(user::NO_SLOT),
        pearl: None,
        pearl_instance: 0,
        refused: None,
    };
    Ok(Begun::Starting(Starting { running, report, answer, deadline: clock().saturating_add(START_NS), empty: false }))
}

/// Where a start is.
pub(super) enum Polled {
    Pending(Starting),
    Ready(Running),
    /// It was told to ask again.
    Again(Running),
    /// It said its drive has no medium. It goes on, and reports again when
    /// there is one.
    Empty(Starting),
    /// It said it cannot serve this stick.
    Refused(Running),
    /// It ended without a word or took too long.
    Died(Running),
}

impl Starting {
    /// Takes the report if it has come. Waits for nothing.
    pub(super) fn poll(self) -> Result<Polled, &'static str> {
        // Looked at first: a report that a driver which has ended since sent
        // is taken all the same.
        let ended = domain_info(self.running.domain).map_or(true, |i| i.state == abi::domain::state::ENDED);
        let got = receive(self.report, self.answer, 0, clock()).ok();
        let said = got.map(|got| (got.message.label, got.message.words));
        if said.is_none() && !ended && clock() < self.deadline {
            return Ok(Polled::Pending(self));
        }
        if said.is_some() {
            let _ = reply(self.answer, &Message::new(OK, [0; 4]));
        }
        if matches!(said, Some((disk::EMPTY, _))) {
            return Ok(Polled::Empty(Starting { deadline: NEVER, empty: true, ..self }));
        }
        let Starting { mut running, report, answer, .. } = self;
        for slot in [report, answer] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(match said {
            Some((disk::READY, words)) => {
                [running.blocks, running.block_size] = [words[0], words[1]];
                if running.blocks > 0 && running.block_size >= 512 {
                    Polled::Ready(running)
                } else {
                    Polled::Refused(running)
                }
            }
            Some((disk::AGAIN, _)) => Polled::Again(running),
            Some(_) => Polled::Refused(running),
            None => Polled::Died(running),
        })
    }

    /// Takes back what a start holds, but for the driver itself.
    pub(super) fn abandon(self) -> Result<Running, &'static str> {
        for slot in [self.report, self.answer] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        Ok(self.running)
    }
}

/// What one try to serve the stick came to.
enum Served {
    Running(Running),
    Again,
    Gone,
    Refused,
    Empty,
}

/// [`begin`], and waits for the report.
fn serve(boot: &Boot, xhci: &Xhci, record: &Record, badge: u64, clients: Clients) -> Result<Served, &'static str> {
    let mut starting = match begin(boot, xhci, record, badge, 0, clients)? {
        Begun::Starting(starting) => starting,
        Begun::Again => return Ok(Served::Again),
        Begun::Gone => return Ok(Served::Gone),
        Begun::Failed => return Ok(Served::Refused),
    };
    loop {
        match starting.poll()? {
            Polled::Pending(still) => starting = still,
            // The first stick is an empty drive: ended here, and served by the
            // supervisor, which waits for its medium.
            Polled::Empty(starting) => {
                let running = starting.abandon()?;
                end(xhci, running)?;
                return Ok(Served::Empty);
            }
            Polled::Ready(running) => return Ok(Served::Running(running)),
            Polled::Again(running) => {
                end(xhci, running)?;
                return Ok(Served::Again);
            }
            Polled::Refused(running) | Polled::Died(running) => {
                end(xhci, running)?;
                return Ok(Served::Refused);
            }
        }
        sleep(5_000_000);
    }
}

/// [`serve`], asking again with back-off while told to. Also says how often it
/// asked.
fn serve_patiently(
    boot: &Boot,
    xhci: &Xhci,
    mut badge: u64,
    clients: Clients,
) -> Result<(Option<Running>, u32), &'static str> {
    let mut wait = BACK_OFF_NS;
    for tries in 1..=TRIES {
        // The list again: a device that was reset has a new generation.
        if let Some(record) = stick(xhci)? {
            match serve(boot, xhci, &record, badge, clients)? {
                Served::Running(running) => return Ok((Some(running), tries)),
                Served::Gone | Served::Refused => return Ok((None, tries)),
                Served::Empty => {
                    EMPTY.store(true, SeqCst);
                    return Ok((None, tries));
                }
                Served::Again => {}
            }
        }
        badge += 1;
        sleep(wait);
        wait *= 2;
    }
    Err("the stick could not be bound after several tries")
}

/// Unbinds `badge` and waits until the controller is done with the session.
fn unbind(xhci: &Xhci, badge: u64) -> Result<(), &'static str> {
    let give_up = clock().saturating_add(RELEASE_NS);
    loop {
        let label = xhci.call3(UNBIND, [badge, 0, 0])?.label;
        if label == OK {
            return Ok(());
        }
        if label != BIND_AGAIN {
            println!("root: usb: xhci refused the UNBIND; the driver is ended all the same");
            return Ok(());
        }
        if clock() >= give_up {
            println!("root: usb: a session is not released yet; its driver is ended all the same");
            return Ok(());
        }
        sleep(1_000_000);
    }
}

/// Unbinds a `usbdisk`, or what is left of one, waits for the controller to be
/// done with its session, and ends it.
pub(super) fn end(xhci: &Xhci, running: Running) -> Result<(), &'static str> {
    let unbound = unbind(xhci, running.badge);
    reap(running)?;
    unbound
}

/// Ends a `usbdisk` that is not to run on. Everything is deleted first:
/// unbinding needs a place for its doorbell, and this program has none to
/// spare.
pub(super) fn unwatched(xhci: &Xhci, running: Running) -> Result<(), &'static str> {
    let badge = running.badge;
    reap(running)?;
    unbind(xhci, badge)
}

/// Ends a `usbdisk` whose `xhci` is gone: nothing to unbind.
pub(super) fn reap(running: Running) -> Result<(), &'static str> {
    destroy(running.budget).map_err(|_| "could not destroy usbdisk's budget")?;
    // After its driver, so that a report being written is answered.
    if let Some(saver) = running.saver {
        saver.stop()?;
    }
    #[cfg(feature = "usb-write-test")]
    if running.writer != u64::from(user::NO_SLOT) {
        delete(running.writer).map_err(|_| "could not delete")?;
    }
    if let Some(grants) = running.pearl {
        // What the shell holds of this stick's file service goes with the stick.
        let _ = user::revoke(grants);
        delete(grants).map_err(|_| "could not delete")?;
    }
    let Running { domain, budget, client, other, large, supervisor, handover, place_page, .. } = running;
    let made = [domain, budget, client, other, large, supervisor, handover, place_page];
    for slot in made.into_iter().filter(|&slot| slot != u64::from(user::NO_SLOT)) {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// A check of the test that failed: said, for the script, and no more. Only a
/// call of the root task's own that fails ends USB.
fn said(checked: Result<(), &'static str>) {
    if let Err(what) = checked {
        println!("root: usbdisk: CHECK FAILED: {what}");
    }
}

/// The stick left the list: `usbdisk` ends by itself, its clients are told.
pub(super) fn left(xhci: &Xhci, running: Running) -> Result<(), &'static str> {
    let give_up = clock().saturating_add(LEFT_NS);
    let ended = || domain_info(running.domain).map_or(true, |i| i.state == abi::domain::state::ENDED);
    while !ended() && clock() < give_up {
        sleep(10_000_000);
    }
    if ended() {
        // With a `usbfat` the root task has no capability of a client.
        if running.client != u64::from(user::NO_SLOT) {
            said(not_served(running.client));
        }
        end(xhci, running)?;
        println!("root: usbdisk: ended with the stick gone");
    } else {
        // It is ended all the same: one driver that does not notice costs no
        // more than itself.
        end(xhci, running)?;
        println!("root: usbdisk: did not end after its stick left, and was ended");
    }
    Ok(())
}

/// What the other client's thread and the first tell each other.
static STOP: AtomicBool = AtomicBool::new(false);
/// Its reads that were answered `OK`, and how the last call ended: the label,
/// [`TOLD`] added if the kernel said it and not the driver; and when.
static OTHERS: AtomicU64 = AtomicU64::new(0);
static ENDED: AtomicU32 = AtomicU32::new(0);
static ENDED_AT: AtomicU64 = AtomicU64::new(0);
static OTHER_DONE: AtomicU64 = AtomicU64::new(0);
const TOLD: u32 = 1 << 16;

/// How a read of the disk ended: the driver's answer, or the kernel's word
/// that there is no driver.
pub(super) fn how(to: u64, words: [u64; 4]) -> u32 {
    match call(to, &Message::new(op::READ, words), 0, clock().saturating_add(CALL_NS)) {
        Ok(answer) => answer.label,
        Err(Error::Gone) => TOLD | answer::GONE,
        Err(_) => u32::MAX,
    }
}

/// The other client: reads without pause, so that one of the two clients is
/// queued whenever the other is served.
extern "C" fn other_client(client: usize) -> ! {
    let mut label = answer::OK;
    while label == answer::OK && !STOP.load(SeqCst) {
        label = how(client as u64, [0, OTHER_BLOCKS, 0, 0]);
        if label == answer::OK {
            OTHERS.fetch_add(1, SeqCst);
        }
    }
    ENDED_AT.store(clock(), SeqCst);
    ENDED.store(label, SeqCst);
    let _ = signal(OTHER_DONE.load(SeqCst));
    thread_exit()
}

/// The thread of the other client, and what it needs.
struct Other {
    thread: u64,
    stack: u64,
    done: u64,
}

impl Other {
    fn start(client: u64) -> Result<Other, &'static str> {
        let stack = allocate(STACK_BYTES / 4096).map_err(|_| "no stack")?;
        map(stack, STACK_AT.at(STACK_BYTES)).map_err(|_| "the stack could not be mapped")?;
        let done = create_notification(BUDGET).map_err(|_| "no notification")?;
        STOP.store(false, SeqCst);
        OTHERS.store(0, SeqCst);
        OTHER_DONE.store(done, SeqCst);
        let thread = thread_create(BUDGET).map_err(|_| "no thread")?;
        thread_start(thread, other_client, STACK_AT.here() + STACK_BYTES, client as usize)
            .map_err(|_| "the thread did not start")?;
        Ok(Other { thread, stack, done })
    }

    /// Waits for its last call, and ends it: how that call ended, and when.
    fn finish(self) -> Result<(u32, u64), &'static str> {
        let waited = wait_until(self.done, u64::MAX, clock().saturating_add(CALL_NS));
        let _ = thread_stop(self.thread);
        for slot in [self.thread, self.stack, self.done] {
            delete(slot).map_err(|_| "could not delete")?;
        }
        expect(waited.is_ok(), "the other client's call did not end")?;
        Ok((ENDED.load(SeqCst), ENDED_AT.load(SeqCst)))
    }
}

/// The whole disk, one request after the other, with the other client reading
/// too after the first 4 MiB. `Ok(false)`: the stick left.
fn whole(running: &Running, at: usize, other_buffer: u64) -> Result<bool, &'static str> {
    let &Running { blocks, block_size, client, other, .. } = running;
    let per = BUFFER as u64 / block_size;
    let mut crc = Crc::new();
    let (mut block, mut calls, mut spent) = (0, 0u64, 0u64);
    let mut next = PROGRESS;
    let mut second: Option<Other> = None;
    expect(open(other, CLIENT_PAGES as u64, other_buffer) == answer::OK, "a second client's OPEN")?;
    println!("root: usbdisk: reading {blocks} blocks of {block_size}");
    while block < blocks {
        let count = per.min(blocks - block);
        let start = clock();
        let label = how(client, [block, count, 0, 0]);
        let ended = clock();
        if label & !TOLD == answer::GONE {
            let Some(second) = second.take() else {
                return Err("the stick left before there were two clients");
            };
            let (theirs, when) = second.finish()?;
            expect(theirs & !TOLD == answer::GONE, "the other client was not told that the disk is gone")?;
            // One was answered by the driver; the other waited for it.
            expect((label | theirs) & TOLD != 0, "no queued caller was told by the kernel")?;
            let apart = ended.abs_diff(when);
            expect(apart < APART_NS, "the two clients learnt it far apart")?;
            not_served(client)?;
            println!(
                "root: usbdisk: the stick left at block {block}: two clients were told GONE, {} ms apart",
                apart / 1_000_000
            );
            return Ok(false);
        }
        if label != answer::OK {
            println!("root: usbdisk: a read at block {block} was answered {label}");
            return Err("the whole disk was not read");
        }
        if second.is_none() {
            spent += ended - start;
            calls += 1;
        }
        crc.take(at, (count * block_size) as usize);
        block += count;
        if block * block_size >= next {
            if next == PROGRESS {
                let kib = block * block_size / 1024;
                let tenths = kib * 10_000_000_000 / 1024 / spent.max(1);
                println!(
                    "root: usbdisk: speed, one client: {kib} KiB in {calls} calls, {} ms in them, {}.{} MiB/s",
                    spent / 1_000_000,
                    tenths / 10,
                    tenths % 10
                );
                second = Some(Other::start(other)?);
            }
            println!("root: usbdisk: at block {block}");
            next += PROGRESS;
        }
    }
    let Some(second) = second else {
        return Err("the disk is too small for the test");
    };
    STOP.store(true, SeqCst);
    let (theirs, _) = second.finish()?;
    let reads = OTHERS.load(SeqCst);
    expect(theirs == answer::OK && reads > 0, "the other client's reads failed")?;
    println!("root: usbdisk: read {blocks} blocks, crc32 {:08x}; another client read {reads} times meanwhile", !crc.value);
    Ok(true)
}

/// Requests of the largest size the service says it takes: more than the
/// pipe moves at once, so that the driver splits them.
fn large(running: &Running, buffer: u64) -> Result<(), &'static str> {
    let &Running { block_size, large, supervisor, .. } = running;
    let per = (LARGE_PAGES * 4096) as u64 / block_size;
    expect(open(large, LARGE_PAGES as u64, buffer) == answer::OK, "OPEN of 2 MiB was refused")?;
    let is = |at: usize, block: u64, count: u64| holds(at, block, (count * block_size) as usize, block_size);
    expect(ask(large, op::READ, [3, per, 0, 0]) == answer::OK && is(LARGE_AT.here(), 3, per), "a read of 2 MiB")?;
    let half = per / 2 - 8 * (512 / block_size).max(1);
    let list = [(4096, per, half), (4096 + half * block_size, 1, half)];
    for (i, (offset, block, count)) in list.into_iter().enumerate() {
        for (k, byte) in nacre_blk::entry(offset, block, count).into_iter().enumerate() {
            // SAFETY: the list page of the client's own buffer.
            unsafe { ((LARGE_AT.here() + i * nacre_blk::EXTENT_BYTES + k) as *mut u8).write_volatile(byte) };
        }
    }
    expect(ask(large, op::READV, [2, 0, 0, 0]) == answer::OK, "a vectored read of 2 MiB")?;
    for (offset, block, count) in list {
        expect(is(LARGE_AT.here() + offset as usize, block, count), "a large vectored read's data")?;
    }
    expect(ask(supervisor, op::RELEASE, [LARGE, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
    println!("root: usbdisk: reads of 2 MiB in one request are the file's");
    Ok(())
}

/// Reads of odd sizes and at the end, vectored ones, those past the end,
/// writes, and two clients at once.
fn checks(running: &Running, first: u64, other_buffer: u64) -> Result<(), &'static str> {
    let &Running { blocks, block_size, client, other, .. } = running;
    let per = BUFFER as u64 / block_size;
    expect(blocks > 4 * per, "the disk is too small for the test")?;
    let read = |to, at, block: u64, count: u64| {
        ask(to, op::READ, [block, count, 0, 0]) == answer::OK
            && holds(at, block, (count * block_size) as usize, block_size)
    };
    let info = call(client, &Message::new(op::INFO, [0; 4]), 0, clock().saturating_add(CALL_NS));
    let words = info.map_err(|_| "no answer to INFO")?.words;
    let refused = info_flag::READ_ONLY | info_flag::WRITES_REFUSED;
    expect(words[1] == blocks && words[2] == MAX_TRANSFER && words[3] & refused == refused, "INFO is not the stick's")?;
    let odd = [(1, 1), (3, 5), (7, 13), (100, per - 1), (per - 1, 2), (blocks - 1, 1), (blocks - 3, 3), (blocks - per, per)];
    for (block, count) in odd {
        expect(read(client, FIRST_AT.here(), block, count), "a read of an odd size or at the end")?;
    }
    let list = [(4096, 5, 3), (16384, blocks - 2, 2), (32768, 1000, 9)];
    for (i, (offset, block, count)) in list.into_iter().enumerate() {
        for (k, byte) in nacre_blk::entry(offset, block, count).into_iter().enumerate() {
            // SAFETY: the list page of the client's own buffer.
            unsafe { ((FIRST_AT.here() + i * nacre_blk::EXTENT_BYTES + k) as *mut u8).write_volatile(byte) };
        }
    }
    expect(ask(client, op::READV, [3, 0, 0, 0]) == answer::OK, "a vectored read")?;
    for (offset, block, count) in list {
        expect(holds(FIRST_AT.here() + offset as usize, block, (count * block_size) as usize, block_size), "a vectored read's data")?;
    }
    println!("root: usbdisk: reads of odd sizes, at the end and vectored are the file's");

    let past = [(blocks, 1), (blocks - 1, 2), (blocks - 3, 4), (u64::MAX, 1), (u64::MAX - 1, 4), (0, per + 1), (0, 0)];
    for (block, count) in past {
        let label = ask(client, op::READ, [block, count, 0, 0]);
        expect(label == answer::INVALID, "a read past the end or over the most was not refused")?;
    }
    expect(read(client, FIRST_AT.here(), blocks - 1, 1), "no read after the refused ones")?;
    println!("root: usbdisk: reads past the end are refused");

    expect(ask(client, op::WRITE, [0, 1, 0, 0]) == answer::READ_ONLY, "a WRITE was not refused")?;
    expect(ask(client, op::WRITE, [blocks - 1, 1, 0, 0]) == answer::READ_ONLY, "a WRITE at the end was not refused")?;
    for (k, byte) in nacre_blk::entry(4096, 0, 1).into_iter().enumerate() {
        // SAFETY: as above.
        unsafe { ((FIRST_AT.here() + k) as *mut u8).write_volatile(byte) };
    }
    expect(ask(client, op::WRITEV, [1, 0, 0, 0]) != answer::OK, "a WRITEV was not refused")?;
    expect(ask(client, op::FLUSH, [0; 4]) != answer::OK, "a FLUSH said it was done")?;
    expect(ask(client, op::DERIVE, [0, 1, 1, 0]) != answer::OK, "a range that may write was given")?;
    expect(read(client, FIRST_AT.here(), 0, 8), "block 0 is not what it was")?;
    println!("root: usbdisk: writes are refused");

    expect(open(other, CLIENT_PAGES as u64, other_buffer) == answer::OK, "a second client's OPEN")?;
    for round in 0..32 {
        let count = 1 + round % 17;
        let (a, b) = (round * 37 % (blocks - per), blocks - per - round * 61 % (blocks - per));
        expect(read(client, FIRST_AT.here(), a, count), "the first of two clients")?;
        expect(read(other, OTHER_AT.here(), b, 18 - count), "the second of two clients")?;
        expect(holds(FIRST_AT.here(), a, (count * block_size) as usize, block_size), "one client's read reached the other")?;
    }
    for badge in [OTHER, CLIENT] {
        expect(ask(running.supervisor, op::RELEASE, [badge, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
    }
    expect(open(client, CLIENT_PAGES as u64, first) == answer::OK, "OPEN after RELEASE")?;
    println!("root: usbdisk: two clients each read their own");
    Ok(())
}


struct RawBell(u64);

impl ring::Bell for RawBell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Err(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        signal(self.0).map_err(drop)
    }
}

/// Submits `d` on `client` with `tag`.
fn submit(client: &mut ring::Client<RawBell>, mut d: ring::Descriptor, tag: u64) -> Result<(), &'static str> {
    d.tag = tag;
    expect(matches!(client.try_submit(&d), Ok(true)), "the ring takes no request")
}

/// One request on `client`: the status of its `DONE`.
fn status_of(client: &mut ring::Client<RawBell>, d: ring::Descriptor, tag: u64) -> Result<u32, &'static str> {
    submit(client, d, tag)?;
    let give_up = clock().saturating_add(CALL_NS);
    loop {
        match client.try_complete() {
            Ok(Some(done)) if done.opcode == DONE && done.tag == tag => return Ok(done.flags),
            Ok(_) => sleep(1_000_000),
            Err(_) => return Err("the ring is broken"),
        }
        expect(clock() < give_up, "xhci did not answer a request")?;
    }
}

/// A request that reads 512 bytes from `endpoint` into pool `pool`.
fn into(endpoint: u64, pool: u32, offset: u64) -> ring::Descriptor {
    ring::Descriptor {
        opcode: IN,
        pool,
        offset,
        length: 512,
        inline: [endpoint, 30_000_000_000, 0, 0],
        ..ring::Descriptor::default()
    }
}

/// A session the root task lays out itself, as a class driver would.
pub(super) struct Raw {
    #[cfg_attr(not(feature = "usb-crash-test"), allow(dead_code))]
    badge: u64,
    session: u64,
    doorbell: u64,
    note: u64,
    wake: u64,
    ring: u64,
    region: ring::Region,
    /// What `ATTACH` lent.
    pools: [u64; 2],
}

const CLAIMED: [u64; 4] = [RING_PAGES as u64, POOL_PAGES as u64, POOL_PAGES as u64, 0];

fn ring_at(memory: u64, at: Addr) -> Result<ring::Region, &'static str> {
    map(memory, at).map_err(|_| "the ring could not be mapped")?;
    // SAFETY: the ring's pages, mapped writable above; `xhci` is the other side,
    // and is trusted no more than the ring crate trusts any.
    let region = unsafe { ring::Region::new(at.get() as *mut u8, RING_PAGES * 4096) }.map_err(|_| "no ring")?;
    ring::init(region, SUBMIT, COMPLETE).map_err(|_| "the ring could not be laid out")?;
    Ok(region)
}

impl Raw {
    /// `BIND`s `record`'s interface and lays out a ring; nothing is attached.
    fn bind(xhci: &Xhci, record: &Record, badge: u64) -> Result<(Raw, usize), &'static str> {
        let device = u64::from(record.place()) | u64::from(record.generation) << 32;
        let bound = xhci.call3(BIND, [badge, device, u64::from(record.interface)])?;
        expect(bound.label == OK, "xhci refused the BIND")?;
        let place = place_of(bound.words[0])?;
        let session = derive(xhci.service, SEND | GRANT, badge).map_err(|_| "no session endpoint")?;
        let doorbell = derive(xhci.bell, SIGNAL, doorbell_bit(place)).map_err(|_| "no doorbell")?;
        let note = create_notification(BUDGET).map_err(|_| "no notification")?;
        let wake = derive(note, SIGNAL, 1).map_err(|_| "no signal")?;
        let ring = allocate(RING_PAGES).map_err(|_| "no memory")?;
        let region = ring_at(ring, RAW_AT.at(RING_PAGES * 4096))?;
        let pools = [u64::from(user::NO_SLOT); 2];
        Ok((Raw { badge, session, doorbell, note, wake, ring, region, pools }, place))
    }

    /// `ATTACH` with `ring` and, if `signal`led, the signal: the label.
    fn attach(&mut self, ring: u64, with_signal: bool) -> Result<u32, &'static str> {
        let lent = [ring as u16, self.wake as u16];
        let count = if with_signal { 2 } else { 1 };
        let message = Message::new(ATTACH, CLAIMED).with_capabilities(&lent[..count], false);
        signal(self.doorbell).map_err(|_| "could not ring xhci")?;
        let answered = call(self.session, &message, 2, clock().saturating_add(CALL_NS))
            .map_err(|_| "xhci does not answer")?;
        if answered.label == OK {
            self.pools = [u64::from(answered.slots[0]), u64::from(answered.slots[1])];
        }
        Ok(answered.label)
    }

    fn client(&self) -> Result<ring::Client<RawBell>, &'static str> {
        ring::Client::attach(self.region, RawBell(self.doorbell), 0).map_err(|_| "the ring is not a ring")
    }

    /// Frees what this program holds; `UNBIND` is the caller's.
    fn free(self) -> Result<(), &'static str> {
        for slot in [self.session, self.doorbell, self.note, self.wake, self.ring, self.pools[0], self.pools[1]] {
            if slot != u64::from(user::NO_SLOT) {
                delete(slot).map_err(|_| "could not delete")?;
            }
        }
        Ok(())
    }
}

/// What a class driver that does wrong is told: the root task lays out a
/// session itself, for the interface `usbdisk` gets next. Nothing is moved.
fn refusals(xhci: &Xhci, record: &Record, badge: u64) -> Result<(), &'static str> {
    let (mut raw, _) = Raw::bind(xhci, record, badge)?;
    let refused = wrong(&mut raw, xhci, record, badge);
    // Whatever it came to, nothing stays bound.
    unbind(xhci, badge)?;
    raw.free()?;
    refused?;
    println!("root: usbdisk: a session that does wrong is refused");
    Ok(())
}

fn wrong(raw: &mut Raw, xhci: &Xhci, record: &Record, badge: u64) -> Result<(), &'static str> {
    let device = u64::from(record.place()) | u64::from(record.generation) << 32;
    let twice = xhci.call3(BIND, [badge + 1, device, u64::from(record.interface)])?;
    expect(twice.label == BAD, "one interface was bound twice")?;
    let large = allocate(abi::dma::WINDOW_PAGES + 1).map_err(|_| "no memory")?;
    // The large object holds a good ring too: only its size is wrong.
    ring_at(large, RAW_LARGE_AT.at((abi::dma::WINDOW_PAGES + 1) * 4096))?;
    let ring = raw.ring;
    expect(raw.attach(ring, false)? == BAD, "an ATTACH without a signal was taken")?;
    expect(raw.attach(large, true)? == BAD, "a ring larger than a window was taken")?;
    expect(raw.attach(ring, true)? == OK, "xhci refused a good session")?;
    delete(large).map_err(|_| "could not delete")?;
    let mut client = raw.client()?;
    // Past the pool's end, the pool the controller only reads, an endpoint that
    // is not of the grant, and a request that configures the device.
    let configure = u64::from_le_bytes([0, 9, 0, 0, 0, 0, 0, 0]);
    let configure = ring::Descriptor { opcode: CONTROL, inline: [configure, CALL_NS / 2, 0, 0], ..Default::default() };
    let asked = [into(0x81, 0, POOL_BYTES as u64 - 256), into(0x81, 1, 0), into(0x8f, 0, 0), configure];
    for (tag, d) in asked.into_iter().enumerate() {
        expect(status_of(&mut client, d, 1 + tag as u64)? == status::REFUSED, "a request that must be refused was not")?;
    }
    // A `CLEAR` given no time has the least one, and resets no healthy device.
    let clear = ring::Descriptor { opcode: CLEAR, inline: [0x81, 0, 0, 0], ..Default::default() };
    expect(status_of(&mut client, clear, 9)? == status::OK, "a CLEAR with no time did not end")?;
    Ok(())
}

#[cfg(feature = "usb-crash-test")]
/// For the restart test only: a second session, on the stick of the port that is not named, with a
/// transfer under way: a bulk read that nothing was asked of, which pends.
/// Nothing but that is sent to that stick.
pub(super) fn second_session(xhci: &Xhci, badge: u64) -> Result<Option<Raw>, &'static str> {
    let Some(record) = storage_on(xhci, |place| place != u32::from(DISK_PORT))? else {
        return Ok(None);
    };
    let (mut raw, _) = Raw::bind(xhci, &record, badge)?;
    let ring = raw.ring;
    expect(raw.attach(ring, true)? == OK, "xhci refused a second session")?;
    let mut client = raw.client()?;
    submit(&mut client, into(0x81, 0, 0), 1)?;
    signal(raw.doorbell).map_err(|_| "could not ring xhci")?;
    // Its mapping of a pool going takes nothing from the controller.
    for slot in &mut raw.pools {
        delete(*slot).map_err(|_| "could not delete")?;
        *slot = u64::from(user::NO_SLOT);
    }
    Ok(Some(raw))
}

#[cfg(feature = "usb-crash-test")]
/// That class driver is ended in the middle of its transfer: its memory goes,
/// with no word to `xhci` before.
pub(super) fn end_in_transfer(xhci: &Xhci, raw: Raw) -> Result<(), &'static str> {
    user::revoke(raw.ring).map_err(|_| "could not take the ring back")?;
    sleep(100_000_000);
    unbind(xhci, raw.badge)?;
    raw.free()?;
    println!("root: usbdisk: a second session ran beside the driver, and was ended in the middle of a transfer");
    Ok(())
}

/// A few reads of a stick that is served again, whose disk holds the script's
/// pattern or zeros. A stick that leaves meanwhile is no failure.
pub(super) fn check(running: &Running, buffer: u64, at: usize) {
    said(reads(running, buffer, at));
}

fn reads(running: &Running, buffer: u64, at: usize) -> Result<(), &'static str> {
    let &Running { blocks, block_size, client, .. } = running;
    let per = (CLIENT_PAGES * 4096) as u64 / block_size;
    let gone = |label: u32| label == u32::MAX || label & !TOLD == answer::GONE;
    let opened = open(client, CLIENT_PAGES as u64, buffer);
    if opened != answer::OK {
        return expect(gone(opened), "OPEN of a stick served again was refused");
    }
    let zero = |bytes: u64| {
        // SAFETY: the caller's own mapping of the buffer, `CLIENT_PAGES` long.
        (0..bytes as usize / 4).all(|i| unsafe { ((at + 4 * i) as *const u32).read_volatile() } == 0)
    };
    let places = [0, 1234, blocks / 2, blocks.saturating_sub(per)];
    for block in places {
        let count = per.min(blocks - block);
        let label = how(client, [block, count, 0, 0]);
        if gone(label) {
            return Ok(());
        }
        expect(label == answer::OK, "a read of a stick served again")?;
        let bytes = count * block_size;
        expect(holds(at, block, bytes as usize, block_size) || zero(bytes), "a stick served again gave wrong data")?;
    }
    println!("root: usbdisk: a stick served again was read at {} places", places.len());
    Ok(())
}

/// The test's buffers, which its sessions at the driver hold until they end.
fn free(buffers: &[u64]) -> Result<(), &'static str> {
    buffers.iter().try_for_each(|&slot| delete(slot).map_err(|_| "could not delete"))
}

/// The test of the stick on [`DISK_PORT`]: the driver that is left running, if
/// the stick is still there. A check that fails is said and ends the test.
pub(super) fn test(boot: &Boot, xhci: &Xhci) -> Result<Option<Running>, &'static str> {
    let first = allocate(CLIENT_PAGES).map_err(|_| "no buffer")?;
    let other = allocate(CLIENT_PAGES).map_err(|_| "no buffer")?;
    map(first, FIRST_AT.at(CLIENT_PAGES * 4096)).map_err(|_| "the buffer could not be mapped")?;
    map(other, OTHER_AT.at(CLIENT_PAGES * 4096)).map_err(|_| "the buffer could not be mapped")?;
    let big = allocate(LARGE_PAGES).map_err(|_| "no buffer")?;
    map(big, LARGE_AT.at(LARGE_PAGES * 4096)).map_err(|_| "the buffer could not be mapped")?;
    let mut left = None;
    let checked = tests(boot, xhci, [first, other, big], &mut left);
    said(checked);
    free(&[first, other, big])?;
    Ok(left)
}

fn tests(boot: &Boot, xhci: &Xhci, buffers: [u64; 3], left: &mut Option<Running>) -> Result<(), &'static str> {
    let [first, other, big] = buffers;
    let badge = 0x5544_0000;
    if let Some(record) = stick(xhci)? {
        refusals(xhci, &record, badge - 0x100)?;
    }
    let (served, _) = serve_patiently(boot, xhci, badge, Clients::Read)?;
    let Some(served) = served else {
        return Ok(());
    };
    let running = left.insert(served);
    expect(open(running.client, CLIENT_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
    if !whole(running, FIRST_AT.here(), other)? {
        return Ok(());
    }

    large(running, big)?;
    checks(running, first, other)?;

    // A driver that dies and is started again, on a grant that was used: it is
    // told to ask again, which resets the device.
    let generation = running.generation;
    if let Some(running) = left.take() {
        end(xhci, running)?;
    }
    // In the write test the second driver is the one that is written to.
    #[cfg(not(feature = "usb-write-test"))]
    let clients = Clients::Read;
    #[cfg(feature = "usb-write-test")]
    let clients = Clients::Writer;
    let (again, tries) = serve_patiently(boot, xhci, badge + 0x100, clients)?;
    let Some(again) = again else {
        return Err("the stick was not there for a second driver");
    };
    let again = left.insert(again);
    expect(tries > 1 && again.generation != generation, "a used grant was opened without a reset")?;
    expect(open(again.client, CLIENT_PAGES as u64, first) == answer::OK, "OPEN was refused by the second driver")?;
    expect(
        ask(again.client, op::READ, [9, 7, 0, 0]) == answer::OK && holds(FIRST_AT.here(), 9, (7 * again.block_size) as usize, again.block_size),
        "the second driver's read",
    )?;
    println!("root: usbdisk: a second driver was told to ask again ({tries} tries), and reads the reset stick");
    // After every read check: one that failed has returned, and nothing is
    // written.
    #[cfg(feature = "usb-write-test")]
    write::run(again, big)?;
    println!("root: usbdisk: done");
    Ok(())
}
