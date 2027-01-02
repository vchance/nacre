//! The file service's client side (`docs/filesystem-service.md`, stage F3).
//!
//! A program is started with a capability to the service's endpoint that
//! carries its grant. [`Session::open`] calls it and is answered with two
//! capabilities: an endpoint for the session's requests, and the session's
//! buffer, which the service pays for and this program maps. A request is
//! one `CALL`: names and data go and come in the buffer.
//!
//! The buffer is the service's memory. If the service ends, or takes the
//! session back, the mapping goes from under this program, so the buffer is
//! only ever touched through `user::guarded`, which this module arms the
//! first time a session is opened: a program that uses it leaves `recover`
//! alone. A copy that fails closes the session ([`Error::Gone`]), by the
//! rule of `guarded`: the capability is deleted and nothing is waited for.

use crate::mapping::{Addr, Spot};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

/// How long one call of a session waits for its answer, in nanoseconds; 0
/// for as long as the session's deadline allows.
static PATIENCE: AtomicU64 = AtomicU64::new(0);
/// How long an `OPEN` waits while the last call that was given up on has had
/// no successor answered.
static PROBE: AtomicU64 = AtomicU64::new(0);
/// A call was given up on, and none has been answered since.
static UNANSWERED: AtomicBool = AtomicBool::new(false);
/// A call was given up on in the command under way: no more is asked in it.
static GIVEN_UP: AtomicBool = AtomicBool::new(false);

/// From now on a call of a session of this program is given up `patience`
/// after it was made, and the session with it ([`Session::silent`]): the
/// service closes a session whose caller has stopped waiting, and aborts what
/// it had open (docs/filesystem-service.md). **A change whose call was given
/// up may still have been made.**
///
/// After that, until [`new_command`], every call fails at once with
/// `TimedOut` and is not sent; and until the service answers again an `OPEN`,
/// which changes nothing, waits only `probe`.
pub fn set_patience(patience: u64, probe: u64) {
    PROBE.store(probe, Relaxed);
    PATIENCE.store(patience, Relaxed);
}

/// A new command of the person's begins: it may ask the service again.
pub fn new_command() {
    GIVEN_UP.store(false, Relaxed);
}

/// The deadline of a call made now by one whose own is `deadline`.
fn until(deadline: u64) -> u64 {
    match PATIENCE.load(Relaxed) {
        0 => deadline,
        patience => deadline.min(clock().saturating_add(patience)),
    }
}

/// Whether nothing more is asked of the service in this command.
fn given_up() -> bool {
    PATIENCE.load(Relaxed) != 0 && GIVEN_UP.load(Relaxed)
}

/// Notes what a call that was to end by `until`, for one whose own deadline
/// is `deadline`, came to: whether it was given up on by [`set_patience`].
fn heard<T>(answer: &Result<T, crate::Error>, until: u64, deadline: u64) -> bool {
    match answer {
        Err(crate::Error::TimedOut) if until < deadline => {
            GIVEN_UP.store(true, Relaxed);
            UNANSWERED.store(true, Relaxed);
            true
        }
        Ok(_) => {
            UNANSWERED.store(false, Relaxed);
            false
        }
        Err(_) => false,
    }
}

pub use nacre_files::proto;
use proto::{BUFFER, DURABLE, op, status};

use crate::rights::SEND;
use crate::{BUDGET, call, clock, create_endpoint, create_notification, delete, derive, guarded, map, Message, NEVER, wait_until};
use nacre_files::service::group::CHECKPOINT_GAP_NS;

/// Where the root task puts things in the table of the file service and of
/// its test (`user/src/bin/root.rs`, `user/src/bin/files.rs`).
pub mod wiring {
    use crate::mapping::Spot;

    /// The service's endpoint: all of it for the service, and for a client
    /// the right to send and to give, badged with the client's grant.
    pub const SERVICE: u64 = 0;
    /// The service's: the wall clock, to read.
    pub const CLOCK: u64 = 1;
    /// The client that is to be ended: where it says it is ready.
    pub const REPORT: u64 = 1;
    /// In the test client only, a PAGE-only capability for a single file page.
    pub const REGION: u64 = 1;
    pub const REGION_AT: Spot = crate::spot!(0xa400_0000, 4096);
    /// What it says.
    pub const READY: u32 = 0x4649_4c45;
    /// The program's argument: which of the four it is.
    pub const ROLE_SERVICE: usize = 0;
    pub const ROLE_TEST: usize = 1;
    pub const ROLE_VICTIM: usize = 2;
    /// Fills every session, then returns, so the domain ends between requests.
    pub const ROLE_BETWEEN: usize = 3;
    /// Formats nothing: a client of the service that is on the data partition,
    /// which counts this boot in `/boots`.
    pub const ROLE_NOTE: usize = 4;
    /// The service, on the data partition instead of a pool in memory.
    pub const ROLE_DISK_SERVICE: usize = 5;
    /// Reads `/boots` and does not write. The pool must already be there.
    pub const ROLE_REREAD: usize = 6;
    /// The service again, after the storage manager has ended: slot 2 is the
    /// driver and slot 3 is the data partition's range.
    pub const ROLE_DISK_RANGE: usize = 7;
    /// The storage bench's client (`docs/storage-bench.md`): writes and reads
    /// files of several request sizes, times durable commits, and leaves a
    /// marker.
    pub const ROLE_BENCH: usize = 8;
    /// Finds the bench's marker on the pool opened a second time.
    pub const ROLE_BENCH_REOPEN: usize = 9;
    /// A client that makes durable commits among kills of the service and
    /// reopens its session each time (`restart-test`). Its argument carries,
    /// above the role: the kills (8 bits), then the seed (32 bits).
    pub const ROLE_RESTART: usize = 10;
    /// A client that keeps a session capability across one restart and calls
    /// through it (`restart-test=stale`); argument as `ROLE_RESTART`'s.
    pub const ROLE_STALE: usize = 11;
    /// A client that reads `/churn` again and again on one session while the
    /// storage driver is ended and the service is put on a new one
    /// (`docs/restart-w2.md`): it must never lose its session, and what it
    /// reads is whole and never goes back.
    pub const ROLE_READER: usize = 12;
    /// Stores all it may through a grant with a cap of `GREEDY_MIB`, and looks
    /// from another client's side what that did.
    pub const ROLE_GREEDY: usize = 13;
    /// The service on a stick's Pearl partition, read only: slot 2 is the stick's driver, slot 3 the
    /// partition's range (read only, made by the root task), slot [`ALIVE`] a notification it signals
    /// between requests and while it opens the pool, so that the root task sees that it is not stuck.
    pub const ROLE_DISK_STICK: usize = 14;
    /// In [`ROLE_DISK_STICK`]: the sign of life, bit 2 of the notification (`usbreader`).
    pub const ALIVE: u64 = 7;
    pub const ALIVE_BIT: u64 = 2;
    /// In that program: a grant without a cap.
    pub const OTHER: u64 = 2;
    /// Its cap.
    pub const GREEDY_MIB: u32 = 1;
    /// In the two clients above: a notification the root task waits on. A
    /// signal asks it to end the service, which it then restarts.
    pub const KILL: u64 = 2;
    /// In the service on a partition, when the root task supervises it: a
    /// notification it signals once it serves.
    pub const SERVING: u64 = 4;
    /// Test build only (`usb-crash-test`), in the service on a partition: a
    /// notification the root task waits on. A signal asks it to end the
    /// storage driver.
    pub const END_DRIVER: u64 = 5;
    /// In the service on a partition: a page to read that begins with the 16 random bytes that identify this boot, the
    /// same for every start of the service in it. The service reads it and deletes the capability.
    pub const BOOT_ID: u64 = 6;
    /// The most partitions of one volume (`nacre_fs::format::PARTS_MOST`).
    pub const PARTS_MOST: usize = 4;
    /// In the service on a partition whose volume has others: for the second, third
    /// and fourth what slots 2 and 3 are for the first, two slots each from here
    /// on. Nothing is in those of a volume with fewer (`docs/design-strands.md` 7).
    pub const MORE_PARTS: u64 = 8;
    /// The capability for the driver, and the range or the storage manager's
    /// endpoint, of partition `part` of the volume, 1 or more.
    pub const fn part_slots(part: usize) -> (u64, u64) {
        assert!(part >= 1 && part < PARTS_MOST);
        let first = MORE_PARTS + 2 * (part as u64 - 1);
        (first, first + 1)
    }
    /// The argument bits of a file service on a partition: how many others its
    /// volume has.
    pub const OTHERS_SHIFT: u32 = 51;
    pub const fn others(argument: usize) -> usize {
        argument >> OTHERS_SHIFT & (PARTS_MOST - 1)
    }
    /// In a restart client's argument: the storage driver is ended and the
    /// file service is to keep its session across each end (`docs/restart-w2.md`).
    pub const KEEP_SESSION: u64 = 1 << 48;
    /// The argument bit of a file service instance: it does not group durable
    /// commits, each is made durable by its own checkpoint inside its request
    /// (`files-group=off`). A line that wants the end of the driver to land
    /// under a plain request, W2's in-flight path, needs it: grouped, every
    /// such end lands under the group's checkpoint.
    pub const UNGROUPED: u64 = 1 << 50;
    /// The argument bit of a file service that is started on a whole-disk session on purpose (`unsupervised_files`, in the
    /// kernels of `block` with no shell only: the bench's second start and the second reader). It is the one service that does not
    /// look for the partition's bound (`check_bound`): the driver does not bind the session of the badge it holds.
    pub const WHOLE_DISK: u64 = 1 << 49;
    /// The argument bit of `ROLE_NOTE` in a restart or rewire line (the stick
    /// has options): the second client commits 20 times, not
    /// the full run, so that the four boots of a line cost less.
    pub const NOTE_SHORT: u64 = 1 << 40;
    /// The argument of a restart client: role, kills and seed.
    pub const fn client_argument(role: usize, kills: u32, seed: u64) -> u64 {
        role as u64 | (kills as u64 & 0xff) << 8 | (seed & 0xffff_ffff) << 16
    }
    /// The argument carries the role in its low byte and, above it, the
    /// instance number of the service (`docs/design-restart.md` 6.2).
    pub const ROLE_BITS: u32 = 8;
    /// The argument for `role` as instance `instance`.
    pub const fn argument(role: usize, instance: u32) -> u64 {
        role as u64 | (instance as u64) << ROLE_BITS
    }
}

/// How often a request is made again that was answered `LATER`.
const LATER_TRIES: u32 = 50;

/// Waits until `then`, on the processor if there is nothing to wait on.
fn pause(then: u64) {
    if let Ok(never) = create_notification(BUDGET) {
        let _ = wait_until(never, u64::MAX, then);
        let _ = delete(never);
    }
    while clock() < then {
        core::hint::spin_loop();
    }
}

/// Where sessions' buffers are mapped: one megabyte of addresses each.
const AT: Spot = crate::spot!(0xc000_0000, 256 << 20);
const SPAN: usize = 1 << 20;
/// The places at `AT` that are taken: a bit each.
static PLACES: AtomicU32 = AtomicU32::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
/// The slot of this program's token, plus one; 0 before there is one.
static TOKEN: AtomicU32 = AtomicU32::new(0);

/// The token: an endpoint of this program's that nobody receives on. Each
/// session gives the service the right to send to it, and nothing is ever
/// sent that arrives. When this program ends, however it ends, the kernel
/// closes the endpoint, and the service's next try answers `GONE`: that is
/// how it learns that a client it was not serving at the time has gone.
fn token() -> Result<u64, crate::Error> {
    match TOKEN.load(Relaxed) {
        0 => {
            let made = create_endpoint(BUDGET)?;
            match TOKEN.compare_exchange(0, made as u32 + 1, Relaxed, Relaxed) {
                Ok(_) => Ok(made),
                Err(other) => {
                    // Another thread made one first.
                    let _ = delete(made);
                    Ok(u64::from(other) - 1)
                }
            }
        }
        slot => Ok(u64::from(slot) - 1),
    }
}

/// Why a request did not do what was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The service's answer: one of `proto::status`.
    Status(u32),
    /// The call itself failed: `TimedOut` at a deadline, `Gone` when the
    /// service has ended.
    Call(crate::Error),
    /// The session's buffer is no longer there: the service ended or took
    /// the session back. The session is closed.
    Gone,
    /// More bytes than a request carries.
    TooLarge,
    /// The instance of the service that held this session is gone: it ended
    /// or was ended, and a supervisor may have started another
    /// (`docs/design-restart.md` 6.3). What this request did is **unknown**:
    /// it may have landed, wholly or not. The session is closed, nothing was
    /// retried, and nothing will be: a program that must know reads what it
    /// wrote (or asks `sync_to` for the commit it was told of) after
    /// [`Session::reopen`].
    Restarted,
}

impl Error {
    /// Whether the session is lost to the end of the service's instance: the
    /// request's outcome is unknown, and [`Session::reopen`] is the way on.
    /// (`Gone` says the same for a buffer that went; `Status(NO_SESSION)` for
    /// a request a new instance received on an old session.)
    pub fn session_lost(&self) -> bool {
        matches!(
            self,
            Error::Restarted | Error::Gone | Error::Status(status::NO_SESSION) | Error::Call(crate::Error::Gone | crate::Error::NoCapability)
        )
    }
}

/// What `stat` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// Bytes in a file.
    pub size: u64,
    /// `proto::kind`.
    pub kind: u64,
    /// `proto::mark` bits.
    pub marks: u64,
    /// Names that hold a file.
    pub links: u64,
    /// The commit that last changed it.
    pub changed: u64,
}

/// Who wrote the newest root of a pool, as `WRITER` answers ([`Session::writer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolWriter {
    /// The pool's identifier.
    pub pool: [u8; 16],
    /// The writer's boot identifier: zero where none was given.
    pub boot: [u8; 16],
    /// The sequence number of that root.
    pub sequence: u64,
    /// `proto::writer` flags.
    pub flags: u64,
    /// When that root was written, if the machine knew.
    pub wall: Option<i64>,
}

impl PoolWriter {
    /// The newest root was written by this start of the machine.
    pub fn this_start(&self) -> bool {
        self.flags & proto::writer::THIS_START != 0
    }
}

/// Where a change landed: the commit it is in, or will be in, and the
/// generation that number belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Landed {
    pub commit: u64,
    pub generation: u64,
}

/// An open session.
pub struct Session {
    endpoint: u64,
    memory: u64,
    place: usize,
    open: bool,
    /// The flags the service gave at `OPEN` (`proto::flag`).
    pub flags: u64,
    /// The service's generation at `OPEN`.
    pub generation: u64,
    /// The deadline of every call this session makes: `NEVER` unless set.
    pub deadline: u64,
    /// Set by [`Session::reopen`] when the service's generation is not the
    /// one the previous session had: the service was restarted (or its pool
    /// reopened) in between, and every commit number from before names
    /// nothing now.
    pub restarted: bool,
    /// Set when an answer of this *kept* session carries a generation of the
    /// same instance of the service that is not the one this session knew: the
    /// service's pool was opened again under it (a failure, or its storage
    /// driver was replaced, `docs/restart-w2.md`). The session, its handles and
    /// its grants are intact; open transactions and maps are gone, and a commit
    /// number of an earlier generation is `LOST` to `SYNC`. `generation` then
    /// holds the new one. Cleared by the program that has looked.
    pub reopened: bool,
    /// A call was not answered within [`set_patience`]'s time: the session
    /// is gone, and whether that call's change was made is not known.
    pub silent: bool,
    /// Opened by [`Session::open_apart`].
    apart: bool,
}

/// The generation an answer to `label` carries, if it carries one: word 0 of
/// `INFO`, word 3 of `BEGIN`, `COMMIT` and `SYNC`.
const fn generation_of(label: u32, words: [u64; 4]) -> Option<u64> {
    match label & proto::OP_MASK {
        op::INFO => Some(words[0]),
        op::BEGIN | op::COMMIT | op::SYNC | op::VOLUME | op::PARTS | op::UNREAD => Some(words[3]),
        _ => None,
    }
}

fn take_place() -> Option<usize> {
    let mut taken = PLACES.load(Relaxed);
    loop {
        let place = (!taken).trailing_zeros() as usize;
        if place >= 32 {
            return None;
        }
        match PLACES.compare_exchange(taken, taken | 1 << place, Relaxed, Relaxed) {
            Ok(_) => return Some(place),
            Err(now) => taken = now,
        }
    }
}

/// A read-only eager snapshot. The exclusive borrow keeps UNMAP_VERSION
/// paired with this snapshot. Drop attempts release using the session deadline.
#[must_use]
pub struct VersionMapping<'a> {
    session: &'a mut Session,
    slot: Option<u64>,
    len: usize,
}

impl VersionMapping<'_> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The service can revoke the pages at any time. Use guarded access.
    pub fn address(&self) -> usize {
        self.mapped_at().get()
    }

    /// The same, to map at again once it is released.
    pub fn mapped_at(&self) -> Addr {
        AT.part(self.session.place * SPAN + BUFFER, self.len)
    }

    /// Copy the valid prefix that fits in the destination.
    pub fn read(&mut self, into: &mut [u8]) -> Result<usize, Error> {
        let slot = self.slot.ok_or(Error::Gone)?;
        let count = self.len.min(into.len());
        let at = self.address();
        // SAFETY: the validated prefix is mapped read-only or revoked.
        if let Err(lost) = unsafe { guarded::copy_in(at as *const u8, &mut into[..count]) } {
            assert!(lost.within(at, count));
            // Lost requires immediate local teardown without another call.
            self.slot = None;
            let _ = delete(slot);
            self.session.drop_side();
            return Err(Error::Gone);
        }
        Ok(count)
    }

    /// Report the service result and return the local slot even on failure.
    pub fn release(mut self) -> Result<(), Error> {
        self.finish(false)
    }

    /// Close the session with the snapshot outstanding. CLOSE revokes it.
    pub fn close(mut self) -> Result<(), Error> {
        self.finish(true)
    }

    fn finish(&mut self, close: bool) -> Result<(), Error> {
        let Some(slot) = self.slot.take() else { return Ok(()) };
        let result = if close { self.session.close_inner() } else { self.session.unmap_version() };
        // Revocation empties the kernel slot but delete also returns it
        // to the local allocator.
        let cleanup = match delete(slot) {
            Ok(()) | Err(crate::Error::Gone | crate::Error::NoCapability) => Ok(()),
            Err(error) => Err(Error::Call(error)),
        };
        result.and(cleanup)
    }
}

impl Drop for VersionMapping<'_> {
    fn drop(&mut self) {
        let _ = self.finish(false);
    }
}

/// What [`finish`] came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    /// What the pool holds is durable.
    Durable,
    /// The pool takes no writes, so there is nothing to make durable. At the generation
    /// at which nothing was lost it never took one.
    TakesNoWrites,
}

/// Has the service behind `grant` make everything it still holds durable,
/// through a session of its own that needs none of its memory mapped. Gives up
/// at `until`; asking again is then safe.
///
/// `generation`: the only one at which nothing was lost
/// (`nacre_files::attach::first_generation`). At any other the pool was opened again
/// and the answer is `LOST`, with nothing done: also if what failed was the
/// checkpoint that an earlier try waited for. 0 is the pool as it is now.
///
/// The token is one of this call's own: a caller that has few places keeps none, and
/// with it goes the session of a call that was given up on.
pub fn finish(grant: u64, generation: u64, until: u64) -> Result<Finished, Error> {
    let token = create_endpoint(BUDGET).map_err(Error::Call)?;
    let done = finish_with(grant, token, generation, until);
    let _ = delete(token);
    done
}

fn finish_with(grant: u64, token: u64, generation: u64, until: u64) -> Result<Finished, Error> {
    let alive = derive(token, SEND, 0).map_err(Error::Call)?;
    let asked = Message::new(op::OPEN, [proto::VERSION, 0, 0, 0]).with_capabilities(&[alive as u16], true);
    let answer = call(grant, &asked, 2, until).map_err(|error| {
        // It may not have been sent, and is then still here.
        let _ = delete(alive);
        Error::Call(error)
    })?;
    if answer.label != status::OK {
        return Err(Error::Status(answer.label));
    }
    let [endpoint, memory, ..] = answer.slots.map(u64::from);
    let done = call(endpoint, &Message::new(op::SYNC, [generation, 0, 0, 0]), 0, until);
    if done.is_ok() {
        let _ = call(endpoint, &Message::new(op::CLOSE, [0; 4]), 0, until);
    }
    let _ = delete(memory);
    let _ = delete(endpoint);
    match done.map_err(Error::Call)?.label {
        status::OK => Ok(Finished::Durable),
        status::READ_ONLY => Ok(Finished::TakesNoWrites),
        other => Err(Error::Status(other)),
    }
}

impl Session {
    /// Map a snapshot in the unused part of this session's address span.
    pub fn version_mapping(&mut self, file: u64, offset: u64, length: usize) -> Result<VersionMapping<'_>, Error> {
        let (slot, len) = self.map_version(file, offset, length)?;
        let mapping = VersionMapping { session: self, slot: Some(slot), len };
        if len == 0 || len > length.min(BUFFER) {
            return Err(Error::Status(status::INVALID));
        }
        map(slot, mapping.mapped_at()).map_err(Error::Call)?;
        Ok(mapping)
    }

    /// Low-level interface. The caller must delete the returned slot even
    /// after revocation. Prefer [`Session::version_mapping`].
    ///
    /// Obtain a read-only snapshot of up to BUFFER bytes from an OPEN_AT
    /// handle. Returns the memory slot and valid length. Map at a free page
    /// boundary. UNMAP_VERSION or session close revokes all copies.
    pub fn map_version(&mut self, file: u64, offset: u64, length: usize) -> Result<(u64, usize), Error> {
        if !self.open {
            return Err(self.shut());
        }
        let request = Message::new(op::MAP_VERSION, [file, 0, offset, length as u64]);
        let answer = self.ask(&request, 1).map_err(Error::Call)?;
        if answer.label != status::OK {
            return Err(Error::Status(answer.label));
        }
        if answer.slots[0] == crate::NO_SLOT {
            return Err(Error::Status(status::INVALID));
        }
        Ok((u64::from(answer.slots[0]), answer.words[0] as usize))
    }

    /// Release the one outstanding eager mapping.
    pub fn unmap_version(&mut self) -> Result<(), Error> {
        self.request(op::UNMAP_VERSION, [0; 4], &[]).map(drop)
    }

    /// Opens a session through the capability in `grant`.
    pub fn open(grant: u64) -> Result<Session, Error> {
        Self::open_by(grant, NEVER)
    }

    /// As [`Self::open`], giving up at `deadline`, which is then that of every
    /// call of the session: for one that must not wait for a service that
    /// does not answer.
    pub fn open_by(grant: u64, deadline: u64) -> Result<Session, Error> {
        Self::open_as(grant, deadline, false)
    }

    /// As [`Self::open_by`], for a thread beside the one that the person's
    /// commands run in: what was given up on in a command ([`set_patience`])
    /// does not hold for it, only `deadline` does, and nothing that it gives
    /// up on holds for a command. An answer it gets does tell the next command
    /// that the service answers again.
    pub fn open_apart(grant: u64, deadline: u64) -> Result<Session, Error> {
        Self::open_as(grant, deadline, true)
    }

    fn open_as(grant: u64, deadline: u64, apart: bool) -> Result<Session, Error> {
        if !ARMED.swap(true, Relaxed) {
            guarded::arm().map_err(Error::Call)?;
        }
        if !apart && given_up() {
            return Err(Error::Call(crate::Error::TimedOut));
        }
        let alive = token().and_then(|token| derive(token, SEND, 0)).map_err(Error::Call)?;
        let asked = Message::new(op::OPEN, [proto::VERSION, 0, 0, 0]).with_capabilities(&[alive as u16], true);
        let by = match PROBE.load(Relaxed) {
            _ if apart => deadline,
            probe if probe != 0 && UNANSWERED.load(Relaxed) => deadline.min(clock().saturating_add(probe)),
            _ => until(deadline),
        };
        let answered = call(grant, &asked, 2, by);
        heard(&answered, by, deadline);
        let answer = match answered {
            Ok(answer) => answer,
            Err(error) => {
                // It was not sent, and is still here.
                let _ = delete(alive);
                return Err(Error::Call(error));
            }
        };
        let [endpoint, memory, ..] = answer.slots.map(u64::from);
        if answer.label != status::OK {
            return Err(Error::Status(answer.label));
        }
        let give_back = |error| {
            let _ = delete(endpoint);
            let _ = delete(memory);
            error
        };
        let place = take_place().ok_or_else(|| give_back(Error::Status(status::FULL)))?;
        if let Err(error) = map(memory as u64, AT.part(place * SPAN, BUFFER)) {
            PLACES.fetch_and(!(1 << place), Relaxed);
            return Err(give_back(Error::Call(error)));
        }
        Ok(Session {
            endpoint,
            memory,
            place,
            open: true,
            flags: answer.words[1],
            generation: answer.words[2],
            deadline,
            restarted: false,
            reopened: false,
            silent: false,
            apart,
        })
    }

    /// Opens a session again through `grant` after the service was lost
    /// ([`Error::session_lost`]); `previous` is the lost session's
    /// `generation`. The grant survives a restart, and a call through it
    /// waits for the next instance, so this returns when one serves. `restarted` is
    /// set on the new session when its generation differs. A service that was
    /// given up on answers `Call(Gone)` for good. Never retries a request: only the
    /// `OPEN`, which changes nothing, and that at most three times.
    pub fn reopen(grant: u64, previous: u64) -> Result<Session, Error> {
        let mut tries = 0;
        loop {
            match Self::open(grant) {
                Ok(mut session) => {
                    session.restarted = session.generation != previous;
                    return Ok(session);
                }
                Err(Error::Call(crate::Error::Gone)) if tries < 2 => tries += 1,
                Err(error) => return Err(error),
            }
        }
    }

    /// The capability of the session's requests, which a program may keep
    /// to show that it answers `Gone` after the service restarted.
    pub fn endpoint(&self) -> u64 {
        self.endpoint
    }

    fn base(&self) -> usize {
        AT.here() + self.place * SPAN
    }

    /// One call on the session, given up as [`set_patience`] says.
    fn ask(&mut self, message: &Message, accept: u64) -> Result<Message, crate::Error> {
        if !self.apart && given_up() {
            // Not sent.
            self.silent = true;
            self.drop_side();
            return Err(crate::Error::TimedOut);
        }
        let by = if self.apart { self.deadline } else { until(self.deadline) };
        let answer = call(self.endpoint, message, accept, by);
        if heard(&answer, by, self.deadline) {
            self.silent = true;
            self.drop_side();
        }
        answer
    }

    /// Why a session that is no longer open takes no request.
    fn shut(&self) -> Error {
        if self.silent { Error::Call(crate::Error::TimedOut) } else { Error::Gone }
    }

    /// Gives up this program's side of the session.
    fn drop_side(&mut self) {
        if self.open {
            self.open = false;
            // Deleting the capability removes the mapping, if it is there.
            let _ = delete(self.memory);
            let _ = delete(self.endpoint);
            PLACES.fetch_and(!(1 << self.place), Relaxed);
        }
    }

    /// A copy to or from the buffer failed (`guarded`, the rule for `Lost`).
    fn lost(&mut self, lost: guarded::Lost) -> Error {
        if !lost.within(self.base(), BUFFER) {
            // Not the buffer: this program's own fault, which a fault
            // would have ended it for.
            panic!("files: a copy went outside the session's buffer, at {:#x}", lost.address);
        }
        self.drop_side();
        Error::Gone
    }

    /// One request: `input` goes in the buffer, the answer's words come
    /// back. What the answer left in the buffer is read with `fetch`.
    ///
    /// The answer `LATER` is not passed on: the request is made again after the
    /// next checkpoint, for about a second at the most and not past the session's
    /// deadline (`docs/design-storage-fairness.md`).
    pub fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Error> {
        for _ in 0..LATER_TRIES {
            match self.request_once(label, words, input) {
                Err(Error::Status(status::LATER)) => {
                    let then = clock().saturating_add(CHECKPOINT_GAP_NS);
                    if then >= self.deadline {
                        return Err(Error::Status(status::LATER));
                    }
                    pause(then);
                }
                answer => return answer,
            }
        }
        self.request_once(label, words, input)
    }

    fn request_once(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Error> {
        if !self.open {
            return Err(self.shut());
        }
        if input.len() > BUFFER {
            return Err(Error::TooLarge);
        }
        // SAFETY: the buffer is `BUFFER` bytes mapped writable at `base`,
        // or gone, which the copy answers; `input` is this program's own.
        if let Err(lost) = unsafe { guarded::copy_out(input, self.base() as *mut u8) } {
            return Err(self.lost(lost));
        }
        let answer = match self.ask(&Message::new(label, words), 0) {
            Ok(answer) => answer,
            Err(crate::Error::Gone | crate::Error::NoCapability) => {
                // The instance ended with this request in flight, or already
                // had: the capability was revoked or its endpoint went.
                self.drop_side();
                return Err(Error::Restarted);
            }
            Err(error) => return Err(Error::Call(error)),
        };
        if answer.label != status::OK {
            if answer.label == status::NO_SESSION {
                self.drop_side();
            }
            return Err(Error::Status(answer.label));
        }
        // The same instance (the high half), another reopen count (the low).
        if let Some(now) = generation_of(label, answer.words)
            && now != self.generation
            && now >> 32 == self.generation >> 32
            && now > self.generation
        {
            self.generation = now;
            self.reopened = true;
        }
        Ok(answer.words)
    }

    /// Copies the first bytes of the buffer, as the last answer left them.
    pub fn fetch(&mut self, into: &mut [u8]) -> Result<(), Error> {
        if !self.open {
            return Err(self.shut());
        }
        if into.len() > BUFFER {
            return Err(Error::TooLarge);
        }
        // SAFETY: as in `request`, read this time.
        match unsafe { guarded::copy_in(self.base() as *const u8, into) } {
            Ok(()) => Ok(()),
            Err(lost) => Err(self.lost(lost)),
        }
    }

    fn label(operation: u32, durable: bool) -> u32 {
        if durable { operation | DURABLE } else { operation }
    }

    fn landed(words: [u64; 4]) -> Landed {
        Landed { commit: words[2], generation: words[3] }
    }

    /// (generation, head commit, free blocks, flags).
    pub fn info(&mut self) -> Result<[u64; 4], Error> {
        self.request(op::INFO, [0; 4], &[])
    }

    /// (bytes, the volume's number, 0, generation); the pool's identifier and
    /// then the volume's name are left for [`Session::fetch`].
    pub fn volume(&mut self) -> Result<[u64; 4], Error> {
        self.request(op::VOLUME, [0; 4], &[])
    }

    /// (bytes, free blocks, blocks for data, generation); the volume's
    /// partitions, a `proto::PartLine` for each, are left for
    /// [`Session::fetch`].
    pub fn parts(&mut self) -> Result<[u64; 4], Error> {
        self.request(op::PARTS, [0; 4], &[])
    }

    /// A step of naming what is lost with the blocks that do not read; `what` is
    /// one of `proto::unread`. (bytes, one of its answers, 0, generation); the page,
    /// for `proto::take_lost`, is left for [`Session::fetch`].
    pub fn unread(&mut self, what: u64) -> Result<[u64; 4], Error> {
        self.request(op::UNREAD, [what, 0, 0, 0], &[])
    }

    /// The handle of `path` below the folder `dir`.
    pub fn lookup(&mut self, dir: u64, txn: u64, path: &str) -> Result<u64, Error> {
        let words = self.request(op::LOOKUP, [dir, txn, path.len() as u64, 0], path.as_bytes())?;
        Ok(words[0])
    }

    /// Makes a file (`proto::kind::FILE`, with `marks`) or a folder named
    /// `name` in `dir`, and answers its handle.
    pub fn create(&mut self, dir: u64, txn: u64, name: &str, kind: u64, marks: u64, durable: bool) -> Result<u64, Error> {
        let what = kind | marks << 8;
        let words = self.request(Self::label(op::CREATE, durable), [dir, txn, name.len() as u64, what], name.as_bytes())?;
        Ok(words[0])
    }

    pub fn remove(&mut self, dir: u64, txn: u64, name: &str, durable: bool) -> Result<Landed, Error> {
        self.request(Self::label(op::REMOVE, durable), [dir, txn, name.len() as u64, 0], name.as_bytes()).map(Self::landed)
    }

    pub fn rename(&mut self, from: u64, name: &str, to: u64, new_name: &str, txn: u64, durable: bool) -> Result<Landed, Error> {
        let mut names = [0u8; 510];
        let total = name.len() + new_name.len();
        if total > names.len() {
            return Err(Error::TooLarge);
        }
        names[..name.len()].copy_from_slice(name.as_bytes());
        names[name.len()..total].copy_from_slice(new_name.as_bytes());
        let lengths = name.len() as u64 | (new_name.len() as u64) << 32;
        self.request(Self::label(op::RENAME, durable), [from, txn, to, lengths], &names[..total]).map(Self::landed)
    }

    /// Lists `dir` from its first name: the entries are left in `into`,
    /// each a kind byte, a length byte and the name. Answers how many and
    /// how many bytes they take.
    pub fn list(&mut self, dir: u64, txn: u64, into: &mut [u8]) -> Result<(usize, usize), Error> {
        let words = self.request(op::LIST, [dir, txn, 0, 0], &[])?;
        let bytes = (words[1] as usize).min(into.len());
        self.fetch(&mut into[..bytes])?;
        Ok((words[0] as usize, bytes))
    }

    /// Lists `dir` from the first name after `after` (empty: from the start).
    /// Answers the bytes left in `into`, whose last entry is cut off if it did
    /// not fit, and whether there is more than is in it.
    pub fn list_after(&mut self, dir: u64, txn: u64, after: &[u8], into: &mut [u8]) -> Result<(usize, bool), Error> {
        let words = self.request(op::LIST, [dir, txn, after.len() as u64, 0], after)?;
        let bytes = (words[1] as usize).min(into.len());
        self.fetch(&mut into[..bytes])?;
        Ok((bytes, words[2] != 0 || words[1] as usize > bytes))
    }

    /// [`Session::list_after`] with what [`Session::stat`] says of each name,
    /// in one request (`proto::op::LIST_STAT`): whole entries only, as many
    /// as fit in `into`, which must hold `proto::ENTRY_ROOM` bytes at least.
    /// Answers the bytes left in `into`, to be read with [`proto::listed`],
    /// and whether to ask again after the last name in them.
    ///
    /// Names come in byte order and each at most once. A name that is there
    /// all the while is listed; one added, removed or renamed meanwhile may
    /// be or not, and a renamed file may be listed under both names.
    pub fn list_stat(&mut self, dir: u64, txn: u64, after: &[u8], into: &mut [u8]) -> Result<(usize, bool), Error> {
        let room = into.len().min(BUFFER) as u64;
        let words = self.request(op::LIST_STAT, [dir, txn, after.len() as u64, room], after)?;
        let bytes = (words[1] as usize).min(into.len());
        self.fetch(&mut into[..bytes])?;
        Ok((bytes, words[2] != 0))
    }

    pub fn stat(&mut self, handle: u64, txn: u64) -> Result<Stat, Error> {
        let [size, what, changed, _] = self.request(op::STAT, [handle, txn, 0, 0], &[])?;
        Ok(Stat { size, kind: what & 0xff, marks: (what >> 8) & 0xff, links: what >> 32, changed })
    }

    /// Reads up to `into.len()` bytes at `offset`; answers how many.
    pub fn read(&mut self, file: u64, txn: u64, offset: u64, into: &mut [u8]) -> Result<usize, Error> {
        let asked = into.len().min(BUFFER);
        let words = self.request(op::READ, [file, txn, offset, asked as u64], &[])?;
        let got = (words[0] as usize).min(asked);
        self.fetch(&mut into[..got])?;
        Ok(got)
    }

    pub fn write(&mut self, file: u64, txn: u64, offset: u64, data: &[u8], durable: bool) -> Result<Landed, Error> {
        self.request(Self::label(op::WRITE, durable), [file, txn, offset, data.len() as u64], data).map(Self::landed)
    }

    /// Adds `data` at the end; answers the offset it went to.
    pub fn append(&mut self, file: u64, txn: u64, data: &[u8], durable: bool) -> Result<u64, Error> {
        let words = self.request(Self::label(op::APPEND, durable), [file, txn, 0, data.len() as u64], data)?;
        Ok(words[0])
    }

    pub fn truncate(&mut self, file: u64, txn: u64, size: u64, durable: bool) -> Result<Landed, Error> {
        self.request(Self::label(op::TRUNCATE, durable), [file, txn, size, 0], &[]).map(Self::landed)
    }

    pub fn set_never_purge(&mut self, file: u64, txn: u64, on: bool, durable: bool) -> Result<Landed, Error> {
        self.request(Self::label(op::SET_NEVER_PURGE, durable), [file, txn, u64::from(on), 0], &[]).map(Self::landed)
    }

    /// Starts a transaction and answers its number.
    pub fn begin(&mut self) -> Result<u64, Error> {
        Ok(self.request(op::BEGIN, [0; 4], &[])?[0])
    }

    pub fn commit(&mut self, txn: u64, durable: bool) -> Result<Landed, Error> {
        self.request(Self::label(op::COMMIT, durable), [txn, 0, 0, 0], &[]).map(Self::landed)
    }

    pub fn abort(&mut self, txn: u64) -> Result<(), Error> {
        self.request(op::ABORT, [txn, 0, 0, 0], &[]).map(drop)
    }

    /// Gives a handle up.
    pub fn release(&mut self, handle: u64) -> Result<(), Error> {
        self.request(op::RELEASE, [handle, 0, 0, 0], &[]).map(drop)
    }

    /// A handle to the same object as it was at `commit`.
    pub fn open_at(&mut self, handle: u64, commit: u64) -> Result<u64, Error> {
        Ok(self.request(op::OPEN_AT, [handle, commit, 0, 0], &[])?[0])
    }

    /// The object's versions, newest first, as (changed, commit, size):
    /// fills `into` and answers how many there are in it.
    pub fn versions(&mut self, handle: u64, into: &mut [[u64; 3]]) -> Result<usize, Error> {
        let words = self.request(op::VERSIONS, [handle, 0, 0, 0], &[])?;
        let count = (words[0] as usize).min(into.len());
        let mut raw = [0u8; proto::VERSION_BYTES];
        // One copy for all of them would be faster; these are few.
        let mut all = [0u8; 16 * proto::VERSION_BYTES];
        let count = count.min(16);
        self.fetch(&mut all[..count * proto::VERSION_BYTES])?;
        for (n, version) in into.iter_mut().take(count).enumerate() {
            raw.copy_from_slice(&all[n * proto::VERSION_BYTES..(n + 1) * proto::VERSION_BYTES]);
            *version = core::array::from_fn(|w| u64::from_le_bytes(core::array::from_fn(|b| raw[w * 8 + b])));
        }
        Ok(count)
    }

    /// What `path` named from the folder `dir` below the commit `before`, or
    /// with 0 now and before ([`proto::PAST`]): fills `into` with entries, and
    /// answers their bytes and the commit to go on below, 0 at the end.
    pub fn past(&mut self, dir: u64, before: u64, path: &str, into: &mut [u8]) -> Result<(usize, u64), Error> {
        let words = self.request(op::PAST, [dir, before, path.len() as u64, 0], path.as_bytes())?;
        let bytes = (words[1] as usize).min(into.len());
        self.fetch(&mut into[..bytes])?;
        Ok((bytes, words[2]))
    }

    /// The names that the folder `dir` had and has not ([`proto::GONE`]):
    /// entries, their bytes and the commit to ask with next, 0 at the end.
    pub fn gone(&mut self, dir: u64, commit: u64, after: &[u8], into: &mut [u8]) -> Result<(usize, u64), Error> {
        let words = self.request(op::GONE, [dir, commit, after.len() as u64, 0], after)?;
        let bytes = (words[1] as usize).min(into.len());
        self.fetch(&mut into[..bytes])?;
        Ok((bytes, words[2]))
    }

    /// The newest commit made at or before `wall` seconds; `None` if none.
    pub fn at_time(&mut self, handle: u64, wall: i64) -> Result<Option<u64>, Error> {
        let words = self.request(op::AT_TIME, [handle, wall as u64, 0, 0], &[])?;
        Ok((words[0] != 0).then_some(words[0]))
    }

    /// How many commits the volume keeps. Needs the root folder with `ADMIN`.
    pub fn commits(&mut self, root: u64) -> Result<u64, Error> {
        Ok(self.request(op::COMMITS, [root, 0, 0, 0], &[])?[0])
    }

    /// Who wrote the newest root of the pool this opening found (`WRITER`): needs the root folder with `HISTORY`. Asks nothing of the medium.
    pub fn writer(&mut self, root: u64) -> Result<PoolWriter, Error> {
        let words = self.request(op::WRITER, [root, 0, 0, 0], &[])?;
        let mut bytes = [0u8; proto::WRITER_BYTES];
        self.fetch(&mut bytes)?;
        let mut pool = [0u8; 16];
        let mut boot = [0u8; 16];
        pool.copy_from_slice(&bytes[..16]);
        boot.copy_from_slice(&bytes[16..32]);
        Ok(PoolWriter { pool, boot, sequence: words[0], flags: words[1], wall: Some(words[2] as i64).filter(|&wall| wall != i64::MIN) })
    }

    /// Waits until everything this session was told is durable.
    pub fn sync(&mut self) -> Result<Landed, Error> {
        self.request(op::SYNC, [0; 4], &[]).map(Self::landed)
    }

    /// Whether the commit `landed` names is durable: `Status(LOST)` if the
    /// pool was opened again since it was acknowledged.
    pub fn sync_to(&mut self, landed: Landed) -> Result<Landed, Error> {
        self.request(op::SYNC, [landed.generation, landed.commit, 0, 0], &[]).map(Self::landed)
    }

    /// One retention pass: (dropped, left, whether the clock was refused).
    pub fn retain(&mut self, root: u64, share: u64) -> Result<(u64, u64, bool), Error> {
        let words = self.request(op::RETAIN, [root, share, 0, 0], &[])?;
        Ok((words[0], words[1], words[2] != 0))
    }

    /// A grant for a program: of the handles in `roots`, each with the rights
    /// asked for, through which at most `mebibytes` are stored (0: any
    /// amount). Answers the capability to open a session of it with, and its
    /// number for [`Session::underive`].
    pub fn derive(&mut self, roots: &[(u64, u64)], mebibytes: u64) -> Result<(u64, u64), Error> {
        self.derive_as(roots, mebibytes, false)
    }

    /// A watch (`docs/design-run-undo.md` 2): a grant nobody is to be given,
    /// which notes every change to come but this session's.
    pub fn watch(&mut self, roots: &[(u64, u64)]) -> Result<(u64, u64), Error> {
        self.derive_as(roots, 0, true)
    }

    fn derive_as(&mut self, roots: &[(u64, u64)], mebibytes: u64, watch: bool) -> Result<(u64, u64), Error> {
        let mut input = [0; proto::ROOTS * proto::ROOT_BYTES];
        if roots.len() > proto::ROOTS {
            return Err(Error::Status(status::INVALID));
        }
        for (into, (handle, rights)) in input.chunks_exact_mut(proto::ROOT_BYTES).zip(roots) {
            into[..8].copy_from_slice(&handle.to_le_bytes());
            into[8..].copy_from_slice(&rights.to_le_bytes());
        }
        let bytes = roots.len() * proto::ROOT_BYTES;
        if !self.open {
            return Err(self.shut());
        }
        // SAFETY: as in `request_once`.
        if let Err(lost) = unsafe { guarded::copy_out(&input[..bytes], self.base() as *mut u8) } {
            return Err(self.lost(lost));
        }
        let asked = Message::new(op::DERIVE, [u64::from(watch), 0, bytes as u64, mebibytes]);
        let answer = match self.ask(&asked, 1) {
            Ok(answer) => answer,
            Err(crate::Error::Gone | crate::Error::NoCapability) => {
                self.drop_side();
                return Err(Error::Restarted);
            }
            Err(error) => return Err(Error::Call(error)),
        };
        if answer.label != status::OK {
            if answer.label == status::NO_SESSION {
                self.drop_side();
            }
            return Err(Error::Status(answer.label));
        }
        Ok((u64::from(answer.slots[0]), answer.words[0]))
    }

    /// The derived grant of this number is gone, and every session of it.
    pub fn underive(&mut self, number: u64) -> Result<(), Error> {
        self.request(op::UNDERIVE, [number, 0, 0, 0], &[]).map(|_| ())
    }

    /// Closes the session.
    pub fn close(mut self) -> Result<(), Error> {
        self.close_inner()
    }

    fn close_inner(&mut self) -> Result<(), Error> {
        let result = if self.open {
            self.ask(&Message::new(op::CLOSE, [0; 4]), 0).map(drop).map_err(Error::Call)
        } else {
            Ok(())
        };
        self.drop_side();
        result
    }
}

/// A session-owned demand map. Private edits reach the file only via
/// explicit write-back. Dropping the map discards remaining private changes.
pub struct DemandMapping<'a> {
    session: &'a mut Session,
    id: Option<u64>,
    length: u64,
    private: bool,
}

impl Session {
    /// Reserve a file range without fetching its bytes. Use a live file
    /// for private maps and a fixed handle from `open_at` otherwise.
    pub fn demand_mapping(&mut self, file: u64, offset: u64, length: u64, private: bool)
        -> Result<DemandMapping<'_>, Error>
    {
        if length == 0 || length % 4096 != 0 || offset % 4096 != 0 || offset.checked_add(length).is_none() {
            return Err(Error::Status(status::INVALID));
        }
        let id = self.request(op::MAP, [file, u64::from(private), offset, length], &[])?[0];
        Ok(DemandMapping { session: self, id: Some(id), length, private })
    }
}

impl DemandMapping<'_> {
    /// Read one map-relative page. Bytes beyond EOF in a partial page are zero.
    pub fn page(&mut self, page: u64, into: &mut [u8; 4096]) -> Result<(), Error> {
        if page >= self.length / 4096 {
            return Err(Error::Status(status::INVALID));
        }
        let answer = self.session.request(op::MAP_PAGE, [self.id.unwrap(), 0, page * 4096, 0], &[])?;
        if answer[0] != 4096 {
            return Err(Error::Status(status::INVALID));
        }
        self.session.fetch(into)
    }

    /// Service a fixed-version read fault for a map occupying the region
    /// from page zero. The caller sends the returned reply on success and
    /// chooses a fault cause on error. Use a dedicated pager endpoint and
    /// a distinct badge per live region.
    ///
    /// # Safety
    /// `frame` must be an exclusive, writable view of page `source_page`
    /// in the region's first source. The caller must leave that frame
    /// immutable and allocated until the region entry has been unmapped
    /// and its shootdown completed. Removing this file map does not revoke
    /// pages already copied into the caller's own source.
    pub unsafe fn serve_read(&mut self, message: &Message, badge: u64, region: u64,
        source_page: u64, frame: &mut [u8; 4096]) -> Result<Message, Error>
    {
        let fault = crate::pager::Request::of(message).ok_or(Error::Status(status::INVALID))?;
        if self.private || fault.badge != badge || fault.access != abi::fault::access::READ {
            return Err(Error::Status(status::DENIED));
        }
        self.page(fault.page, frame)?;
        crate::pager::map(region, fault.page, 0, source_page, 1, abi::access::READ_ONLY)
            .map_err(Error::Call)?;
        Ok(crate::pager::retry())
    }

    /// Change bytes within one private page. The offset is relative to the map.
    pub fn store(&mut self, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        self.session.request(op::MAP_STORE, [self.id.unwrap(), 0, offset, bytes.len() as u64], bytes)?;
        Ok(())
    }

    /// Commit dirty bytes in this map-relative range in one transaction.
    /// Returns the byte count and the commit, if anything changed.
    pub fn write_back(&mut self, offset: u64, length: u64, durable: bool)
        -> Result<(u64, Option<Landed>), Error>
    {
        let words = self.session.request(Session::label(op::WRITE_BACK, durable),
            [self.id.unwrap(), 0, offset, length], &[])?;
        Ok((words[0], (words[0] != 0).then(|| Session::landed(words))))
    }

    /// Resident, dirty and locked page counts.
    pub fn counts(&mut self) -> Result<[u64; 3], Error> {
        let [resident, dirty, locked, _] =
            self.session.request(op::MAP_STAT, [self.id.unwrap(), 0, 0, 0], &[])?;
        Ok([resident, dirty, locked])
    }

    /// Release the service's copy and report errors to the caller.
    pub fn release(mut self) -> Result<(), Error> {
        self.finish()
    }

    fn finish(&mut self) -> Result<(), Error> {
        if let Some(id) = self.id.take() {
            self.session.request(op::UNMAP, [id, 0, 0, 0], &[])?;
        }
        Ok(())
    }
}

impl Drop for DemandMapping<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[wiring::REGION_AT, AT];
