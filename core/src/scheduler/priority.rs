//! Fixed priorities (`docs/realtime.md`): scheduling contexts, the domain
//! ceiling, and where a thread is queued because of them.

use super::*;

/// The priority a thread runs at (0 is best-effort) and, if it has one, the
/// only core it runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub priority: u16,
    pub core: Option<usize>,
}

impl Placement {
    fn pack(self) -> u32 {
        u32::from(self.priority) | self.core.map_or(0, |core| core as u32 + 1) << 16
    }

    fn unpack(word: u32) -> Placement {
        Placement {
            priority: word as u16,
            core: (word >> 16).checked_sub(1).map(|core| core as usize),
        }
    }
}

impl<H: Host> Scheduler<H> {
    /// Thread `t`'s priority and core as of now, without a lock: a core that
    /// holds the thread is told by `Host::reschedule` when they change.
    pub fn placement(&self, t: usize) -> Placement {
        Placement::unpack(self.placements[t].load(Acquire))
    }

    /// Queues thread `t`, whose lock is held and whose context is in its
    /// record, on its context's core, or else the core it last ran on.
    pub(super) fn enqueue(&self, t: usize, thread: &Thread<H::Context>) {
        let placement = self.placement(t);
        H::enqueue(
            placement.core.unwrap_or(thread.last_core),
            placement.priority,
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
    fn context_of(&self, id: ObjectId) -> Option<(u16, u8, Option<ThreadId>)> {
        match self.g.objects.get(id) {
            Some(&Object::Context {
                priority,
                core,
                thread,
            }) => Some((priority, core, thread)),
            _ => None,
        }
    }

    fn put_context(&mut self, id: ObjectId, priority: u16, core: u8, thread: Option<ThreadId>) {
        if let Some(object) = self.g.objects.get_mut(id) {
            *object = Object::Context {
                priority,
                core,
                thread,
            };
        }
    }

    fn ceiling(&self, d: usize) -> u16 {
        self.g.domains[d].as_ref().map_or(0, |domain| domain.ceiling)
    }

    /// Makes thread `t`'s placement what its context and its domain's ceiling
    /// now say, and moves it there: a queued thread is queued again, and a
    /// core that holds it is interrupted. A blocked one finds out when woken.
    fn place(&mut self, t: usize) {
        let s = self.s;
        let (d, sched) = {
            let thread = s.thread(t);
            (thread.domain, thread.sched)
        };
        let ceiling = self.ceiling(d);
        let placement = sched
            .and_then(|context| self.context_of(context))
            .map(|(priority, core, _)| (priority.min(ceiling), usize::from(core)))
            .filter(|&(priority, _)| priority > 0)
            .map_or_else(Placement::default, |(priority, core)| Placement {
                priority,
                core: Some(core),
            });
        let thread = s.thread(t);
        if s.placements[t].swap(placement.pack(), AcqRel) == placement.pack() || !thread.alive {
            return;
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
        }
    }

    /// Takes the context `context` off thread `id`, if it is still the
    /// thread's.
    pub(super) fn unbind(&mut self, id: ThreadId, context: ObjectId) {
        if let Some((priority, core, _)) = self.context_of(context) {
            self.put_context(context, priority, core, None);
        }
        {
            let mut thread = self.s.thread(id.slot);
            if !thread.is(id) || thread.sched != Some(context) {
                return;
            }
            thread.sched = None;
        }
        self.place(id.slot);
    }

    /// Thread `t` is being ended and is on no queue: frees its context for
    /// another, and leaves the slot best-effort for its next thread.
    pub(super) fn forget_context(&mut self, t: usize) {
        let sched = self.s.thread(t).sched.take();
        if let Some(context) = sched
            && let Some((priority, core, _)) = self.context_of(context)
        {
            self.put_context(context, priority, core, None);
        }
        self.s.placements[t].store(0, Release);
    }

    /// The context object the capability in `slot` of domain `d` names; needs
    /// `CONTROL`.
    fn context_named(&self, d: usize, slot: u64) -> Result<ObjectId, u64> {
        let is_context: fn(&Object<H>) -> bool = |o| matches!(o, Object::Context { .. });
        Ok(self.capability(d, slot, rights::CONTROL, is_context)?.object)
    }

    /// `CONTEXT_SET` by thread `t` of domain `d`.
    pub(super) fn context_set(
        &mut self,
        t: usize,
        d: usize,
        slot: u64,
        priority: u64,
        core: u64,
    ) -> Reply {
        let context = self.context_named(d, slot)?;
        let core = if core == NONE {
            self.s.thread(t).last_core
        } else {
            usize::try_from(core)
                .ok()
                .filter(|&core| core < self.g.cores)
                .ok_or(status::INVALID)?
        };
        if !(1..=abi::sched::LEVELS).contains(&priority) {
            return Err(status::INVALID);
        }
        let priority = priority as u16;
        let bound = self.context_of(context).and_then(|(_, _, thread)| thread);
        let above = priority > self.ceiling(d)
            || bound.is_some_and(|id| priority > self.ceiling(self.s.domain_of(id.slot)));
        if above {
            return Err(status::NOT_PERMITTED);
        }
        self.put_context(context, priority, core as u8, bound);
        if let Some(id) = bound {
            self.place(id.slot);
        }
        DONE
    }

    /// `CONTEXT_BIND`.
    pub(super) fn context_bind(&mut self, d: usize, slot: u64, target: u64) -> Reply {
        let context = self.context_named(d, slot)?;
        let (priority, core, bound) = self.context_of(context).ok_or(status::NO_CAPABILITY)?;
        if target == NONE {
            if let Some(id) = bound {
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
        if priority == 0 {
            return Err(status::INVALID);
        }
        if bound.is_some_and(|bound| bound != id) || sched.is_some_and(|sched| sched != context) {
            return Err(status::FULL);
        }
        if priority > self.ceiling(domain) {
            return Err(status::NOT_PERMITTED);
        }
        self.put_context(context, priority, core, Some(id));
        self.s.thread(id.slot).sched = Some(context);
        self.place(id.slot);
        DONE
    }

    /// `DOMAIN_CEILING` by domain `d`.
    pub(super) fn domain_ceiling(&mut self, d: usize, slot: u64, ceiling: u64) -> Reply {
        let e = self.domain_running(d, slot, rights::CONTROL)?;
        if ceiling > abi::sched::LEVELS {
            return Err(status::INVALID);
        }
        let ceiling = ceiling as u16;
        if ceiling > self.ceiling(d) {
            return Err(status::NOT_PERMITTED);
        }
        self.domain(e).ceiling = ceiling;
        for t in bits(thread_mask(self.s, e)) {
            self.place(t);
        }
        DONE
    }
}
