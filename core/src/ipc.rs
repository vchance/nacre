//! The state machine behind `SEND`, `RECEIVE`, `SIGNAL` and `WAIT`: who waits
//! on which endpoint or notification, in what order they are served, and which
//! wake-ups are still wanted. It knows nothing of capabilities, address spaces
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
#![forbid(unsafe_code)]

use crate::cap::Rights;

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

/// What a blocked sender is sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parcel {
    pub message: u64,
    pub transfer: Option<Transfer>,
    /// The badge of the capability it sends through.
    pub badge: u64,
}

impl Parcel {
    const EMPTY: Parcel = Parcel {
        message: 0,
        transfer: None,
        badge: 0,
    };
}

/// Which list a waiting thread is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Queued {
    No,
    Senders,
    Receivers,
    Waiters,
}

/// A thread's place in the list it waits in, and what it waits with.
#[derive(Clone, Copy)]
struct Link {
    next: u16,
    prev: u16,
    on: Queued,
    /// Counts the times the thread has blocked. Never reset, even when the
    /// process the thread stands for is replaced, so a wake-up meant for the
    /// old one cannot reach the new.
    epoch: u64,
    /// Whether the thread is blocked now; the wait of `epoch`.
    waiting: bool,
    parcel: Parcel,
    /// For a waiter: the bits it wants. Zero means all of them.
    mask: u64,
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
    links: [Link; N],
}

impl<const N: usize> Default for Threads<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Threads<N> {
    pub const fn new() -> Self {
        assert!(N < NIL as usize, "a thread is a 16-bit number");
        Threads {
            links: [Link::NEW; N],
        }
    }

    /// Puts `thread` at the back of `list`, as a wait that begins now, and
    /// returns the wait's epoch.
    fn push(
        &mut self,
        list: &mut List,
        on: Queued,
        thread: usize,
        parcel: Parcel,
        mask: u64,
    ) -> u64 {
        let link = &mut self.links[thread];
        assert!(
            !link.waiting && link.on == Queued::No,
            "a thread waits once"
        );
        link.epoch += 1;
        link.waiting = true;
        link.on = on;
        link.parcel = parcel;
        link.mask = mask;
        link.next = NIL;
        link.prev = list.tail;
        let epoch = link.epoch;
        match list.tail {
            NIL => list.head = thread as u16,
            tail => self.links[usize::from(tail)].next = thread as u16,
        }
        list.tail = thread as u16;
        epoch
    }

    /// Takes `thread` out of `list`, wherever it is, and ends its wait.
    fn unlink(&mut self, list: &mut List, thread: usize) {
        let Link { next, prev, .. } = self.links[thread];
        match prev {
            NIL => list.head = next,
            prev => self.links[usize::from(prev)].next = next,
        }
        match next {
            NIL => list.tail = prev,
            next => self.links[usize::from(next)].prev = prev,
        }
        let link = &mut self.links[thread];
        link.next = NIL;
        link.prev = NIL;
        link.on = Queued::No;
        link.waiting = false;
    }

    /// The thread after `thread` in its list: the one that has waited the
    /// next longest.
    fn after(&self, thread: usize) -> Option<usize> {
        match self.links[thread].next {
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

    /// What `thread` is sending, if it waits as a sender.
    pub fn parcel(&self, thread: usize) -> Parcel {
        self.links[thread].parcel
    }

    /// The bits `thread` waits for, if it waits as a waiter; zero means all.
    pub fn mask(&self, thread: usize) -> u64 {
        self.links[thread].mask
    }

    /// The epoch of `thread`'s latest wait.
    pub fn epoch(&self, thread: usize) -> u64 {
        self.links[thread].epoch
    }

    /// Whether `thread` is still in the wait that began with `epoch`: nothing
    /// has woken it since. A wake-up that cannot be taken back checks this
    /// first.
    pub fn is_waiting(&self, thread: usize, epoch: u64) -> bool {
        let link = &self.links[thread];
        link.waiting && link.epoch == epoch
    }

    /// Whether `thread` is on a list, which only a wait puts it on.
    pub fn is_queued(&self, thread: usize) -> bool {
        self.links[thread].on != Queued::No
    }
}

/// Where senders and receivers meet. Whichever side comes first waits for the
/// other; whoever waited longest is served first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Endpoint {
    senders: List,
    receivers: List,
}

impl Endpoint {
    pub const fn new() -> Self {
        Endpoint {
            senders: List::new(),
            receivers: List::new(),
        }
    }

    /// The receiver that has waited longest, left in place: a sender may find
    /// it cannot give it what it carries, and then it must keep waiting.
    pub fn receiver<const N: usize>(&self, threads: &Threads<N>) -> Option<usize> {
        threads.first(&self.receivers)
    }

    /// Takes the receiver that has waited longest out of the queue, to be woken.
    pub fn take_receiver<const N: usize>(&mut self, threads: &mut Threads<N>) -> Option<usize> {
        let first = threads.first(&self.receivers)?;
        threads.unlink(&mut self.receivers, first);
        Some(first)
    }

    /// The sender that has waited longest, and what it sends, taken out of the
    /// queue to be woken.
    pub fn take_sender<const N: usize>(
        &mut self,
        threads: &mut Threads<N>,
    ) -> Option<(usize, Parcel)> {
        let first = threads.first(&self.senders)?;
        let parcel = threads.parcel(first);
        threads.unlink(&mut self.senders, first);
        Some((first, parcel))
    }

    /// `sender` waits for a receiver, with `parcel`. Returns the wait's epoch.
    pub fn queue_sender<const N: usize>(
        &mut self,
        threads: &mut Threads<N>,
        sender: usize,
        parcel: Parcel,
    ) -> u64 {
        threads.push(&mut self.senders, Queued::Senders, sender, parcel, 0)
    }

    /// `receiver` waits for a sender. Returns the wait's epoch.
    pub fn queue_receiver<const N: usize>(
        &mut self,
        threads: &mut Threads<N>,
        receiver: usize,
    ) -> u64 {
        threads.push(
            &mut self.receivers,
            Queued::Receivers,
            receiver,
            Parcel::EMPTY,
            0,
        )
    }

    /// Takes `thread` out of whichever queue of this endpoint it waits in, so
    /// that it can be woken for some other reason. False if it is in neither.
    pub fn remove<const N: usize>(&mut self, threads: &mut Threads<N>, thread: usize) -> bool {
        match threads.links[thread].on {
            Queued::Senders => threads.unlink(&mut self.senders, thread),
            Queued::Receivers => threads.unlink(&mut self.receivers, thread),
            _ => return false,
        }
        true
    }

    /// Whether anyone waits here.
    pub fn is_idle(&self) -> bool {
        self.senders.is_empty() && self.receivers.is_empty()
    }
}

/// Bits that signallers set and waiters collect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Notification {
    bits: u64,
    waiters: List,
}

impl Notification {
    pub const fn new() -> Self {
        Notification {
            bits: 0,
            waiters: List::new(),
        }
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
    pub fn next_waiter<const N: usize>(
        &mut self,
        threads: &mut Threads<N>,
    ) -> Option<(usize, u64)> {
        if self.bits == 0 {
            return None;
        }
        let mut at = threads.first(&self.waiters);
        while let Some(thread) = at {
            let bits = self.take(threads.mask(thread));
            if bits != 0 {
                threads.unlink(&mut self.waiters, thread);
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
        threads: &mut Threads<N>,
        waiter: usize,
        mask: u64,
    ) -> u64 {
        threads.push(
            &mut self.waiters,
            Queued::Waiters,
            waiter,
            Parcel::EMPTY,
            mask,
        )
    }

    /// Takes `thread` out of the queue, so that it can be woken for some other
    /// reason. False if it is not in it.
    pub fn remove<const N: usize>(&mut self, threads: &mut Threads<N>, thread: usize) -> bool {
        if threads.links[thread].on != Queued::Waiters {
            return false;
        }
        threads.unlink(&mut self.waiters, thread);
        true
    }

    /// Whether anyone waits here.
    pub fn is_idle(&self) -> bool {
        self.waiters.is_empty()
    }
}
