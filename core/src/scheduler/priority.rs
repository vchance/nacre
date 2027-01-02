//! Scheduling contexts (`docs/realtime.md`): their priority and core, the
//! domain ceiling, where a thread is queued because of them, and the calls
//! that give a context its budget (`budget` has what a core does with it).

use super::*;
use super::budget::Overrun;
use super::donation::Loan;
use crate::sync::atomic::Ordering::SeqCst;
use crate::admit::{Class, CoreLoad, Limits};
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
    pub(super) fn pack(self) -> u64 {
        u64::from(self.priority)
            | self.core.map_or(0, |core| core as u64 + 1) << 16
            | u64::from(self.reserved) << 63
    }

    pub(super) fn unpack(word: u64) -> Placement {
        Placement {
            priority: word as u16,
            core: (word << 1 >> 17).checked_sub(1).map(|core| core as usize),
            reserved: word >> 63 != 0,
        }
    }
}

/// A context's admission on its core, read from its object.
#[derive(Clone, Copy)]
pub(super) struct Admitted(ObjectId, Context);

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
    /// Its numbers wait for their first period, if they did when last
    /// looked at: they have had nothing.
    unstarted: bool,
    /// And what is still counted of those that ran before them, if there was
    /// room to keep it (`PLACES`).
    kept: Option<Waiting>,
}

impl Context {
    /// What its budget takes of a share of CPU: what its core counts for it,
    /// a reservation's kernel hold with it.
    fn share(&self, limits: Limits) -> u32 {
        CoreLoad::rate_of(class_of(self), self.budget, self.period, limits) as u32
    }

    /// What its core counts for it.
    fn load(&self, limits: Limits) -> CoreLoad {
        CoreLoad::of(class_of(self), self.budget, self.period, limits)
    }
}

impl Waiting {
    /// The numbers of `context`, which ran, counted until `until`.
    fn ran(context: &Context, until: u64) -> Waiting {
        Waiting {
            until,
            core: context.core,
            band: context.priority != 0,
            budget: context.budget,
            period: context.period,
            core_tag: 0,
            payer: context.payer,
            share_tag: 0,
        }
    }

    fn class(&self) -> Class {
        if self.band { Class::Band } else { Class::Reservation }
    }

    /// What of them is counted on their core beside `new`, and of their
    /// payer's share.
    fn excess(&self, new: Option<&Context>, limits: Limits) -> (CoreLoad, u32) {
        let ran = CoreLoad::of(self.class(), self.budget, self.period, limits);
        let share = CoreLoad::rate_of(self.class(), self.budget, self.period, limits) as u32;
        let beside = new.filter(|new| new.core == self.core);
        let load = beside.map_or(ran, |new| CoreLoad::excess(&ran, &new.load(limits)));
        let paid = new.filter(|new| new.payer == self.payer);
        (load, share.saturating_sub(paid.map_or(0, |new| new.share(limits))))
    }
}

/// The domain an object names as paying, if any.
fn named(payer: u8, generation: u32) -> Option<(usize, u32)> {
    (payer != NO_PAYER).then_some((payer.into(), generation))
}

/// How many contexts that a domain pays for have, at once, the record of what
/// ran before numbers that wait. One that gets none has all that ran counted
/// until its zero-lag time and the new numbers beside it, which refuses more
/// than it needs to, never less. It is the domain that asked whose changes
/// that refuses, except when a paying domain ends and its giver has no place
/// for a record: the core and the giver's share then count it whole until
/// its time, and can refuse others there.
const PLACES: usize = 4;

/// Every domain's places, those of domain `d` from `d * PLACES`.
pub(super) const KEPT: usize = crate::scheduler::MAX_DOMAINS * PLACES;

/// Where domain `d`'s records are.
fn places(d: usize) -> core::ops::Range<usize> {
    d * PLACES..(d + 1) * PLACES
}

/// What a context whose numbers wait for their first period keeps of those
/// that ran before them (`docs/realtime.md` 7c): still counted on their core
/// and in their payer's share until `until`, under these tags
/// (`admit::Leaving`).
#[derive(Clone, Copy)]
pub(super) struct Waiting {
    until: u64,
    core: u32,
    band: bool,
    budget: u64,
    period: u64,
    core_tag: u32,
    payer: Option<(usize, u32)>,
    share_tag: u32,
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
        let core = self.placement(t).core.unwrap_or(thread.last_core);
        if self.budgeted(t) && self.set_aside(t, core) {
            return;
        }
        // Read again: a loan that had run out has gone back.
        let core = self.placement(t).core.unwrap_or(thread.last_core);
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
                unstarted,
            }) => Some(Context {
                priority,
                core,
                thread: bound.then_some(thread),
                budget: budget.into(),
                period: period.into(),
                resume,
                payer: named(payer, payer_generation),
                unstarted,
                kept: named(payer, payer_generation).and_then(|(d, _)| {
                    let mut found = self.g.kept[places(d)].iter().flatten();
                    found.find(|(of, _)| *of == id).map(|&(_, kept)| kept)
                }),
            }),
            _ => None,
        }
    }

    fn put_context(&mut self, id: ObjectId, context: Context) {
        let payer = self.context_of(id).and_then(|stored| stored.payer);
        self.keep(id, payer, &context);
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
                unstarted: context.unstarted,
            };
        }
    }

    /// Keeps `context.kept` for `id`, or forgets what was kept. `payer` is who
    /// pays as the object says so far: what was kept is in that domain's
    /// places and nowhere else, as this puts it there, and a domain that ends
    /// empties its places (`surrender_places`) before its contexts change
    /// hands.
    fn keep(&mut self, id: ObjectId, payer: Option<(usize, u32)>, context: &Context) {
        if let Some((d, _)) = payer {
            for entry in &mut self.g.kept[places(d)] {
                tally::links(1);
                if entry.is_some_and(|(of, _)| of == id) {
                    *entry = None;
                }
            }
        }
        #[cfg(any(test, feature = "fake"))]
        assert!(
            self.g.kept.iter().flatten().all(|&(of, _)| of != id),
            "a record of {id:?} outside its payer's places"
        );
        let (Some(kept), Some((d, _))) = (context.kept.filter(|_| context.unstarted), context.payer)
        else {
            return;
        };
        let now = H::now();
        // One whose time has passed is of no more use.
        let mut places = self.g.kept[places(d)].iter_mut();
        let free = places.find(|entry| entry.is_none_or(|(_, old)| old.until <= now));
        if let Some(entry) = free {
            *entry = Some((id, kept));
        }
    }

    /// Whether `keep` can take a record for `id`, which `payer` pays for.
    fn has_room(&self, id: ObjectId, payer: Option<(usize, u32)>, now: u64) -> bool {
        payer.is_some_and(|(d, _)| {
            let mut places = self.g.kept[places(d)].iter();
            places.any(|entry| entry.is_none_or(|(of, old)| of == id || old.until <= now))
        })
    }

    /// Domain `d` is ending: its places will be another's. Each record in
    /// them moves, with its context, to a free place of the giver, who pays
    /// from then on. Where there is none, what it holds is counted whole from
    /// now, as if there had been no record, so that nothing relies on one
    /// that is gone.
    pub(super) fn surrender_places(&mut self, d: usize) {
        let now = H::now();
        let dead = self.paying(d);
        let giver = self.g.domains[d].as_ref().and_then(|domain| domain.giver);
        let heir = giver
            .filter(|&giver| self.g.domains[giver].is_some())
            .and_then(|giver| self.paying(giver));
        for place in places(d) {
            let Some((id, _)) = self.g.kept[place] else {
                continue;
            };
            if let Some(mut context) = self.context_of(id)
                && let Some(mut ran) = context.kept.filter(|ran| ran.until > now)
                && context.unstarted
            {
                if self.has_room(id, heir, now) {
                    context.payer = heir;
                    if ran.payer == dead {
                        // Its share goes to the heir under another name.
                        ran.payer = heir;
                        ran.share_tag = 0;
                    }
                    context.kept = Some(ran);
                } else {
                    let (load, share) = ran.excess(Some(&context), self.g.limits);
                    let (whole, all) = ran.excess(None, self.g.limits);
                    self.s.with_load(ran.core as usize, |ledger| {
                        ledger.retract(now, ran.core_tag, load);
                        ran.core_tag = ledger.linger(now, ran.until, whole);
                    });
                    if let Some(domain) = self.payer(ran.payer) {
                        if domain.share_leaving.retract(ran.share_tag, share.into()) {
                            domain.share_bound -= share;
                        }
                        domain.share_leaving.push(ran.until, all.into());
                        domain.share_bound += all;
                    }
                    context.kept = None;
                }
                self.put_context(id, context);
            }
            self.g.kept[place] = None;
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
        s.set_home(t, placement);
        // A server on a loan, or serving as best effort, keeps what it has.
        if matches!(s.loan(t), Loan::Lent { .. } | Loan::Unhomed { .. }) {
            return false;
        }
        // A caller whose context is lent: its servers follow its level.
        if s.runner(t) != t {
            s.placements[t].store(placement.pack(), SeqCst);
            s.follow(t);
            return false;
        }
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
        // Who is on the account: `t`, or a server it is lent to, or nobody,
        // `t` serving on somebody else's.
        let on = s.present(t);
        let (wants, running) = on.map_or((false, None), |r| {
            let thread = s.thread(r);
            (
                thread.state == State::Ready,
                thread.running.then_some(thread.last_core),
            )
        });
        s.set_homed(t, context.budget != 0);
        s.with_account(t, |account| {
            *account = Account::bound(now, context.budget, context.period, context.resume);
            account.schedule_by_deadline(context.priority == 0);
            if context.unstarted && now < context.resume {
                account.mark_unstarted();
            }
            // It did not have this context for all of the period.
            account.block(now);
            if wants {
                account.wake(now);
            }
            // What it ran before now is not this budget's.
            if running.is_some_and(|core| core != H::core()) {
                account.forgive_before(now);
            }
        });
        if context.budget != 0
            && let Some(r) = on
        {
            s.budgeted.fetch_or(1 << r, AcqRel);
            // Its core learns of the budget at its next charge.
            if let Some(core) = running {
                H::reschedule(core);
            }
        }
    }

    /// Takes the account from thread `t` and ends what its overruns
    /// signalled. Answers what its context keeps (`Account::resume`), and
    /// whether the thread was set aside, which it is no longer (the caller
    /// queues it once its placement is right, `unthrottle`), and whether new
    /// numbers were still waiting.
    fn detach(&mut self, t: usize) -> (u64, bool, bool) {
        let s = self.s;
        let now = H::now();
        let signalled = s.overrun(t).take();
        if let Some(signalled) = signalled {
            self.release(signalled.object);
        }
        // What was lent of it goes back first.
        s.recall_all(t);
        s.set_homed(t, false);
        if s.present(t) == Some(t) {
            s.budgeted.fetch_and(!(1 << t), AcqRel);
        }
        s.overrun_pending.fetch_and(!(1 << t), AcqRel);
        // A thread that runs on another core has time there that is not yet
        // charged, and will not be to this account: all that was left.
        let uncharged = self.runs_elsewhere(t) | s.drop_owed_to(t);
        s.with_account(t, |account| {
            if uncharged {
                account.use_up(now);
            }
            let was = account.release();
            if was {
                s.throttled.fetch_and(!(1 << t), AcqRel);
            }
            let unstarted = account.unstarted(now);
            let resume = account.resume(now);
            *account = Account::NONE;
            (resume, was, unstarted)
        })
    }

    /// A notification is being destroyed: no context signals it any more.
    pub(super) fn forget_overruns(&mut self, notification: ObjectId) {
        for t in every_thread() {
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

    /// Whether a core other than the calling one holds the thread on account
    /// `a` (the caller's own was charged as it came in).
    fn runs_elsewhere(&self, a: usize) -> bool {
        // The thread on the account, not the one its context is bound to.
        let Some(t) = self.s.present(a) else {
            return false;
        };
        let thread = self.s.thread(t);
        thread.running && thread.last_core != H::core()
    }

    /// Takes the context `context` off thread `id`, if it is still the
    /// thread's: what the context then keeps as `resume` and whether its
    /// numbers still wait, if it was.
    pub(super) fn unbind(&mut self, id: ThreadId, context: ObjectId) -> Option<(u64, bool)> {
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
        let (resume, was_throttled, unstarted) = self.detach(id.slot);
        if let Some(mut found) = self.context_of(context) {
            found.thread = None;
            found.resume = resume;
            found.unstarted = unstarted;
            self.put_context(context, found);
        }
        self.s.thread(id.slot).sched = None;
        self.place(id.slot);
        self.s.homeless(id.slot);
        if was_throttled {
            self.unthrottle(id.slot);
        }
        Some((resume, unstarted))
    }

    /// Thread `t` is being ended and is on no queue: frees its context for
    /// another, and leaves the slot best-effort for its next thread.
    pub(super) fn forget_context(&mut self, t: usize) {
        self.s.forget_loans(t);
        let sched = self.s.thread(t).sched.take();
        let (resume, _, unstarted) = self.detach(t);
        if let Some(context) = sched
            && let Some(mut found) = self.context_of(context)
        {
            found.thread = None;
            found.resume = resume;
            found.unstarted = unstarted;
            self.put_context(context, found);
        }
        self.s.placements[t].store(0, Release);
        self.s.set_home(t, Placement::default());
    }

    /// Counts `new` in place of `was`, on its core and in the share of who
    /// pays; `ran` is what of `was`, or of the numbers before it, has had CPU
    /// that its rate has not caught up with, and `unstarted` that `was` itself
    /// has had none: it goes at once, with what was kept for those before it.
    /// With no `new`, the context goes. Answers the record of what is kept;
    /// or, with nothing changed, that the core or the share cannot take
    /// `new`.
    fn recount(
        &mut self,
        id: ObjectId,
        was: Option<&Context>,
        unstarted: bool,
        ran: Option<Waiting>,
        new: Option<&Context>,
        now: u64,
    ) -> Result<Option<Waiting>, ()> {
        let limits = self.g.limits;
        let before = was.and_then(|was| was.kept).filter(|_| unstarted);
        let cores = [was.map(|c| c.core), before.map(|w| w.core), ran.map(|w| w.core), new.map(|c| c.core)];
        let ledgers = cores.map(|core| {
            core.and_then(|core| self.s.with_load(core as usize, |ledger| (core, *ledger)))
        });
        let payers = [
            was.and_then(|c| c.payer),
            before.and_then(|w| w.payer),
            ran.and_then(|w| w.payer),
            new.and_then(|c| c.payer),
        ];
        for (d, _) in payers.iter().flatten() {
            self.settle_share(*d, now);
        }
        let shares = payers.map(|payer| {
            self.payer(payer).map(|domain| (payer, domain.share_bound, domain.share_leaving))
        });
        if let Some(was) = was {
            self.s.with_load(was.core as usize, |ledger| {
                ledger.remove(now, class_of(was), was.budget, was.period, limits)
            });
            if let Some(domain) = self.payer(was.payer) {
                domain.share_bound -= was.share(limits);
            }
        }
        if let Some(kept) = before {
            let (load, share) = kept.excess(was, limits);
            self.s
                .with_load(kept.core as usize, |ledger| ledger.retract(now, kept.core_tag, load));
            if let Some(domain) = self.payer(kept.payer)
                && domain.share_leaving.retract(kept.share_tag, share.into())
            {
                domain.share_bound -= share;
            }
        }
        // Only a record lets a later change take some of what lingers back.
        // With no room for one, all that ran is counted: `keep` must not be
        // left to drop what the counts rely on.
        let room = new.is_some_and(|new| self.has_room(id, new.payer, now));
        let kept = ran.filter(|ran| ran.until > now).map(|mut ran| {
            let (load, share) = ran.excess(new.filter(|_| room), limits);
            ran.core_tag = self
                .s
                .with_load(ran.core as usize, |ledger| ledger.linger(now, ran.until, load))
                .unwrap_or(0);
            ran.share_tag = 0;
            if let Some(domain) = self.payer(ran.payer) {
                ran.share_tag = domain.share_leaving.push(ran.until, share.into());
                domain.share_bound += share;
            }
            ran
        });
        let Some(new) = new else {
            return Ok(None);
        };
        let share = new.share(limits);
        let paid = self.payer(new.payer).is_some_and(|domain| {
            u64::from(domain.share_bound) + u64::from(domain.share_given) + u64::from(share)
                <= u64::from(domain.share)
        });
        let fits = paid
            && self
                .s
                .with_load(new.core as usize, |ledger| {
                    ledger.admit(now, class_of(new), new.budget, new.period, limits)
                })
                .unwrap_or(false);
        if fits {
            if let Some(domain) = self.payer(new.payer) {
                domain.share_bound += share;
            }
            return Ok(kept.filter(|_| room));
        }
        for (core, ledger) in ledgers.into_iter().flatten() {
            self.s.with_load(core as usize, |found| *found = ledger);
        }
        for (payer, bound, leaving) in shares.into_iter().flatten() {
            if let Some(domain) = self.payer(payer) {
                domain.share_bound = bound;
                domain.share_leaving = leaving;
            }
        }
        Err(())
    }

    /// What the object `id` has admitted, if it is a context with a budget:
    /// read before its last reference goes.
    pub(super) fn admission_of(&self, id: ObjectId) -> Option<Admitted> {
        self.context_of(id).filter(|context| context.budget != 0).map(|context| Admitted(id, context))
    }

    /// Gives back what `admission_of` read, on its core and to the share that
    /// pays, once the rate it had is free again: `unbound`, what it was
    /// unbound with just now, says when.
    pub(super) fn drop_admission(&mut self, admitted: Option<Admitted>, unbound: Option<(u64, bool)>) {
        if let Some(Admitted(id, context)) = admitted {
            let now = H::now();
            let (resume, unstarted) = unbound.unwrap_or_else(|| {
                (context.resume, context.unstarted && now < context.resume)
            });
            let ran = if unstarted {
                context.kept.filter(|kept| kept.until > now)
            } else {
                // What it owes beyond its period is time already had.
                Some(Waiting::ran(&context, resume.min(now + context.period)))
            };
            // Nothing to fit, so nothing to refuse.
            let _ = self.recount(id, Some(&context), unstarted, ran, None, now);
            // Its record's place is free for the next.
            self.keep(id, context.payer, &Context { kept: None, ..context });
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

    /// Domain `d`, whose record is `domain`, has ended: what it was given
    /// goes back to its giver, less what it gave to children that outlive
    /// it. Those keep theirs, and the giver is theirs from then on, so their
    /// part comes back to it when they end. The contexts it set that outlive
    /// it, held by others, are the giver's to pay from then on, out of what
    /// came back; with no giver, nobody's.
    ///
    /// The search for those contexts looks at every capability table once.
    pub(super) fn return_share(&mut self, d: usize, domain: &DomainState<H>) {
        for e in every_domain() {
            if let Some(other) = self.g.domains[e].as_mut()
                && other.giver == Some(d)
            {
                other.giver = domain.giver;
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
        for table in every_domain() {
            for slot in 0..crate::cap::SLOTS {
                // One being deleted still names its context.
                let Some(capability) = self.tables[table].peek(slot) else {
                    continue;
                };
                let Some(mut found) = self.context_of(capability.object) else {
                    continue;
                };
                let mut changed = false;
                if found.payer == dead {
                    found.payer = heir;
                    changed = true;
                }
                if let Some(kept) = found.kept.as_mut()
                    && kept.payer == dead
                {
                    // Its share went to the heir under another name.
                    kept.payer = heir;
                    kept.share_tag = 0;
                    changed = true;
                }
                if changed {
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
        let mut new = Context {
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
        // Nor what a server that has left the account has yet to charge it:
        // all that was left counts as run, as on an unbind.
        let owed = was.thread.is_some_and(|id| self.s.is_owed_to(id.slot));
        // `unstarted`: the old numbers wait for their first period, and have
        // had nothing. `start`: when the new ones may have theirs.
        let (unstarted, start) = match was.thread {
            _ if !had => (false, now),
            Some(id) => self.s.with_account(id.slot, |account| {
                let mut account = *account;
                if account.unstarted(now) {
                    return (true, account.deadline());
                }
                if uncharged || owed {
                    account.use_up(now);
                }
                (false, account.zero_lag(now))
            }),
            // Unbound, it has no account: the end of the period it used.
            None if was.unstarted && now < was.resume => (true, was.resume),
            None => (false, was.resume.min(now + was.period)),
        };
        // The caller's share pays for what it sets (`docs/realtime.md` 7c).
        if moved || repaid {
            let ran = if unstarted {
                was.kept.filter(|kept| kept.until > now)
            } else {
                (had && start > now).then(|| Waiting::ran(&was, start))
            };
            let Ok(kept) = self.recount(context, had.then_some(&was), unstarted, ran, Some(&new), now) else {
                self.s.metrics.admission_events(H::core(), 1, 0);
                return Err(status::NOT_ADMITTED);
            };
            new.unstarted = start > now;
            new.kept = kept;
        }
        self.put_context(context, new);
        let Some(id) = new.thread else {
            return DONE;
        };
        if had && (was.core != new.core || class_of(&was) != class_of(&new)) {
            self.s.recall_all(id.slot);
        }
        // Who is on the account: the thread, or a server it is lent to.
        let on = self.s.present(id.slot);
        // The bound thread's account is the scheduler's.
        let s = self.s;
        let home = new.core as usize;
        let (freed, throttled) = s.with_account(id.slot, |account| {
            let was = account.is_throttled();
            if moved {
                // It is not charged later, against the new numbers.
                if s.drop_owed_to(id.slot) {
                    account.use_up(now);
                }
                account.change(now, start, budget, period, uncharged && !unstarted);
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
            if let Some(on) = on.filter(|&on| on != id.slot) {
                let thread = s.thread(on);
                if thread.running {
                    H::reschedule(thread.last_core);
                }
            }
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
        self.s.loans.ceilings[e].store(ceiling, SeqCst);
        for t in bits(thread_mask(self.s, e)) {
            self.place(t);
            // Under (b), a server's own ceiling caps what it is lent.
            if let Loan::Lent { .. } = self.s.loan(t) {
                self.s.follow(self.s.runs_on(t));
            }
        }
        DONE
    }
}
