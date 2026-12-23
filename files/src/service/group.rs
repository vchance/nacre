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
