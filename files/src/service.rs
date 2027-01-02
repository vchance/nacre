//! The file service's engine: sessions, handles, transactions and requests
//! over one pool (`docs/filesystem-service.md`).
//!
//! It is called; it has no thread, no clock and no shared memory. The
//! program around it gives each request's words, a private copy of the
//! bytes the request brought, and the time. Everything a client can make it
//! keep is counted and bounded by [`crate::proto`]'s limits, and lives in the
//! service's own memory (F3 review, F-4).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use nacre_fs::{BlockDevice, DeviceError, Durability, Error, FileFlags, Fs, Handle, Kind, Listed, OpenOptions, OpenSince, Rights, Stamp, Txn, WallClock};
use abi::time::{source, standing};
use nacre_fs::format::{TimeKind, TimeSaid};

use crate::attach::{self, Resolution};
use crate::changes::{FILTER_BYTES, Filter};
use crate::proto::{
    self, BUFFER, COMMIT_BYTES, DURABLE, HANDLES, ID_BYTES, OP_MASK, PATH_MAX, ROOT_HANDLE, SESSION_BADGE, SESSIONS,
    DERIVED_BADGE, DERIVED_CAP_MOST, DERIVED_MADE, DERIVED_SESSIONS, GENERATION_SHIFT, GIVEN, GRANTS, INSTANCE_SHIFT, MAX_INSTANCE, NONCE_BITS, NONCE_SHIFT,
    PART_BYTES, PartLine, ROOT_BYTES, ROOTS,
    TXN_BYTES, TXN_ITEMS, TXNS, VERSION_BYTES, flag, kind, mark, op, status,
};

/// The most chunks that one change of the service's own drops.
pub const PIECE_CHUNKS: usize = 2048;

/// Cuts `file` to `size`, a change of its own. A grant with a cap may have as
/// much as it may waiting for a checkpoint from the pieces before: then that is
/// made first, as the client that is told [`status::LATER`] would have to wait
/// for it.
fn piece<D: BlockDevice + Clone>(
    fs: &mut Fs<D>,
    ledger: &mut ledger::Ledger,
    (grant, open): (u64, OpenSince),
    file: &Handle,
    size: u64,
) -> Result<(), Stop> {
    let mut own = fs.begin();
    fs.truncate(&mut own, file, size)?;
    match ledger.admit(fs, &mut own) {
        Err(Stop::Status(status::LATER)) => {
            settle_pieces(fs, ledger, (grant, open))?;
            ledger.admit(fs, &mut own)?;
        }
        other => other?,
    }
    ledger.commit(fs, own, Durability::Atomic)?;
    Ok(())
}

/// Makes what the pieces changed durable, so that the change that follows them
/// is not put off for them.
fn settle_pieces<D: BlockDevice + Clone>(
    fs: &mut Fs<D>,
    ledger: &mut ledger::Ledger,
    (grant, open): (u64, OpenSince),
) -> Result<(), Stop> {
    fs.checkpoint()?;
    ledger.begin(fs, grant, open);
    Ok(())
}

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
    /// For this long after it began, a transaction is not made to conflict by
    /// how much others change.
    pub txn_kept: u64,
    /// When every place is taken, a session unused this long gives its
    /// place to a new one.
    pub idle: u64,
    /// How often a retention pass runs.
    pub retention_every: u64,
    /// The share of the history one pass may drop, in percent
    /// (`docs/review-2026-12-15.md` 12r).
    pub retention_share: u8,
    /// Bytes one transaction may hold: what it changed and what it read
    /// (`proto::TXN_BYTES`).
    pub txn_bytes: u64,
    /// What a session's transactions may hold that no other can take
    /// (`proto::TXN_SHARE`).
    pub txn_share: u64,
    /// What all may hold past their shares (`proto::TXN_SHARED`).
    pub txn_shared: u64,
    /// Device reads after which a `LIST_STAT` answers
    /// (`proto::LIST_STAT_READS`).
    pub list_reads: u64,
}

impl Config {
    /// The settings of stage F3, for a pool in memory.
    pub const F3: Self = Self {
        checkpoint_gap: group::CHECKPOINT_GAP_NS,
        checkpoint_every: group::CHECKPOINT_EVERY_NS,
        txn_age: 30_000_000_000,
        txn_kept: 10_000_000_000,
        idle: 60_000_000_000,
        retention_every: 60_000_000_000,
        retention_share: 10,
        txn_bytes: TXN_BYTES,
        txn_share: proto::TXN_SHARE,
        txn_shared: proto::TXN_SHARED,
        list_reads: proto::LIST_STAT_READS,
    };
}

/// What is said of a time the kernel gave (`TIME_READ`): where it came from (`abi::time::source`), what a boot reading rests on
/// (`abi::time::standing`) and the bound in nanoseconds. A source this build does not know claims nothing, and nothing here makes
/// a time better than its source: a zone somebody gave is not a check, and a number a standing does not know leaves the machine's
/// clock with its zone unknown.
pub fn said_of(from: u64, rests: u64, bound: Option<u64>) -> TimeSaid {
    let kind = match from {
        source::FIRMWARE | source::CMOS => match rests {
            standing::CONFIRMED | standing::FIRMWARE_ZONED => TimeKind::HardwareZone,
            _ => TimeKind::Hardware,
        },
        source::PL031 => TimeKind::Hardware,
        source::ZONE => TimeKind::HardwareZone,
        source::SET => TimeKind::Hand,
        source::NETWORK => TimeKind::Network,
        source::UNPROVEN => TimeKind::Unproven,
        _ => TimeKind::Unknown,
    };
    TimeSaid { kind, bound: bound.map(|ns| ns.div_ceil(1_000_000_000)) }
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
    /// What the stamp's wall clock rested on, for the commit's note (format note, 5.3). It travels with the stamp: a time is not
    /// stored with another's.
    pub time: TimeSaid,
}

impl Clock {
    /// The clock the program makes of one read of the system's wall clock (`seconds`, or `None` where there is none): **always unconfirmed**.
    ///
    /// The engine drops history by age only on a confirmed clock (`docs/filesystem-service.md` 5, F-17). Nothing in this system can say that a
    /// time is right: the source `SET` says that somebody set it, and since the shell's `date set` that somebody can be anybody who types, with
    /// a wrong year. A year 40 ahead would thin the history (101 commits to 33 in ten passes, and only the head after thirty), and putting the date back does not bring it back. So
    /// the program does not map the source to confirmation, and there is no way here to confirm. The commits are stamped with the time read,
    /// right or wrong: the stamp is what was read, not a statement that it was true.
    pub fn from_wall(monotonic: u64, boot: [u8; 16], seconds: Option<i64>, time: TimeSaid) -> Clock {
        Clock { monotonic, wall: WallClock::Unconfirmed, stamp: Stamp { boot, monotonic, wall: seconds }, time }
    }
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
    /// The keys of what it changed, for the watches, when it is committed.
    noted: Option<Box<Filter>>,
}

mod compare;
mod demand;

/// Bytes of chunks and dirty bits a session's mappings hold at most.
pub const MAPPED_BYTES: usize = demand::LIMIT;
pub mod group;
mod ledger;
mod strand;

pub use strand::{AFTER_OPEN_NS, AGAIN_NS, AT_WORK_NS, BETWEEN_NS, Progress, Separated};

use group::{Flushed, Owed, Parked, Submitted};

struct Session {
    maps: demand::Maps,
    badge: u64,
    /// The badge of the grant it was opened through.
    grant: u64,
    used: u64,
    handles: Vec<Option<Handle>>,
    /// The first handles that are the grant's own and are not released.
    roots: usize,
    txns: Vec<Open>,
    next_txn: u64,
}

/// A grant made by `DERIVE`: what a session opened through it begins with.
struct Derived {
    badge: u64,
    /// The badge of the grant whose session made it.
    by: u64,
    roots: Vec<Handle>,
    /// Whose changes are not another's: this grant's badge, or, of a watch,
    /// the badge of the session that asked for it.
    mine: u64,
    /// The keys of what others changed since it was made
    /// (`docs/design-run-undo.md` 2); none for a grant that only reads.
    others: Option<Box<Filter>>,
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

/// The state of a `LIST_STAT` entry whose name does not stat: what `STAT` of
/// the name's handle would answer, which is `REMOVED` for an object that has
/// no record. `None`: the request fails.
fn entry_state(error: Error) -> Option<u32> {
    match error {
        Error::NotFound => Some(status::REMOVED),
        Error::Corrupt(_) | Error::Mismatch(_) | Error::Denied => Some(status_of(error)),
        _ if unread(error) => Some(status::CORRUPT),
        _ => None,
    }
}

/// A block that does not read, on a device that answers.
const fn unread(error: Error) -> bool {
    matches!(error, Error::Device(DeviceError::Medium(_)))
}

/// The protocol's word for one of the core's errors.
pub fn status_of(error: Error) -> u32 {
    match error {
        Error::Corrupt(_) | Error::Mismatch(_) => status::CORRUPT,
        Error::Device(_) => status::FAILED,
        Error::NotFormatted | Error::Version(_) | Error::MissingPart(_) | Error::CopiedPart | Error::NotJoined(_) | Error::NotSeparated(_) | Error::RoomMissing(_) |Error::Unsure(_) | Error::OlderRoot { .. } | Error::Failed | Error::Internal(_) => status::FAILED,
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
        Error::TooManyPieces => status::NO_SPACE,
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
            | Error::NeverPurge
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
    ledger: ledger::Ledger,
    /// How many times the pool has been opened by this service. Every
    /// sequence number an answer carries goes with it (F3 review, F-18).
    generation: u64,
    nonce: u64,
    /// The derived grants that are, [`GRANTS`] at most, and how many were made.
    derived: Vec<Derived>,
    derived_made: u64,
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
    /// The device's driver is gone (`BlockDevice::lost`) and the pool failed
    /// under it: nothing is done on the pool until [`Service::rewire`].
    detached: bool,
    /// The request the loss interrupted, until the program takes it.
    interrupted: Option<Interrupted>,
    /// Whether the pool was read-only when the driver went (the pool had
    /// failed, or the reopen on the lost device left no pool to ask).
    loss_read_only: bool,
    /// The device the pool was last opened on was flushed before it was read
    /// (`Service::rewire`).
    reopened_flushed: bool,
    /// A request was resolved against a pool older than it began on, or a
    /// rewire opened another pool or an older state of this one.
    alarm: bool,
    /// The time of the last clock seen, for a root made where none is given.
    stamp: Stamp,
    time_said: TimeSaid,
    /// The pool's identity and last checkpoint when the driver went: the pool
    /// a rewire must find again, at that checkpoint or past it. Kept apart
    /// from `fs`, which is dropped when a reopen on the lost device fails.
    lost_at: Option<([u8; 16], u64)>,
    /// A stick's pool: nothing is written by the service itself until a change was made in this service's time ([`Service::hold_until_change`]).
    hold: bool,
    /// A change was made since this service started (held pools only).
    changed: bool,
    /// The steps of a part that is leaving ([`strand`]).
    pace: strand::Pace,
    /// What is lost with the blocks that keep it ([`op::UNREAD`]), and the opening
    /// of the pool that this is about.
    naming: (u64, nacre_fs::unread::Naming),
    /// The bytes the pool had written when this service started, to tell whether it has written since.
    written_at_start: u64,
}

/// A request that was running when the driver went (`docs/restart-w2.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupted {
    /// The session's place.
    pub slot: usize,
    /// The request's label.
    pub label: u32,
    /// Its four words.
    pub words: [u64; 4],
    /// The pool's last checkpoint when it began.
    pub before: u64,
    /// The checkpoint its own commit was making (`Fs::commit_target`).
    pub target: Option<u64>,
    /// Whether it began to run. A request the loss met before it began (the
    /// pool was found lost by the periodic work, in front of it) is run, not
    /// resolved, whatever it is.
    pub ran: bool,
}

/// What [`Service::quiesce`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quiesced {
    /// What the pool holds is durable: a checkpoint was made, flushed.
    Durable,
    /// Nothing was changed since this service started (a held pool): no checkpoint was written.
    Untouched,
    /// The pool takes no writes.
    TakesNoWrites,
    /// The generation is not the service's, or the checkpoint failed: what was acknowledged is gone, and the pool is not to be called safe.
    Lost,
}

/// What became of a partition that was to join ([`Service::join`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Joined {
    /// It is a part of the pool, on the medium.
    Done,
    /// It is no part, and its device is given up, for the reason at this place of
    /// `nacre_fs::join::REASONS`.
    Refused(usize),
    /// The pool takes no writes. Nothing was done.
    ReadOnly,
    /// It is no part, and its device is given up: the pool is not there or failed
    /// before the partition was named, or the partition failed.
    Failed,
    /// The checkpoint that names it failed. The device is among the pool's from
    /// here on, or is to be given to it with the others at the next
    /// [`Service::rewire_parts`]. Whether it is a part, the next opening finds
    /// out; `PARTS` says it.
    Unknown,
}

/// Why a pool could not be put on a new device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewireError {
    /// The reopen count of this instance is used up.
    Exhausted,
    /// The pool did not open on the new device.
    Open(Error),
    /// The pool that opened is another pool, or an older state of this one
    /// than the service held when the driver went (a driver bound to another
    /// disk, or to a copy; a root that did not read and an older one was
    /// opened). It is not served.
    NotThePool,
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

/// What `path` names from the folder `dir` in the view `at`, if anything.
fn named<D: BlockDevice>(fs: &mut Fs<D>, at: &Handle, path: &str) -> Result<Option<proto::Past>, Stop> {
    let found = match fs.lookup(None, at, path) {
        Ok(found) => found,
        Err(Error::NotFound | Error::NotDir) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fs.stat(None, &found)?;
    let (kind, marks) = (kind_word(stat.kind) as u8, stat.flags.0);
    Ok(Some(proto::Past { commit: 0, wall: i64::MIN, changed: stat.changed, size: stat.size, object: stat.id, kind, marks, clock: 0 }))
}

/// `PAST`: fills `buffer` and answers (entries, bytes, where to go on).
fn past<D: BlockDevice>(fs: &mut Fs<D>, dir: &Handle, path: &str, before: u64, reads: u64, buffer: &mut [u8]) -> Result<(u64, usize, u64), Stop> {
    let (mut count, mut out) = (0, 0);
    let mut put = |entry: proto::Past, buffer: &mut [u8]| {
        buffer[out..out + proto::PAST_BYTES].copy_from_slice(&entry.encode());
        (count, out) = (count + 1, out + proto::PAST_BYTES);
    };
    if before == 0
        && let Some(now) = named(fs, dir, path)?
    {
        put(now, buffer);
    }
    let commits = fs.commits_before(before, proto::PAST_BATCH)?;
    let whole = commits.len() < proto::PAST_BATCH;
    let mut run: Option<proto::Past> = None;
    let read = fs.device_reads();
    let mut last = 0;
    let mut stopped = false;
    for (sequence, wall, clock) in commits {
        // One at least, so that the answers go on.
        if last != 0 && fs.device_reads() - read >= reads {
            stopped = true;
            break;
        }
        last = sequence;
        let here = match fs.open_at(dir, sequence) {
            Ok(at) => named(fs, &at, path)?,
            // The folder was not there.
            Err(Error::NotFound) => None,
            Err(error) => return Err(error.into()),
        };
        let here = here.map(|one| proto::Past { commit: sequence, wall: wall.unwrap_or(i64::MIN), clock: clock as u8, ..one });
        if let Some(ended) = run
            && !here.is_some_and(|one| one.same(&ended))
        {
            put(ended, buffer);
        }
        run = here;
    }
    if let Some(run) = run {
        put(run, buffer);
    }
    Ok((count, out, if whole && !stopped { 0 } else { last }))
}

/// Names of one pair of commits that `GONE` takes from the file system at once.
const GONE_NAMES: usize = 64;

/// An entry of an answer to `GONE`.
fn put_gone(buffer: &mut [u8], out: usize, commit: u64, size: u64, kind: u8, name: &str, (wall, clock): (Option<i64>, TimeKind)) -> usize {
    let end = out + proto::GONE_BYTES + name.len();
    let record = &mut buffer[out..end];
    record[..8].copy_from_slice(&commit.to_le_bytes());
    record[8..16].copy_from_slice(&size.to_le_bytes());
    record[16..proto::GONE_BYTES].fill(0);
    record[16] = kind;
    record[17] = name.len() as u8;
    record[18] = clock as u8;
    // Seconds in the five bytes that are left: 0 where not known, or past what they hold.
    let wall = wall.and_then(|wall| u64::try_from(wall).ok()).filter(|&wall| wall < 1 << 40).unwrap_or(0);
    record[19..proto::GONE_BYTES].copy_from_slice(&wall.to_le_bytes()[..5]);
    record[proto::GONE_BYTES..].copy_from_slice(name.as_bytes());
    end
}

/// The answer of a `GONE` that ends inside the pair whose newer commit is
/// `newer`, having looked at the names up to `after`, the last it said of them
/// being `said`. With nothing looked at yet, it is to start the pair.
fn cut(buffer: &mut [u8], mut count: u64, mut out: usize, said: &str, after: &str, newer: u64) -> (u64, usize, u64) {
    if after.is_empty() {
        return (count, out, newer);
    }
    // An entry of commit 0 is no name, only where to go on.
    if said != after {
        out = put_gone(buffer, out, 0, 0, 0, after, (None, TimeKind::Unknown));
        count += 1;
    }
    (count, out, newer | proto::GONE_CUT)
}

/// `GONE`: what the commits, each against the one after it, had in the folder
/// `dir` that it has not now. Of a pair only the folder's own names are
/// compared, a few at a time, and the request ends inside one when it has read
/// enough. It goes on by the pair's newer commit and a name; should the older
/// one be given up in between, a name before that one which only the commit
/// before it had is not said.
fn gone<D: BlockDevice>(fs: &mut Fs<D>, dir: &Handle, after: &str, cursor: u64, reads: u64, buffer: &mut [u8]) -> Result<(u64, usize, u64), Stop> {
    // Room for where to go on, past the last entry.
    const MARKER: usize = proto::GONE_BYTES + nacre_fs::format::NAME_MAX;
    let folder = fs.stat(None, dir)?.id;
    let asked = cursor & !proto::GONE_CUT;
    // The commit `asked` against the one before it, then down from there. If
    // that one has been given up, the next that is kept.
    let mut newer = match asked {
        0 => fs.commits_before(0, 1)?.first().map_or(0, |one| one.0),
        asked => fs.commit_from(asked).ok_or(Error::NotFound)?,
    };
    let mut after = String::from(if cursor & proto::GONE_CUT != 0 && newer == asked { after } else { "" });
    let older = fs.commits_before(newer, proto::PAST_BATCH)?;
    let whole = older.len() < proto::PAST_BATCH;
    let (mut count, mut out) = (0, 0);
    let read = fs.device_reads();
    for (nth, (older, wall, clock)) in older.into_iter().enumerate() {
        if nth != 0 && fs.device_reads() - read >= reads {
            return Ok((count, out, newer));
        }
        let then = match fs.open_at(dir, older) {
            Ok(then) => Some(then),
            Err(Error::NotFound) => None,
            Err(error) => return Err(error.into()),
        };
        // The last name of this pair that was said, or "".
        let mut said = after.clone();
        while let Some(then) = then.as_ref() {
            // The comparing has `reads` of its own, so that what it answers is
            // looked at before the request ends for it.
            let (names, listed) = fs.names_changed(older, newer, folder, &after, GONE_NAMES, reads)?;
            let more = listed != Listed::All;
            let reached = match listed {
                Listed::Reached(name) => Some(name),
                Listed::All | Listed::Full => None,
            };
            let ends = reached.is_some();
            for (name, was) in names {
                let mut had = None;
                if was && named(fs, dir, &name)?.is_none() {
                    had = named(fs, then, &name)?;
                }
                let full = had.is_some() && out + proto::GONE_BYTES + name.len() + MARKER > BUFFER;
                if !full {
                    if let Some(had) = had {
                        out = put_gone(buffer, out, older, had.size, had.kind, &name, (wall, clock));
                        count += 1;
                        said.clone_from(&name);
                    }
                    after = name;
                }
                if full || !ends && fs.device_reads() - read >= reads {
                    return Ok(cut(buffer, count, out, &said, &after, newer));
                }
            }
            if let Some(reached) = reached {
                after = reached;
                return Ok(cut(buffer, count, out, &said, &after, newer));
            }
            if !more {
                break;
            }
        }
        newer = older;
        after.clear();
    }
    Ok((count, out, if whole { 0 } else { newer }))
}

impl<D: BlockDevice + Clone> Service<D> {
    /// The service over an open pool, with no session.
    pub fn new(mut fs: Fs<D>, config: Config) -> Self {
        // The service's heap is bounded.
        fs.set_cache_limit(nacre_fs::CACHE_BYTES);
        fs.set_give_up_runs(crate::open::GIVE_UP_RUNS);
        Self {
            fs: Some(fs),
            config,
            sessions: [const { None }; SESSIONS],
            ledger: ledger::Ledger::default(),
            generation: 1,
            nonce: 0,
            derived: Vec::new(),
            derived_made: 0,
            instance: 0,
            last_checkpoint: 0,
            last_retention: 0,
            unproven: false,
            parked: Vec::new(),
            orphans: Vec::new(),
            owed: None,
            detached: false,
            interrupted: None,
            loss_read_only: false,
            reopened_flushed: true,
            alarm: false,
            stamp: Stamp::default(),
            time_said: TimeSaid::default(),
            lost_at: None,
            hold: false,
            changed: false,
            pace: strand::Pace::default(),
            naming: Default::default(),
            written_at_start: 0,
        }
    }

    /// A stick's pool (`docs/design-pearl-sticks.md` 7.1, (a) 5): until a change is made in this service's time, the service writes nothing by itself: no
    /// retention pass, no checkpoint, and a `SYNC` answers `OK` without one. "Untouched" is since this service started, not since the pool was opened
    /// (a pool opened again after a failed checkpoint was not flushed before its open). Before any session is opened.
    #[must_use]
    pub fn hold_until_change(mut self) -> Self {
        self.hold = true;
        self.written_at_start = self.fs.as_ref().map_or(0, |fs| fs.written().total());
        self
    }

    /// Whether the pool has a change, or anything was written to its drive since this service started. A request that is refused can write too: what
    /// waits in the pool is made free for it first, which takes the pool over (`docs/filesystem-format.md` 7.3).
    fn touched(&self) -> bool {
        self.fs.as_ref().is_some_and(|fs| fs.unsaved() || fs.written().total() != self.written_at_start)
    }

    /// Remembers a change before anything can drop the pool for a reopen: a reopened pool has nothing unsaved and no checkpoints, and would look
    /// as if none was made. Called where a request has run and before its checkpoint is settled, and before a group's.
    fn latch(&mut self) {
        if self.hold && !self.changed && self.touched() {
            self.changed = true;
        }
    }

    /// Whether a held pool has had no change since this service started.
    pub fn untouched(&self) -> bool {
        self.hold && !self.changed && self.fs.is_some() && !self.touched()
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

    /// The pool's last checkpoint, 0 if there is no pool.
    pub fn pool_sequence(&self) -> u64 {
        self.fs.as_ref().map_or(0, |fs| fs.info().sequence)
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
        if grant == 0 || grant & SESSION_BADGE != 0 || grant == proto::REWIRE_BADGE {
            return Err(status::DENIED);
        }
        if self.detached {
            return Err(status::FULL);
        }
        if version != proto::VERSION {
            return Err(status::VERSION);
        }
        if self.fs.is_none() {
            return Err(status::FAILED);
        }
        // A derived grant has one session at a time: a new one takes the old
        // one's place, so that its holder cannot take every place.
        let derived = grant & DERIVED_BADGE != 0;
        if derived && !self.derived.iter().any(|d| d.badge == grant) {
            return Err(status::DENIED);
        }
        let held = self.sessions.iter().position(|s| derived && s.as_ref().is_some_and(|s| s.grant == grant));
        let of_derived = |s: &Option<Session>| s.as_ref().is_some_and(|s| s.grant & DERIVED_BADGE != 0);
        // Their share of the places is used up: only one of theirs that is
        // idle makes room.
        let share_used = derived && held.is_none() && self.sessions.iter().filter(|s| of_derived(s)).count() >= DERIVED_SESSIONS;
        let free = self.sessions.iter().position(Option::is_none).filter(|_| !share_used);
        let slot = match held.or(free) {
            Some(slot) => slot,
            None => {
                let idlest = (0..SESSIONS)
                    .filter(|&slot| !share_used || of_derived(&self.sessions[slot]))
                    .min_by_key(|&slot| self.sessions[slot].as_ref().map_or(0, |s| s.used));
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
        let mut handles = vec![None; HANDLES];
        let roots = match self.derived.iter().find(|d| derived && d.badge == grant) {
            Some(derived) => {
                for (place, root) in handles.iter_mut().zip(&derived.roots) {
                    *place = Some(*root);
                }
                derived.roots.len()
            }
            None => {
                let rights = Rights((grant & u64::from(Rights::ALL.0)) as u16);
                handles[ROOT_HANDLE as usize - 1] = Some(fs.root().derive(rights));
                1
            }
        };
        // The nonce never wraps into the instance's bits: used up, no more sessions.
        if self.nonce + 1 >= 1 << NONCE_BITS {
            return Err(status::FULL);
        }
        self.nonce += 1;
        let badge = SESSION_BADGE | self.instance << INSTANCE_SHIFT | self.nonce << NONCE_SHIFT | slot as u64;
        self.sessions[slot] = Some(Session {
            maps: demand::Maps::default(),
            badge,
            grant,
            used: now,
            handles,
            roots,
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

    /// The grant the session in `slot` is of.
    pub fn grant_of(&self, slot: usize) -> Option<u64> {
        self.sessions.get(slot)?.as_ref().map(|s| s.grant)
    }

    /// Every grant that sessions of the grant `by` made ends, with its
    /// sessions: whoever made them is gone. Answers the places closed, bit `n`
    /// for the place `n`.
    pub fn end_made_by(&mut self, by: u64) -> u8 {
        let mut closed = 0;
        while let Some(at) = self.derived.iter().position(|d| d.by == by) {
            closed |= self.end_derived(at);
        }
        closed
    }

    fn end_derived(&mut self, at: usize) -> u8 {
        let grant = self.derived.remove(at).badge;
        let mut closed = 0;
        for slot in 0..SESSIONS {
            if self.sessions[slot].as_ref().is_some_and(|s| s.grant == grant) {
                self.close(slot);
                closed |= 1 << slot;
            }
        }
        self.ledger.forget(grant);
        closed
    }

    /// The program could not give the capability of the derived grant of
    /// `badge` to whoever asked: the grant is gone again.
    pub fn forget_derived(&mut self, badge: u64) {
        self.derived.retain(|d| d.badge != badge);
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

    /// How long after the last checkpoint the next is made if nobody asks for one:
    /// never sooner than the gap.
    fn checkpoint_within(&self) -> u64 {
        if self.ledger.early { self.config.checkpoint_gap } else { self.config.checkpoint_every }
    }

    /// When `tick` next has something to do.
    pub fn next_deadline(&self, now: u64) -> u64 {
        let mut at = self.last_retention + self.config.retention_every;
        if self.fs.as_ref().is_some_and(|fs| fs.unsaved()) {
            at = at.min(self.last_checkpoint + self.checkpoint_within());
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
        (self.stamp, self.time_said) = (clock.stamp, clock.time);
        for session in self.sessions.iter_mut().flatten() {
            session.txns.retain(|open| now.saturating_sub(open.born) < self.config.txn_age);
        }
        if self.detached {
            return;
        }
        let within = self.checkpoint_within();
        self.latch();
        let Some(fs) = self.fs.as_mut() else { return };
        fs.set_time(clock.stamp);
        fs.set_time_kind(clock.time);
        let held = self.hold && !self.changed;
        let before = fs.checkpointed();
        // What parked requests wait for is made and answered by `flush`, no later:
        // made here, they would wait for another gap.
        if self.parked.is_empty() && fs.unsaved() && now.saturating_sub(self.last_checkpoint) >= within {
            let _ = fs.checkpoint();
        }
        if now.saturating_sub(self.last_retention) >= self.config.retention_every {
            // Also when the pass is held: the deadline of the next one moves on, or the program would wake every 10 ms.
            self.last_retention = now;
            if !held {
                // What a pass drops is durable at the next checkpoint.
                let _ = fs.apply_retention(clock.wall, self.config.retention_share);
            }
        }
        self.settle(before, now);
    }

    /// After anything that may have made a checkpoint or failed the pool;
    /// `before` is [`Fs::checkpointed`] as it was. Taking the pool over after
    /// an opening does not count: it proves nothing of the data area. Nor does one
    /// that made room within a request that then failed: on a nearly full pool
    /// with bad blocks there would be one each time, and no end to it.
    /// Says whether the pool had failed and was opened again.
    fn settle(&mut self, before: u64, now: u64) -> bool {
        let Some(fs) = self.fs.as_ref() else { return false };
        let info = fs.info();
        if fs.checkpointed() != before {
            self.last_checkpoint = now;
            self.unproven &= info.failed;
        }
        if info.failed {
            // The driver is gone, not the pool: opening it again on the same
            // device would only fail and lose what a new driver can read.
            if self.note_loss() {
                return true;
            }
            self.recover();
        }
        info.failed
    }

    /// Whether the driver is gone; then the service waits for another.
    fn note_loss(&mut self) -> bool {
        let Some(fs) = self.fs.as_ref().filter(|fs| fs.devices().any(D::lost)) else { return false };
        let info = fs.info();
        self.detached = true;
        self.loss_read_only = info.read_only;
        self.lost_at = Some((info.pool, info.sequence));
        true
    }

    /// Whether the driver was lost under the pool and nothing is done until
    /// [`Service::rewire`].
    pub fn detached(&self) -> bool {
        self.detached
    }

    /// The request the loss interrupted, once: the program answers it after
    /// the rewire ([`Service::resolve`]).
    pub fn take_interrupted(&mut self) -> Option<Interrupted> {
        self.interrupted.take()
    }

    /// The pool put on a new device: the driver was replaced
    /// (`docs/restart-w2.md`). The pool is opened again in place, as after a
    /// failure (F-20), and for the same reasons: the generation goes up, open
    /// transactions and maps are gone, sessions and handles stay, and what was
    /// acknowledged and not durable is lost, which `SYNC` then says. It is not
    /// marked `unproven`: a driver's end is not the pool's fault, so two
    /// quick ends of the driver do not make the pool read-only for good. The
    /// pool is opened read-only if the device says it takes no writes. The
    /// pool that was open is dropped, writing nothing.
    ///
    /// # Errors
    /// The pool did not open, or the reopens of this instance are used up;
    /// the service then has no pool and answers `FAILED`.
    ///
    /// `flushed`: the new device was flushed before this call, or has no
    /// volatile cache. If not (a read-only device is not flushed), what the
    /// pool reads may be in a volatile cache a power cut takes away, and a
    /// durable commit is then never answered `OK` from it.
    pub fn rewire(&mut self, device: D, flushed: bool) -> Result<(), RewireError> {
        self.rewire_parts(vec![device], flushed)
    }

    /// [`Service::rewire`] of a volume of several parts: a new device for each.
    pub fn rewire_parts(&mut self, devices: Vec<D>, flushed: bool) -> Result<(), RewireError> {
        // A pool that was read-only (a failure it did not survive, a root
        // that did not read, the supervisor's latch) stays read-only on a
        // device that takes writes; one that was writable follows a device
        // that takes none. `loss_read_only` is what it was when the driver
        // went, if the pool itself is gone.
        let was_read_only = self.fs.as_ref().map_or(self.loss_read_only, |fs| fs.info().read_only);
        // The pool the new device must hold: this one, at the checkpoint it had
        // when the driver went or later.
        let expected = self.lost_at.take().or_else(|| self.fs.as_ref().map(|fs| (fs.info().pool, fs.info().sequence)));
        self.fs = None;
        self.detached = false;
        self.interrupted = None;
        if self.generation & u64::from(u32::MAX) == u64::from(u32::MAX) {
            self.lost_at = expected;
            self.detached = true;
            return Err(RewireError::Exhausted);
        }
        // A parked request of the opening the driver went under is of the one
        // after the rewire (its pool is the same one, read again); one of an
        // opening that was already gone (generation 0) stays so.
        let before = self.generation;
        self.generation += 1;
        for p in &mut self.parked {
            if p.generation == before {
                p.generation = self.generation;
            }
        }
        for session in self.sessions.iter_mut().flatten() {
            session.txns.clear();
            session.maps.clear();
        }
        // Which device takes no writes is for the opening to judge: a
        // partition that is no part of the volume keeps it from none.
        self.reopened_flushed = flushed;
        match Fs::open_parts(devices, OpenOptions { read_only: was_read_only, ..crate::open::options() }) {
            Ok(fs) => {
                let info = fs.info();
                self.loss_read_only = info.read_only;
                if expected.is_some_and(|(pool, sequence)| info.pool != pool || info.sequence < sequence) {
                    // Nothing is served from it, and nothing is written to it
                    // (the pool is dropped as it is).
                    self.alarm = true;
                    self.loss_read_only = true;
                    self.lost_at = expected;
                    // No pool is open: the service is still waiting for a
                    // driver, so that a second `REWIRE` is not probed against
                    // the one that just failed.
                    self.detached = true;
                    return Err(RewireError::NotThePool);
                }
                self.fs = Some(fs);
                self.bound_pool();
                self.forget_unmade();
                Ok(())
            }
            Err(error) => {
                self.loss_read_only = true;
                self.lost_at = expected;
                self.detached = true;
                Err(RewireError::Open(error))
            }
        }
    }

    /// The bytes of the heap the open transactions of a session hold, for the
    /// test of the budget.
    #[doc(hidden)]
    pub fn transactions_hold(&self, slot: usize) -> u64 {
        self.sessions[slot].as_ref().map_or(0, |session| session.txns.iter().map(|open| open.txn.held()).sum())
    }

    /// Whether a request was resolved against a pool older than the one it
    /// began on; once.
    pub fn take_alarm(&mut self) -> bool {
        core::mem::take(&mut self.alarm)
    }

    /// The answer to a request the loss interrupted, once the pool is open
    /// again (`attach::resolve`): a read is run once more (`attempts` 0), a
    /// durable commit says whether it landed, and nothing else is ever
    /// answered `OK` or run again. `buffer` holds the request's bytes, as
    /// for [`Service::request`], and takes the answer's.
    pub fn resolve(&mut self, interrupted: Interrupted, attempts: u8, buffer: &mut [u8], clock: &Clock) -> Reply {
        let fail = |status| Reply { status, words: [0; 4], out: 0 };
        let Some(fs) = self.fs.as_mut() else { return fail(status::FAILED) };
        let after = fs.info().sequence;
        if !interrupted.ran {
            return self.request(interrupted.slot, interrupted.label, interrupted.words, buffer, clock);
        }
        let facts = attach::Facts { before: interrupted.before, after, target: interrupted.target, flushed: self.reopened_flushed };
        match attach::resolve(interrupted.label, attempts, facts) {
            Resolution::Rerun => self.request(interrupted.slot, interrupted.label, interrupted.words, buffer, clock),
            Resolution::Aborted => fail(status::ABORTED),
            Resolution::Failed => fail(status::FAILED),
            Resolution::Inconsistent => {
                self.alarm = true;
                fail(status::FAILED)
            }
            Resolution::Landed => {
                if !self.make_durable() {
                    return fail(status::FAILED);
                }
                let Some(fs) = self.fs.as_mut() else { return fail(status::FAILED) };
                match fs.commit_info(after) {
                    Ok(info) if buffer.len() >= ID_BYTES => {
                        buffer[..ID_BYTES].copy_from_slice(&info.id[..ID_BYTES]);
                        Reply { status: status::OK, words: [0, 0, after, self.generation], out: ID_BYTES }
                    }
                    _ => fail(status::FAILED),
                }
            }
        }
    }

    /// The pool failed (F3 review, F-20). It is opened again in place, once:
    /// the generation goes up, every open transaction is aborted, handles
    /// stay (an object's id does not change), and what was acknowledged and
    /// not durable is lost, which `SYNC` then says. If that open is refused,
    /// or the pool fails again before a checkpoint has succeeded, it is
    /// opened read-only; if that fails too, every request answers `FAILED`
    /// until the service is started again.
    // Out of line: it opens a pool, a large frame that the ordinary request
    // path does not pay for.
    #[inline(never)]
    fn recover(&mut self) {
        let Some(fs) = self.fs.take() else { return };
        let was_read_only = fs.info().read_only;
        let at = (fs.info().pool, fs.info().sequence);
        // A pool that was read-only stays so: the device under it may take
        // writes again (a rewire), and that changes nothing.
        let read_only = self.unproven || was_read_only;
        let (generation, unproven) = (self.generation, self.unproven);
        // Of every part.
        let devices = fs.into_devices();
        let spare = devices.clone();
        let probe = devices.clone();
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
        let only_reading = OpenOptions { read_only: true, ..crate::open::options() };
        self.fs = if read_only {
            Fs::open_parts(devices, only_reading).ok()
        } else {
            Fs::open_parts(devices, crate::open::options()).or_else(|_| Fs::open_parts(spare, only_reading)).ok()
        };
        // A drive that now shows no trace of the checkpoint the pool was at
        // (both copies of its root record read wrong) shows an older pool.
        // That checkpoint is one that was durable, or one the opening only
        // read, which nothing has flushed since. Nothing is served from the
        // older pool and nothing more is written to it, as after a rewire. A
        // newest root that is there with trees that do not read is the other
        // case: the older one is then served, read-only, and says so.
        if self.fs.as_ref().is_some_and(|fs| {
            let info = fs.info();
            (info.pool, info.rolled_back_from.unwrap_or(info.sequence) >= at.1) != (at.0, true)
        }) {
            self.fs = None;
        }
        self.bound_pool();
        if self.fs.is_none() {
            // A rewire holds a new drive to this.
            self.lost_at = Some(at);
        }
        if probe.iter().any(D::lost) {
            // The first failure was a time-out, and the driver was found gone
            // only by these reads (a new instance answering the old one's
            // session `INVALID`). It is the driver's loss, not the pool's
            // fault: the pool is as it was, waiting for the rewire.
            self.fs = None;
            self.generation = generation;
            self.unproven = unproven;
            self.detached = true;
            self.loss_read_only = was_read_only;
            self.lost_at = Some(at);
        } else if self.fs.is_none() {
            // Nothing is left to ask what it was.
            self.loss_read_only |= read_only;
        }
        self.forget_unmade();
    }

    /// After the pool was opened again. A handle to an object made and never
    /// written must not come to name the next object, which gets its number:
    /// it names nothing from here on, and answers `REMOVED`.
    fn forget_unmade(&mut self) {
        let Some(fs) = self.fs.as_ref() else { return };
        // A pool that takes no changes gives no number again, and may be an
        // older one that a later rewire leaves behind.
        if fs.info().read_only {
            return;
        }
        let sessions = self.sessions.iter_mut().flatten().flat_map(|s| s.handles.iter_mut().flatten());
        for handle in sessions.chain(self.derived.iter_mut().flat_map(|d| d.roots.iter_mut())) {
            if !fs.has_made(handle) {
                *handle = handle.gone();
            }
        }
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
        // Not while the driver is lost: the group waits for the rewire.
        (!self.parked.is_empty() && !self.detached).then(|| group::due(self.last_checkpoint, self.config.checkpoint_gap))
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
        if self.detached || self.parked.is_empty() {
            // Nothing touches a pool whose driver is gone; the group waits.
            return Vec::new();
        }
        let (parked, stale): (Vec<Parked>, Vec<Parked>) =
            core::mem::take(&mut self.parked).into_iter().partition(|p| p.generation == self.generation);
        // Members of an opening that is gone are answered now, before the
        // checkpoint: it is not theirs (it may be the same number as their
        // target, made for another request).
        let mut answered: Vec<Flushed> = stale.into_iter().map(|p| self.refused_stale(p)).collect();
        if parked.is_empty() {
            return answered;
        }
        self.latch();
        let outcome = match self.fs.as_mut() {
            None => Err(status::FAILED),
            Some(fs) => {
                (self.stamp, self.time_said) = (clock.stamp, clock.time);
                fs.set_time(clock.stamp);
                fs.set_time_kind(clock.time);
                let before = fs.checkpointed();
                let result = fs.checkpoint();
                if self.settle(before, clock.monotonic) {
                    if self.detached {
                        // The driver went under the checkpoint: whether it
                        // landed is for the pool after the rewire to say, for
                        // every member of the group ([`Self::resolve_parked`]).
                        self.parked = parked;
                        return answered;
                    }
                    // The pool failed and was opened again: none of it is there.
                    Err(status::FAILED)
                } else {
                    result.map_err(status_of)
                }
            }
        };
        answered.extend(parked.into_iter().map(|p| self.answer(p, outcome)));
        answered
    }

    /// After a rewire: every parked request, resolved by what the reopened
    /// pool holds, by the rules of `attach::resolve` for a durable commit.
    /// `OK` only if the pool's head is exactly the checkpoint the request was
    /// waiting for (and the device was flushed): then it is in the pool, and
    /// is answered as if the checkpoint had been made, with the new
    /// generation. A pool one checkpoint short of it did not get the request:
    /// `ABORTED`. Anything else, `FAILED`: when in doubt, never `OK`. A
    /// request is never applied again.
    pub fn resolve_parked(&mut self) -> Vec<Flushed> {
        let parked = core::mem::take(&mut self.parked);
        let after = self.fs.as_ref().map(|fs| fs.info().sequence);
        let (generation, flushed) = (self.generation, self.reopened_flushed);
        let resolve = |p: &Parked| match after {
            None => Resolution::Failed,
            Some(after) => attach::resolve(
                op::COMMIT | DURABLE,
                0,
                attach::Facts { before: p.before, after, target: Some(p.target), flushed },
            ),
        };
        // Before anything is answered `OK` from the pool read here: a root of
        // this opening, flushed (`Fs::open`).
        let durable = parked.iter().any(|p| p.generation == generation && resolve(p) == Resolution::Landed)
            && self.make_durable();
        parked
            .into_iter()
            .map(|p| {
                if p.generation != generation {
                    return self.refused_stale(p);
                }
                match resolve(&p) {
                    Resolution::Landed if !durable => self.refused(p, status::FAILED),
                    Resolution::Landed => self.answer_landed(p, after.unwrap_or(0)),
                    // `SYNC` says `LOST` of what was acknowledged and is not
                    // durable (`op::SYNC`); the others were not made: `ABORTED`.
                    Resolution::Aborted if p.owed == Owed::Sync => self.refused(p, status::LOST),
                    Resolution::Aborted => self.refused(p, status::ABORTED),
                    Resolution::Inconsistent => {
                        // Older than the request began on is an alarm; a pool
                        // that is past the checkpoint it waited for (another
                        // checkpoint came between) is only not known to hold
                        // it by the strict rule: `FAILED`, in doubt.
                        self.alarm |= after.is_some_and(|after| after < p.before);
                        self.refused(p, status::FAILED)
                    }
                    Resolution::Rerun | Resolution::Failed => self.refused(p, status::FAILED),
                }
            })
            .collect()
    }

    /// Has the pool write and flush what it takes for its answers to be
    /// durable ([`Fs::durable_pending`]), with no request behind it. Says
    /// whether they now are.
    fn make_durable(&mut self) -> bool {
        self.latch();
        let Some(fs) = self.fs.as_mut() else { return false };
        fs.set_time(self.stamp);
        fs.set_time_kind(self.time_said);
        let before = fs.checkpointed();
        let made = fs.checkpoint();
        !self.settle(before, self.last_checkpoint) && made.is_ok()
    }

    /// The supervisor ends this service for a stick that is to be taken out (`docs/design-pearl-sticks.md` 7.1, (b) 1): what the pool holds is made
    /// durable, or said not to need it. `generation` as `SYNC` takes it: the service's own, or 0 for "as it is now". The calls parked for a group
    /// checkpoint are answered by the caller first ([`Service::flush`]).
    pub fn quiesce(&mut self, generation: u64) -> Quiesced {
        if generation != 0 && generation != self.generation {
            return Quiesced::Lost;
        }
        self.latch();
        let Some(fs) = self.fs.as_ref() else { return Quiesced::Lost };
        if fs.info().read_only {
            return Quiesced::TakesNoWrites;
        }
        if self.untouched() {
            return Quiesced::Untouched;
        }
        if self.make_durable() { Quiesced::Durable } else { Quiesced::Lost }
    }

    /// The partition `device` becomes a part of the pool while sessions are open
    /// (`docs/design-strands.md` 4 and 7.1). Nothing of theirs changes, nor the
    /// generation: the pool is not opened again. The calls parked for a group
    /// checkpoint are answered by the caller first ([`Service::flush`]).
    ///
    /// A failure to write to the partition before the checkpoint that joins is
    /// not the pool's. One in that checkpoint is, and then the pool is opened
    /// again with the partition beside it, which finds out whether it is a part;
    /// or the driver is gone, and the rewire finds out.
    // Out of line, as [`Self::recover`].
    #[inline(never)]
    pub fn join(&mut self, device: D, id: [u8; 16]) -> Joined {
        self.latch();
        let Some(fs) = self.fs.as_mut().filter(|_| !self.detached) else { return Joined::Failed };
        if fs.info().read_only {
            return Joined::ReadOnly;
        }
        fs.set_time(self.stamp);
        fs.set_time_kind(self.time_said);
        let (before, parts, here) = (fs.checkpointed(), fs.parts().len(), fs.partitions().count());
        let made = fs.join(device, id);
        let holds = fs.partitions().count() > here;
        let failed = self.settle(before, self.last_checkpoint);
        // The pool was changed in this service's time.
        self.changed = true;
        match made {
            Ok(_) => {
                self.bound_pool();
                Joined::Done
            }
            // The pool was opened again and has it. That root was only read: it
            // may be one that the drive gave up with a flush that failed, and
            // another has to be written before this is said.
            Err(_) if holds && self.more_parts(parts) && self.make_durable() && self.more_parts(parts) => Joined::Done,
            Err(_) if holds => Joined::Unknown,
            Err(_) if failed => Joined::Failed,
            Err(error) => nacre_fs::join::reason(&error).map_or(Joined::Failed, Joined::Refused),
        }
    }

    /// Whether the pool is open and has more than `parts` parts.
    fn more_parts(&self, parts: usize) -> bool {
        !self.detached && self.fs.as_ref().is_some_and(|fs| fs.parts().len() > parts)
    }

    /// A parked request of an opening of the pool that is gone: what it did is
    /// not in the pool. `SYNC` says `LOST` of what was acknowledged and is not
    /// durable; the others `FAILED`.
    fn refused_stale(&mut self, parked: Parked) -> Flushed {
        let status = if parked.owed == Owed::Sync { status::LOST } else { status::FAILED };
        self.refused(parked, status)
    }

    /// A parked request answered without the checkpoint it waited for.
    fn refused(&mut self, parked: Parked, status: u32) -> Flushed {
        self.release_handle(&parked);
        Flushed { ticket: parked.ticket, slot: parked.slot, reply: Reply { status, words: [0; 4], out: 0 }, bytes: [0; ID_BYTES] }
    }

    /// A create that did not become durable: the handle it was given names
    /// nothing (a pool opened again keeps handles).
    fn release_handle(&mut self, parked: &Parked) {
        if parked.handle == 0 {
            return;
        }
        if let Some(session) = self.sessions.get_mut(parked.slot).and_then(Option::as_mut) {
            if let Some(place) = session.handles.get_mut(parked.handle as usize - 1) {
                *place = None;
            }
        }
    }

    /// What a parked request is told, given the checkpoint's outcome.
    fn answer(&mut self, parked: Parked, outcome: Result<u64, u32>) -> Flushed {
        match outcome {
            _ if parked.generation != self.generation => self.refused_stale(parked),
            _ if self.fs.is_none() => self.refused(parked, status::FAILED),
            Err(status) => self.refused(parked, status),
            Ok(sequence) => self.answer_landed(parked, sequence),
        }
    }

    /// The answer of a request the pool now holds, durable at `sequence`.
    fn answer_landed(&mut self, parked: Parked, sequence: u64) -> Flushed {
        let generation = self.generation;
        let Some(fs) = self.fs.as_mut() else { return self.refused(parked, status::FAILED) };
        let mut bytes = [0u8; ID_BYTES];
        let mut words = parked.words;
        words[3] = generation;
        let reply = match parked.owed {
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
                    Err(error) => return self.refused(parked, status_of(error)),
                }
            }
        };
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
        self.pace.request(clock.monotonic);
        self.tick(clock);
        if self.sessions.get(slot).is_none_or(Option::is_none) {
            return fail(status::NO_SESSION);
        }
        if label & OP_MASK == op::CLOSE {
            self.close(slot);
            return fail(status::OK);
        }
        if label == op::UNDERIVE {
            return Submitted::Done(self.underive(slot, words[0], clock.monotonic, buffer));
        }
        if self.detached {
            // The periodic work, just now, found the driver gone: this request
            // has not begun, and is kept to run after the rewire.
            if self.interrupted.is_none() {
                self.interrupted = Some(Interrupted { slot, label, words, before: 0, target: None, ran: false });
            }
            return fail(status::FAILED);
        }
        let Some(fs) = self.fs.as_mut() else {
            return fail(status::FAILED);
        };
        fs.set_time(clock.stamp);
        fs.set_time_kind(clock.time);
        fs.clear_commit_target();
        let (before, checkpointed) = (fs.info().sequence, fs.checkpointed());
        self.owed = None;
        let result = self.run(slot, label, words, input, buffer, clock, ticket.is_some());
        self.latch();
        let result = self.bounded(slot, label, words, result);
        self.latch();
        let owed = self.owed.take();
        // Before the pool is looked at again: it may be dropped for a reopen.
        let target = self.fs.as_ref().and_then(|fs| fs.commit_target());
        // A read does not go through `mutate`, so a device error there has
        // not failed the pool yet. It takes the same path as a failed write,
        // but for a block that does not read: that is damage of what it
        // holds, and nothing in memory is half done for it. Where a change
        // met it, or a write that the read handed over failed, the core has
        // failed the pool itself.
        if matches!(result, Err(Stop::Fs(error @ Error::Device(_))) if !unread(error)) {
            if let Some(fs) = self.fs.as_mut() {
                fs.fail();
            }
        }
        if self.settle(checkpointed, clock.monotonic) {
            if self.detached {
                // The driver went under it: the program keeps the request and
                // answers it after the rewire.
                self.interrupted = Some(Interrupted { slot, label, words, before, target, ran: true });
            }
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
                if self.fs.as_ref().is_some_and(|fs| !fs.durable_pending()) {
                    let parked = Parked { ticket, slot, generation: self.generation, owed, words, handle, before, target: 0 };
                    let sequence = self.fs.as_ref().map_or(0, |fs| fs.info().sequence);
                    let flushed = self.answer(parked, Ok(sequence));
                    buffer[..flushed.reply.out].copy_from_slice(&flushed.bytes[..flushed.reply.out]);
                    return Submitted::Done(flushed.reply);
                }
                let target = self.fs.as_ref().map_or(0, |fs| fs.info().sequence) + 1;
                self.parked.push(Parked { ticket, slot, generation: self.generation, owed, words, handle, before, target });
                Submitted::Parked
            }
            Err(Stop::Status(status)) => fail(status),
            // The pool stands, or the lines above had answered.
            Err(Stop::Fs(error)) if unread(error) => fail(status::CORRUPT),
            Err(Stop::Fs(error)) => fail(status_of(error)),
        }
    }

    /// `UNDERIVE`: nothing of the pool is touched, so it is done also while
    /// the pool cannot be reached.
    fn underive(&mut self, slot: usize, grant: u64, now: u64, buffer: &mut [u8]) -> Reply {
        let fail = |status| Reply { status, words: [0; 4], out: 0 };
        let Some(session) = self.sessions.get_mut(slot).and_then(Option::as_mut) else {
            return fail(status::NO_SESSION);
        };
        session.used = now;
        let by = session.grant;
        let Some(at) = self.derived.iter().position(|d| d.badge == grant && d.by == by) else {
            return fail(status::NOT_FOUND);
        };
        let out = match &self.derived[at].others {
            Some(others) => {
                buffer[..FILTER_BYTES].copy_from_slice(&others.0);
                FILTER_BYTES
            }
            None => 0,
        };
        self.end_derived(at);
        Reply { status: status::OK, words: [out as u64, 0, 0, self.generation], out }
    }

    /// `result`, unless the transaction the request was in now holds more
    /// than it may: then it is aborted and the request answers `FULL`. Asked
    /// after every request in one, since a read and a refusal are noted in it
    /// too. A request holds little more than its own answer before this.
    fn bounded(&mut self, slot: usize, label: u32, words: [u64; 4], result: Result<([u64; 4], usize), Stop>) -> Result<([u64; 4], usize), Stop> {
        // `COMPARE` names its transaction in the third word, and says so in
        // the last.
        let compares = label & OP_MASK == op::COMPARE && words[3] & crate::changes::IN_TXN != 0;
        let id = if compares { words[2] } else { words[1] };
        let in_txn = compares || matches!(label & OP_MASK, op::LOOKUP..=op::TRUNCATE | op::SET_NEVER_PURGE | op::LIST_STAT);
        if !in_txn || id == 0 {
            return result;
        }
        let held = |session: &Session| -> u64 { session.txns.iter().map(|open| open.txn.held()).sum() };
        let Some(session) = self.sessions[slot].as_ref() else { return result };
        let Some(open) = session.txns.iter().find(|open| open.id == id) else { return result };
        let (items, bytes) = open.txn.size();
        let share = self.config.txn_share;
        let over = items > TXN_ITEMS
            || bytes + open.txn.noted() > self.config.txn_bytes
            || (held(session) > share
                && self.sessions.iter().flatten().map(|s| held(s).saturating_sub(share)).sum::<u64>() > self.config.txn_shared);
        if !over {
            return result;
        }
        if let Some(session) = self.sessions[slot].as_mut() {
            session.take(id)?;
            // The handle the answer would have named was never given out.
            if let Ok((words, _)) = result
                && matches!(label & OP_MASK, op::LOOKUP | op::CREATE)
            {
                session.handles[words[0] as usize - 1] = None;
            }
        }
        // What is wrong with the pool is still what is said.
        match result {
            Err(Stop::Fs(error)) if !harmless(error) => Err(Stop::Fs(error)),
            _ => refuse(status::FULL),
        }
    }

    /// For a pool opened again.
    fn bound_pool(&mut self) {
        if let Some(fs) = &mut self.fs {
            fs.set_cache_limit(nacre_fs::CACHE_BYTES);
            fs.set_give_up_runs(crate::open::GIVE_UP_RUNS);
        }
    }

    /// Where the open transactions began, as the session in `slot` sees them.
    fn open_since(&self, slot: usize, now: u64) -> OpenSince {
        let mut open = OpenSince::default();
        let earlier = |known: Option<u64>, began: u64| Some(known.map_or(began, |k| k.min(began)));
        for (place, session) in self.sessions.iter().enumerate() {
            open.live[place] = session.as_ref().map_or(0, |s| s.grant);
            for t in session.iter().flat_map(|s| &s.txns) {
                let began = t.txn.began();
                if place == slot {
                    open.own = earlier(open.own, began);
                    continue;
                }
                open.others = earlier(open.others, began);
                if now.saturating_sub(t.born) < self.config.txn_kept {
                    open.kept = earlier(open.kept, began);
                }
            }
        }
        open
    }

    fn run(&mut self, slot: usize, label: u32, words: [u64; 4], input: usize, buffer: &mut [u8], clock: &Clock, grouping: bool) -> Result<([u64; 4], usize), Stop> {
        let generation = self.generation;
        let flags = self.flags();
        let open = self.open_since(slot, clock.monotonic);
        let progress = (label & OP_MASK == op::PARTS).then(|| self.progress(clock.monotonic)).flatten().unwrap_or_default();
        let ledger = &mut self.ledger;
        let (derived, derived_made, instance) = (&mut self.derived, &mut self.derived_made, self.instance);
        let (Some(fs), Some(session)) = (self.fs.as_mut(), self.sessions[slot].as_mut()) else {
            return refuse(status::NO_SESSION);
        };
        ledger.begin(fs, session.grant, open);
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
                        ledger.admit(fs, &mut own)?;
                        let sequence = ledger.commit(fs, own, durability)?;
                        if wants && grouping {
                            self.owed = Some(Owed::Change);
                        }
                        (out, sequence)
                    }
                    Some($txn) => {
                        // Its own function, so that a `?` of the body comes
                        // back here, where a half-done transaction is given up.
                        let out: Result<_, Stop> = (|$fs: &mut Fs<D>, $txn: &mut Txn| $body)(&mut *fs, &mut *$txn);
                        match out {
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
        compare::note(fs, session, derived, label, words, buffer, input);
        match label & OP_MASK {
            op::MAP..=op::UNMAP => {
                let (result, output) = session.demand(fs, ledger, label, words, buffer)?;
                Ok(([result[0], result[1], result[2], generation], output))
            }
            // What a program that was handed folders has no use for.
            op::INFO | op::VOLUME | op::PARTS | op::UNREAD if session.grant & DERIVED_BADGE != 0 => refuse(status::DENIED),
            op::PARTS => {
                let leaving = fs.separation();
                let mut end = 0;
                for ((id, device, state), out) in fs.partitions().zip(buffer.chunks_exact_mut(PART_BYTES)) {
                    let left = leaving.filter(|separation| separation.part == id).map_or(0, |separation| separation.left);
                    let progress = if leaving.is_some_and(|separation| separation.part == id) { progress } else { Progress::default() };
                    let state = state.map_or(0, |state| state as u64);
                    out.copy_from_slice(&PartLine { id, place: device.place(), blocks: device.info().blocks, left, state, progress }.encode());
                    end += PART_BYTES;
                }
                let info = fs.info();
                Ok(([end as u64, info.free_blocks, info.data_blocks, generation], end))
            }
            op::UNREAD => {
                let (of, naming) = &mut self.naming;
                let (state, end) = strand::name_unread(fs, naming, core::mem::replace(of, generation) != generation, a, buffer)?;
                Ok(([end as u64, state, fs.unread_mark(), generation], end))
            }
            op::INFO => Ok(([generation, fs.head(), fs.info().free_blocks, flags], 0)),
            op::VOLUME => {
                // A name is at most a record's, far less than the buffer.
                let name = fs.volume_name().as_bytes();
                let end = 16 + name.len();
                let Some(out) = buffer.get_mut(..end) else {
                    return refuse(status::TOO_LARGE);
                };
                out[..16].copy_from_slice(&fs.info().pool);
                out[16..].copy_from_slice(name);
                // A pool holds one volume today, and it is number 0.
                Ok(([end as u64, 0, fs.given_up_for_room(), generation], end))
            }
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
                // A program cannot pin the pool full for good.
                if marks & mark::NEVER_PURGE != 0 && session.grant & DERIVED_BADGE != 0 {
                    return refuse(status::DENIED);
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
                compare::made(session, derived, b, made.id());
                done(session.keep(made)?, sequence)
            }
            op::REMOVE => {
                let name = String::from(text(&buffer[..input])?);
                let dir = session.handle(a)?;
                if b == 0 {
                    // A file of many chunks is shortened first, in changes of
                    // their own: one that held them all would take more
                    // memory than there is, and is refused.
                    // What is wrong with the request is said by the change below.
                    if let Ok(Some((file, cuts))) = fs.cuts_of_removed(None, &dir, &name, PIECE_CHUNKS)
                        && !cuts.is_empty()
                    {
                        for &cut in cuts.iter().rev() {
                            piece(fs, ledger, (session.grant, open), &file, cut)?;
                        }
                        settle_pieces(fs, ledger, (session.grant, open))?;
                    }
                } else if let Some(txn) = session.txn(b)?
                    && matches!(fs.cuts_of_removed(Some(txn), &dir, &name, TXN_ITEMS), Ok(Some((_, cuts))) if !cuts.is_empty())
                {
                    return refuse(status::FULL);
                }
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
                let derived = session.grant & DERIVED_BADGE != 0;
                // Whether what it moves is kept cannot be looked at without
                // the right to look up.
                if derived && !from.rights().has(Rights::LOOKUP) {
                    return refuse(status::DENIED);
                }
                let ((), sequence) = change!(|fs, txn| {
                    alive(fs, Some(&mut *txn), &from)?;
                    alive(fs, Some(&mut *txn), &to)?;
                    // A program does not move a kept file: what it could not
                    // remove would go to another name, and one of its own take
                    // its place (the POSIX layer does so for a file that is
                    // removed or replaced while open).
                    if derived
                        && let Ok(moved) = fs.lookup(Some(&mut *txn), &from, &name)
                        && fs.stat(Some(&mut *txn), &moved)?.flags.has(FileFlags::NEVER_PURGE)
                    {
                        return Err(nacre_fs::Error::NeverPurge.into());
                    }
                    Ok(fs.rename(txn, &from, &name, &to, &new_name)?)
                });
                done(0, sequence)
            }
            // A list starts after a name, and what is noted of one is bounded
            // with it.
            op::LIST | op::LIST_STAT if input > nacre_fs::format::NAME_MAX => refuse(status::BAD_NAME),
            op::LIST => {
                let after = if input == 0 { None } else { Some(String::from(text(&buffer[..input])?)) };
                let dir = session.handle(a)?;
                let mut view = session.txn(b)?;
                alive(fs, view.as_deref_mut(), &dir)?;
                let entries = fs.list(view, &dir, after.as_deref(), proto::LIST_STAT_BATCH)?;
                let (mut count, mut out) = (0u64, 0usize);
                let mut more = entries.len() == proto::LIST_STAT_BATCH;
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
            op::LIST_STAT => {
                let after = if input == 0 { None } else { Some(String::from(text(&buffer[..input])?)) };
                let dir = session.handle(a)?;
                let mut view = session.txn(b)?;
                alive(fs, view.as_deref_mut(), &dir)?;
                let room = usize::try_from(d).unwrap_or(BUFFER).min(BUFFER);
                let read = fs.device_reads();
                if room < proto::ENTRY_ROOM {
                    return refuse(status::INVALID);
                }
                let entries = fs.list(view.as_deref_mut(), &dir, after.as_deref(), proto::LIST_STAT_BATCH)?;
                let (mut count, mut out) = (0u64, 0usize);
                let mut more = entries.len() == proto::LIST_STAT_BATCH;
                for entry in &entries {
                    let name = entry.name.as_bytes();
                    let end = out + proto::ENTRY_BYTES + name.len();
                    // One name at least, so that the list goes on.
                    if end > room || (count > 0 && fs.device_reads() - read >= self.config.list_reads) {
                        more = true;
                        break;
                    }
                    // What is wrong with one entry is said of it; a drive
                    // that does not answer fails the request and the pool.
                    let (state, stat) = match fs.stat_entry(view.as_deref_mut(), &dir, entry) {
                        Ok(stat) => (status::OK, Some(stat)),
                        Err(error) => match entry_state(error) {
                            Some(state) => (state, None),
                            None => return Err(error.into()),
                        },
                    };
                    let record = &mut buffer[out..end];
                    record.fill(0);
                    record[0] = state as u8;
                    record[1] = kind_word(entry.kind) as u8;
                    record[3] = name.len() as u8;
                    if let Some(stat) = stat {
                        record[2] = stat.flags.0;
                        record[4..8].copy_from_slice(&stat.links.to_le_bytes());
                        record[8..16].copy_from_slice(&stat.size.to_le_bytes());
                        record[16..24].copy_from_slice(&stat.changed.to_le_bytes());
                        record[24..32].copy_from_slice(&stat.created.to_le_bytes());
                    }
                    record[proto::ENTRY_BYTES..].copy_from_slice(name);
                    out = end;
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
                if b == 0 {
                    if let Ok(cuts) = fs.cuts_of(None, &file, c, PIECE_CHUNKS)
                        && !cuts.is_empty()
                    {
                        for &cut in cuts.iter().rev() {
                            piece(fs, ledger, (session.grant, open), &file, cut)?;
                        }
                        settle_pieces(fs, ledger, (session.grant, open))?;
                    }
                } else if let Some(txn) = session.txn(b)?
                    && matches!(fs.cuts_of(Some(txn), &file, c, TXN_ITEMS), Ok(cuts) if !cuts.is_empty())
                {
                    return refuse(status::FULL);
                }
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
                if session.grant & DERIVED_BADGE != 0 {
                    return refuse(status::DENIED);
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
                session.txns.push(Open { id, txn: fs.begin(), born: clock.monotonic, noted: None });
                Ok(([id, 0, 0, generation], 0))
            }
            op::COMMIT => {
                if a == 0 {
                    return refuse(status::INVALID);
                }
                let refused = match session.txn(a)? {
                    Some(txn) => ledger.admit(fs, txn),
                    None => return refuse(status::INVALID),
                };
                if let Err(stop) = refused {
                    // Past its grant's cap it can never be committed.
                    if matches!(stop, Stop::Status(status::NO_SPACE | status::TOO_LARGE)) {
                        session.take(a)?;
                    }
                    return Err(stop);
                }
                let txn = session.take(a)?;
                let sequence = ledger.commit(fs, txn, durability)?;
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
                if a <= session.roots as u64 {
                    return refuse(status::INVALID);
                }
                session.handles[a as usize - 1] = None;
                Ok(([0; 4], 0))
            }
            op::DERIVE if label == op::DERIVE => {
                let asked = &buffer[..input];
                let count = input / ROOT_BYTES;
                // `a` = 1: a watch, of every change but this session's.
                if input % ROOT_BYTES != 0 || count == 0 || count > ROOTS || d > DERIVED_CAP_MOST || a > 1 {
                    return refuse(status::INVALID);
                }
                // A derived grant has no `GRANT`, and one of a capped grant
                // would not be counted against its cap.
                if session.grant & DERIVED_BADGE != 0 || proto::cap_mebibytes(session.grant) != 0 {
                    return refuse(status::DENIED);
                }
                if derived.len() >= GRANTS || *derived_made >= DERIVED_MADE {
                    return refuse(status::FULL);
                }
                let mut roots = Vec::with_capacity(count);
                for one in asked.chunks_exact(ROOT_BYTES) {
                    let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| one[at + i]));
                    let (handle, rights) = (session.handle(word(0))?, word(8));
                    if rights & !GIVEN != 0 || rights == 0 {
                        return refuse(status::INVALID);
                    }
                    if !handle.rights().has(Rights::GRANT) || handle.commit().is_some() {
                        return refuse(status::DENIED);
                    }
                    // The top is every name there is, also those that are
                    // the shell's.
                    if handle.is_top() {
                        return refuse(status::DENIED);
                    }
                    alive(fs, None, &handle)?;
                    // What is written to a never-purge file is kept for
                    // good: not by a program it is named to.
                    let handed = handle.derive(Rights(rights as u16));
                    let stat = fs.stat(None, &handle)?;
                    if handed.rights().has(Rights::WRITE)
                        && handle.kind() != Kind::Dir
                        && u64::from(stat.flags.0) & mark::NEVER_PURGE != 0
                    {
                        return refuse(status::NEVER_PURGE);
                    }
                    roots.push(handed);
                }
                let badge = proto::derived(instance, *derived_made, d);
                *derived_made += 1;
                let changes = |root: &Handle| [Rights::WRITE, Rights::APPEND, Rights::CREATE, Rights::REMOVE].into_iter().any(|right| root.rights().has(right));
                let others = (a == 1 || roots.iter().any(changes)).then(Box::default);
                let mine = if a == 1 { session.badge } else { badge };
                derived.push(Derived { badge, by: session.grant, roots, mine, others });
                Ok(([badge, 0, 0, generation], 0))
            }
            op::COMPARE => compare::compare(fs, session, words, input, self.config.list_reads, buffer)
                .map(|(count, out, more)| ([count, out as u64, more, generation], out)),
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
            op::PAST => {
                if input > PATH_MAX {
                    return refuse(status::TOO_LARGE);
                }
                let path = String::from(text(&buffer[..input])?);
                let dir = session.handle(a)?;
                if !dir.rights().has(Rights::HISTORY) || dir.commit().is_some() {
                    return refuse(status::DENIED);
                }
                past(fs, &dir, &path, b, self.config.list_reads, buffer)
                    .map(|(count, out, next)| ([count, out as u64, next, generation], out))
            }
            op::GONE => {
                if input > nacre_fs::format::NAME_MAX {
                    return refuse(status::BAD_NAME);
                }
                let after = String::from(text(&buffer[..input])?);
                let dir = session.handle(a)?;
                if !dir.rights().has(Rights::HISTORY.with(Rights::LIST)) || dir.commit().is_some() {
                    return refuse(status::DENIED);
                }
                alive(fs, None, &dir)?;
                gone(fs, &dir, &after, b, self.config.list_reads, buffer)
                    .map(|(count, out, next)| ([count, out as u64, next, generation], out))
            }
            op::AT_TIME => {
                let handle = session.handle(a)?;
                if !handle.rights().has(Rights::HISTORY) {
                    return refuse(status::DENIED);
                }
                Ok(([fs.commit_at_time(b as i64)?.unwrap_or(0), 0, 0, generation], 0))
            }
            op::WRITER => {
                // Asks about the whole pool: only a grant on the root folder with HISTORY, which the shell's grant has and no program's ever does (`ADMIN`,
                // which COMMITS needs, the shell has not). Writes nothing.
                let handle = session.handle(a)?;
                if handle.id() != fs.root().id() || handle.commit().is_some() || !handle.rights().has(Rights::HISTORY) {
                    return refuse(status::DENIED);
                }
                let writer = fs.newest_writer();
                let mut flags = 0;
                for (on, flag) in [(writer.this_start, proto::writer::THIS_START), (writer.written_here, proto::writer::WRITTEN_HERE), (writer.rolled_back, proto::writer::ROLLED_BACK), (writer.read_only, proto::writer::READ_ONLY)] {
                    if on {
                        flags |= flag;
                    }
                }
                let wall = writer.stamp.wall.unwrap_or(i64::MIN);
                buffer[..16].copy_from_slice(&writer.pool);
                buffer[16..32].copy_from_slice(&writer.stamp.boot);
                buffer[32..proto::WRITER_BYTES].copy_from_slice(&wall.to_le_bytes());
                Ok(([writer.sequence, flags, wall as u64, generation], proto::WRITER_BYTES))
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
                if self.hold && !self.changed && (fs.unsaved() || fs.written().total() != self.written_at_start) {
                    self.changed = true;
                }
                // A pool that takes no writes answers as it did (`READ_ONLY`, through the checkpoint below): this short way is for one that does.
                if self.hold && !self.changed && !fs.info().read_only {
                    // Nothing was changed in this service's time: nothing to make durable, and a new root is not written (the flush before the open
                    // passed, `files::serve_stick`).
                    return Ok(([0, 0, fs.head(), generation], 0));
                }
                // A pool that takes no writes has no group to join: the
                // checkpoint below says so at once.
                if grouping && fs.durable_pending() && !fs.info().read_only {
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

#[cfg(test)]
mod entry_tests {
    use super::*;

    #[test]
    fn a_name_that_does_not_stat_is_said_as_stat_says_it() {
        assert_eq!(entry_state(Error::NotFound), Some(status::REMOVED));
        assert_eq!(entry_state(Error::Corrupt("x")), Some(status::CORRUPT));
        assert_eq!(entry_state(Error::Denied), Some(status::DENIED));
        assert_eq!(entry_state(Error::Failed), None);
        // One block that does not read is that entry's; a drive that does
        // not answer is the pool's.
        assert_eq!(entry_state(Error::Device(DeviceError::Medium(7))), Some(status::CORRUPT));
        assert_eq!(entry_state(Error::Device(DeviceError::Timeout)), None);
        assert_eq!(entry_state(Error::Device(DeviceError::Gone)), None);
    }
}
