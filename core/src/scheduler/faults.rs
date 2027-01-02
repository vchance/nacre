//! Fault handlers (`docs/faults.md`): where a thread's faults go, delivering
//! one as a message, the answer, and what happens when the handler, or the
//! means to answer, is lost.
//!
//! A faulted thread waits as a caller does: in the handler endpoint's queue of
//! senders (`State::Sending`), or, once received, bound to the reply object
//! (`State::Calling`), with `Thread::fault` set to tell it from one. It has no
//! deadline and is on no run queue, so nothing runs it but an answer to resume.
//! Its registers stay as the fault left them.
//!
//! # Locks
//!
//! Everything here runs under the global lock with every table: the fault path
//! takes it, and an answer to a fault makes the replying call take it. Delivery
//! then takes the endpoint, the reply object, the link and the thread, as a
//! `CALL` does.
//!
//! Ending a thread or a domain takes other objects' locks, so what is found
//! while one is held (an answer to end, a deleted reply object, a closed
//! endpoint) is noted in `Global::pending` and done by `settle`, which every
//! such call runs before it lets the global lock go.
//!
//! # A chain of handlers ends
//!
//! A queued fault can only be answered if some thread can still receive it: a
//! thread of a domain that holds `RECEIVE` on the endpoint which is not itself
//! waiting for a handler, or one that is and whose own fault can still be
//! answered. `Search::good` finds the domains that have such a thread, from
//! what is kept of who can receive where (`answerers`): no capability table is
//! read. A fault that
//! nobody can answer (a thread that is its own handler, or a ring of faulted
//! handlers) has no handler. It is checked when a fault is raised and again
//! whenever something is taken away.

use super::*;
use crate::metrics::RegionFallback;
use crate::pager;

/// The search as it was at first, which sweeps the tables for every question.
/// Every search of the tests is compared with it.
#[cfg(all(test, not(loom)))]
#[path = "../tests/fault_search.rs"]
mod reference;

/// A bit for each domain.
type Domains = u64;
const _: () = assert!(MAX_DOMAINS <= Domains::BITS as usize);
/// Every domain.
const ALL: Domains = Domains::MAX >> (Domains::BITS as usize - MAX_DOMAINS);

/// What a search for answerable faults needs (`docs/design-fault-search.md`
/// section 4), read in one pass over the threads. It holds only while no
/// capability and no thread changes: one search, and no further.
///
/// A thread that waits counts for others only through its domain, so the
/// search is one for domains.
struct Search {
    /// The faulted threads.
    faulted: u64,
    /// For each of those: the domains that hold what answers it where it
    /// waits. None for one that waits for nothing.
    answerers: [Domains; MAX_THREADS],
    /// The domains that can answer as things are: with a thread that is not
    /// waiting for a handler, or with none yet.
    able: Domains,
    /// For each domain: who could answer one of its threads, and so make it
    /// able to answer others.
    rescue: [Domains; MAX_DOMAINS],
}

impl Search {
    /// The domains that can answer, or could once their own threads are
    /// answered.
    fn good(&self) -> Domains {
        // Turned round: for each domain, those that it makes good.
        let mut rescues = self.rescue;
        turn(&mut rescues);
        let mut good = self.able;
        // Those whose rescues have yet to join. Each is taken once.
        let mut next = good;
        while next != 0 {
            tally::domains(1);
            let d = next.trailing_zeros() as usize;
            next &= next - 1;
            let joining = rescues[d] & !good;
            good |= joining;
            next |= joining;
        }
        good
    }
}

/// Turns a square of bits round its diagonal: bit `b` of row `a` becomes bit
/// `a` of row `b`. Halves change places, then the halves of those, and so on
/// to single bits: `MAX_DOMAINS / 2` exchanges for each size.
fn turn(rows: &mut [Domains; MAX_DOMAINS]) {
    const { assert!(MAX_DOMAINS.is_power_of_two(), "it can be halved down to one") };
    let mut half = MAX_DOMAINS / 2;
    while half != 0 {
        // The bits whose number does not have the bit `half` set.
        let low = Domains::MAX / ((1u64 << half) + 1);
        for a in (0..MAX_DOMAINS).filter(|a| a & half == 0) {
            tally::domains(1);
            let b = a + half;
            let differ = ((rows[a] >> half) ^ rows[b]) & low;
            rows[a] ^= differ << half;
            rows[b] ^= differ;
        }
        half /= 2;
    }
}

/// What a fault handler is told: `abi::fault` says what the fields mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultReport {
    pub kind: u64,
    pub address: u64,
    pub ip: u64,
    pub access: u64,
    pub sp: u64,
}

impl FaultReport {
    /// The four words of the fault message.
    fn words(&self) -> [u64; 4] {
        let page = self.sp & !(PAGE as u64 - 1);
        [self.kind, self.address, self.ip, page | self.access]
    }
}

impl fmt::Display for FaultReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [kind, address, ip, _] = self.words();
        write!(
            f,
            "fault kind {kind}, access {}, address {address:#x}, instruction {ip:#x}",
            self.access
        )
    }
}

/// What `Locked::settle` is to do about a faulted thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pending {
    /// Its handler, or the means to answer through it, went: deliver again.
    Redeliver,
    PagerFailed(u64),
    /// End it.
    EndThread,
    /// End its domain.
    EndDomain,
}

/// Where a region fault goes.
enum Route {
    /// The entry already allows it: run the instruction again.
    Retry,
    /// To the region's pager, or failed as it would fail.
    Pager,
    /// The fault path any address takes.
    Ordinary,
}

/// What an answer to a fault says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Run again, from this address if it is not zero.
    Resume(u64),
    EndThread,
    EndDomain,
}

impl Verdict {
    /// The answer `answer` gives; a badly formed one ends the domain.
    fn of(answer: &Parcel) -> Verdict {
        use abi::fault::reply::{END_THREAD, RESUME};
        let [address, rest @ ..] = answer.words;
        let user = USER_BASE as u64..USER_END as u64;
        if answer.has_transfers() || rest != [0; 3] {
            return Verdict::EndDomain;
        }
        match (answer.info & info::LABEL) as u32 {
            RESUME if address == 0 || user.contains(&address) => Verdict::Resume(address),
            END_THREAD if address == 0 => Verdict::EndThread,
            // `END_DOMAIN`, and every badly formed answer.
            _ => Verdict::EndDomain,
        }
    }
}

impl<H: Host> Scheduler<H> {
    /// Thread `id`, held by the core that makes this call, has taken `fault`:
    /// stops it for its handler, or ends its domain if it has none.
    pub(super) fn fault(&self, id: ThreadId, fault: H::Fault) -> Flow {
        let t = id.slot;
        let report = {
            let thread = self.thread(t);
            let context = thread.context.as_ref().expect("its context is here");
            H::report_fault(&fault, context)
        };
        let mapping = H::mapping_fault(&fault);
        if let Some(flow) = self.shared_region_fault(id, report, mapping) {
            return flow;
        }
        let mut slow = self.lock_slow_for(Some(t), metrics::LOCK_FAULT);
        let mut locked = slow.view();
        self.thread(t).fault_cause = 0;
        let mut first = None;
        match locked.route_pager(t, report, mapping) {
            Route::Retry => return Flow::Ran,
            Route::Pager => {}
            Route::Ordinary => {
                if locked.recovered(t, &report) {
                    return Flow::Ran;
                }
                let (d, gone) = {
                    let thread = self.thread(t);
                    (thread.domain, !thread.alive || thread.dying)
                };
                if gone {
                    // Ended from another core; nothing to tell of it.
                } else if locked.raise(t, report) {
                    self.metrics.fault_delivered(d);
                } else {
                    // No handler as things are. `settle` decides, as for a
                    // fault delivered again: it first moves or fails what
                    // nothing can answer, and that may leave one.
                    locked.g.pending[t] = Some(Pending::Redeliver);
                    first = Some((t, &fault));
                }
            }
        }
        locked.settle_taking(first);
        let thread = self.thread(t);
        if thread.is(id) && !thread.dying {
            Flow::Blocked
        } else {
            Flow::Ended
        }
    }
}

impl<H: Host> Scheduler<H> {
    /// A region fault with the world lock held shared, when it can be seen
    /// here that it succeeds and leaves no other fault without an answerer
    /// (`docs/design-fault-locking.md` section 3.2). `None`, with nothing
    /// changed, sends it the exclusive way, which decides it again.
    fn shared_region_fault(
        &self,
        id: ThreadId,
        report: FaultReport,
        mapping: bool,
    ) -> Option<Flow> {
        if report.kind != abi::fault::kind::MEMORY || !self.shared_calls.load(Relaxed) {
            return None;
        }
        let t = id.slot;
        let d = self.domain_of(t);
        let mut hold = self.hold(t, d, metrics::LOCK_FAULT);
        let (g, table) = hold.parts(d);
        let domain = g.domains[d].as_ref()?;
        // Held until the fault is delivered, so that what is checked here
        // still holds then, and so that of two sibling threads the second
        // sees the first's `faulted` bit.
        let guard = self.memory(d);
        let memory = guard.get(&domain.memory);
        let address = report.address as usize;
        let region = memory.regions.find(address)?;
        let fall_back = |why| {
            self.metrics.region_fallback(H::core(), why);
            None
        };
        {
            let thread = self.thread(t);
            if !thread.is(id) || thread.dying || domain.ending {
                return fall_back(RegionFallback::Ending);
            }
        }
        if !region.permits(report.access) {
            return fall_back(RegionFallback::Refused);
        }
        // Another thread's fault may have had the page mapped meanwhile.
        if mapping && memory.space.allows(address, report.access) {
            return Some(Flow::Ran);
        }
        let Some(delivery) = g.pager_delivery(&guard, region, address, report.access, H::now())
        else {
            return fall_back(RegionFallback::Refused);
        };
        // A domain counts as able to answer while one of its threads waits for
        // no handler, so only its last such thread can take that from others.
        // Sibling threads are faulted under this domain's memory lock, or with
        // the world held exclusively.
        let faulted = self.faulted.load(Relaxed);
        let last = !threads_of(self, d)
            .any(|o| o != t && faulted & 1 << o == 0 && !self.thread(o).dying);
        if last
            && table.iter().any(|(_, c)| {
                c.kind == Kind::Reply
                    || c.kind == Kind::Endpoint && c.rights & rights::RECEIVE != 0
            })
        {
            return fall_back(RegionFallback::LastThread);
        }
        let attachment = g.attachment(region.object).expect("it delivers");
        let endpoint = self.endpoint(delivery.endpoint.slot);
        // Only exclusive holders close one.
        if endpoint.is_closed() {
            return fall_back(RegionFallback::Closed);
        }
        let Some(receiver) = endpoint.receiver(&self.threads) else {
            return fall_back(RegionFallback::NoReceiver);
        };
        let deadline = delivery.deadline.unwrap_or(NEVER);
        {
            let mut thread = self.thread(t);
            thread.fault_cause = 0;
            thread.fault = Some(report);
            thread.pager = Some(region.object);
            thread.pager_deadline = deadline;
        }
        self.faulted.fetch_or(1 << t, Relaxed);
        self.link_waiter(t, attachment.place);
        self.hand_fault(
            endpoint,
            receiver,
            t,
            delivery.endpoint,
            delivery.words,
            abi::fault::kind::REGION,
            deadline,
        );
        Some(Flow::Blocked)
    }

    /// Hands thread `t`'s fault to `receiver`, which waits on `endpoint`, and
    /// wakes it. `deadline` is armed first, with the epoch of the wait this
    /// starts.
    #[allow(clippy::too_many_arguments)]
    fn hand_fault(
        &self,
        mut endpoint: Guard<'_, Endpoint>,
        receiver: usize,
        t: usize,
        handler: Capability,
        words: [u64; 4],
        label: u64,
        deadline: u64,
    ) {
        let armed = self
            .thread(receiver)
            .armed
            .expect("a waiting receiver is armed");
        let mut reply = self.reply_object(armed.slot);
        endpoint.take_receiver(&self.threads);
        let flags = {
            let mut thread = self.thread(receiver);
            thread.armed = None;
            core::mem::take(&mut thread.flags)
        };
        reply.bind(t, Window::NONE);
        let epoch = self.threads.begin_hold(t, armed.slot);
        self.thread(t).state = State::Calling(armed.object);
        self.set_deadline(t, epoch, deadline);
        let [w0, w1, w2, w3] = words;
        self.wake(
            receiver,
            [
                status::OK,
                info::FAULT | info::CALLED | flags | label,
                NO_SLOTS,
                handler.badge,
                w0,
                w1,
                w2,
                w3,
            ],
        );
    }

    /// The lock and head of the list of waiters of pager place `place`.
    fn waiters(&self, place: usize) -> Guard<'_, Option<u16>> {
        self.waiters[place - PAGER_BASE].lock_rank(rank::WAITERS)
    }

    pub(super) fn first_waiter(&self, place: usize) -> Option<usize> {
        self.waiters(place).map(usize::from)
    }

    /// Puts thread `t`, whose region has the pager place `place`, on the list
    /// of waiters there.
    fn link_waiter(&self, t: usize, place: usize) {
        let mut head = self.waiters(place);
        let first = *head;
        {
            let mut thread = self.thread(t);
            debug_assert!(!thread.pager_linked, "one wait at a time");
            thread.pager_linked = true;
            thread.pager_place = place as u16;
            thread.pager_next = first;
            thread.pager_prev = None;
        }
        if let Some(first) = first {
            self.thread(usize::from(first)).pager_prev = Some(t as u16);
        }
        *head = Some(t as u16);
    }

    /// Takes thread `t` off its region's list, if it is on one.
    pub(super) fn unlink_waiter(&self, t: usize) {
        let place = {
            let thread = self.thread(t);
            if !thread.pager_linked {
                return;
            }
            usize::from(thread.pager_place)
        };
        let mut head = self.waiters(place);
        let (next, prev) = {
            let mut thread = self.thread(t);
            // Only who ends the thread's wait takes it off, one at a time.
            assert!(core::mem::take(&mut thread.pager_linked), "one unlinker");
            (thread.pager_next.take(), thread.pager_prev.take())
        };
        if let Some(next) = next {
            self.thread(usize::from(next)).pager_prev = prev;
        }
        match prev {
            Some(prev) => self.thread(usize::from(prev)).pager_next = next,
            None => *head = next,
        }
    }

    /// Ends thread `t`'s wait for its region's pager: it runs the instruction
    /// again. The caller has ended its wait on the reply object, under that
    /// object's lock and with a capability table held, which keeps every
    /// exclusive holder out.
    pub(super) fn resume_pager_wait(&self, t: usize) {
        self.unlink_waiter(t);
        let mut thread = self.thread(t);
        thread.pager = None;
        thread.fault = None;
        self.faulted.fetch_and(!(1 << t), Relaxed);
        self.run_again(t, &mut thread);
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// Only user memory faults take this path. The original report stays
    /// with the client until a retry or a second, ordinary fault. `mapping`
    /// says that an entry allowing the access would satisfy it.
    fn route_pager(&mut self, t: usize, report: FaultReport, mapping: bool) -> Route {
        if report.kind != abi::fault::kind::MEMORY {
            return Route::Ordinary;
        }
        let s = self.s;
        let d = s.thread(t).domain;
        let address = report.address as usize;
        let Some(domain) = self.g.domains[d].as_ref() else {
            return Route::Ordinary;
        };
        let guard = s.memory(d);
        let memory = guard.get(&domain.memory);
        let Some(region) = memory.regions.find(address) else {
            return Route::Ordinary;
        };
        // Above the ceiling no pager could ever satisfy it.
        if !region.permits(report.access) {
            return Route::Ordinary;
        }
        // Another thread's fault may have had the page mapped meanwhile.
        if mapping && memory.space.allows(address, report.access) {
            return Route::Retry;
        }
        let delivery = self
            .g
            .pager_delivery(&guard, region, address, report.access, H::now());
        drop(guard);
        let Some(delivery) = delivery else {
            s.thread(t).fault_cause = pager::GONE;
            return Route::Ordinary;
        };
        {
            let mut thread = s.thread(t);
            thread.fault = Some(report);
            thread.pager = Some(region.object);
            thread.pager_deadline = delivery.deadline.unwrap_or(NEVER);
        }
        s.faulted.fetch_or(1 << t, Relaxed);
        let attachment = self.g.attachment(region.object).expect("it delivers");
        s.link_waiter(t, attachment.place);
        self.deliver_pager(t, delivery.endpoint, delivery.words);
        Route::Pager
    }

    /// Sends thread `t`'s region fault to `endpoint` and arms what is left of
    /// its deadline.
    fn deliver_pager(&mut self, t: usize, endpoint: Capability, words: [u64; 4]) {
        let s = self.s;
        let deadline = s.thread(t).pager_deadline;
        let deliver = |locked: &mut Self| {
            locked.deliver(t, endpoint, words, abi::fault::kind::REGION, deadline)
        };
        // Not given up while a queued fault has yet to move to a handler that
        // is answered: its domain may be the one that receives from here.
        if !(deliver(self) || self.take_back_moved() && deliver(self)) {
            self.g.pending[t] = Some(Pending::PagerFailed(pager::GONE));
        }
    }

    /// The pager of `region` is now `endpoint` with `badge`: every fault that
    /// waits on the one before is taken back and delivered to it, with the
    /// deadline it had. The old reply object is unbound, so an answer through
    /// it does nothing.
    pub(super) fn redeliver_pager_waits(
        &mut self,
        region: pager::Region,
        endpoint: Capability,
        badge: u64,
    ) {
        let place = self.g.attachment(region.object).expect("it has a pager").place;
        // Nothing else changes the list meanwhile: the world is held
        // exclusively.
        let mut next = self.s.first_waiter(place);
        while let Some(t) = next {
            let (after, report) = {
                let thread = self.s.thread(t);
                (thread.pager_next.map(usize::from), thread.fault)
            };
            next = after;
            if self.s.cancel(t, None, Filter::Any, &How::Quiet) {
                let report = report.expect("pager wait retains the original report");
                let page = (report.address as usize - region.start) / PAGE;
                self.deliver_pager(t, endpoint, [badge, page as u64, report.access, 0]);
            }
        }
    }

    /// The world lock serializes this with expiry, and the tables held with
    /// every fault reply. Settle after dropping the endpoint and reply locks.
    /// Takes every waiter off the list of pager place `place`, as the
    /// attachment there may go with this hold; the ones it cancels keep
    /// `pager` for `settle` to fail.
    pub(super) fn cancel_pager_waits(&mut self, place: usize) {
        while let Some(t) = self.s.first_waiter(place) {
            self.s.unlink_waiter(t);
            if self.s.cancel(t, None, Filter::Any, &How::Quiet) {
                self.g.pending[t] = Some(Pending::PagerFailed(pager::GONE));
            }
        }
    }

    /// The endpoint in `slot`, if the capability in `slot_of` of domain `d`
    /// is the last that receives from it and pagers still name it: their
    /// children are closed, a few a hold, before it goes.
    pub(super) fn pagers_block(&self, d: usize, slot_of: usize) -> Option<Slot> {
        let c = self.tables[d].peek(slot_of)?;
        let last = c.kind == Kind::Endpoint
            && c.rights & rights::RECEIVE != 0
            && self.g.receivers[usize::from(c.slot)].load(Relaxed) == 1;
        (last && self.g.ring_head(c.slot, PAGERS).is_some()).then_some(c.slot)
    }

    /// Closes one of those (`pagers_block`). A capability that is being
    /// deleted gives nobody else `RECEIVE`, so the endpoint is as good as
    /// closed, and no more pagers are attached to it meanwhile.
    pub(super) fn close_blocking_pager(&mut self, d: usize, slot_of: usize, endpoint: Slot) {
        if self.tables[d].is_deleting(slot_of) {
            self.g.closed[usize::from(endpoint)].store(true, Relaxed);
        }
        let place = self.g.ring_head(endpoint, PAGERS).expect("it blocks");
        self.close_pager(place);
    }

    fn failed_pager(&mut self, t: usize, report: FaultReport, cause: u64) {
        let s = self.s;
        s.unlink_waiter(t);
        {
            let mut thread = s.thread(t);
            thread.pager = None;
            thread.fault_cause = cause;
            thread.timed = false;
        }
        if self.recovered(t, &report) {
            s.faulted.fetch_and(!(1 << t), Relaxed);
            let mut thread = s.thread(t);
            thread.fault = None;
            s.run_again(t, &mut thread);
        } else {
            // Not at once: the others that have failed are to be counted as
            // on their way to a handler too.
            self.g.pending[t] = Some(Pending::Redeliver);
        }
    }

    /// Delivers thread `t`'s fault to its handler, its own if it has one that
    /// can answer, else its domain's. False with neither: the fault is left on
    /// the thread, for `unhandled` or a later try. `t` waits for nothing.
    fn raise(&mut self, t: usize, report: FaultReport) -> bool {
        let s = self.s;
        let (d, own) = {
            let thread = s.thread(t);
            (thread.domain, thread.handler)
        };
        let default = self.g.domains[d].as_ref().and_then(|d| d.handler);
        s.thread(t).fault = Some(report);
        s.faulted.fetch_or(1 << t, Relaxed);
        let cause = s.thread(t).fault_cause;
        let mut handlers = [own, default].into_iter().flatten();
        handlers.any(|handler| self.deliver(t, handler, report.words(), cause, NEVER))
    }

    /// Ends domain `d`, whose thread `t` has a fault with no handler. `fault`
    /// is given the first time, and not when the fault is delivered again
    /// after a handler was lost.
    fn unhandled(&mut self, t: usize, d: usize, report: FaultReport, fault: Option<&H::Fault>) {
        let s = self.s;
        s.thread(t).fault = None;
        s.faulted.fetch_and(!(1 << t), Relaxed);
        s.metrics.fault_unhandled(d);
        match fault {
            // The line a program without a handler has always left.
            Some(fault) => self.end(d, domain::how::FAULT, format_args!("killed: {fault:x?}")),
            None => self.end(
                d,
                domain::how::FAULT,
                format_args!("killed: its fault handler is gone: {report}"),
            ),
        }
    }

    /// Sends thread `t`'s fault through `handler`, to a receiver that waits or
    /// onto the endpoint's queue. False if it counts as no handler: the
    /// endpoint is closed, or nothing could ever answer.
    ///
    /// `deadline` (`NEVER` for none) is armed with the epoch of the wait this
    /// starts, under the endpoint's lock and before a receiver is woken, so
    /// that no answer can end the wait first and leave a timer behind
    /// (`docs/design-fault-locking.md` section 3.2).
    fn deliver(
        &mut self,
        t: usize,
        handler: Capability,
        words: [u64; 4],
        label: u64,
        deadline: u64,
    ) -> bool {
        let s = self.s;
        {
            let endpoint = s.endpoint(handler.slot);
            if endpoint.is_closed() {
                return false;
            }
            // A receiver that waits is one that can answer.
            if endpoint.receiver(&s.threads).is_none() {
                drop(endpoint);
                if !self.could_be_received(handler.slot) {
                    return false;
                }
            }
        }
        let mut endpoint = s.endpoint(handler.slot);
        if let Some(receiver) = endpoint.receiver(&s.threads) {
            s.hand_fault(endpoint, receiver, t, handler, words, label, deadline);
        } else {
            let parcel = Parcel {
                info: info::FAULT | label,
                words,
                badge: handler.badge,
                via: handler.id,
                call: true,
                ..Parcel::EMPTY
            };
            let epoch = endpoint.queue_sender(&s.threads, t, parcel);
            s.thread(t).state = State::Sending(handler.object);
            s.set_deadline(t, epoch, deadline);
        }
        true
    }

    /// Reads, in one pass over the threads, what a search needs.
    fn search(&self) -> Search {
        let s = self.s;
        let mut search = Search {
            faulted: s.faulted.load(Relaxed),
            answerers: [0; MAX_THREADS],
            able: 0,
            rescue: [0; MAX_DOMAINS],
        };
        // The domains with a thread that is not ending.
        let mut peopled = 0;
        for t in every_thread() {
            let faulted = search.faulted & 1 << t != 0;
            if faulted {
                search.answerers[t] = self.answerers_of(t);
            }
            let thread = s.thread(t);
            if !thread.alive || thread.dying {
                continue;
            }
            peopled |= 1 << thread.domain;
            if faulted {
                search.rescue[thread.domain] |= search.answerers[t];
            } else {
                search.able |= 1 << thread.domain;
            }
        }
        search.able |= ALL & !peopled;
        search
    }

    /// The domains that hold what answers faulted thread `t`: `RECEIVE` for
    /// the endpoint it is queued at, or the reply object it is bound to. A
    /// capability that is being deleted answers nothing.
    fn answerers_of(&self, t: usize) -> Domains {
        let kept = &self.g.answerers;
        match self.s.threads.wait(t).map(|wait| (wait.on, wait.slot)) {
            Some((Queued::Senders, slot)) => kept.receivers(slot),
            Some((Queued::Reply, slot)) => kept.holder(slot),
            // One that `settle` has yet to deliver again is as good as
            // queued at its handlers, or whichever of two such was done
            // first would find the other stuck.
            None if self.g.pending[t] == Some(Pending::Redeliver) => {
                let handlers = self.open_handlers(t).into_iter().flatten();
                handlers.fold(0, |all, slot| all | kept.receivers(slot))
            }
            _ => 0,
        }
    }

    /// The endpoints that `raise` would try for thread `t`'s fault, those
    /// that are closed left out. None for a region fault, which its pager
    /// has not failed yet.
    fn open_handlers(&self, t: usize) -> [Option<Slot>; 2] {
        let (d, own) = {
            let thread = self.s.thread(t);
            if thread.pager.is_some() {
                return [None; 2];
            }
            (thread.domain, thread.handler)
        };
        let default = self.g.domains[d].as_ref().and_then(|d| d.handler);
        [own, default].map(|handler| {
            handler
                .map(|handler| handler.slot)
                .filter(|&slot| !self.g.closed[usize::from(slot)].load(Relaxed))
        })
    }

    /// Whether anything could ever receive on the endpoint in `slot`.
    ///
    /// Never inlined, as `lost_fault`: the search's masks are then on the
    /// stack only while it runs, not under what `settle` and `deliver` call.
    #[inline(never)]
    fn could_be_received(&self, slot: Slot) -> bool {
        let search = self.search();
        #[cfg(all(test, not(loom)))]
        self.check_search(&search, Some(slot));
        let receivers = self.g.answerers.receivers(slot);
        // Who is able is good, so a yes from them is final and nobody else is
        // looked for.
        receivers & search.able != 0 || receivers & search.good() != 0
    }

    /// Takes queued fault `t` back, to be delivered again.
    fn take_back(&mut self, t: usize) {
        self.s.cancel(t, None, Filter::Any, &How::Quiet);
        self.g.pending[t] = Some(Pending::Redeliver);
    }

    /// Takes back, for a region fault that finds no pager, every queued fault
    /// that has only to move to another handler: one to be delivered again
    /// counts at all of them.
    /// Region faults are left, as taking one back fails its pager. Whether
    /// there were any.
    fn take_back_moved(&mut self) -> bool {
        let mut any = false;
        loop {
            let lost = self.lost_fault();
            #[cfg(all(test, not(loom)))]
            self.check_lost(lost);
            let Some(t) = lost else {
                break;
            };
            if self.s.thread(t).pager.is_some() {
                break;
            }
            self.take_back(t);
            any = true;
        }
        any
    }

    /// The first thread whose queued fault nothing can answer where it is.
    /// Region faults come last: those that have only to move go first, and may
    /// make the pager's answerable.
    #[inline(never)]
    fn lost_fault(&self) -> Option<usize> {
        let s = self.s;
        let queued = |t: usize| {
            !s.thread(t).dying
                && s.threads.wait(t).is_some_and(|wait| wait.on == Queued::Senders)
        };
        // `settle` ends nearly every call that is not plain IPC: with no fault
        // queued, there is no search.
        if !bits(s.faulted.load(Relaxed)).any(queued) {
            return None;
        }
        // Read again for each search: what was done for the last thread that
        // was lost may have ended a domain and emptied its table.
        let search = self.search();
        #[cfg(all(test, not(loom)))]
        self.check_search(&search, None);
        // The faults that are queued where none of `domains` receives.
        let answerers = &search.answerers;
        let beyond = |domains: Domains| {
            bits(search.faulted).filter(move |&t| answerers[t] & domains == 0 && queued(t))
        };
        // As in `could_be_received`: who is good is looked for only if some
        // queued fault waits at nobody who is able.
        if beyond(search.able).next().is_none() {
            return None;
        }
        let good = search.good();
        let lost = || beyond(good);
        lost()
            .find(|&t| s.thread(t).pager.is_none())
            .or_else(|| lost().next())
    }

    /// Does what is pending about faults, and finds the queued faults that
    /// nothing can answer any more, until there is nothing left to do. Run by
    /// every call that may have left something, before it lets the global lock
    /// go, with no object locked.
    pub(super) fn settle(&mut self) {
        self.settle_taking(None);
    }

    /// `settle`, with the thread whose fault has just been taken and found no
    /// handler, if there is one.
    fn settle_taking(&mut self, first: Option<(usize, &H::Fault)>) {
        let s = self.s;
        self.adopt_orphans();
        while let Some(t) = self.next_to_settle(first.map(|(t, _)| t)) {
            let pending = self.g.pending[t].take().expect("it was chosen for it");
            let (report, d) = {
                let thread = s.thread(t);
                match thread.fault {
                    Some(report) if thread.alive && !thread.dying => (report, thread.domain),
                    // It is ending anyway.
                    _ => continue,
                }
            };
            if s.thread(t).pager.is_some() {
                let cause = match pending {
                    Pending::PagerFailed(cause) => cause,
                    _ => pager::GONE,
                };
                self.failed_pager(t, report, cause);
                continue;
            }
            match pending {
                Pending::PagerFailed(_) => unreachable!("pager wait already ended"),
                Pending::Redeliver => {
                    let fault = first.filter(|&(f, _)| f == t).map(|(_, fault)| fault);
                    if !self.raise(t, report) {
                        self.unhandled(t, d, report, fault);
                    } else if fault.is_some() {
                        s.metrics.fault_delivered(d);
                    }
                }
                Pending::EndThread => {
                    s.metrics.fault_ended(d);
                    self.end_faulted(t, d, report);
                }
                Pending::EndDomain => {
                    s.metrics.fault_ended(d);
                    self.end(
                        d,
                        domain::how::FAULT,
                        format_args!("killed by its fault handler: {report}"),
                    );
                }
            }
        }
    }

    /// The thread `settle` deals with next, which has something pending; none
    /// once nothing is left. A fault is delivered again only when every other
    /// that has lost its handler is pending too, so that the search counts
    /// each as on its way to one. So, in this order: those that wait for a
    /// pager, of which the ones that recover run again and can answer; what a
    /// handler has decided; queued faults that nothing can answer, which are
    /// taken back; and only then the deliveries, that of `taken` before the
    /// others, as its domain ends at once if it still has no handler.
    fn next_to_settle(&mut self, taken: Option<usize>) -> Option<usize> {
        let s = self.s;
        loop {
            let due = |t: &usize| self.g.pending[*t].is_some();
            let first = every_thread()
                .filter(due)
                .find(|&t| s.thread(t).pager.is_some())
                .or_else(|| {
                    every_thread()
                        .filter(due)
                        .find(|&t| self.g.pending[t] != Some(Pending::Redeliver))
                });
            if first.is_some() {
                return first;
            }
            let lost = self.lost_fault();
            #[cfg(all(test, not(loom)))]
            self.check_lost(lost);
            let Some(t) = lost else {
                return taken
                    .into_iter()
                    .chain(every_thread())
                    .find(|&t| self.g.pending[t].is_some());
            };
            self.take_back(t);
        }
    }

    /// Ends faulted thread `t` of domain `d`: as `THREAD_STOP`, and if no
    /// other started thread is left, the domain.
    fn end_faulted(&mut self, t: usize, d: usize, report: FaultReport) {
        let s = self.s;
        let others = threads_of(s, d).any(|o| {
            let thread = s.thread(o);
            o != t && !thread.dying && thread.state != State::Stopped
        });
        if !others {
            self.end(
                d,
                domain::how::FAULT,
                format_args!("killed: its last thread was ended for a {report}"),
            );
            return;
        }
        let held = {
            let mut thread = s.thread(t);
            thread.dying = true;
            thread.running
        };
        self.g.tree.stop_closing(t);
        if held {
            H::kick(s.thread(t).last_core);
        } else {
            self.retire_thread(t);
        }
    }

    /// The answer `answer` to the fault of thread `t`, whose reply object is
    /// already unbound. Ending is left to `settle`.
    pub(super) fn answer_fault(&mut self, t: usize, answer: &Parcel) {
        let s = self.s;
        if s.thread(t).pager.is_some() {
            let report = s.thread(t).fault.expect("pager wait retains the original report");
            match pager::answer(answer, report.access, false) {
                pager::Outcome::Retry => s.resume_pager_wait(t),
                pager::Outcome::Deliver(cause) | pager::Outcome::Recover(cause) => {
                    self.g.pending[t] = Some(Pending::PagerFailed(cause));
                }
            }
            return;
        }
        match Verdict::of(answer) {
            Verdict::Resume(address) => {
                let mut thread = s.thread(t);
                thread.fault = None;
                s.faulted.fetch_and(!(1 << t), Relaxed);
                s.metrics.fault_resumed(thread.domain);
                if address != 0 {
                    let context = thread.context.as_mut().expect("a faulted thread has one");
                    H::resume_at(context, address as usize);
                }
                s.run_again(t, &mut thread);
            }
            Verdict::EndThread => self.g.pending[t] = Some(Pending::EndThread),
            Verdict::EndDomain => self.g.pending[t] = Some(Pending::EndDomain),
        }
    }

    /// `FAULT_HANDLER`: see `abi::call`. Everything is checked before anything
    /// changes.
    pub(super) fn fault_handler(
        &mut self,
        d: usize,
        target: u64,
        endpoint: u64,
        badge: u64,
    ) -> Reply {
        let s = self.s;
        let capability = self.capability(d, target, rights::CONTROL, |o| {
            is_thread::<H>(o) || is_domain::<H>(o)
        })?;
        let thread = match self.g.objects.get(capability.object) {
            Some(&Object::Thread { slot, generation }) => {
                let id = ThreadId { slot, generation };
                let thread = s.thread(slot);
                if !thread.is(id) || thread.dying {
                    return Err(status::GONE);
                }
                Some(slot)
            }
            _ => None,
        };
        let domain = match thread {
            Some(_) => 0,
            None => self.domain_running(d, target, rights::CONTROL)?,
        };
        let new = if endpoint == NO_SLOT {
            None
        } else {
            let named = ipc_capability(&self.tables[d], endpoint, rights::SEND, Kind::Endpoint)?;
            self.refuse_doomed(named.object)?;
            let new = self.derived(d, endpoint, rights::SEND, badge)?;
            // Before the old one goes, which may be to the same endpoint.
            self.g.objects.hold(new.object);
            Some(new)
        };
        let old = match thread {
            Some(t) => core::mem::replace(&mut s.thread(t).handler, new),
            None => core::mem::replace(&mut self.domain(domain).handler, new),
        };
        let place = match thread {
            Some(t) => thread_handler_place(t),
            None => domain_handler_place(domain),
        };
        if let Some(old) = old {
            self.drop_handler(place, old);
        }
        if let Some(new) = new {
            // `derived` found `endpoint` in the table.
            self.g.tree.insert(place, Some(slot_place(d, endpoint as usize)));
            self.g.link_handler(place, new.slot);
        }
        DONE
    }

    /// Lets go of a handler capability that was taken out of its thread or
    /// domain, at `place`: a fault queued through it is delivered again.
    pub(super) fn drop_handler(&mut self, place: usize, handler: Capability) {
        let s = self.s;
        self.g.tree.remove(place);
        self.g.unlink_handler(place, handler.slot);
        for t in bits(s.faulted.load(Relaxed)) {
            let queued = s
                .threads
                .wait(t)
                .is_some_and(|wait| wait.on == Queued::Senders);
            if queued && s.threads.parcel(t).via == handler.id {
                s.cancel(t, None, Filter::Any, &How::Quiet);
                self.g.pending[t] = Some(Pending::Redeliver);
            }
        }
        self.release(handler.object);
    }
}
