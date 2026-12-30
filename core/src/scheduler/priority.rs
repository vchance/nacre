//! Scheduling contexts (`docs/realtime.md`): their priority and core, the
//! domain ceiling, where a thread is queued because of them, and the calls
//! that give a context its budget (`budget` has what a core does with it).

use super::*;
use super::budget::Overrun;
use crate::admit::{Class, CoreLoad};
use crate::object::NO_PAYER;
use crate::queue::Rank;
use crate::reserve::Account;

/// The band level a thread runs at (0 for none), whether it runs on a
/// reservation, and, with either, the only core it runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub priority: u16,
    pub core: Option<usize>,
    pub reserved: bool,
}

impl Placement {
    fn pack(self) -> u64 {
        u64::from(self.priority)
            | self.core.map_or(0, |core| core as u64 + 1) << 16
            | u64::from(self.reserved) << 63
    }

    fn unpack(word: u64) -> Placement {
        Placement {
            priority: word as u16,
            core: (word << 1 >> 17).checked_sub(1).map(|core| core as usize),
            reserved: word >> 63 != 0,
        }
    }
}

/// A context's admission on its core, read from its object.
#[derive(Clone, Copy)]
pub(super) struct Admitted(Context);

/// What a context object says.
#[derive(Clone, Copy)]
struct Context {
    priority: u16,
    core: u32,
    thread: Option<ThreadId>,
    /// Q and T as last set, 0 for none.
    budget: u64,
    period: u64,
    /// While unbound: until when the budget counts as used up, or 0.
    resume: u64,
    /// The domain whose share pays for it: slot and which use of it.
    payer: Option<(usize, u32)>,
}

impl Context {
    /// What its budget takes of a share of CPU.
    fn share(&self) -> u32 {
        CoreLoad::share_of(self.budget, self.period) as u32
    }
}

/// Which of admission's classes a context with a budget is in.
fn class_of(context: &Context) -> Class {
    if context.priority == 0 {
        Class::Reservation
    } else {
        Class::Band
    }
}

impl<H: Host> Scheduler<H> {
    /// Thread `t`'s priority and core as of now, without a lock: a core that
    /// holds the thread is told by `Host::reschedule` when they change.
    pub fn placement(&self, t: usize) -> Placement {
        Placement::unpack(self.placements[t].load(Acquire))
    }

    /// Where thread `t` stands now among what a core may run, without a lock.
    pub fn rank_of(&self, t: usize) -> Rank {
        let placement = self.placement(t);
        if placement.reserved {
            Rank::deadline(self.deadlines[t].load(Acquire))
        } else {
            Rank::band(placement.priority)
        }
    }

    /// Queues thread `t`, whose lock is held and whose context is in its
    /// record, on its context's core, or else the core it last ran on. If its
    /// context is out of budget it is set aside until its next period
    /// instead (`budget`).
    pub(super) fn enqueue(&self, t: usize, thread: &Thread<H::Context>) {
        let placement = self.placement(t);
        let core = placement.core.unwrap_or(thread.last_core);
        if self.budgeted(t) && self.set_aside(t, core) {
            return;
        }
        H::enqueue(
            core,
            self.rank_of(t),
            Run {
                thread: t,
                generation: thread.generation,
                domain: thread.domain,
                root: thread.root,
                context: thread.context.as_ref().expect("its context is here"),
            },
        );
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// What the context `id` names, if it is one.
    fn context_of(&self, id: ObjectId) -> Option<Context> {
        match self.g.objects.get(id) {
            Some(&Object::Context {
                priority,
                core,
                bound,
                thread,
                budget,
                period,
                resume,
                payer,
                payer_generation,
            }) => Some(Context {
                priority,
                core,
                thread: bound.then_some(thread),
                budget: budget.into(),
                period: period.into(),
                resume,
                payer: (payer != NO_PAYER).then_some((payer.into(), payer_generation)),
            }),
            _ => None,
        }
    }

    fn put_context(&mut self, id: ObjectId, context: Context) {
        if let Some(object) = self.g.objects.get_mut(id) {
            *object = Object::Context {
                priority: context.priority,
                core: context.core,
                bound: context.thread.is_some(),
                thread: context.thread.unwrap_or(ThreadId {
                    slot: 0,
                    generation: 0,
                }),
                // A period is at most a second, and a budget at most that.
                budget: context.budget as u32,
                period: context.period as u32,
                resume: context.resume,
                payer: context.payer.map_or(NO_PAYER, |(d, _)| d as u8),
                payer_generation: context.payer.map_or(0, |(_, generation)| generation),
            };
        }
    }

    fn ceiling(&self, d: usize) -> u16 {
        self.g.domains[d].as_ref().map_or(0, |domain| domain.ceiling)
    }

    /// Makes thread `t`'s placement what its context and its domain's ceiling
    /// now say, and moves it there: a queued thread is queued again, and a
    /// core that holds it is interrupted. A blocked one finds out when woken,
    /// and one set aside when it is put back. True if it queued it.
    fn place(&mut self, t: usize) -> bool {
        let s = self.s;
        let (d, sched) = {
            let thread = s.thread(t);
            (thread.domain, thread.sched)
        };
        let ceiling = self.ceiling(d);
        // A level 0 context with a budget is a reservation, which no ceiling
        // touches; a band context cut to level 0 by one is best-effort.
        let placement = sched
            .and_then(|context| self.context_of(context))
            .and_then(|context| {
                let priority = context.priority.min(ceiling);
                let reserved = context.priority == 0 && context.budget != 0;
                (reserved || priority > 0).then_some(Placement {
                    priority,
                    core: Some(context.core as usize),
                    reserved,
                })
            })
            .unwrap_or_default();
        let thread = s.thread(t);
        if s.placements[t].swap(placement.pack(), AcqRel) == placement.pack() || !thread.alive {
            return false;
        }
        if thread.running {
            H::reschedule(thread.last_core);
        } else if H::dequeue(ThreadId {
            slot: t,
            generation: thread.generation,
        }) {
            // Not found if a core has just taken it, which looks at its
            // placement before it runs it.
            s.enqueue(t, &thread);
            return true;
        } else if s.budgeted(t) {
            // Set aside, perhaps: the core it now belongs to must know when
            // it is due back.
            let account = s.account(t);
            if account.is_throttled() {
                let at = account.deadline();
                drop(account);
                s.due(placement.core.unwrap_or(thread.last_core), at);
            }
        }
        false
    }

    /// Gives thread `t` the account of the context being bound to it.
    fn attach(&mut self, t: usize, context: &Context) {
        let s = self.s;
        let now = H::now();
        let thread = s.thread(t);
        let wants = thread.state == State::Ready;
        s.with_account(t, |account| {
            *account = Account::bound(now, context.budget, context.period, context.resume);
            account.schedule_by_deadline(context.priority == 0);
            // It did not have this context for all of the period.
            account.block(now);
            if wants {
                account.wake(now);
            }
            // What it ran before now is not this budget's.
            if thread.running && thread.last_core != H::core() {
                account.forgive_next();
            }
        });
        if context.budget != 0 {
            s.budgeted.fetch_or(1 << t, AcqRel);
            // Its core learns of the budget at its next charge.
            if thread.running {
                H::reschedule(thread.last_core);
            }
        }
    }

    /// Takes the account from thread `t` and ends what its overruns
    /// signalled. Answers what its context keeps (`Account::resume`), and
    /// whether the thread was set aside, which it is no longer: the caller
    /// queues it once its placement is right (`unthrottle`).
    fn detach(&mut self, t: usize) -> (u64, bool) {
        let s = self.s;
        let now = H::now();
        let signalled = s.overrun(t).take();
        if let Some(signalled) = signalled {
            self.release(signalled.object);
        }
        s.budgeted.fetch_and(!(1 << t), AcqRel);
        s.overrun_pending.fetch_and(!(1 << t), AcqRel);
        // A thread that runs on another core has time there that is not yet
        // charged, and will not be to this account: all that was left.
        let uncharged = self.runs_elsewhere(t);
        s.with_account(t, |account| {
            if uncharged {
                account.use_up(now);
            }
            let was = account.release();
            if was {
                s.throttled.fetch_and(!(1 << t), AcqRel);
            }
            let resume = account.resume(now);
            *account = Account::NONE;
            (resume, was)
        })
    }

    /// A notification is being destroyed: no context signals it any more.
    pub(super) fn forget_overruns(&mut self, notification: ObjectId) {
        for t in 0..MAX_THREADS {
            let signalled = {
                let mut bound = self.s.overrun(t);
                if !bound.is_some_and(|b| b.object == notification) {
                    continue;
                }
                bound.take()
            };
            if signalled.is_some() {
                self.release(notification);
            }
        }
    }

    /// Queues thread `t`, which was set aside and was just released.
    fn unthrottle(&mut self, t: usize) {
        let thread = self.s.thread(t);
        if thread.alive && !thread.dying {
            self.s.enqueue(t, &thread);
        }
    }

    /// Whether a core other than the calling one holds thread `t` (the
    /// caller's own was charged as it came in).
    fn runs_elsewhere(&self, t: usize) -> bool {
        let thread = self.s.thread(t);
        thread.running && thread.last_core != H::core()
    }

    /// Takes the context `context` off thread `id`, if it is still the
    /// thread's: what the context then keeps as `resume`, if it was.
    pub(super) fn unbind(&mut self, id: ThreadId, context: ObjectId) -> Option<u64> {
        {
            let thread = self.s.thread(id.slot);
            if !thread.is(id) || thread.sched != Some(context) {
                drop(thread);
                if let Some(mut found) = self.context_of(context) {
                    found.thread = None;
                    self.put_context(context, found);
                }
                return None;
            }
        }
        let (resume, was_throttled) = self.detach(id.slot);
        if let Some(mut found) = self.context_of(context) {
            found.thread = None;
            found.resume = resume;
            self.put_context(context, found);
        }
        self.s.thread(id.slot).sched = None;
        self.place(id.slot);
        if was_throttled {
            self.unthrottle(id.slot);
        }
        Some(resume)
    }

    /// Thread `t` is being ended and is on no queue: frees its context for
    /// another, and leaves the slot best-effort for its next thread.
    pub(super) fn forget_context(&mut self, t: usize) {
        let sched = self.s.thread(t).sched.take();
        let (resume, _) = self.detach(t);
        if let Some(context) = sched
            && let Some(mut found) = self.context_of(context)
        {
            found.thread = None;
            found.resume = resume;
            self.put_context(context, found);
        }
        self.s.placements[t].store(0, Release);
    }

    /// Counts `context` on its core, beside what is there at `now`; false,
    /// and nothing changed, if the core cannot promise it.
    fn admit(&mut self, context: &Context, now: u64) -> bool {
        let limits = self.g.limits;
        self.s
            .with_load(context.core as usize, |ledger| {
                ledger.admit(now, class_of(context), context.budget, context.period, limits)
            })
            .unwrap_or(false)
    }

    /// Takes `context`, which `admit` counted, off its core at `until`.
    fn unadmit(&mut self, context: &Context, now: u64, until: u64) {
        let limits = self.g.limits;
        self.s.with_load(context.core as usize, |ledger| {
            ledger.remove(now, until, class_of(context), context.budget, context.period, limits)
        });
    }

    /// Moves what a core has promised from `was` to `new`, the old leaving at
    /// `until`; false, and nothing changed, if the new does not fit.
    fn readmit(&mut self, was: Option<&Context>, new: &Context, now: u64, until: u64) -> bool {
        let Some(was) = was else {
            return self.admit(new, now);
        };
        if until > now {
            // Both are counted till then.
            let fits = self.admit(new, now);
            if fits {
                self.unadmit(was, now, until);
            }
            return fits;
        }
        let core = was.core as usize;
        let before = self.s.with_load(core, |ledger| *ledger).expect("it was admitted there");
        self.unadmit(was, now, now);
        let fits = self.admit(new, now);
        if !fits {
            self.s.with_load(core, |ledger| *ledger = before);
        }
        fits
    }

    /// What the object `id` has admitted, if it is a context with a budget:
    /// read before its last reference goes.
    pub(super) fn admission_of(&self, id: ObjectId) -> Option<Admitted> {
        self.context_of(id).filter(|context| context.budget != 0).map(Admitted)
    }

    /// Gives back what `admission_of` read, on its core and to the share that
    /// pays, once the rate it had is free again: `resume`, what it was
    /// unbound with just now, says when.
    pub(super) fn drop_admission(&mut self, admitted: Option<Admitted>, resume: Option<u64>) {
        if let Some(Admitted(context)) = admitted {
            let now = H::now();
            // What it owes beyond its period is time already had.
            let until = resume.unwrap_or(context.resume).min(now + context.period);
            self.unadmit(&context, now, until);
            self.release_share(context.payer, context.share(), now, until);
        }
    }

    /// The record of the domain that pays, if it still lives.
    fn payer(&mut self, payer: Option<(usize, u32)>) -> Option<&mut DomainState<H>> {
        let (d, generation) = payer?;
        if self.g.domain_generation[d] as u32 != generation {
            return None;
        }
        self.g.domains[d].as_mut()
    }

    /// Who pays for what domain `d` sets.
    fn paying(&self, d: usize) -> Option<(usize, u32)> {
        Some((d, self.g.domain_generation[d] as u32))
    }

    /// Takes off domain `d`'s share what has finished leaving it.
    fn settle_share(&mut self, d: usize, now: u64) {
        if let Some(domain) = self.g.domains[d].as_mut() {
            let gone = domain.share_leaving.drain(now);
            domain.share_bound -= gone as u32;
        }
    }

    /// What domain `d` has of its share that nothing takes.
    fn share_free(&mut self, d: usize, now: u64) -> u32 {
        self.settle_share(d, now);
        let domain = self.domain(d);
        domain.share.saturating_sub(domain.share_bound + domain.share_given)
    }

    /// Takes `share` off what `payer`'s contexts take, at `until`.
    fn release_share(&mut self, payer: Option<(usize, u32)>, share: u32, now: u64, until: u64) {
        if let Some(domain) = self.payer(payer) {
            if until <= now {
                domain.share_bound -= share;
            } else {
                domain.share_leaving.push(until, share.into());
            }
        }
    }

    /// Domain `d`, whose record is `domain`, has ended: what it was given
    /// goes back to its giver, less what it gave to children that outlive
    /// it, who keep theirs and now have no giver. The contexts it set that
    /// outlive it, held by others, are the giver's to pay from then on, out
    /// of what came back; with no giver, nobody's.
    ///
    /// The search for those contexts looks at every capability table once.
    pub(super) fn return_share(&mut self, d: usize, domain: &DomainState<H>) {
        for other in self.g.domains.iter_mut().flatten() {
            if other.giver == Some(d) {
                other.giver = None;
            }
        }
        let Some(giver) = domain.giver else {
            return;
        };
        let Some(record) = self.g.domains[giver].as_mut() else {
            return;
        };
        record.share_given -= domain.share - domain.share_given;
        record.share_bound += domain.share_bound;
        record.share_leaving.take_over(&domain.share_leaving);
        if domain.share_bound == 0 {
            return;
        }
        let dead = self.paying(d);
        let heir = self.paying(giver);
        for table in 0..self.tables.len() {
            for slot in 0..crate::cap::SLOTS as u64 {
                let Ok(capability) = self.tables[table].get(slot) else {
                    continue;
                };
                if let Some(mut found) = self.context_of(capability.object)
                    && found.payer == dead
                {
                    found.payer = heir;
                    self.put_context(capability.object, found);
                }
            }
        }
    }

    /// The context object the capability in `slot` of domain `d` names; needs
    /// `needed`.
    fn context_named(&self, d: usize, slot: u64, needed: Rights) -> Result<ObjectId, u64> {
        let is_context: fn(&Object<H>) -> bool = |o| matches!(o, Object::Context { .. });
        Ok(self.capability(d, slot, needed, is_context)?.object)
    }

    /// `CONTEXT_SET` by thread `t` of domain `d`.
    pub(super) fn context_set(&mut self, t: usize, d: usize, args: [u64; WORDS]) -> Reply {
        let [slot, priority, core, budget, period, unused @ ..] = args;
        if unused != [0; 3] {
            return Err(status::INVALID);
        }
        let context = self.context_named(d, slot, rights::CONTROL)?;
        let core = if core == NONE {
            self.s.thread(t).last_core
        } else {
            usize::try_from(core)
                .ok()
                .filter(|&core| core < self.g.cores)
                .ok_or(status::INVALID)?
        };
        // Every context has a budget (owner, review 12b decision 4).
        let fits = (abi::sched::PERIOD_MIN_NS..=abi::sched::PERIOD_MAX_NS).contains(&period)
            && (abi::sched::BUDGET_MIN_NS..=period).contains(&budget);
        if priority > abi::sched::LEVELS || !fits {
            return Err(status::INVALID);
        }
        let priority = priority as u16;
        let was = self.context_of(context).ok_or(status::NO_CAPABILITY)?;
        let above = priority > self.ceiling(d)
            || was
                .thread
                .is_some_and(|id| priority > self.ceiling(self.s.domain_of(id.slot)));
        if above {
            return Err(status::NOT_PERMITTED);
        }
        let new = Context {
            priority,
            core: core as u32,
            budget,
            period,
            payer: self.paying(d),
            ..was
        };
        let had = was.budget != 0;
        // What a core has promised changes: the numbers, the core or the
        // class. And who pays.
        let moved = !had
            || (was.budget, was.period, was.core) != (new.budget, new.period, new.core)
            || class_of(&was) != class_of(&new);
        let repaid = had && was.payer != new.payer;
        let now = H::now();
        let uncharged = was.thread.is_some_and(|id| self.runs_elsewhere(id.slot));
        // Until when the old numbers are still promised: the zero-lag time.
        let until = match was.thread {
            _ if !had || !(moved || repaid) => now,
            Some(id) => self.s.with_account(id.slot, |account| {
                let mut account = *account;
                if uncharged {
                    account.use_up(now);
                }
                account.zero_lag(now)
            }),
            // Unbound, it has no account: the end of the period it used.
            None => was.resume.min(now + was.period),
        };
        // The caller's share pays for what it sets (`docs/realtime.md` 7c,
        // proposed). What the same payer had is taken in the new.
        let same = had && !repaid;
        if moved || repaid {
            let mut free = self.share_free(d, now);
            if same {
                free += was.share();
            }
            if new.share() > free || moved && !self.readmit(had.then_some(&was), &new, now, until) {
                self.s.metrics.admission_events(H::core(), 1, 0);
                return Err(status::NOT_ADMITTED);
            }
            if same {
                // What is shed by one that ran ahead is not free yet.
                let shed = was.share().saturating_sub(new.share());
                let held = if until > now { shed } else { 0 };
                let domain = self.domain(d);
                domain.share_bound = domain.share_bound - was.share() + new.share() + held;
                domain.share_leaving.push(until, held.into());
            } else {
                if had {
                    self.release_share(was.payer, was.share(), now, until);
                }
                self.domain(d).share_bound += new.share();
            }
        }
        self.put_context(context, new);
        let Some(id) = new.thread else {
            return DONE;
        };
        // The bound thread's account is the scheduler's.
        let s = self.s;
        let home = new.core as usize;
        let (freed, throttled) = s.with_account(id.slot, |account| {
            let was = account.is_throttled();
            if moved {
                account.change(now, until, budget, period, uncharged);
                account.schedule_by_deadline(priority == 0);
            }
            let still = account.is_throttled();
            (was && !still, still.then(|| account.deadline()))
        });
        if freed {
            s.throttled.fetch_and(!(1 << id.slot), AcqRel);
        }
        if moved {
            // Its core learns of a new budget at its next charge.
            let thread = s.thread(id.slot);
            if thread.is(id) && thread.running {
                H::reschedule(thread.last_core);
            }
        }
        let queued = self.place(id.slot);
        if freed {
            self.unthrottle(id.slot);
        } else if let Some(at) = throttled {
            // Its wait may now end sooner, and on another core.
            s.due(home, at);
        } else if moved && !queued {
            // Queued with its old deadline or budget, it is queued anew.
            let thread = s.thread(id.slot);
            if thread.is(id) && !thread.running && H::dequeue(id) {
                s.enqueue(id.slot, &thread);
            }
        }
        DONE
    }

    /// `CONTEXT_BIND`.
    pub(super) fn context_bind(&mut self, d: usize, slot: u64, target: u64) -> Reply {
        let context = self.context_named(d, slot, rights::CONTROL)?;
        let mut found = self.context_of(context).ok_or(status::NO_CAPABILITY)?;
        if target == NONE {
            if let Some(id) = found.thread {
                self.unbind(id, context);
            }
            return DONE;
        }
        let id = self.thread_named(d, target)?;
        let (domain, sched) = {
            let thread = self.s.thread(id.slot);
            if !thread.is(id) || thread.dying {
                return Err(status::GONE);
            }
            (thread.domain, thread.sched)
        };
        // Never set.
        if found.budget == 0 {
            return Err(status::INVALID);
        }
        if found.thread.is_some_and(|bound| bound != id) || sched.is_some_and(|sched| sched != context) {
            return Err(status::FULL);
        }
        if found.priority > self.ceiling(domain) {
            return Err(status::NOT_PERMITTED);
        }
        if found.thread.is_none() {
            self.attach(id.slot, &found);
            found.thread = Some(id);
            self.put_context(context, found);
            self.s.thread(id.slot).sched = Some(context);
        }
        self.place(id.slot);
        DONE
    }

    /// `CONTEXT_NOTIFY`: what an overrun of the context signals, for as
    /// long as it stays bound to its thread.
    pub(super) fn context_notify(&mut self, d: usize, slot: u64, notification: u64, bits: u64) -> Reply {
        let context = self.context_named(d, slot, rights::CONTROL)?;
        let found = self.context_of(context).ok_or(status::NO_CAPABILITY)?;
        let Some(id) = found.thread else {
            return Err(status::INVALID);
        };
        let notify = if notification == NONE {
            None
        } else {
            let signalled =
                ipc_capability(&self.tables[d], notification, rights::SIGNAL, Kind::Notification)?;
            if bits == 0 {
                return Err(status::INVALID);
            }
            // A badge says which bits its holder may set.
            if signalled.badge != 0 && bits & !signalled.badge != 0 {
                return Err(status::NOT_PERMITTED);
            }
            self.g.objects.hold(signalled.object);
            Some(Overrun {
                object: signalled.object,
                slot: signalled.slot,
                bits,
            })
        };
        // Out of where a core reads it before the reference goes: the
        // notification's slot may be another's once it is released.
        let old = core::mem::replace(&mut *self.s.overrun(id.slot), notify);
        if let Some(old) = old {
            self.release(old.object);
        }
        DONE
    }

    /// `CONTEXT_INFO`: what the context's account says now.
    pub(super) fn context_info(&mut self, d: usize, slot: u64) -> Reply {
        let context = self.context_named(d, slot, 0)?;
        let found = self.context_of(context).ok_or(status::NO_CAPABILITY)?;
        let now = H::now();
        // Unbound, it has no account: what it would start with if bound now.
        let account = match found.thread {
            Some(id) => self.s.with_account(id.slot, |account| {
                account.roll(now);
                *account
            }),
            None => Account::bound(now, found.budget, found.period, found.resume),
        };
        let mut totals = account.totals();
        if found.thread.is_none() {
            totals.periods = 0;
        }
        let (budget, period) = account.parameters();
        Ok(Some([
            status::OK,
            totals.overruns,
            totals.misses,
            totals.used,
            totals.periods,
            budget,
            period,
            account.left(),
        ]))
    }

    /// `DOMAIN_CEILING` by domain `d`.
    pub(super) fn domain_ceiling(&mut self, d: usize, slot: u64, ceiling: u64, share: u64) -> Reply {
        let e = self.domain_running(d, slot, rights::CONTROL)?;
        if ceiling > abi::sched::LEVELS || share > u64::from(u32::MAX) {
            return Err(status::INVALID);
        }
        let ceiling = ceiling as u16;
        if ceiling > self.ceiling(d) {
            return Err(status::NOT_PERMITTED);
        }
        // The share is a split: what the child gets, its giver has not.
        let share = share as u32;
        let now = H::now();
        self.settle_share(e, now);
        let (has, spent, giver) = {
            let child = self.domain(e);
            (child.share, child.share_bound + child.share_given, child.giver)
        };
        if share != has {
            if e == d || (has != 0 && giver != Some(d)) {
                return Err(status::NOT_PERMITTED);
            }
            let left = self.share_free(d, now);
            if share > has && share - has > left || share < spent {
                self.s.metrics.admission_events(H::core(), 1, 0);
                return Err(status::NOT_ADMITTED);
            }
            let own = self.domain(d);
            own.share_given = own.share_given + share - has;
            let child = self.domain(e);
            child.share = share;
            child.giver = Some(d);
        }
        self.domain(e).ceiling = ceiling;
        for t in bits(thread_mask(self.s, e)) {
            self.place(t);
        }
        DONE
    }
}
