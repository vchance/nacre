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
//! answered. `hopeful` computes that from the capability tables; a fault that
//! nobody can answer (a thread that is its own handler, or a ring of faulted
//! handlers) has no handler. It is checked when a fault is raised and again
//! whenever something is taken away.

use super::*;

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
    /// End it.
    EndThread,
    /// End its domain.
    EndDomain,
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
        let mut slow = self.lock_slow(Some(t));
        let mut locked = slow.view();
        locked.raise(t, report, Some(&fault));
        locked.settle();
        let thread = self.thread(t);
        if thread.is(id) && !thread.dying {
            Flow::Blocked
        } else {
            Flow::Ended
        }
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// Delivers thread `t`'s fault to its handler, its own if it has one that
    /// can answer, else its domain's; with none, ends the domain. `fault` is
    /// given the first time, and not when the fault is delivered again after
    /// a handler was lost. `t` waits for nothing.
    fn raise(&mut self, t: usize, report: FaultReport, fault: Option<&H::Fault>) {
        let s = self.s;
        let (d, own) = {
            let thread = s.thread(t);
            if !thread.alive || thread.dying {
                return;
            }
            (thread.domain, thread.handler)
        };
        let default = self.g.domains[d].as_ref().and_then(|d| d.handler);
        s.thread(t).fault = Some(report);
        self.g.faulted |= 1 << t;
        for handler in [own, default].into_iter().flatten() {
            if self.deliver(t, handler, report) {
                if fault.is_some() {
                    s.metrics.fault_delivered(d);
                }
                return;
            }
        }
        s.thread(t).fault = None;
        self.g.faulted &= !(1 << t);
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
    fn deliver(&mut self, t: usize, handler: Capability, report: FaultReport) -> bool {
        let s = self.s;
        {
            let endpoint = s.endpoint(handler.slot);
            if endpoint.is_closed() {
                return false;
            }
            // A receiver that waits is one that can answer.
            if endpoint.receiver(&s.threads).is_none() {
                drop(endpoint);
                let good = self.hopeful();
                if !self.answerable(handler.slot, Kind::Endpoint, good) {
                    return false;
                }
            }
        }
        let mut endpoint = s.endpoint(handler.slot);
        let words = report.words();
        if let Some(receiver) = endpoint.receiver(&s.threads) {
            let armed = s
                .thread(receiver)
                .armed
                .expect("a waiting receiver is armed");
            let mut reply = s.reply_object(armed.slot);
            endpoint.take_receiver(&s.threads);
            let flags = {
                let mut thread = s.thread(receiver);
                thread.armed = None;
                core::mem::take(&mut thread.flags)
            };
            reply.bind(t, 0);
            let [w0, w1, w2, w3] = words;
            s.wake(
                receiver,
                [
                    status::OK,
                    info::FAULT | info::CALLED | flags,
                    NO_SLOTS,
                    handler.badge,
                    w0,
                    w1,
                    w2,
                    w3,
                ],
            );
            s.threads.begin_hold(t, armed.slot);
            s.thread(t).state = State::Calling(armed.object);
        } else {
            let parcel = Parcel {
                info: info::FAULT,
                words,
                badge: handler.badge,
                via: handler.id,
                call: true,
                ..Parcel::EMPTY
            };
            endpoint.queue_sender(&s.threads, t, parcel);
            s.thread(t).state = State::Sending(handler.object);
        }
        true
    }

    /// The faulted threads whose faults can still be answered, a bit each.
    fn hopeful(&self) -> u64 {
        let s = self.s;
        let mut good = 0;
        loop {
            let before = good;
            for t in bits(self.g.faulted & !good) {
                let Some(wait) = s.threads.wait(t) else {
                    continue;
                };
                let kind = match wait.on {
                    Queued::Senders => Kind::Endpoint,
                    Queued::Reply => Kind::Reply,
                    _ => continue,
                };
                if self.answerable(wait.slot, kind, good) {
                    good |= 1 << t;
                }
            }
            if good == before {
                return good;
            }
        }
    }

    /// Whether some domain holds what it takes to answer through the object of
    /// `kind` in `slot` (`RECEIVE` for an endpoint, the reply object itself
    /// otherwise) and could do it: it has no thread yet, or one that is not
    /// waiting for a handler or is among `good`.
    fn answerable(&self, slot: Slot, kind: Kind, good: u64) -> bool {
        let needed = if kind == Kind::Endpoint {
            rights::RECEIVE
        } else {
            0
        };
        (0..MAX_DOMAINS).any(|d| {
            let holds = self.tables[d]
                .iter()
                .any(|(_, c)| c.kind == kind && c.slot == slot && c.rights & needed == needed);
            if !holds {
                return false;
            }
            let mut threads = 0;
            for t in threads_of(self.s, d) {
                if self.s.thread(t).dying {
                    continue;
                }
                threads += 1;
                if self.g.faulted & !good & 1 << t == 0 {
                    return true;
                }
            }
            threads == 0
        })
    }

    /// Does what is pending about faults, and finds the queued faults that
    /// nothing can answer any more, until there is nothing left to do. Run by
    /// every call that may have left something, before it lets the global lock
    /// go, with no object locked.
    pub(super) fn settle(&mut self) {
        let s = self.s;
        loop {
            if let Some(t) = (0..MAX_THREADS).find(|&t| self.g.pending[t].is_some()) {
                let pending = self.g.pending[t].take().expect("found above");
                let (report, d) = {
                    let thread = s.thread(t);
                    match thread.fault {
                        Some(report) if thread.alive && !thread.dying => (report, thread.domain),
                        // It is ending anyway.
                        _ => continue,
                    }
                };
                match pending {
                    Pending::Redeliver => self.raise(t, report, None),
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
                continue;
            }
            if self.g.faulted == 0 {
                return;
            }
            let good = self.hopeful();
            let lost = bits(self.g.faulted & !good).find(|&t| {
                !s.thread(t).dying
                    && s.threads
                        .wait(t)
                        .is_some_and(|wait| wait.on == Queued::Senders)
            });
            let Some(t) = lost else {
                return;
            };
            s.cancel(t, None, Filter::Any, &How::Quiet);
            self.g.pending[t] = Some(Pending::Redeliver);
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
        match Verdict::of(answer) {
            Verdict::Resume(address) => {
                let mut thread = s.thread(t);
                thread.fault = None;
                self.g.faulted &= !(1 << t);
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
            ipc_capability(&self.tables[d], endpoint, rights::SEND, Kind::Endpoint)?;
            let new = self.derived(d, endpoint, rights::SEND, badge)?;
            // Before the old one goes, which may be to the same endpoint.
            self.g.objects.acquire(new.object);
            Some(new)
        };
        let old = match thread {
            Some(t) => {
                if new.is_some() {
                    self.g.handled |= 1 << t;
                } else {
                    self.g.handled &= !(1 << t);
                }
                core::mem::replace(&mut s.thread(t).handler, new)
            }
            None => core::mem::replace(&mut self.domain(domain).handler, new),
        };
        if let Some(old) = old {
            self.drop_handler(old);
        }
        DONE
    }

    /// Lets go of a handler capability that was taken out of its thread or
    /// domain: a fault queued through it is delivered again.
    pub(super) fn drop_handler(&mut self, handler: Capability) {
        let s = self.s;
        for t in bits(self.g.faulted) {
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

    /// The handler capabilities derived from the one with id `from` become
    /// children of `to`, as capabilities in a table do when their parent is
    /// deleted.
    pub(super) fn reparent_handlers(&mut self, from: u64, to: Option<u64>) {
        let s = self.s;
        for domain in self.g.domains.iter_mut().flatten() {
            if let Some(handler) = domain.handler.as_mut().filter(|h| h.parent == Some(from)) {
                handler.parent = to;
            }
        }
        for t in bits(self.g.handled) {
            let mut thread = s.thread(t);
            if let Some(handler) = thread.handler.as_mut().filter(|h| h.parent == Some(from)) {
                handler.parent = to;
            }
        }
    }

    /// Removes the handlers that are children of the capability `root`, which
    /// is being revoked.
    pub(super) fn drop_handlers_of(&mut self, root: u64) {
        let s = self.s;
        let of_root = |h: &mut Capability| h.parent == Some(root);
        for d in 0..MAX_DOMAINS {
            let handler = self.g.domains[d]
                .as_mut()
                .and_then(|domain| domain.handler.take_if(of_root));
            if let Some(handler) = handler {
                self.drop_handler(handler);
            }
        }
        for t in bits(self.g.handled) {
            let handler = s.thread(t).handler.take_if(of_root);
            if let Some(handler) = handler {
                self.g.handled &= !(1 << t);
                self.drop_handler(handler);
            }
        }
    }
}
