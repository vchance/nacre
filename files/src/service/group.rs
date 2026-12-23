//! Group commit (`docs/design-storage-perf.md` 4.13): durable commits that
//! arrive within one checkpoint gap share the next checkpoint.
//!
//! Pure policy and bookkeeping, no clock and no system call. The program
//! around the service hands every request a `ticket` (the reply object that
//! will answer it), and a commit that must be durable is applied as an
//! ordinary atomic one, parked, and answered by [`super::Service::flush`]
//! once the checkpoint has returned. Nothing is answered durable before the
//! checkpoint's second flush has completed.
//!
//! # The policy
//!
//! - **One checkpoint at most every [`CHECKPOINT_GAP_NS`]** (F-16): the rate
//!   at which a client that asks for durable commits can turn the root rings
//!   and make kept commits. This is a bound on the rate and does not
//!   change here. It is measured from the start of the last checkpoint.
//! - **The first durable commit after an idle period is not held**: when
//!   the last checkpoint is at least a gap old, [`due`] is already past and
//!   the checkpoint is made as soon as the service has taken what is already
//!   queued (up to [`DRAIN_MAX`] requests). A lone commit then costs the
//!   service's own time, not the gap.
//! - **Commits that arrive within the gap wait for its end** and share one
//!   checkpoint, however many (at most one a session, and
//!   [`crate::proto::SESSIONS`] sessions). A single client committing back to
//!   back is therefore still held to one commit a gap: the gap is the rate
//!   bound, and only a smaller gap would change that (an owner's decision).
//! - **Every answer is durable or none**: if the checkpoint fails, or the
//!   pool was opened again since the commit was applied (so it is gone),
//!   every commit of the group answers `FAILED`, or the error the checkpoint
//!   gave, and none says durable.

use crate::proto::{ID_BYTES, SESSIONS};

use super::Reply;

/// At most one checkpoint in this long (F-16): a durable commit that arrives
/// sooner waits for the end of the gap and shares the checkpoint with every
/// other that does.
pub const CHECKPOINT_GAP_NS: u64 = 20_000_000;

/// Changes not yet durable are made so after this long, unasked.
pub const CHECKPOINT_EVERY_NS: u64 = 5_000_000_000;

/// When a checkpoint is due, the program takes at most this many more
/// requests that are already queued before it makes it, so that commits sent
/// together share it. Bounded, so that a client that keeps calling cannot
/// postpone it.
pub const DRAIN_MAX: usize = SESSIONS;

/// The reply objects the program keeps for the service: one is always armed
/// to receive, and a call whose answer is parked keeps its own until
/// [`super::Service::flush`] answers it.
pub const REPLY_OBJECTS: usize = SESSIONS + 1;

/// What a full set of sessions needs of the capability table, besides the
/// reply objects: a token for each, and the three an `OPEN` and the next
/// receive hold at once (the window, the endpoint and the memory handed out).
pub const OPEN_SLOTS: usize = 3;
/// Slots kept beyond that: the heap may take one when it grows.
pub const SLOT_MARGIN: usize = 2;

/// A new reply object is made only while more than this many slots are free.
pub const MAKE_ABOVE: usize = OPEN_SLOTS + SLOT_MARGIN;
/// Idle reply objects are given up, to make room for an `OPEN` or the next
/// receive, while fewer than this many slots are free.
pub const SHRINK_BELOW: usize = OPEN_SLOTS;

/// Whether `free` slots (after the reply objects are made) leave what a full
/// set of sessions needs: the program refuses to start otherwise, rather than
/// stop at the eighth `OPEN`.
pub fn slots_fit(free: usize) -> bool {
    free >= SESSIONS + OPEN_SLOTS
}

/// When a checkpoint for commits parked now may be made: a gap after the
/// last one began. Already past after an idle period.
#[must_use]
pub const fn due(last_checkpoint: u64, gap: u64) -> u64 {
    last_checkpoint.saturating_add(gap)
}

/// What a parked request is owed when the checkpoint is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owed {
    /// A change: its answer carries the checkpoint's sequence number.
    Change,
    /// A commit: the head and its id.
    Commit,
    /// `SYNC`: the head.
    Sync,
}

/// A request whose answer waits for a checkpoint.
#[derive(Clone, Copy, Debug)]
pub(super) struct Parked {
    pub ticket: u64,
    pub slot: usize,
    /// The opening of the pool the request was applied in.
    pub generation: u64,
    pub owed: Owed,
    pub words: [u64; 4],
    /// The handle a `CREATE` gave the session (1-based), or 0: freed if the
    /// checkpoint does not make the create durable.
    pub handle: u64,
    /// The pool's last checkpoint when the request began.
    pub before: u64,
    /// The checkpoint that makes it durable: the one after the pool's last
    /// when it was applied (after any space it made, so a later member of a
    /// group may have a later target than an earlier one).
    pub target: u64,
}

/// What [`super::Service::request_grouped`] did with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submitted {
    /// Answered now.
    Done(Reply),
    /// Applied, and answered by the next [`super::Service::flush`].
    Parked,
}

/// A parked request's answer, once its checkpoint is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flushed {
    /// The `ticket` the request came with.
    pub ticket: u64,
    /// The session it was.
    pub slot: usize,
    /// The answer; `reply.out` is [`ID_BYTES`] or 0.
    pub reply: Reply,
    /// The bytes of the answer, when `reply.out` is not 0.
    pub bytes: [u8; ID_BYTES],
}

/// The reply objects the program is not using: it receives with one and
/// parks calls on the rest. Pure bookkeeping, so that `cargo test` pins it.
#[derive(Debug, Default)]
pub struct Replies {
    idle: alloc::vec::Vec<u64>,
    /// How many exist, idle or bound to a call.
    made: usize,
}

impl Replies {
    /// A pool of the objects `idle`.
    pub fn new(idle: alloc::vec::Vec<u64>) -> Self {
        Self { made: idle.len(), idle }
    }

    /// Whether another object may be made with `free` capability slots: not
    /// past [`REPLY_OBJECTS`] - 1, and only while the slots keep what a full
    /// set of sessions needs ([`MAKE_ABOVE`]).
    #[must_use]
    pub fn may_make(&self, free: usize) -> bool {
        self.made < REPLY_OBJECTS - 1 && free > MAKE_ABOVE
    }

    /// Whether [`Self::take`] would give an object, one being made if need be.
    #[must_use]
    pub fn can_take(&self, free: usize) -> bool {
        !self.idle.is_empty() || self.may_make(free)
    }

    /// A newly made object, idle.
    pub fn add(&mut self, object: u64) {
        self.made += 1;
        self.idle.push(object);
    }

    /// An idle object to give up (its slot is needed): `None` if every one is bound.
    pub fn give_up(&mut self) -> Option<u64> {
        let object = self.idle.pop()?;
        self.made -= 1;
        Some(object)
    }

    /// An object that was bound is gone (deleted, not given back).
    pub fn forget(&mut self) {
        self.made = self.made.saturating_sub(1);
    }

    /// An object to receive the next call with; `None` when every one is
    /// bound to a parked call (the program waits for the checkpoint).
    pub fn take(&mut self) -> Option<u64> {
        self.idle.pop()
    }

    /// An object to keep a call with, if `needed`; nothing is taken (and so
    /// nothing is left unbound and lost) when the call is not to be kept.
    pub fn take_if(&mut self, needed: bool) -> Option<u64> {
        if needed { self.take() } else { None }
    }

    /// An object answered, or never bound, is idle again.
    pub fn give(&mut self, object: u64) {
        self.idle.push(object);
    }

    /// Whether every object is bound.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.idle.is_empty()
    }

    /// How many are idle.
    #[must_use]
    pub fn idle(&self) -> usize {
        self.idle.len()
    }
}

/// What the program does next, given the parked commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Make the checkpoint and answer.
    Flush,
    /// Receive until `deadline` (0: only what is queued). `due` says the
    /// checkpoint is due and the request that comes is one of the drained.
    Receive {
        /// Absolute time, or 0.
        deadline: u64,
        /// The checkpoint is due now.
        due: bool,
    },
}

/// The next step. `due` is [`super::Service::due`], `next` the service's own
/// next deadline, `drained` the requests taken since the checkpoint fell due.
#[must_use]
pub fn step(due: Option<u64>, now: u64, next: u64, drained: usize) -> Step {
    match due {
        None => Step::Receive { deadline: next, due: false },
        Some(due) if now >= due => {
            if drained >= DRAIN_MAX {
                Step::Flush
            } else {
                Step::Receive { deadline: 0, due: true }
            }
        }
        Some(due) => Step::Receive { deadline: next.min(due), due: false },
    }
}

/// How much of the gap is left at `now`: the program waits this long again
/// until it is 0, so that an early return of its wait cannot make a
/// checkpoint sooner than the gap allows.
#[must_use]
pub const fn remaining(now: u64, due: u64) -> u64 {
    due.saturating_sub(now)
}
