//! The state machine behind `SEND`, `CALL`, `RECEIVE`, `SIGNAL` and `WAIT`: who
//! waits on which endpoint, notification or reply object, in what order they
//! are served, and which wake-ups are still wanted. It knows nothing of capabilities, address spaces
//! or registers; the scheduler asks it questions and does what the answers
//! imply. Portable, and generic over what a thread is: a thread is a number
//! below `N`.
//!
//! Nothing here allocates, so a blocked call costs the kernel no memory that
//! the caller did not already pay for. A thread waits on at most one object,
//! so the one `Link` it owns is all the queueing it needs: each endpoint and
//! notification holds only the two ends of an intrusive list through the
//! `Link`s of the threads waiting on it, which makes joining at the back and
//! leaving from anywhere cost the same however many wait.
//!
//! Every wait has an epoch, counted up each time its thread blocks. A thread
//! can be woken several ways, a message, a signal, the loss of what it waits
//! on, and later a deadline, and the ways may race. A waker that holds an old
//! epoch finds the thread already woken, or woken and waiting again, and does
//! nothing; so a wake-up that was queued somewhere cheap to forget, as a
//! deadline is, never has to be taken back.
//!
//! Locking: each object's lists and bits are protected by that object's own
//! lock, which the caller takes (see `sync::rank`); a thread's `Link` is
//! protected by the lock of the object whose list or reply it is in, and
//! changes only while the caller holds that. The links sit behind locks of
//! their own all the same, which are never contended: they let a deadline or
//! a deletion read where a thread waits, without any object's lock, to learn
//! which object's lock to take and then check again under it.
#![forbid(unsafe_code)]

use crate::cap::Rights;
use crate::sync::{Guard, SpinLock, array_of, rank};

/// No thread: the end of a list.
const NIL: u16 = u16::MAX;

/// A capability a blocked sender offers, as it was when the send began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub slot: u64,
    /// The capability that was in `slot` when the send began.
    pub id: u64,
    pub rights: Rights,
}

/// How many capabilities and data words a message carries.
pub const CAPS: usize = 4;
pub const WORDS: usize = 4;

/// What a blocked sender or caller is sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parcel {
    /// The label and the flags the sender may set (`MOVE`); or, for a fault,
    /// which only the kernel makes, `FAULT`.
    pub info: u64,
    pub words: [u64; WORDS],
    /// Per position of the message's slots: the capability to give, if any.
    pub transfers: [Option<Transfer>; CAPS],
    /// The badge of the capability it sends through.
    pub badge: u64,
    /// The id of the capability it sends through, so that deleting that
    /// capability ends a send still queued, even when the sender holds
    /// another one to the same endpoint. Zero for a reply, which goes through
    /// none.
    pub via: u64,
    /// Whether the sender is a caller, and so waits for the reply.
    pub call: bool,
    /// For a caller: where the capabilities of its reply go.
    pub accept: Window,
}

impl Parcel {
    /// Whether it carries capabilities.
    pub fn has_transfers(&self) -> bool {
        self.transfers.iter().any(Option::is_some)
    }

    pub const EMPTY: Parcel = Parcel {
        info: 0,
        words: [0; WORDS],
        transfers: [None; CAPS],
        badge: 0,
        via: 0,
        call: false,
        accept: Window::NONE,
    };

    /// A message of one word and nothing else; for tests.
    pub const fn word(message: u64) -> Parcel {
        Parcel {
            words: [message, 0, 0, 0],
            ..Parcel::EMPTY
        }
    }
}

/// The slots in which a receiver takes the capabilities of a message: `len`
/// of them from `base` (`abi::call::RECEIVE`). The capability in position `k`
/// of the message goes in slot `base + k`; the kernel never picks a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub len: u8,
    pub base: u16,
}

impl Window {
    /// Takes no capabilities.
    pub const NONE: Window = Window { len: 0, base: 0 };

    /// The window the first word of a `CALL`, `RECEIVE` or `REPLY_RECEIVE`
    /// names; `None` if it is longer than a message or not all slots.
    pub fn from_word(word: u64) -> Option<Window> {
        let len = (word >> abi::ACCEPT_SHIFT) & 0xffff;
        let base = (word >> abi::RECEIVE_BASE_SHIFT) & 0xffff;
        if len > abi::MAX_ACCEPT || base + len > abi::SLOTS as u64 {
            return None;
        }
        Some(Window {
            len: len as u8,
            base: base as u16,
        })
    }
}

/// Which list a waiting thread is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queued {
    No,
    Senders,
    Receivers,
    Waiters,
    /// A caller whose message was taken: it waits for its reply, which is
    /// bound to it in the reply object, not in a list.
    Reply,
}

/// A thread's place in the list it waits in, and what it waits with.
#[derive(Clone, Copy)]
struct Link {
    next: u16,
    prev: u16,
    on: Queued,
    /// Counts the times the thread has blocked. Never reset, even when the
    /// thread the slot stands for is replaced, so a wake-up meant for the
    /// old one cannot reach the new.
    epoch: u64,
    /// Whether the thread is blocked now; the wait of `epoch`.
    waiting: bool,
    parcel: Parcel,
    /// For a waiter: the bits it wants. Zero means all of them.
    mask: u64,
    /// The slot of the object whose lock protects this link: the endpoint or
    /// notification it is queued on, or the reply object it waits for.
    slot: u16,
}

/// Where a thread waits, as of one look: enough to take the lock of the
/// object and see whether it is still true.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wait {
    pub epoch: u64,
    pub on: Queued,
    /// The slot of the endpoint, notification or reply object.
    pub slot: u16,
}

impl Link {
    const NEW: Link = Link {
        next: NIL,
        prev: NIL,
        on: Queued::No,
        epoch: 0,
        waiting: false,
        parcel: Parcel::EMPTY,
        mask: 0,
        slot: 0,
    };
}

/// The two ends of a list of waiting threads, oldest first. It belongs to one
/// object, and its threads' links to a `Threads`; both must be the same ones
/// each time, and a thread is removed only from the list it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct List {
    head: u16,
    tail: u16,
}

impl List {
    pub const fn new() -> Self {
        List {
            head: NIL,
            tail: NIL,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.head == NIL
    }
}

impl Default for List {
    fn default() -> Self {
        Self::new()
    }
}

/// The links of every thread, `N` of them.
pub struct Threads<const N: usize> {
    links: [SpinLock<Link>; N],
}

impl<const N: usize> Default for Threads<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Threads<N> {
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        assert!(N < NIL as usize, "a thread is a 16-bit number");
        Threads {
            links: array_of!(N, SpinLock::new(Link::NEW)),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Self {
        assert!(N < NIL as usize, "a thread is a 16-bit number");
        Threads {
            links: array_of!(N, SpinLock::new(Link::NEW)),
        }
    }

    fn link(&self, thread: usize) -> Guard<'_, Link> {
        crate::tally::threads(1);
        self.links[thread].lock_rank(rank::LINK | thread as u32)
    }

    /// Puts `thread` at the back of `list`, as a wait that begins now, and
    /// returns the wait's epoch. `slot` is the object `list` belongs to.
    fn push(
        &self,
        list: &mut List,
        on: Queued,
        slot: u16,
        thread: usize,
        parcel: Parcel,
        mask: u64,
    ) -> u64 {
        let tail = list.tail;
        // Never two links at once: the object's lock is what keeps the others
        // from this one, and the lists' neighbours.
        let epoch = {
            let mut link = self.link(thread);
            assert!(
                !link.waiting && link.on == Queued::No,
                "a thread waits once"
            );
            link.epoch += 1;
            link.waiting = true;
            link.on = on;
            link.slot = slot;
            link.parcel = parcel;
            link.mask = mask;
            link.next = NIL;
            link.prev = tail;
            link.epoch
        };
        match tail {
            NIL => list.head = thread as u16,
            tail => self.link(usize::from(tail)).next = thread as u16,
        }
        list.tail = thread as u16;
        epoch
    }

    /// Takes `thread` out of `list`, wherever it is, and ends its wait; or,
    /// with `hold` the slot of a reply object, if it is a caller, leaves it
    /// waiting on in the same wait, now for the answer, with no instant in
    /// which it is waiting for nothing.
    fn unlink(&self, list: &mut List, thread: usize, hold: Option<u16>) {
        let Link {
            next, prev, parcel, ..
        } = *self.link(thread);
        match prev {
            NIL => list.head = next,
            prev => self.link(usize::from(prev)).next = next,
        }
        match next {
            NIL => list.tail = prev,
            next => self.link(usize::from(next)).prev = prev,
        }
        let mut link = self.link(thread);
        link.next = NIL;
        link.prev = NIL;
        match hold {
            Some(slot) if parcel.call => {
                link.on = Queued::Reply;
                link.slot = slot;
            }
            _ => {
                link.on = Queued::No;
                link.waiting = false;
            }
        }
    }

    /// The thread after `thread` in its list: the one that has waited the
    /// next longest.
    fn after(&self, thread: usize) -> Option<usize> {
        match self.link(thread).next {
            NIL => None,
            next => Some(usize::from(next)),
        }
    }

    fn first(&self, list: &List) -> Option<usize> {
        match list.head {
            NIL => None,
            head => Some(usize::from(head)),
        }
    }

    /// `thread`, which has just been taken out of a sender queue, as a caller
    /// whose message was taken, waits on in the same wait: the epoch, and so
    /// any deadline that was set for it, stays. `slot` is the reply object.
    pub fn hold(&self, thread: usize, slot: u16) {
        let mut link = self.link(thread);
        assert!(
            !link.waiting && link.on == Queued::No,
            "a thread waits once"
        );
        link.waiting = true;
        link.on = Queued::Reply;
        link.slot = slot;
    }

    /// `thread` begins a wait for a reply now, as a caller whose message went
    /// straight to a receiver, at the reply object in `slot`. Returns the
    /// wait's epoch.
    pub fn begin_hold(&self, thread: usize, slot: u16) -> u64 {
        let mut link = self.link(thread);
        assert!(
            !link.waiting && link.on == Queued::No,
            "a thread waits once"
        );
        link.epoch += 1;
        link.waiting = true;
        link.on = Queued::Reply;
        link.slot = slot;
        link.epoch
    }

    /// Ends the wait for a reply of `thread`; false if it was not in one.
    pub fn release_hold(&self, thread: usize) -> bool {
        let mut link = self.link(thread);
        if link.on != Queued::Reply {
            return false;
        }
        link.on = Queued::No;
        link.waiting = false;
        true
    }

    /// What `thread` is sending, if it waits as a sender.
    pub fn parcel(&self, thread: usize) -> Parcel {
        self.link(thread).parcel
    }

    /// The bits `thread` waits for, if it waits as a waiter; zero means all.
    pub fn mask(&self, thread: usize) -> u64 {
        self.link(thread).mask
    }

    /// The epoch of `thread`'s latest wait.
    pub fn epoch(&self, thread: usize) -> u64 {
        self.link(thread).epoch
    }

    /// Whether `thread` is still in the wait that began with `epoch`: nothing
    /// has woken it since. A wake-up that cannot be taken back checks this
    /// first.
    pub fn is_waiting(&self, thread: usize, epoch: u64) -> bool {
        let link = self.link(thread);
        link.waiting && link.epoch == epoch
    }

    /// Where `thread` waits now, if it does. Without the lock of the object
    /// that is only a hint, to know which lock to take: look again under it.
    pub fn wait(&self, thread: usize) -> Option<Wait> {
        let link = self.link(thread);
        link.waiting.then_some(Wait {
            epoch: link.epoch,
            on: link.on,
            slot: link.slot,
        })
    }

    /// Whether `thread` is on a list, which only a wait puts it on.
    pub fn is_queued(&self, thread: usize) -> bool {
        self.link(thread).on != Queued::No
    }
}

/// Where senders and receivers meet. Whichever side comes first waits for the
/// other; whoever waited longest is served first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Endpoint {
    senders: List,
    receivers: List,
    /// This endpoint's slot in the kernel's table of them, which the links of
    /// the threads in its lists name.
    slot: u16,
    /// No capability with `RECEIVE` to it is left, and none can appear. Read
    /// and set under the endpoint's lock, so a send either finds it set or
    /// has queued before the close, which wakes it. Never cleared.
    closed: bool,
    /// Calls through it lend the caller's context (`docs/realtime.md` 9).
    /// Set as the endpoint is made, and never changed.
    donating: bool,
}

impl Endpoint {
    pub const fn new() -> Self {
        Endpoint {
            senders: List::new(),
            receivers: List::new(),
            slot: 0,
            closed: false,
            donating: false,
        }
    }

    pub fn is_donating(&self) -> bool {
        self.donating
    }

    pub fn set_donating(&mut self) {
        self.donating = true;
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Marks the endpoint closed. The caller then takes the senders out.
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// Whether no receiver waits here.
    pub fn receivers_idle(&self) -> bool {
        self.receivers.is_empty()
    }

    pub fn set_slot(&mut self, slot: u16) {
        self.slot = slot;
    }

    pub fn slot(&self) -> u16 {
        self.slot
    }

    /// The receiver that has waited longest, left in place: a sender may find
    /// it cannot give it what it carries, and then it must keep waiting.
    pub fn receiver<const N: usize>(&self, threads: &Threads<N>) -> Option<usize> {
        threads.first(&self.receivers)
    }

    /// Takes the receiver that has waited longest out of the queue, to be woken.
    pub fn take_receiver<const N: usize>(&mut self, threads: &Threads<N>) -> Option<usize> {
        let first = threads.first(&self.receivers)?;
        threads.unlink(&mut self.receivers, first, None);
        Some(first)
    }

    /// The sender that has waited longest, and what it sends, taken out of the
    /// queue to be woken.
    pub fn take_sender<const N: usize>(
        &mut self,
        threads: &Threads<N>,
    ) -> Option<(usize, Parcel)> {
        self.take_sender_holding(threads, None)
    }

    /// As `take_sender`; but a caller, instead of being taken out of its wait,
    /// goes on in it, for the answer, at the reply object in `reply`, with no
    /// moment in which it waits for nothing and a deadline could miss it.
    pub fn take_sender_holding<const N: usize>(
        &mut self,
        threads: &Threads<N>,
        reply: Option<u16>,
    ) -> Option<(usize, Parcel)> {
        let first = threads.first(&self.senders)?;
        let parcel = threads.parcel(first);
        threads.unlink(&mut self.senders, first, reply);
        Some((first, parcel))
    }

    /// Whether some waiting sender carries capabilities.
    pub fn senders_carry<const N: usize>(&self, threads: &Threads<N>) -> bool {
        let mut at = threads.first(&self.senders);
        while let Some(thread) = at {
            if threads.parcel(thread).transfers.iter().any(Option::is_some) {
                return true;
            }
            at = threads.after(thread);
        }
        false
    }

    /// `sender` waits for a receiver, with `parcel`. Returns the wait's epoch.
    pub fn queue_sender<const N: usize>(
        &mut self,
        threads: &Threads<N>,
        sender: usize,
        parcel: Parcel,
    ) -> u64 {
        threads.push(
            &mut self.senders,
            Queued::Senders,
            self.slot,
            sender,
            parcel,
            0,
        )
    }

    /// `receiver` waits for a sender. Returns the wait's epoch.
    pub fn queue_receiver<const N: usize>(
        &mut self,
        threads: &Threads<N>,
        receiver: usize,
    ) -> u64 {
        threads.push(
            &mut self.receivers,
            Queued::Receivers,
            self.slot,
            receiver,
            Parcel::EMPTY,
            0,
        )
    }

    /// Takes `thread` out of whichever queue of this endpoint it waits in, so
    /// that it can be woken for some other reason. False if it is in neither.
    pub fn remove<const N: usize>(&mut self, threads: &Threads<N>, thread: usize) -> bool {
        let on = threads.link(thread).on;
        match on {
            Queued::Senders => threads.unlink(&mut self.senders, thread, None),
            Queued::Receivers => threads.unlink(&mut self.receivers, thread, None),
            _ => return false,
        }
        true
    }

    /// Whether some sender or caller waits here for a receiver.
    pub fn has_senders(&self) -> bool {
        !self.senders.is_empty()
    }

    /// Whether anyone waits here.
    pub fn is_idle(&self) -> bool {
        self.senders.is_empty() && self.receivers.is_empty()
    }
}

/// Where a reply object stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyState {
    /// Nobody waits to receive with it and no caller is bound to it.
    Idle,
    /// The thread waits to receive with it.
    Armed(usize),
    /// The thread called, and waits for the answer to be given through it.
    Bound(usize),
}

/// What a server holds so that one caller at a time can be answered: it is
/// armed when the server waits to receive with it, bound to the caller whose
/// call it then takes, and idle again once the answer is given, the caller
/// stops waiting for any reason, or the message was only sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    state: ReplyState,
    /// Where the thread it is armed or bound for takes capabilities.
    accept: Window,
    /// This reply object's slot in the kernel's table of them.
    slot: u16,
}

impl Reply {
    pub const fn new() -> Self {
        Reply {
            state: ReplyState::Idle,
            accept: Window::NONE,
            slot: 0,
        }
    }

    pub fn set_slot(&mut self, slot: u16) {
        self.slot = slot;
    }

    pub fn slot(&self) -> u16 {
        self.slot
    }

    pub fn state(&self) -> ReplyState {
        self.state
    }

    /// Where the armed receiver, or the bound caller, takes capabilities.
    pub fn accept(&self) -> Window {
        self.accept
    }

    /// `receiver` waits to receive with it.
    pub fn arm(&mut self, receiver: usize, accept: Window) {
        assert_eq!(self.state, ReplyState::Idle, "only an idle reply is armed");
        self.state = ReplyState::Armed(receiver);
        self.accept = accept;
    }

    /// The call of `caller` was taken by the thread armed with it.
    pub fn bind(&mut self, caller: usize, accept: Window) {
        assert!(
            !matches!(self.state, ReplyState::Bound(_)),
            "a reply answers one caller"
        );
        self.state = ReplyState::Bound(caller);
        self.accept = accept;
    }

    /// Nobody is armed or bound any longer.
    pub fn clear(&mut self) {
        self.state = ReplyState::Idle;
        self.accept = Window::NONE;
    }
}

impl Default for Reply {
    fn default() -> Self {
        Self::new()
    }
}

/// Bits that signallers set and waiters collect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Notification {
    bits: u64,
    waiters: List,
    /// This notification's slot in the kernel's table of them.
    slot: u16,
}

impl Notification {
    pub const fn new() -> Self {
        Notification {
            bits: 0,
            waiters: List::new(),
            slot: 0,
        }
    }

    pub fn set_slot(&mut self, slot: u16) {
        self.slot = slot;
    }

    /// The bits set and not yet collected.
    pub fn pending(&self) -> u64 {
        self.bits
    }

    /// Sets `bits`. Waiters are not woken: `next_waiter` says who now can be.
    pub fn signal(&mut self, bits: u64) {
        self.bits |= bits;
    }

    /// Collects the pending bits that `mask` names, all of them if it is zero.
    /// Zero if there are none.
    pub fn take(&mut self, mask: u64) -> u64 {
        let wanted = if mask == 0 { u64::MAX } else { mask };
        let taken = self.bits & wanted;
        self.bits &= !taken;
        taken
    }

    /// The waiter that has waited longest among those with a pending bit they
    /// want, taken out of the queue with the bits it collects, to be woken.
    /// Call again until it says none: bits that one waiter's mask left may
    /// satisfy another's.
    pub fn next_waiter<const N: usize>(&mut self, threads: &Threads<N>) -> Option<(usize, u64)> {
        if self.bits == 0 {
            return None;
        }
        let mut at = threads.first(&self.waiters);
        while let Some(thread) = at {
            let bits = self.take(threads.mask(thread));
            if bits != 0 {
                threads.unlink(&mut self.waiters, thread, None);
                return Some((thread, bits));
            }
            at = threads.after(thread);
        }
        None
    }

    /// `waiter` waits for a bit in `mask`, or any if it is zero. Returns the
    /// wait's epoch.
    pub fn queue_waiter<const N: usize>(
        &mut self,
        threads: &Threads<N>,
        waiter: usize,
        mask: u64,
    ) -> u64 {
        threads.push(
            &mut self.waiters,
            Queued::Waiters,
            self.slot,
            waiter,
            Parcel::EMPTY,
            mask,
        )
    }

    /// Takes `thread` out of the queue, so that it can be woken for some other
    /// reason. False if it is not in it.
    pub fn remove<const N: usize>(&mut self, threads: &Threads<N>, thread: usize) -> bool {
        if threads.link(thread).on != Queued::Waiters {
            return false;
        }
        threads.unlink(&mut self.waiters, thread, None);
        true
    }

    /// Whether anyone waits here.
    pub fn is_idle(&self) -> bool {
        self.waiters.is_empty()
    }
}
