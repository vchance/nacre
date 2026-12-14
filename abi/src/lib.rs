//! The system-call interface between the kernel and programs. The kernel
//! (`nacre-core`) and the `user` library both take these numbers from here, so
//! they cannot drift apart.
//!
//! A system call is a number and up to eight argument words, and returns up to
//! eight result words, the first a status. A call ignores the arguments it does
//! not take, and the results it does not give are zero. An unknown number
//! returns `status::INVALID`.
#![no_std]

/// Argument and result words of a system call.
pub const ARGS: usize = 8;
/// Data words in a message.
pub const MESSAGE_WORDS: usize = 4;
/// Capabilities in a message.
pub const CAPS: usize = 4;
/// Slots in a capability table.
pub const SLOTS: usize = 32;
/// The slot every program starts with its budget in.
pub const BUDGET_SLOT: usize = SLOTS - 1;

/// System call numbers.
pub mod call {
    /// (address, length)
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    /// Retired: the numbers 2 and 3 were the one-word `SEND` and `RECEIVE`.
    /// They return `status::INVALID`, as any unknown number does.
    pub const RETIRED: [u64; 2] = [2, 3];
    /// (notification)
    pub const SIGNAL: u64 = 4;
    /// (notification, mask: 0 for every bit, -, deadline: the time to give up,
    /// in nanoseconds on the clock; 0 does not wait, `NEVER` waits for ever)
    /// -> bits
    pub const WAIT: u64 = 5;
    /// (memory, address)
    pub const MAP: u64 = 6;
    /// (slot) -> how many capabilities were deleted
    pub const REVOKE: u64 = 7;
    /// (budget, pages) -> slot: a new memory object, readable and writable,
    /// paid for by the budget.
    pub const ALLOCATE: u64 = 8;
    /// (budget, pages) -> slot: a new budget holding pages taken from this one.
    pub const SPLIT: u64 = 9;
    /// (budget, kind: one of `super::kind`) -> slot
    pub const CREATE: u64 = 10;
    /// (slot): drops that capability, and what was mapped through it.
    pub const DELETE: u64 = 11;
    /// (slot, rights to keep, badge: 0 keeps the source's) -> slot: a new
    /// capability for the same object, with fewer rights, and a badge if the
    /// source has none.
    pub const DERIVE: u64 = 12;
    /// () -> nanoseconds on the monotonic clock
    pub const CLOCK: u64 = 13;
    /// (endpoint | accept << 32, info, slots, deadline, m0..m3) -> (info,
    /// slots, -, -, m0..m3) of the reply. Sends, then waits for the answer,
    /// both until the deadline.
    pub const CALL: u64 = 14;
    /// As `CALL`, and returns only a status: waits only for a receiver.
    pub const SEND: u64 = 15;
    /// (endpoint | reply << 16 | accept << 32, -, -, deadline) -> (info,
    /// slots, badge, m0..m3 at r4..r7)
    pub const RECEIVE: u64 = 16;
    /// (reply, info, slots, -, m0..m3): answers the caller bound to the reply.
    pub const REPLY: u64 = 17;
    /// `REPLY` then `RECEIVE`, with the arguments of both, in one call.
    pub const REPLY_RECEIVE: u64 = 18;
    /// () -> (major, minor, features), as the words after the status: the
    /// ABI version of the kernel and a bitmap of `super::feature`. The major
    /// version changes only when the meaning of a call changes; call numbers
    /// are never reused. The minor version grows when calls are added. Programs
    /// check it once, at start.
    pub const VERSION: u64 = 19;
    /// (budget) -> slot: a new thread of the caller's domain, stopped: it has
    /// no registers yet and never runs until `THREAD_START`. The capability
    /// in `slot` names it and has `rights::CONTROL`. The thread's object is
    /// paid for by the budget (its share of an object chunk, as an
    /// endpoint's is). `NO_MEMORY` if the budget cannot pay or the kernel has
    /// no free thread slot.
    pub const THREAD_CREATE: u64 = 20;
    /// (thread, entry, stack, argument): starts a stopped thread at `entry`,
    /// with `stack` as its stack pointer and `argument` in its first argument
    /// register, on the core that handles this call. Needs `rights::CONTROL`.
    /// `INVALID` if the thread is not stopped (started already), is not in the
    /// caller's domain, or if `entry` or `stack` is not an address of a
    /// program; `GONE` if the thread has ended.
    pub const THREAD_START: u64 = 21;
    /// (): ends the calling thread. It does not return. If it was the last
    /// thread of its domain that has been started, the domain ends as by
    /// `EXIT`; otherwise the rest of the domain runs on. The thread's slot is
    /// free for a new thread, and capabilities to it read as `GONE`.
    pub const THREAD_EXIT: u64 = 22;
    /// (thread): ends another thread of the caller's domain, whatever it is
    /// doing, and returns when it has stopped: if it was running on another
    /// core, only after that core has stopped it. Needs `rights::CONTROL`.
    /// `GONE` if the thread has ended already; `INVALID` if it is in another
    /// domain. A thread that stops itself does what `THREAD_EXIT` does.
    pub const THREAD_STOP: u64 = 23;
}

/// The ABI version this interface describes. The kernel reports it with
/// `call::VERSION`.
pub const VERSION_MAJOR: u64 = 1;
pub const VERSION_MINOR: u64 = 1;

/// Bits of the feature bitmap `call::VERSION` returns, for parts of the
/// interface a kernel may or may not have. A bit is never reused.
pub mod feature {
    /// No optional feature.
    pub const NONE: u64 = 0;
    /// Several threads in a domain: `THREAD_CREATE`, `THREAD_START`,
    /// `THREAD_EXIT` and `THREAD_STOP`, and `rights::CONTROL`.
    pub const THREADS: u64 = 1;
    /// Every feature this kernel has.
    pub const ALL: u64 = THREADS;
}

/// What `CREATE` makes. Threads are not here: a thread is made by
/// `THREAD_CREATE`, which puts it in the caller's own domain and needs a free
/// slot of the kernel's fixed table of threads, so it is not one more kind of
/// object that any budget makes anywhere. `CREATE` of an unknown kind returns
/// `INVALID`.
pub mod kind {
    pub const ENDPOINT: u64 = 0;
    pub const NOTIFICATION: u64 = 1;
    pub const REPLY: u64 = 2;
}

/// The bits of a message's info word: the label below, flags above.
pub mod info {
    pub const LABEL: u64 = 0xffff_ffff;
    /// Where the flags start.
    pub const FLAGS_SHIFT: u32 = 32;
    /// Sent: the capabilities leave the sender's table instead of being derived.
    pub const MOVE: u64 = 1 << 32;
    /// Received: a reply is expected, through the reply object.
    pub const CALLED: u64 = 1 << 33;
    /// Received by `REPLY_RECEIVE`: the reply found no caller.
    pub const REPLY_LOST: u64 = 1 << 34;
}

/// The first result word of every call.
pub mod status {
    pub const OK: u64 = 0;
    pub const NO_CAPABILITY: u64 = 1;
    pub const NOT_PERMITTED: u64 = 2;
    pub const BAD_ADDRESS: u64 = 3;
    /// The object or capability went away.
    pub const GONE: u64 = 4;
    pub const FULL: u64 = 5;
    pub const NO_MEMORY: u64 = 6;
    /// An argument the kernel does not accept, or a call that does not exist.
    pub const INVALID: u64 = 7;
    /// The deadline came before what the call waited for.
    pub const TIMED_OUT: u64 = 8;
    /// The receiver of a message cannot take its capabilities: too many for
    /// its `accept`, or no room in its table. The receiver is unaffected.
    pub const REFUSED: u64 = 9;
}

/// Rights bits of a capability.
pub mod rights {
    pub const SEND: u64 = 1;
    pub const RECEIVE: u64 = 2;
    pub const SIGNAL: u64 = 4;
    pub const WAIT: u64 = 8;
    pub const READ: u64 = 16;
    pub const WRITE: u64 = 32;
    /// Draw on a budget.
    pub const SPEND: u64 = 64;
    /// Messages sent through an endpoint capability may carry capabilities.
    pub const GRANT: u64 = 128;
    /// Start and stop a thread: the right a thread capability has, and the
    /// only one that means anything on it.
    pub const CONTROL: u64 = 256;
    pub const ALL: u64 = 511;
}

/// No capability, in the slot field of a call that takes one slot.
pub const NONE: u64 = u64::MAX;
/// No capability, in one of the four 16-bit fields of a message's slots word.
pub const NO_SLOT: u64 = 0xffff;
/// The slots word of a message with no capabilities.
pub const NO_SLOTS: u64 = u64::MAX;
/// The most capabilities a receiver may say it takes.
pub const MAX_ACCEPT: u64 = CAPS as u64;
/// A deadline that never comes.
pub const NEVER: u64 = u64::MAX;
