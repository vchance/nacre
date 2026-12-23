//! The file service's engine: sessions, handles, transactions and requests
//! over one pool (`docs/filesystem-service.md`).
//!
//! It is called; it has no thread, no clock and no shared memory. The
//! program around it gives each request's words, a private copy of the
//! bytes the request brought, and the time. Everything a client can make it
//! keep is counted and bounded by [`crate::proto`]'s limits, and lives in the
//! service's own memory (F3 review, F-4).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use nacre_fs::{BlockDevice, Durability, Error, FileFlags, Fs, Handle, Kind, OpenOptions, Rights, Stamp, Txn, WallClock};

use crate::proto::{
    self, BUFFER, COMMIT_BYTES, DURABLE, HANDLES, ID_BYTES, OP_MASK, PATH_MAX, ROOT_HANDLE, SESSION_BADGE, SESSIONS,
    GENERATION_SHIFT, INSTANCE_SHIFT, MAX_INSTANCE, NONCE_BITS, NONCE_SHIFT,
    TXN_BYTES, TXN_ITEMS, TXNS, VERSION_BYTES, flag, kind, mark, op, status,
};

/// The service's settings: times in nanoseconds of the monotonic clock.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// At most one checkpoint in this long: a request that needs one sooner
    /// waits ([`Service::delay`]). It bounds how many commits a client that
    /// asks for durable changes can make (F3 review, F-16).
    pub checkpoint_gap: u64,
    /// Changes not yet durable are made so after this long.
    pub checkpoint_every: u64,
    /// A transaction left open this long is aborted.
    pub txn_age: u64,
    /// When every place is taken, a session unused this long gives its
    /// place to a new one.
    pub idle: u64,
    /// How often a retention pass runs.
    pub retention_every: u64,
    /// The share of the history one pass may drop, in percent
    /// (`docs/review-2026-12-15.md` 12r).
    pub retention_share: u8,
}

impl Config {
    /// The settings of stage F3, for a pool in memory.
    pub const F3: Self = Self {
        checkpoint_gap: group::CHECKPOINT_GAP_NS,
        checkpoint_every: group::CHECKPOINT_EVERY_NS,
        txn_age: 30_000_000_000,
        idle: 60_000_000_000,
        retention_every: 60_000_000_000,
        retention_share: 10,
    };
}

/// The time, as the program around the engine read it.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    /// The monotonic clock, nanoseconds.
    pub monotonic: u64,
    /// The wall clock, and whether anybody vouches for it.
    pub wall: WallClock,
    /// What commits made now are stamped with.
    pub stamp: Stamp,
}

/// An answer: its status, its words, and how many bytes of the buffer it
/// wrote, from the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    /// One of [`status`].
    pub status: u32,
    /// The four words.
    pub words: [u64; 4],
    /// Bytes of the buffer to give back.
    pub out: usize,
}

/// A session just opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    /// Its place, which names its buffer.
    pub slot: usize,
    /// The badge of its endpoint capability: never used before.
    pub badge: u64,
    /// The words of the answer.
    pub words: [u64; 4],
}

struct Open {
    id: u64,
    txn: Txn,
    born: u64,
}

mod demand;
pub mod group;

use group::{Flushed, Owed, Parked, Submitted};

struct Session {
    maps: demand::Maps,
    badge: u64,
    used: u64,
    handles: Vec<Option<Handle>>,
    txns: Vec<Open>,
    next_txn: u64,
}

/// Why a request stops.
enum Stop {
    Status(u32),
    Fs(Error),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Stop::Fs(error)
    }
}

fn refuse<T>(status: u32) -> Result<T, Stop> {
    Err(Stop::Status(status))
}

/// The protocol's word for one of the core's errors.
pub fn status_of(error: Error) -> u32 {
    match error {
        Error::Corrupt(_) | Error::Mismatch(_) => status::CORRUPT,
        Error::Device(_) => status::FAILED,
        Error::NotFormatted | Error::Version(_) | Error::Feature(_) | Error::OlderRoot { .. } | Error::Failed => status::FAILED,
        Error::ReadOnly => status::READ_ONLY,
        Error::NoSpace => status::NO_SPACE,
        Error::NotFound => status::NOT_FOUND,
        Error::Exists => status::EXISTS,
        Error::NotDir => status::NOT_DIR,
        Error::IsDir => status::IS_DIR,
        Error::NotEmpty => status::NOT_EMPTY,
        Error::InvalidName => status::BAD_NAME,
        Error::InvalidArgument | Error::Busy => status::INVALID,
        Error::TooLarge => status::TOO_LARGE,
        Error::Denied => status::DENIED,
        Error::Conflict => status::CONFLICT,
        Error::Pinned => status::PINNED,
        Error::NeverPurge => status::NEVER_PURGE,
        Error::NoHistory => status::NO_HISTORY,
    }
}

/// Whether the core refused before it changed anything in the transaction:
/// the transaction then goes on. Any other error inside an open transaction
/// aborts it, since it may be half done.
fn harmless(error: Error) -> bool {
    matches!(
        error,
        Error::NotFound
            | Error::Exists
            | Error::NotDir
            | Error::IsDir
            | Error::NotEmpty
            | Error::InvalidName
            | Error::InvalidArgument
            | Error::TooLarge
            | Error::Denied
            | Error::NoHistory
            | Error::ReadOnly
    )
}

fn text(bytes: &[u8]) -> Result<&str, Stop> {
    core::str::from_utf8(bytes).or(refuse(status::BAD_NAME))
}

fn kind_word(kind: Kind) -> u64 {
    match kind {
        Kind::File => kind::FILE,
        Kind::Dir => kind::DIR,
    }
}

impl Session {
    fn handle(&self, number: u64) -> Result<Handle, Stop> {
        let found = number.checked_sub(1).and_then(|index| self.handles.get(usize::try_from(index).ok()?).copied().flatten());
        found.map_or(refuse(status::BAD_HANDLE), Ok)
    }

    fn keep(&mut self, handle: Handle) -> Result<u64, Stop> {
        match self.handles.iter().position(Option::is_none) {
            Some(index) => {
                self.handles[index] = Some(handle);
                Ok(index as u64 + 1)
            }
            None => refuse(status::FULL),
        }
    }

    /// The open transaction `id`; `None` for 0, "this request alone".
    /// A number that names none answers `ABORTED`: numbers are not used
    /// again, so it was aborted or never was.
    fn txn(&mut self, id: u64) -> Result<Option<&mut Txn>, Stop> {
        if id == 0 {
            return Ok(None);
        }
        match self.txns.iter_mut().find(|open| open.id == id) {
            Some(open) => Ok(Some(&mut open.txn)),
            None => refuse(status::ABORTED),
        }
    }

    fn take(&mut self, id: u64) -> Result<Txn, Stop> {
        match self.txns.iter().position(|open| open.id == id) {
            Some(index) => Ok(self.txns.remove(index).txn),
            None => refuse(status::ABORTED),
        }
    }
}

/// The file service over the pool on `D`. A clone of the device must name
/// the same storage, or hold a copy of it: one is taken before the pool is
/// opened again after a failure, in case that open is refused.
pub struct Service<D: BlockDevice + Clone> {
    fs: Option<Fs<D>>,
    config: Config,
    sessions: [Option<Session>; SESSIONS],
    /// How many times the pool has been opened by this service. Every
    /// sequence number an answer carries goes with it (F3 review, F-18).
    generation: u64,
    nonce: u64,
    /// Which instance of the service this is, in every badge and generation.
    instance: u64,
    last_checkpoint: u64,
    last_retention: u64,
    /// The pool was opened again after a failure and no checkpoint has
    /// succeeded since.
    unproven: bool,
    /// Durable requests applied and not yet answered (group commit).
    parked: Vec<Parked>,
    /// Tickets of parked requests whose session closed: the program answers
    /// them `NO_SESSION` and takes its reply objects back.
    orphans: Vec<u64>,
    /// What the request being run owes a checkpoint.
    owed: Option<Owed>,
}

/// The object a handle names is still there, in the view the request has.
/// A removed object answers `REMOVED` (owner's decision 12t); a handle fixed
/// at a commit that was dropped answers `DROPPED`, never damage (F-15).
fn alive<D: BlockDevice>(fs: &mut Fs<D>, txn: Option<&mut Txn>, handle: &Handle) -> Result<(), Stop> {
    if let Some(sequence) = handle.commit() {
        if fs.commit_info(sequence) == Err(Error::NotFound) {
            return refuse(status::DROPPED);
        }
    }
    match fs.stat(txn, handle) {
        Ok(_) => Ok(()),
        Err(Error::NotFound) => refuse(status::REMOVED),
        Err(error) => Err(error.into()),
    }
}

impl<D: BlockDevice + Clone> Service<D> {
    /// The service over an open pool, with no session.
    pub fn new(fs: Fs<D>, config: Config) -> Self {
        Self {
            fs: Some(fs),
            config,
            sessions: [const { None }; SESSIONS],
            generation: 1,
            nonce: 0,
            instance: 0,
            last_checkpoint: 0,
            last_retention: 0,
            unproven: false,
            parked: Vec::new(),
            orphans: Vec::new(),
            owed: None,
        }
    }

    /// This service as instance `instance` (`docs/design-restart.md` 6.2): no
    /// badge or generation it makes equals one of another instance's. `None`
    /// past [`MAX_INSTANCE`]. Before any session is opened.
    #[must_use]
    pub fn with_instance(mut self, instance: u32) -> Option<Self> {
        if instance > MAX_INSTANCE {
            return None;
        }
        self.instance = u64::from(instance);
        self.generation = self.instance << GENERATION_SHIFT | 1;
        Some(self)
    }

    /// The pool, for tests and for the program's own reports.
    pub fn fs(&mut self) -> Option<&mut Fs<D>> {
        self.fs.as_mut()
    }

    /// The generation answers carry now.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// How many sessions are open.
    pub fn sessions(&self) -> usize {
        self.sessions.iter().flatten().count()
    }

    /// Whether the place `slot` holds a session.
    pub fn is_open(&self, slot: usize) -> bool {
        self.sessions.get(slot).is_some_and(Option::is_some)
    }

    fn flags(&self) -> u64 {
        self.fs.as_ref().map_or(flag::READ_ONLY, |fs| {
            let info = fs.info();
            (if info.experimental { flag::EXPERIMENTAL } else { 0 })
                | (if info.read_only { flag::READ_ONLY } else { 0 })
                | (if info.rolled_back_from.is_some() { flag::ROLLED_BACK } else { 0 })
        })
    }

    /// Opens a session for the holder of a grant. The grant is the badge of
    /// the capability the call came through, which whoever started the
    /// client chose: its low bits are the rights (`nacre_fs::Rights`) the
    /// client has over the root folder. When every place is taken, the
    /// session unused for longest gives up its place if that is longer than
    /// `Config::idle`; otherwise `FULL`.
    ///
    /// The caller must clear the buffer of `slot`, and take back every
    /// capability to it, before the new client gets one.
    pub fn open(&mut self, grant: u64, version: u64, now: u64) -> Result<Opened, u32> {
        if grant == 0 || grant & SESSION_BADGE != 0 {
            return Err(status::DENIED);
        }
        if version != proto::VERSION {
            return Err(status::VERSION);
        }
        if self.fs.is_none() {
            return Err(status::FAILED);
        }
        let slot = match self.sessions.iter().position(Option::is_none) {
            Some(slot) => slot,
            None => {
                let idlest = (0..SESSIONS).min_by_key(|&slot| self.sessions[slot].as_ref().map_or(0, |s| s.used));
                match idlest {
                    Some(slot) if self.sessions[slot].as_ref().is_some_and(|s| now.saturating_sub(s.used) > self.config.idle) => slot,
                    _ => return Err(status::FULL),
                }
            }
        };
        // An evicted session is closed first, so that what waits for a
        // checkpoint in its name becomes an orphan the program answers.
        self.close(slot);
        let Some(fs) = self.fs.as_ref() else {
            return Err(status::FAILED);
        };
        let rights = Rights((grant & u64::from(Rights::ALL.0)) as u16);
        let mut handles = vec![None; HANDLES];
        handles[ROOT_HANDLE as usize - 1] = Some(fs.root().derive(rights));
        // The nonce never wraps into the instance's bits: used up, no more sessions.
        if self.nonce + 1 >= 1 << NONCE_BITS {
            return Err(status::FULL);
        }
        self.nonce += 1;
        let badge = SESSION_BADGE | self.instance << INSTANCE_SHIFT | self.nonce << NONCE_SHIFT | slot as u64;
        self.sessions[slot] = Some(Session {
            maps: demand::Maps::default(),
            badge,
            used: now,
            handles,
            txns: Vec::new(),
            next_txn: 1,
        });
        Ok(Opened {
            slot,
            badge,
            words: [BUFFER as u64, self.flags(), self.generation, HANDLES as u64],
        })
    }

    /// The place of the session whose endpoint has `badge`, if it is open.
    pub fn session_of(&self, badge: u64) -> Option<usize> {
        let slot = (badge & 7) as usize;
        (badge & SESSION_BADGE != 0 && self.sessions[slot].as_ref().is_some_and(|s| s.badge == badge)).then_some(slot)
    }

    /// Closes a session: its handles and open transactions go, and nothing
    /// of an open transaction reaches the volume. Also what the program
    /// calls when an answer found nobody waiting.
    pub fn close(&mut self, slot: usize) {
        if let Some(place) = self.sessions.get_mut(slot) {
            *place = None;
        }
        let orphans = &mut self.orphans;
        self.parked.retain(|p| {
            let keep = p.slot != slot;
            if !keep {
                orphans.push(p.ticket);
            }
            keep
        });
    }

    /// How long the program should wait before it hands this request over:
    /// a request that makes a checkpoint is held until `checkpoint_gap` has
    /// passed since the last one.
    pub fn delay(&self, label: u32, now: u64) -> u64 {
        let checkpoints = label & DURABLE != 0 || label & OP_MASK == op::SYNC;
        if !checkpoints {
            return 0;
        }
        (self.last_checkpoint + self.config.checkpoint_gap).saturating_sub(now).min(self.config.checkpoint_gap)
    }

    /// When `tick` next has something to do.
    pub fn next_deadline(&self, now: u64) -> u64 {
        let mut at = self.last_retention + self.config.retention_every;
        if self.fs.as_ref().is_some_and(|fs| fs.unsaved()) {
            at = at.min(self.last_checkpoint + self.config.checkpoint_every);
        }
        for open in self.sessions.iter().flatten().flat_map(|s| &s.txns) {
            at = at.min(open.born + self.config.txn_age);
        }
        at.max(now + 10_000_000)
    }

    /// The periodic work: old transactions are aborted, changes are made
    /// durable, and a retention pass runs when one is due. [`Self::request`]
    /// calls this before the operation, so a client that keeps calling
    /// cannot postpone it. The program also calls it when `RECEIVE` times
    /// out, which is when nobody is calling.
    pub fn tick(&mut self, clock: &Clock) {
        let now = clock.monotonic;
        for session in self.sessions.iter_mut().flatten() {
            session.txns.retain(|open| now.saturating_sub(open.born) < self.config.txn_age);
        }
        let Some(fs) = self.fs.as_mut() else { return };
        fs.set_time(clock.stamp);
        let before = fs.info().sequence;
        if fs.unsaved() && now.saturating_sub(self.last_checkpoint) >= self.config.checkpoint_every {
            let _ = fs.checkpoint();
        }
        if now.saturating_sub(self.last_retention) >= self.config.retention_every {
            self.last_retention = now;
            // What a pass drops is durable at the next checkpoint.
            let _ = fs.apply_retention(clock.wall, self.config.retention_share);
        }
        self.settle(before, now);
    }

    /// After anything that may have made a checkpoint or failed the pool.
    /// Says whether the pool had failed and was opened again.
    fn settle(&mut self, before: u64, now: u64) -> bool {
        let Some(fs) = self.fs.as_ref() else { return false };
        let info = fs.info();
        if info.sequence != before {
            self.last_checkpoint = now;
            self.unproven = false;
        }
        if info.failed {
            self.recover();
        }
        info.failed
    }

    /// The pool failed (F3 review, F-20). It is opened again in place, once:
    /// the generation goes up, every open transaction is aborted, handles
    /// stay (an object's id does not change), and what was acknowledged and
    /// not durable is lost, which `SYNC` then says. If that open is refused,
    /// or the pool fails again before a checkpoint has succeeded, it is
    /// opened read-only; if that fails too, every request answers `FAILED`
    /// until the service is started again.
    fn recover(&mut self) {
        let Some(fs) = self.fs.take() else { return };
        let read_only = self.unproven;
        let device = fs.into_device();
        let spare = device.clone();
        // The reopen count is the low half of the generation and must not carry
        // into the instance: used up, the service answers `FAILED` from here on.
        if self.generation & u64::from(u32::MAX) == u64::from(u32::MAX) {
            return;
        }
        self.generation += 1;
        for session in self.sessions.iter_mut().flatten() {
            session.txns.clear();
            session.maps.clear();
        }
        self.unproven = true;
        let only_reading = OpenOptions { read_only: true, ..OpenOptions::default() };
        self.fs = if read_only {
            Fs::open(device, only_reading).ok()
        } else {
            Fs::open(device, OpenOptions::default()).or_else(|_| Fs::open(spare, only_reading)).ok()
        };
    }

    /// One request of the session in `slot`. `buffer` is the service's own
    /// copy of the session's buffer: the first `proto::input_len` bytes are
    /// what the request brought, and the answer's bytes are written from
    /// its start. It must be `proto::BUFFER` bytes long.
    pub fn request(&mut self, slot: usize, label: u32, words: [u64; 4], buffer: &mut [u8], clock: &Clock) -> Reply {
        match self.submit(slot, None, label, words, buffer, clock) {
            Submitted::Done(reply) => reply,
            // Only a request with a ticket is parked.
            Submitted::Parked => Reply { status: status::FAILED, words: [0; 4], out: 0 },
        }
    }

    /// As [`Self::request`], for a program that groups commits
    /// (`docs/design-storage-perf.md` 4.13): a request that must be durable
    /// (the `DURABLE` label bit, or `SYNC`) is applied, kept under `ticket`
    /// and not answered until [`Self::flush`] has made the checkpoint. The
    /// program makes it at [`Self::due`], and not before, so that commits
    /// that arrive within one gap share it.
    pub fn request_grouped(&mut self, slot: usize, ticket: u64, label: u32, words: [u64; 4], buffer: &mut [u8], clock: &Clock) -> Submitted {
        self.submit(slot, Some(ticket), label, words, buffer, clock)
    }

    /// When the checkpoint the parked requests wait for may be made, or
    /// `None` if none waits. At or before `now` after an idle period.
    #[must_use]
    pub fn due(&self) -> Option<u64> {
        (!self.parked.is_empty()).then(|| group::due(self.last_checkpoint, self.config.checkpoint_gap))
    }

    /// How many requests wait for a checkpoint.
    #[must_use]
    pub fn parked(&self) -> usize {
        self.parked.len()
    }

    /// The tickets of requests that waited for a checkpoint and whose
    /// session was closed since: nothing will answer them but the program.
    pub fn take_orphans(&mut self) -> Vec<u64> {
        core::mem::take(&mut self.orphans)
    }

    /// Makes the one checkpoint every parked request waits for and answers
    /// them all. Each answer is durable, or none is: if the checkpoint
    /// fails, or the pool was opened again since a request was applied (what
    /// it did is gone), the request is answered `FAILED`, or the error the
    /// checkpoint gave. The program sends the answers, in order, after this
    /// returns, so after the checkpoint's last flush.
    pub fn flush(&mut self, clock: &Clock) -> Vec<Flushed> {
        let parked = core::mem::take(&mut self.parked);
        if parked.is_empty() {
            return Vec::new();
        }
        let outcome = match self.fs.as_mut() {
            None => Err(status::FAILED),
            Some(fs) => {
                fs.set_time(clock.stamp);
                let before = fs.info().sequence;
                let result = fs.checkpoint();
                if self.settle(before, clock.monotonic) {
                    // The pool failed and was opened again: none of it is there.
                    Err(status::FAILED)
                } else {
                    result.map_err(status_of)
                }
            }
        };
        parked.into_iter().map(|p| self.answer(p, outcome)).collect()
    }

    /// What a parked request is told, given the checkpoint's outcome.
    fn answer(&mut self, parked: Parked, outcome: Result<u64, u32>) -> Flushed {
        let mut bytes = [0u8; ID_BYTES];
        let fail = |status| Reply { status, words: [0; 4], out: 0 };
        let reply = match (self.fs.as_mut(), outcome) {
            _ if parked.generation != self.generation => fail(status::FAILED),
            (None, _) => fail(status::FAILED),
            (_, Err(status)) => fail(status),
            (Some(fs), Ok(sequence)) => {
                let mut words = parked.words;
                match parked.owed {
                    Owed::Change => {
                        words[2] = sequence;
                        Reply { status: status::OK, words, out: 0 }
                    }
                    Owed::Sync => {
                        words[2] = fs.head();
                        Reply { status: status::OK, words, out: 0 }
                    }
                    Owed::Commit => {
                        let head = fs.head();
                        words[2] = head;
                        match fs.commit_info(head) {
                            Ok(info) => {
                                bytes.copy_from_slice(&info.id[..ID_BYTES]);
                                Reply { status: status::OK, words, out: ID_BYTES }
                            }
                            Err(error) => fail(status_of(error)),
                        }
                    }
                }
            }
        };
        if reply.status != status::OK && parked.handle != 0 {
            // A create whose checkpoint failed: the handle it was given
            // names nothing. (A pool opened again keeps handles, so it is
            // freed here, not by the reopening.)
            if let Some(session) = self.sessions.get_mut(parked.slot).and_then(Option::as_mut) {
                if let Some(place) = session.handles.get_mut(parked.handle as usize - 1) {
                    *place = None;
                }
            }
        }
        Flushed { ticket: parked.ticket, slot: parked.slot, reply, bytes }
    }

    fn submit(&mut self, slot: usize, ticket: Option<u64>, label: u32, words: [u64; 4], buffer: &mut [u8], clock: &Clock) -> Submitted {
        let fail = |status| Submitted::Done(Reply { status, words: [0; 4], out: 0 });
        if buffer.len() != BUFFER {
            return fail(status::INVALID);
        }
        let Some(input) = proto::input_len(label, words) else {
            return fail(status::TOO_LARGE);
        };
        self.tick(clock);
        if self.sessions.get(slot).is_none_or(Option::is_none) {
            return fail(status::NO_SESSION);
        }
        if label & OP_MASK == op::CLOSE {
            self.close(slot);
            return fail(status::OK);
        }
        let Some(fs) = self.fs.as_mut() else {
            return fail(status::FAILED);
        };
        fs.set_time(clock.stamp);
        let before = fs.info().sequence;
        self.owed = None;
        let result = self.run(slot, label, words, input, buffer, clock, ticket.is_some());
        let owed = self.owed.take();
        // A read does not go through `mutate`, so a device error there has
        // not failed the pool yet. It takes the same path as a failed write.
        if matches!(result, Err(Stop::Fs(Error::Device(_)))) {
            if let Some(fs) = self.fs.as_mut() {
                fs.fail();
            }
        }
        if self.settle(before, clock.monotonic) {
            // Whatever the request was told, the pool has been opened
            // again and the request's change is not in it.
            return fail(status::FAILED);
        }
        match result {
            Ok((words, out)) => {
                let reply = Reply { status: status::OK, words, out };
                let handle = if label & OP_MASK == op::CREATE { words[0] } else { 0 };
                let (Some(owed), Some(ticket)) = (owed, ticket) else {
                    return Submitted::Done(reply);
                };
                // Nothing to write: what was asked for is on the device
                // already, and no checkpoint, and no gap, is needed.
                if self.fs.as_ref().is_some_and(|fs| !fs.unsaved()) {
                    let parked = Parked { ticket, slot, generation: self.generation, owed, words, handle };
                    let sequence = self.fs.as_ref().map_or(0, |fs| fs.info().sequence);
                    let flushed = self.answer(parked, Ok(sequence));
                    buffer[..flushed.reply.out].copy_from_slice(&flushed.bytes[..flushed.reply.out]);
                    return Submitted::Done(flushed.reply);
                }
                self.parked.push(Parked { ticket, slot, generation: self.generation, owed, words, handle });
                Submitted::Parked
            }
            Err(Stop::Status(status)) => fail(status),
            Err(Stop::Fs(error)) => fail(status_of(error)),
        }
    }

    fn run(&mut self, slot: usize, label: u32, words: [u64; 4], input: usize, buffer: &mut [u8], clock: &Clock, grouping: bool) -> Result<([u64; 4], usize), Stop> {
        let generation = self.generation;
        let flags = self.flags();
        let (Some(fs), Some(session)) = (self.fs.as_mut(), self.sessions[slot].as_mut()) else {
            return refuse(status::NO_SESSION);
        };
        session.used = clock.monotonic;
        let [a, b, c, d] = words;
        // Grouped, a durable change is applied as an atomic one and owes
        // the checkpoint ([`group`]).
        let wants = label & DURABLE != 0;
        let durability = if wants && !grouping { Durability::Durable } else { Durability::Atomic };
        // A change: in the transaction `b` names, or in one of its own that
        // is committed before the answer. Answers what the change gave and
        // the words that say where it landed.
        macro_rules! change {
            (|$fs:ident, $txn:ident| $body:expr) => {{
                match session.txn(b)? {
                    None => {
                        let mut own = fs.begin();
                        let ($fs, $txn) = (&mut *fs, &mut own);
                        let out: Result<_, Stop> = $body;
                        let out = out?;
                        let sequence = fs.commit(own, durability)?;
                        if wants && grouping {
                            self.owed = Some(Owed::Change);
                        }
                        (out, sequence)
                    }
                    Some($txn) => {
                        let $fs = &mut *fs;
                        let out: Result<_, Stop> = $body;
                        let (items, bytes) = $txn.size();
                        match out {
                            Ok(_) if items > TXN_ITEMS || bytes > TXN_BYTES => {
                                session.take(b)?;
                                return refuse(status::FULL);
                            }
                            Ok(out) => (out, 0),
                            Err(Stop::Fs(error)) if !harmless(error) => {
                                session.take(b)?;
                                return Err(Stop::Fs(error));
                            }
                            Err(stop) => return Err(stop),
                        }
                    }
                }
            }};
        }
        let done = |first: u64, sequence: u64| Ok(([first, 0, sequence, generation], 0));
        match label & OP_MASK {
            op::MAP..=op::UNMAP => {
                let (result, output) = session.demand(fs, label, words, buffer)?;
                Ok(([result[0], result[1], result[2], generation], output))
            }
            op::INFO => Ok(([generation, fs.head(), fs.info().free_blocks, flags], 0)),
            op::LOOKUP => {
                if input > PATH_MAX {
                    return refuse(status::TOO_LARGE);
                }
                let path = text(&buffer[..input])?;
                let dir = session.handle(a)?;
                let mut view = session.txn(b)?;
                alive(fs, view.as_deref_mut(), &dir)?;
                let found = fs.lookup(view, &dir, path)?;
                Ok(([session.keep(found)?, kind_word(found.kind()), 0, 0], 0))
            }
            op::CREATE => {
                let name = String::from(text(&buffer[..input])?);
                let dir = session.handle(a)?;
                let (what, marks, shift) = (d & 0xff, (d >> 8) & 0xff, (d >> 16) & 0xff);
                if d >> 24 != 0 || marks & !(mark::NO_HISTORY | mark::NEVER_PURGE) != 0 || (what == kind::DIR && (marks != 0 || shift != 0)) {
                    return refuse(status::INVALID);
                }
                if session.handles.iter().all(Option::is_some) {
                    return refuse(status::FULL);
                }
                let (made, sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &dir)?;
                    match what {
                        kind::FILE => Ok(fs.create_file_flagged(txn, &dir, &name, if shift == 0 { 17 } else { shift as u8 }, FileFlags(marks as u8))?),
                        kind::DIR => Ok(fs.create_dir(txn, &dir, &name)?),
                        _ => refuse(status::INVALID),
                    }
                });
                done(session.keep(made)?, sequence)
            }
            op::REMOVE => {
                let name = String::from(text(&buffer[..input])?);
                let dir = session.handle(a)?;
                let ((), sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &dir)?;
                    Ok(fs.remove(txn, &dir, &name)?)
                });
                done(0, sequence)
            }
            op::RENAME => {
                let first = (d & 0xffff_ffff) as usize;
                let name = String::from(text(&buffer[..first])?);
                let new_name = String::from(text(&buffer[first..input])?);
                let (from, to) = (session.handle(a)?, session.handle(c)?);
                let ((), sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &from)?;
                    alive(fs, Some(&mut *txn), &to)?;
                    Ok(fs.rename(txn, &from, &name, &to, &new_name)?)
                });
                done(0, sequence)
            }
            op::LIST => {
                let after = if input == 0 { None } else { Some(String::from(text(&buffer[..input])?)) };
                let dir = session.handle(a)?;
                let mut view = session.txn(b)?;
                alive(fs, view.as_deref_mut(), &dir)?;
                const BATCH: usize = 512;
                let entries = fs.list(view, &dir, after.as_deref(), BATCH)?;
                let (mut count, mut out) = (0u64, 0usize);
                let mut more = entries.len() == BATCH;
                for entry in &entries {
                    let name = entry.name.as_bytes();
                    if out + 2 + name.len() > BUFFER {
                        more = true;
                        break;
                    }
                    buffer[out] = kind_word(entry.kind) as u8;
                    buffer[out + 1] = name.len() as u8;
                    buffer[out + 2..out + 2 + name.len()].copy_from_slice(name);
                    out += 2 + name.len();
                    count += 1;
                }
                Ok(([count, out as u64, u64::from(more), 0], out))
            }
            op::STAT => {
                let handle = session.handle(a)?;
                let mut view = session.txn(b)?;
                alive(fs, view.as_deref_mut(), &handle)?;
                let stat = fs.stat(view, &handle)?;
                let what = kind_word(stat.kind) | u64::from(stat.flags.0) << 8 | u64::from(stat.links) << 32;
                Ok(([stat.size, what, stat.changed, stat.created], 0))
            }
            op::UNMAP_VERSION if label == op::UNMAP_VERSION && words == [0; 4] => {
                Ok(([0; 4], 0))
            }
            op::READ | op::MAP_VERSION => {
                let file = session.handle(a)?;
                let mapping = label & OP_MASK == op::MAP_VERSION;
                if mapping {
                    if !file.rights().has(Rights::MAP) {
                        return refuse(status::DENIED);
                    }
                    if label != op::MAP_VERSION || file.commit().is_none() || b != 0 || d == 0 || c.checked_add(d).is_none() {
                        return refuse(status::INVALID);
                    }
                    if d > BUFFER as u64 {
                        return refuse(status::TOO_LARGE);
                    }
                }
                let mut view = session.txn(b)?;
                alive(fs, view.as_deref_mut(), &file)?;
                let length = usize::try_from(d).unwrap_or(BUFFER).min(BUFFER);
                let bytes = if mapping {
                    fs.map_version(&file, c, length)?
                } else {
                    fs.read(view, &file, c, length)?
                };
                buffer[..bytes.len()].copy_from_slice(&bytes);
                Ok(([bytes.len() as u64, 0, 0, 0], bytes.len()))
            }
            op::WRITE | op::APPEND => {
                let data = buffer[..input].to_vec();
                let file = session.handle(a)?;
                let appending = label & OP_MASK == op::APPEND;
                let (offset, sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &file)?;
                    if appending {
                        Ok(fs.append(txn, &file, &data)?)
                    } else {
                        fs.write(txn, &file, c, &data)?;
                        Ok(c)
                    }
                });
                done(offset, sequence)
            }
            op::TRUNCATE => {
                let file = session.handle(a)?;
                let ((), sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &file)?;
                    Ok(fs.truncate(txn, &file, c)?)
                });
                done(0, sequence)
            }
            op::SET_NEVER_PURGE => {
                let file = session.handle(a)?;
                if c > 1 {
                    return refuse(status::INVALID);
                }
                let ((), sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &file)?;
                    Ok(fs.set_never_purge(txn, &file, c == 1)?)
                });
                done(0, sequence)
            }
            op::BEGIN => {
                if session.txns.len() >= TXNS {
                    return refuse(status::FULL);
                }
                let id = session.next_txn;
                session.next_txn += 1;
                session.txns.push(Open { id, txn: fs.begin(), born: clock.monotonic });
                Ok(([id, 0, 0, generation], 0))
            }
            op::COMMIT => {
                if a == 0 {
                    return refuse(status::INVALID);
                }
                let txn = session.take(a)?;
                let sequence = fs.commit(txn, durability)?;
                if wants && grouping {
                    // Answered with the head and its id once the checkpoint is made.
                    self.owed = Some(Owed::Commit);
                    return Ok(([0, 0, sequence, generation], ID_BYTES));
                }
                if durability == Durability::Atomic {
                    return done(0, sequence);
                }
                // Durable: the commit that holds it is the head, and its id
                // names it for good (F-18).
                let head = fs.head();
                let id = fs.commit_info(head)?.id;
                buffer[..ID_BYTES].copy_from_slice(&id[..ID_BYTES]);
                Ok(([0, 0, head, generation], ID_BYTES))
            }
            op::ABORT => {
                if a == 0 {
                    return refuse(status::INVALID);
                }
                let txn = session.take(a)?;
                fs.abort(txn);
                Ok(([0; 4], 0))
            }
            op::RELEASE => {
                session.handle(a)?;
                if a == ROOT_HANDLE {
                    return refuse(status::INVALID);
                }
                session.handles[a as usize - 1] = None;
                Ok(([0; 4], 0))
            }
            op::OPEN_AT => {
                // Not asked whether the object is still there: a file that
                // was removed keeps its history, and this is how its holder
                // reads it (12t).
                let handle = session.handle(a)?;
                let then = fs.open_at(&handle, b)?;
                Ok(([session.keep(then)?, kind_word(then.kind()), 0, 0], 0))
            }
            op::VERSIONS => {
                let handle = session.handle(a)?;
                let mut versions = fs.versions(&handle)?;
                if versions.is_empty() && handle.commit().is_none() {
                    // Removed from the head: its history starts at the
                    // newest commit that still has it.
                    let kept: Vec<u64> = fs.commits()?.iter().map(|commit| commit.sequence).collect();
                    for sequence in kept.into_iter().rev() {
                        match fs.open_at(&handle, sequence) {
                            Ok(then) => {
                                versions = fs.versions(&then)?;
                                break;
                            }
                            Err(Error::NotFound) => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                let mut out = 0;
                for version in versions.iter().take(BUFFER / VERSION_BYTES) {
                    for word in [version.changed, version.commit.unwrap_or(0), version.size] {
                        buffer[out..out + 8].copy_from_slice(&word.to_le_bytes());
                        out += 8;
                    }
                }
                Ok(([(out / VERSION_BYTES) as u64, 0, 0, generation], out))
            }
            op::AT_TIME => {
                let handle = session.handle(a)?;
                if !handle.rights().has(Rights::HISTORY) {
                    return refuse(status::DENIED);
                }
                Ok(([fs.commit_at_time(b as i64)?.unwrap_or(0), 0, 0, generation], 0))
            }
            op::COMMITS | op::RETAIN => {
                // Acts on the whole volume: only a grant on the root folder
                // with ADMIN may (F-12).
                let handle = session.handle(a)?;
                if handle.id() != fs.root().id() || handle.commit().is_some() || !handle.rights().has(Rights::ADMIN) {
                    return refuse(status::DENIED);
                }
                if label & OP_MASK == op::RETAIN {
                    let Ok(share @ 1..=100) = u8::try_from(b) else {
                        return refuse(status::INVALID);
                    };
                    let pass = fs.apply_retention(clock.wall, share)?;
                    return Ok(([pass.dropped.len() as u64, pass.left as u64, u64::from(pass.clock_refused), generation], 0));
                }
                let commits = fs.commits()?;
                let skip = commits.len().saturating_sub(BUFFER / COMMIT_BYTES);
                let mut out = 0;
                for commit in &commits[skip..] {
                    buffer[out..out + 8].copy_from_slice(&commit.sequence.to_le_bytes());
                    buffer[out + 8..out + 16].copy_from_slice(&commit.stamp.wall.unwrap_or(i64::MIN).to_le_bytes());
                    buffer[out + 16..out + COMMIT_BYTES].copy_from_slice(&commit.id[..ID_BYTES]);
                    out += COMMIT_BYTES;
                }
                Ok(([(out / COMMIT_BYTES) as u64, 0, 0, generation], out))
            }
            op::SYNC => {
                // A sequence number names a commit only within one opening
                // of the pool (F-18). (0, 0) is "everything so far". Any
                // other commit is `LOST` unless the pool still has it, or
                // it is the unsaved commit this checkpoint will write.
                if a != 0 && a != generation {
                    return refuse(status::LOST);
                }
                let pending = fs.unsaved() && b == fs.info().sequence.saturating_add(1);
                if b != 0 && !pending {
                    match fs.commit_info(b) {
                        Ok(_) => {}
                        Err(Error::NotFound) => return refuse(status::LOST),
                        Err(error) => return Err(error.into()),
                    }
                }
                if grouping && fs.unsaved() {
                    self.owed = Some(Owed::Sync);
                    return Ok(([0, 0, 0, generation], 0));
                }
                fs.checkpoint()?;
                Ok(([0, 0, fs.head(), generation], 0))
            }
            _ => refuse(status::UNSUPPORTED),
        }
    }
}
