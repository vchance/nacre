//! The protocol's numbers: `docs/filesystem-service.md` is this file in
//! words, and the two must not differ.
//!
//! A request is one `CALL`: the label is an operation of [`op`], with
//! [`DURABLE`] added where it applies, and four words. Names and data go
//! and come in the session's buffer, from its first byte. The answer's
//! label is a [`status`], with four words.

/// The protocol version a client names at `OPEN`.
pub const VERSION: u64 = 1;
/// Sessions the service keeps at once.
pub const SESSIONS: usize = 8;
/// Bytes of a session's buffer: the most one request carries either way.
pub const BUFFER: usize = 64 * 1024;
/// Handles a session holds at once, the root grant's among them.
pub const HANDLES: usize = 32;
/// Transactions a session has open at once.
pub const TXNS: usize = 2;
/// Items a transaction may change before it is refused.
pub const TXN_ITEMS: usize = 4096;
/// Bytes a transaction may hold in the service's memory.
pub const TXN_BYTES: u64 = 2 << 20;
/// The longest path of a `LOOKUP`, in bytes.
pub const PATH_MAX: usize = 1024;
/// The handle every session starts with: the folder of its grant.
pub const ROOT_HANDLE: u64 = 1;
/// In a request's label: the change must be on the device before the
/// answer. Without it a change is all-or-nothing and durable at the next
/// checkpoint.
pub const DURABLE: u32 = 1 << 8;
/// The part of a label that is the operation.
pub const OP_MASK: u32 = 0xff;
/// Where a grant's cap starts in its badge: how many MiB may be stored through
/// it, in the 31 bits from here, 0 for any amount
/// (`docs/design-storage-fairness.md`). Below it are the rights, and what tells
/// grants apart.
pub const CAP_SHIFT: u32 = 32;
/// The badge of a grant with the rights and number of `grant` through which at
/// most `mebibytes` are stored.
pub const fn capped(grant: u64, mebibytes: u32) -> u64 {
    assert!(mebibytes != 0 && mebibytes < 1 << 30 && grant >> CAP_SHIFT == 0);
    let badge = grant | (mebibytes as u64) << CAP_SHIFT;
    assert!(badge != REWIRE_BADGE);
    badge
}
/// Set in the badge of a grant made by [`op::DERIVE`], and in no grant of the
/// root task's but [`REWIRE_BADGE`]. Below it: the MiB that may be stored
/// through it (bits 40 to 59), the instance that made it (20 to 39) and a
/// number never used again in that instance (0 to 19).
pub const DERIVED_BADGE: u64 = 1 << 62;
const DERIVED_NONCE_BITS: u32 = 20;
const DERIVED_CAP_SHIFT: u32 = DERIVED_NONCE_BITS + INSTANCE_BITS;
/// The most derived grants an instance makes.
pub const DERIVED_MADE: u64 = 1 << DERIVED_NONCE_BITS;
/// The most MiB a derived grant may be capped at.
pub const DERIVED_CAP_MOST: u64 = (1 << 20) - 1;

/// The badge of derived grant `nonce` of `instance`, through which at most
/// `mebibytes` are stored (0: any amount).
pub const fn derived(instance: u64, nonce: u64, mebibytes: u64) -> u64 {
    assert!(instance <= MAX_INSTANCE as u64 && nonce < DERIVED_MADE && mebibytes <= DERIVED_CAP_MOST);
    DERIVED_BADGE | mebibytes << DERIVED_CAP_SHIFT | instance << DERIVED_NONCE_BITS | nonce
}

/// The MiB that may be stored through the grant of this badge; 0 for any amount.
pub const fn cap_mebibytes(grant: u64) -> u64 {
    if grant & DERIVED_BADGE != 0 {
        (grant >> DERIVED_CAP_SHIFT) & DERIVED_CAP_MOST
    } else {
        (grant & !SESSION_BADGE) >> CAP_SHIFT
    }
}

/// The most folders and files one derived grant holds.
pub const ROOTS: usize = 8;
/// Derived grants the service keeps at once.
pub const GRANTS: usize = 16;
/// The most sessions of derived grants at once: the other places are kept for
/// the grants the root task gave, so that programs cannot take the shell's.
pub const DERIVED_SESSIONS: usize = SESSIONS - 2;
/// Bytes of one root in a [`op::DERIVE`]'s buffer: a handle and rights, eight
/// bytes each.
pub const ROOT_BYTES: usize = 16;

/// Set in the badge of a session's endpoint capability, and never in a
/// grant's.
pub const SESSION_BADGE: u64 = 1 << 63;
/// Bits of an instance number (`docs/design-restart.md` 6.2). A session badge
/// is `SESSION_BADGE`, the instance, a 40-bit nonce and a 3-bit place; a
/// generation is the instance above 32 bits of reopens.
pub const INSTANCE_BITS: u32 = 20;
/// The largest instance number: the supervisor starts no more than that many
/// instances in a boot.
pub const MAX_INSTANCE: u32 = (1 << INSTANCE_BITS) - 1;
/// Where the nonce starts in a session badge, above the 3-bit place.
pub const NONCE_SHIFT: u32 = 3;
/// Bits of the nonce.
pub const NONCE_BITS: u32 = 40;
/// Where the instance starts in a session badge.
pub const INSTANCE_SHIFT: u32 = NONCE_SHIFT + NONCE_BITS;
/// Where the instance starts in a generation.
pub const GENERATION_SHIFT: u32 = 32;
const _: () = assert!(INSTANCE_SHIFT + INSTANCE_BITS == 63);
/// Bytes of a commit's id that an answer carries.
pub const ID_BYTES: usize = 16;
/// Bytes of one entry of `VERSIONS` and of `COMMITS`.
pub const VERSION_BYTES: usize = 24;
/// See `VERSION_BYTES`.
pub const COMMIT_BYTES: usize = 32;

/// Bytes of the buffer `WRITER` answers: the pool's identifier, the boot identifier of the writer of its newest root, and that root's wall seconds.
pub const WRITER_BYTES: usize = 40;

/// The flags `WRITER` answers.
pub mod writer {
    /// The writer of the newest root is this start of the machine (its boot identifier is nonzero and the service's own).
    pub const THIS_START: u64 = 1;
    /// This opening of the pool has written a root of its own: the newest is its.
    pub const WRITTEN_HERE: u64 = 2;
    /// The pool was opened at an older root because the newest did not read.
    pub const ROLLED_BACK: u64 = 4;
    /// Nothing will be written to this pool.
    pub const READ_ONLY: u64 = 8;
}

/// Bytes of one entry of `PAST`.
pub const PAST_BYTES: usize = 48;
/// Bytes of one entry of `GONE` before its name.
pub const GONE_BYTES: usize = 24;
/// The most commits one `PAST` or `GONE` looks at, so that no request keeps
/// other callers waiting for a whole long history.
pub const PAST_BATCH: usize = 128;

/// What a path named over a run of kept commits: an entry of `PAST`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Past {
    /// The oldest commit of the run, which names this version; 0 for what the
    /// path names now.
    pub commit: u64,
    /// When that commit was made, in seconds; `i64::MIN` where not known.
    pub wall: i64,
    /// The checkpoint at which the object took this form.
    pub changed: u64,
    /// The size it had.
    pub size: u64,
    /// The object.
    pub object: u64,
    /// One of `kind`.
    pub kind: u8,
    /// `mark` bits.
    pub marks: u8,
    /// How far `wall` can be trusted: a `nacre_fs::format::TimeKind` by number.
    pub clock: u8,
}

impl Past {
    /// Whether both are the same object in the same form.
    pub fn same(&self, other: &Past) -> bool {
        (self.object, self.changed) == (other.object, other.changed)
    }

    /// The entry as the buffer holds it.
    pub fn encode(&self) -> [u8; PAST_BYTES] {
        let mut out = [0; PAST_BYTES];
        let words = [self.commit, self.wall as u64, self.changed, self.size, self.object, u64::from(self.kind) | u64::from(self.marks) << 8 | u64::from(self.clock) << 16];
        for (into, word) in out.chunks_exact_mut(8).zip(words) {
            into.copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// The first entry of an answer to `PAST` and what follows it.
    pub fn first(bytes: &[u8]) -> Option<(Past, &[u8])> {
        let (head, rest) = bytes.split_first_chunk::<PAST_BYTES>()?;
        let word = |n: usize| u64::from_le_bytes(core::array::from_fn(|i| head[n * 8 + i]));
        let (commit, wall, changed, size, object) = (word(0), word(1) as i64, word(2), word(3), word(4));
        Some((Past { commit, wall, changed, size, object, kind: head[40], marks: head[41], clock: head[42] }, rest))
    }
}

/// In the commit that `GONE` says to ask with next: it ended inside one, and
/// is to go on after the name of its last entry. An entry whose commit is 0 is
/// such a name only, and no name that is gone.
pub const GONE_CUT: u64 = 1 << 63;

/// The first entry of an answer to `GONE` and what follows it: (the newest
/// kept commit that has the name, the size there, the kind, the name, when that
/// commit was made in seconds or 0 where not known, and how far that can be
/// trusted as [`Past::clock`] says it).
#[allow(clippy::type_complexity)]
pub fn gone(bytes: &[u8]) -> Option<((u64, u64, u8, &[u8], u64, u8), &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<GONE_BYTES>()?;
    let (name, rest) = rest.split_at_checked(usize::from(head[17]))?;
    let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| head[at + i]));
    Some(((word(0), word(8), head[16], name, word(16) >> 24, head[18]), rest))
}

/// Beyond this, what the open transactions of a session hold
/// (`Txn::held`) comes out of [`TXN_SHARED`]. No session can take another's.
pub const TXN_SHARE: u64 = 640 << 10;
/// What all sessions together may hold past their shares. With its share, one
/// session alone has room for [`TXNS`] transactions of [`TXN_BYTES`].
pub const TXN_SHARED: u64 = 3584 << 10;
/// A `LIST_STAT` that has read the device this often answers with what it has.
pub const LIST_STAT_READS: u64 = 64;

/// Bytes of one entry of `LIST_STAT` before its name.
pub const ENTRY_BYTES: usize = 32;
/// The least `LIST_STAT` may be asked for: one entry with the longest name.
pub const ENTRY_ROOM: usize = ENTRY_BYTES + 255;
/// The most entries one `LIST` or `LIST_STAT` answers, so that no request
/// keeps other callers waiting for a whole long folder.
pub const LIST_STAT_BATCH: usize = 512;

/// One entry of an answer to `LIST_STAT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listed<'a> {
    /// The name, as `LIST` gives it.
    pub name: &'a [u8],
    /// One of `status`; what follows `kind` is zero unless it is `OK`.
    pub state: u32,
    /// One of `kind`.
    pub kind: u8,
    /// `mark` bits.
    pub marks: u8,
    /// Names that hold a file.
    pub links: u32,
    /// Bytes in a file.
    pub size: u64,
    /// The commit that changed it last.
    pub changed: u64,
    /// The commit that made it.
    pub created: u64,
}

/// The first entry of an answer to `LIST_STAT` and what follows it; `None`
/// at the end, and at anything that is not a whole entry.
pub fn listed(bytes: &[u8]) -> Option<(Listed<'_>, &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<ENTRY_BYTES>()?;
    let (name, rest) = rest.split_at_checked(usize::from(head[3]))?;
    let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| head[at + i]));
    let entry = Listed {
        name,
        state: u32::from(head[0]),
        kind: head[1],
        marks: head[2],
        links: u32::from_le_bytes(core::array::from_fn(|i| head[4 + i])),
        size: word(8),
        changed: word(16),
        created: word(24),
    };
    Some((entry, rest))
}

/// Operations. `OPEN` is called on the grant's capability; every other on
/// the session's.
pub mod op {
    /// (version) -> (buffer bytes, flags, generation, handles); the answer
    /// moves the session's endpoint and its buffer.
    pub const OPEN: u32 = 1;
    /// () -> (). The session and everything it held are gone.
    pub const CLOSE: u32 = 2;
    /// () -> (generation, head commit, free blocks, flags).
    pub const INFO: u32 = 3;
    /// (folder, txn, path bytes) -> (handle, kind). The path is in the buffer.
    pub const LOOKUP: u32 = 4;
    /// (folder, txn, name bytes, kind | marks << 8 | chunk shift << 16) ->
    /// (handle).
    pub const CREATE: u32 = 5;
    /// (folder, txn, name bytes) -> ().
    pub const REMOVE: u32 = 6;
    /// (folder, txn, folder to, name bytes | new name bytes << 32) -> ().
    /// The two names are in the buffer, one after the other.
    pub const RENAME: u32 = 7;
    /// (folder, txn, bytes of the name to start after) -> (entries, bytes,
    /// more). Each entry: kind (1), name length (1), name.
    pub const LIST: u32 = 8;
    /// (handle, txn) -> (size, kind | marks << 8 | links << 32, changed,
    /// created).
    pub const STAT: u32 = 9;
    /// (file, txn, offset, bytes) -> (bytes read). The data is in the buffer.
    pub const READ: u32 = 10;
    /// (file, txn, offset, bytes) -> ().
    pub const WRITE: u32 = 11;
    /// (file, txn, -, bytes) -> (the offset it went to).
    pub const APPEND: u32 = 12;
    /// (file, txn, size) -> ().
    pub const TRUNCATE: u32 = 13;
    /// (file, txn, 1 to set or 0 to clear) -> ().
    pub const SET_NEVER_PURGE: u32 = 14;
    /// () -> (txn).
    pub const BEGIN: u32 = 15;
    /// (txn) -> (-, -, commit, generation); with `DURABLE`, the first bytes
    /// of the commit's id are in the buffer.
    pub const COMMIT: u32 = 16;
    /// (txn) -> ().
    pub const ABORT: u32 = 17;
    /// (handle) -> (). The handle's number may be given out again.
    pub const RELEASE: u32 = 18;
    /// (handle, commit) -> (handle). The same object as it was then.
    pub const OPEN_AT: u32 = 19;
    /// (handle) -> (entries). Each: changed, commit (0: in none yet), size.
    pub const VERSIONS: u32 = 20;
    /// (handle, wall seconds) -> (commit, or 0 if none is that old).
    pub const AT_TIME: u32 = 21;
    /// (the root folder with `ADMIN`) -> (entries). Each: commit, wall
    /// seconds (`i64::MIN`: unknown), the first bytes of its id.
    pub const COMMITS: u32 = 22;
    /// (generation, commit; or 0, 0 for "everything so far") -> (-, -,
    /// commit, generation). `LOST` if the generation is not the service's,
    /// or the commit is neither in the pool nor the unsaved one this
    /// checkpoint writes.
    pub const SYNC: u32 = 23;
    /// (the root folder with `ADMIN`, share in percent) -> (dropped, left,
    /// 1 if the clock was not believed). One retention pass, now.
    pub const RETAIN: u32 = 24;
    /// [historical handle, 0, byte offset, length]. The transport gives
    /// one read-only memory capability and reports bytes and pages.
    pub const MAP_VERSION: u32 = 25;
    /// Revoke the session's eager mapping.
    pub const UNMAP_VERSION: u32 = 26;
    /// [handle, 0 for fixed version or 1 for private, offset, bytes] -> map.
    pub const MAP: u32 = 27;
    /// [map, 0, page byte offset, 0] -> one zero-padded page. FULL: the
    /// session's cache has no room for another chunk; UNMAP makes room.
    pub const MAP_PAGE: u32 = 28;
    /// [map, 0, byte offset, length] and private bytes within one page.
    /// FULL as for MAP_PAGE.
    pub const MAP_STORE: u32 = 29;
    /// [map, 0, byte offset, length] -> changed bytes, 0, commit, generation.
    pub const WRITE_BACK: u32 = 30;
    /// [map, 0, 0, 0] -> resident pages, dirty pages, locked pages.
    pub const MAP_STAT: u32 = 31;
    /// [map, 0, 0, 0] discards the map and any private changes.
    pub const UNMAP: u32 = 32;
    /// [read-only flag, the new driver's instance, 0, 0] and the new range of
    /// each partition of the volume, in the order they were given at the start
    /// (one capability for a volume of one): **only on [`super::REWIRE_BADGE`]**, the root task's.
    /// The driver the pool was on was replaced: the service re-opens it on the
    /// new range, flushes, opens the pool again in place (the generation goes
    /// up, open transactions are gone, sessions and handles stay) and answers
    /// `OK`; `INVALID` if the range is not the same partition or would take
    /// back a read-only pool's refusal, `FAILED` if the pool did not open
    /// (`docs/restart-w2.md`). Any other badge: `UNSUPPORTED`.
    pub const REWIRE: u32 = 33;
    /// () -> (bytes, the volume's number in the pool, commits given up to make
    /// room since the pool was opened, generation). The
    /// buffer: the pool's identifier (16 bytes), then the volume's name in
    /// UTF-8 (`docs/design-volumes.md` 4). Any session may ask.
    pub const VOLUME: u32 = 34;
    /// (folder, txn, bytes of the name to start after, most bytes of answer)
    /// -> (entries, bytes, more): `LIST` with what `STAT` says of each name.
    /// Needs `LIST`; without `LOOKUP` every entry's state is `DENIED` and it
    /// says nothing but the name and kind. Each entry is
    /// [`super::ENTRY_BYTES`] bytes and then the name: state (1: `OK`, or
    /// the status a `LOOKUP` and `STAT` of the name would have been
    /// answered with), kind (1), marks (1), name length (1), links (4),
    /// size (8), changed (8), created (8), little endian; all but state,
    /// kind and length are zero where the state is not `OK`. Only whole
    /// entries, at most [`super::LIST_STAT_BATCH`] of them and at most the
    /// bytes asked for (of `BUFFER` at most; `INVALID` below
    /// [`super::ENTRY_ROOM`]).
    pub const LIST_STAT: u32 = 35;
    /// (-, -, bytes, MiB that may be stored, 0 for any) -> (the grant's
    /// number, -, -, generation) and, moved with the answer, a capability to
    /// open a session of it with. The buffer: for each of 1 to
    /// [`super::ROOTS`] roots a handle of this session, which carries
    /// `GRANT`, and the rights asked for ([`super::GIVEN`] at most; what the
    /// handle lacks is left out). The session opened through it has the roots
    /// as its handles 1, 2 and so on, and nothing else
    /// (`docs/filesystem-service.md` 3.1).
    pub const DERIVE: u32 = 36;
    /// (the grant's number) -> (bytes, -, -, generation). The derived grant is
    /// gone, and every session opened through it. Only for a session of the
    /// grant that made it. The buffer: for a grant that could change
    /// something, or a watch, the [`crate::changes::Filter`] of what others
    /// changed since it was made; `bytes` is 0 for any other.
    pub const UNDERIVE: u32 = 37;
    /// (folder, commit to look below or 0, path bytes) -> (entries, bytes, the
    /// commit to go on below or 0, generation). What the path named from that
    /// folder, newest first: with 0 first what it names now, then each kept
    /// commit. One [`super::Past`] for each run of commits in which it named
    /// the same, [`super::PAST_BATCH`] commits at most; a run cut there goes on
    /// in the next answer. Where it named nothing there is no entry. Needs
    /// `HISTORY`.
    pub const PAST: u32 = 38;
    /// (folder, commit to look at again or 0, bytes of the name to start
    /// after) -> (entries, bytes, the commit to ask with next or 0,
    /// generation). The names that the folder had in a kept commit and has
    /// not now ([`super::gone`]); a name may be said again. What was removed
    /// since the last checkpoint is not said: `SYNC` first. Needs `HISTORY`
    /// and `LIST`.
    pub const GONE: u32 = 39;
    /// [generation, 0, 0, 0] -> (0 durable, 1 untouched, 2 takes no writes): **only on [`super::REWIRE_BADGE`]**, the root task's. The stick that
    /// this service serves is to be taken out: the calls parked for a group checkpoint are answered, and what the pool holds is made durable
    /// ([`crate::service::Service::quiesce`]). `LOST`: the generation is not the service's (0 is "as it is now"), or the checkpoint failed.
    /// `FAILED`: the service waits for its driver. Any other badge: `UNSUPPORTED`.
    pub const QUIESCE: u32 = 40;
    /// (folder, commit a, commit b or 0 for now, [`crate::changes::lengths`])
    /// -> (entries, bytes, more, generation). With
    /// [`crate::changes::IN_TXN`] in the last word the third is a
    /// transaction, in which "now" is read. The buffer going in: the path of
    /// the folder in a, its path in b, the name to start after. Coming out:
    /// [`crate::changes::answer`]. The names of one folder that differ, and
    /// every folder, [`crate::changes::NAMES`] looked at most
    /// (`docs/design-run-undo.md` 2). Needs `HISTORY`, `LIST` and `LOOKUP`.
    pub const COMPARE: u32 = 41;
    /// (the root folder with `HISTORY`) -> (sequence, [`super::writer`] flags, wall seconds or `i64::MIN`, generation), and [`super::WRITER_BYTES`] in the
    /// buffer: the pool's identifier (16), the writer's boot identifier (16), its wall seconds (8). Who wrote the **newest root** this opening of
    /// the pool found, and whether this opening has written one since. **Reads only**; needs the root folder with `HISTORY`, which a program's
    /// grant never has (`docs/design-pearl-sticks.md` 7.2, the writer of a stick).
    pub const WRITER: u32 = 42;
    /// () -> (bytes, free blocks, blocks for data, generation): the partitions
    /// of the volume. The buffer: [`super::PART_BYTES`] bytes for each, as
    /// [`super::PartLine`] has them (`docs/design-strands.md` 7.5). Who may ask
    /// `VOLUME` may ask this.
    pub const PARTS: u32 = 43;
    /// () and two capabilities, the one for the driver with the new partition's
    /// badge and the partition's range: **only on [`super::REWIRE_BADGE`]**, the
    /// root task's. The partition joins the volume while it is in use
    /// ([`crate::service::Service::join`], `docs/design-strands.md` 7.1). `OK`:
    /// it is a part. Anything else is -> (kept, reason): `kept` 1 says that the
    /// service holds the partition and has to be given its range with the
    /// others' from here on, for it may be a part; with 0 it has let go of it.
    /// `reason` is the place in `nacre_fs::join::REASONS` and one, or 0.
    /// `READ_ONLY`: the pool takes no writes. Any other badge: `UNSUPPORTED`.
    pub const JOIN: u32 = 44;
    /// (one of [`super::separate`], where the partition begins on its drive in
    /// bytes, 0, 0): **only on [`super::REWIRE_BADGE`]**, the root task's. A part
    /// of the volume leaves it while it is in use
    /// ([`crate::service::Service::separate`], `docs/design-strands.md` 5). `OK`,
    /// with what each says; or `FAILED` -> [`crate::service::Separated::words`].
    /// `NOT_FOUND`: no such part. Any other badge: `UNSUPPORTED`.
    pub const SEPARATE: u32 = 45;
    /// (one of [`super::unread`], 0, 0, 0) -> (bytes of the page, one of
    /// [`super::unread`]'s answers, a mark, generation): what is lost with the
    /// blocks that do not read and that keep a part from leaving, a page at a time,
    /// written by [`super::put_lost`]. The mark is another one where the blocks are
    /// others: then what was said before is no longer all, and the list begins anew. A call does a little of it, so that other
    /// requests come between two: as long as it answers `LOOKING` it is asked to go
    /// on. One client at a time. A derived grant: `DENIED`.
    pub const UNREAD: u32 = 46;
}

/// The words of [`op::UNREAD`].
pub mod unread {
    /// Begin, with the first page.
    pub const BEGIN: u64 = 0;
    /// Go on with the page that is looked for.
    pub const ON: u64 = 1;
    /// The page was read: look for the next.
    pub const NEXT: u64 = 2;

    /// The page is not whole yet; there are no bytes.
    pub const LOOKING: u64 = 0;
    /// It is, and there are more.
    pub const PAGE: u64 = 1;
    /// It is, and it is the last.
    pub const LAST: u64 = 2;
}

/// Writes one of the lost to the start of `out`; the bytes it took, or `None` if
/// there are too few.
pub fn put_lost(lost: &nacre_fs::unread::Lost, out: &mut [u8]) -> Option<usize> {
    let path = lost.path.as_deref().unwrap_or_default().as_bytes();
    let length = u16::try_from(path.len()).ok()?;
    let out = out.get_mut(..12 + path.len())?;
    out[..8].copy_from_slice(&lost.commit.to_le_bytes());
    out[8] = u8::from(lost.now);
    out[9] = u8::from(lost.path.is_some());
    out[10..12].copy_from_slice(&length.to_le_bytes());
    out[12..].copy_from_slice(path);
    Some(12 + path.len())
}

/// The first of the lost in `bytes`, and what follows it.
pub fn take_lost(bytes: &[u8]) -> Option<(nacre_fs::unread::Lost, &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<12>()?;
    let [commit @ .., now, named, low, high] = *head;
    let (path, rest) = rest.split_at_checked(usize::from(u16::from_le_bytes([low, high])))?;
    let path = if named != 0 { Some(core::str::from_utf8(path).ok()?.into()) } else { None };
    Some((nacre_fs::unread::Lost { commit: u64::from_le_bytes(commit), now: now != 0, path }, rest))
}

/// What [`op::SEPARATE`] is asked for.
pub mod separate {
    /// -> (blocks that it holds, blocks that are free on the others, blocks that
    /// are missing, blocks left for programs meanwhile). Nothing is changed.
    pub const ROOM: u64 = 1;
    /// The part begins to leave.
    pub const BEGIN: u64 = 2;
    /// The one that is leaving stays, whichever it is.
    pub const STOP: u64 = 3;
    /// The blocks that do not read, and that hold the move up, are given up: those
    /// whose mark, from [`op::UNREAD`](super::op::UNREAD), is the word after the
    /// place.
    pub const GIVE_UP: u64 = 4;
    /// -> (1, where it begins, 0, 0): a partition that the service was given and
    /// that is no part of the volume: it has left, or was to join and did not. The
    /// service has closed it with this answer. (0, 0, 0, 0): there is none. The
    /// service signals `wiring::SERVING` when there is one to ask for.
    pub const LET_GO: u64 = 5;
}

/// Bytes of a partition in the answer to [`op::PARTS`].
pub const PART_BYTES: usize = 48;

/// What [`op::PARTS`] says of one partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartLine {
    /// The part's identifier, as in its label.
    pub id: [u8; 16],
    /// Where it begins on its drive, in bytes, if that is known.
    pub place: Option<u64>,
    /// Blocks of the partition, its labels and rings included.
    pub blocks: u64,
    /// The blocks that are still to be moved off it, if it is leaving.
    pub left: u64,
    /// What the volume's root says of it: one of `nacre_fs`'s `PartState`s, or
    /// 0, when it has a label of the volume and is no part of it.
    pub state: u64,
    /// How its move stands, if it is leaving. It goes with `state` in one word:
    /// bit 8, the unread blocks from bit 16 on, and the seconds from bit 32 on.
    pub progress: crate::service::Progress,
}

impl PartLine {
    pub fn encode(&self) -> [u8; PART_BYTES] {
        let mut out = [0; PART_BYTES];
        out[..16].copy_from_slice(&self.id);
        let crate::service::Progress { seconds, no_room, unread } = self.progress;
        let seconds = u64::from(seconds.unwrap_or(u32::MAX));
        let state = self.state & 0xff | u64::from(no_room) << 8 | unread.min(0xffff) << 16 | seconds << 32;
        let words = [self.place.unwrap_or(u64::MAX), self.blocks, self.left, state];
        for (place, word) in out[16..].chunks_exact_mut(8).zip(words) {
            place.copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8; PART_BYTES]) -> Self {
        let word = |n: usize| {
            let mut word = [0; 8];
            word.copy_from_slice(&bytes[16 + n * 8..][..8]);
            u64::from_le_bytes(word)
        };
        let mut id = [0; 16];
        id.copy_from_slice(&bytes[..16]);
        let state = word(3);
        let progress = crate::service::Progress {
            seconds: Some((state >> 32) as u32).filter(|&seconds| seconds != u32::MAX),
            no_room: state >> 8 & 1 != 0,
            unread: state >> 16 & 0xffff,
        };
        Self { id, place: Some(word(0)).filter(|&place| place != u64::MAX), blocks: word(1), left: word(2), state: state & 0xff, progress }
    }
}

/// The rights a derived grant may have, as `nacre_fs::Rights` numbers them:
/// read, write, append, look up, list, create and remove. Never history,
/// map, grant or admin.
pub const GIVEN: u64 = 0b111_1111;

/// The badge of the one capability that may send [`op::REWIRE`], which only
/// the root task holds: no grant (a grant's low bits are rights) and no
/// session (bit 63 is clear).
pub const REWIRE_BADGE: u64 = 0x5257_4952_4500_0001;
const _: () = assert!(REWIRE_BADGE & SESSION_BADGE == 0);
// No derived grant has its badge.
const _: () = assert!(REWIRE_BADGE & !(DERIVED_BADGE | ((1 << (DERIVED_CAP_SHIFT + 20)) - 1)) != 0);

/// What an answer says.
pub mod status {
    /// Done.
    pub const OK: u32 = 0;
    /// The request is malformed. Nothing was done.
    pub const INVALID: u32 = 1;
    /// The service does not know the operation.
    pub const UNSUPPORTED: u32 = 2;
    /// The handle does not carry the right.
    pub const DENIED: u32 = 3;
    /// No such name, commit or transaction.
    pub const NOT_FOUND: u32 = 4;
    /// The name is taken.
    pub const EXISTS: u32 = 5;
    /// Not a folder.
    pub const NOT_DIR: u32 = 6;
    /// A folder.
    pub const IS_DIR: u32 = 7;
    /// The folder is not empty.
    pub const NOT_EMPTY: u32 = 8;
    /// Not a valid name or path.
    pub const BAD_NAME: u32 = 9;
    /// Too large for a file or for the buffer. From a commit: it may need more
    /// than a whole cap of its grant, however little was stored, and in parts it
    /// could be made; the transaction is aborted.
    pub const TOO_LARGE: u32 = 10;
    /// The pool is full and nothing more may be dropped, or the session's grant
    /// has stored all it may.
    pub const NO_SPACE: u32 = 11;
    /// Another transaction changed what this one read or wrote.
    pub const CONFLICT: u32 = 12;
    /// A limit of the session: sessions, handles, transactions, or what a
    /// transaction may hold (which is then aborted). From a commit: this
    /// client changed more in a short time than the others' open transactions
    /// allow; the transaction stays open. From MAP_PAGE and
    /// MAP_STORE, only the demand cache, which private maps hold until UNMAP.
    pub const FULL: u32 = 13;
    /// The object the handle names was removed. History keeps what it was.
    pub const REMOVED: u32 = 14;
    /// The file keeps no history.
    pub const NO_HISTORY: u32 = 15;
    /// The commit the handle is fixed at was dropped.
    pub const DROPPED: u32 = 16;
    /// The commit is pinned or is the newest.
    pub const PINNED: u32 = 17;
    /// The commit holds a version of a never-purge file.
    pub const NEVER_PURGE: u32 = 18;
    /// The pool takes no writes.
    pub const READ_ONLY: u32 = 19;
    /// What was to be read failed its hash, or a block of it does not read,
    /// for this request alone.
    pub const CORRUPT: u32 = 20;
    /// The pool failed and could not be opened again.
    pub const FAILED: u32 = 21;
    /// No such session: closed, or taken back.
    pub const NO_SESSION: u32 = 22;
    /// The transaction was aborted by the service.
    pub const ABORTED: u32 = 23;
    /// The commit was acknowledged before the pool was opened again, and
    /// may not have reached the device.
    pub const LOST: u32 = 24;
    /// No such handle.
    pub const BAD_HANDLE: u32 = 25;
    /// The client speaks a version the service does not.
    pub const VERSION: u32 = 26;
    /// Nothing was done, and the same request may be made again after the next
    /// checkpoint, which comes within a few tens of milliseconds: what this
    /// client changed since the last one may need all that is left of its grant's
    /// cap. A transaction stays open.
    pub const LATER: u32 = 27;
}

/// Flags of `OPEN` and `INFO`.
pub mod flag {
    /// The format may still change and may lose data.
    pub const EXPERIMENTAL: u64 = 1;
    /// The pool takes no writes.
    pub const READ_ONLY: u64 = 2;
    /// The pool was opened at an older root: a person must decide.
    pub const ROLLED_BACK: u64 = 4;
}

/// Kinds, in `CREATE`, `LOOKUP`, `STAT` and `LIST`.
pub mod kind {
    /// A file.
    pub const FILE: u64 = 1;
    /// A folder.
    pub const DIR: u64 = 2;
}

/// A file's marks, in `CREATE` and `STAT`: `nacre_fs::FileFlags`.
pub mod mark {
    /// Only the current content exists.
    pub const NO_HISTORY: u64 = 1;
    /// Its versions are not dropped.
    pub const NEVER_PURGE: u64 = 2;
}

/// A length of `COMPARE` that says the side has no path.
pub const NO_PATH: u64 = 0xffff;

/// How many bytes of the buffer a `COMPARE` brings, by its fourth word: the
/// lengths of the two paths (or [`NO_PATH`]) and of the name after them.
fn compare_input(word: u64) -> u64 {
    let of = |length: u64| if length == NO_PATH { 0 } else { length };
    of(word & 0xffff) + of(word >> 16 & 0xffff) + (word >> 32 & 0xffff)
}

/// How many bytes of the buffer a request brings, which the service copies
/// out before it looks at them. `None` for a request that says more than
/// the buffer holds.
pub fn input_len(label: u32, words: [u64; 4]) -> Option<usize> {
    // `d` is the last word; `COMPARE`'s holds the lengths.
    let [_, _, c, d] = words;
    let bytes = match label & OP_MASK {
        op::LOOKUP | op::CREATE | op::REMOVE | op::LIST | op::LIST_STAT | op::DERIVE | op::PAST | op::GONE => c,
        op::RENAME => (d & 0xffff_ffff).checked_add(d >> 32)?,
        op::WRITE | op::APPEND | op::MAP_STORE => d,
        op::COMPARE => compare_input(d),
        _ => 0,
    };
    usize::try_from(bytes).ok().filter(|&bytes| bytes <= BUFFER)
}
