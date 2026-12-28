//! Who is left when a fault can no longer be answered, against a model.
//!
//! `settle` and the search it asks are checked elsewhere against a second
//! search with the same rule (`fault_search.rs`), which cannot tell when the
//! rule, or the order in which `settle` does things, is wrong. The model here
//! knows neither. It is worked out from the drawing of a world alone: who
//! receives where, who has which handler, who can recover. It asks the kernel
//! only who is there and who waits, before each fault is taken and before the
//! change, and compares what is left after each.
//!
//! The rule, in plain words:
//!
//! - A thread that has no fault can answer. So can a domain that has no thread
//!   yet (`docs/faults.md` section 8, "Chains end").
//! - A fault that waits for a pager is answered as long as the pager's
//!   endpoint is received by a domain that can answer. When that ends, or the
//!   deadline passes, the fault fails: the thread runs on if its domain
//!   recovers, else the fault is an ordinary one (`docs/pager.md` sections 5,
//!   6 and 8).
//! - An ordinary fault can be answered if its thread's own handler or its
//!   domain's is received by a domain that can answer: one with a thread that
//!   has no fault, or whose own fault can be answered ("Losing the handler" and
//!   "Chains end"). Faults that only count on each other cannot.
//! - Once received, a fault hangs on the reply object: if that goes, the thread
//!   ends, and with the last thread its domain ("Losing the handler", "The
//!   answer").
//! - A fault that cannot be answered ends its domain. What that domain received
//!   it receives no more, so the rest is looked at again.
//!
//! Deadlines that have passed are taken one at a time, in no promised order.
//! Faults that wait for a pager whose endpoint is closed fail together. Those
//! whose pager is open but cannot answer fail one at a time, before any domain
//! is ended, and which goes first is not promised (`docs/faults.md` section 8,
//! "Chains end"): the model leaves every outcome of that, and the kernel is to
//! leave one of them. Else what is left does not depend on the order of any of
//! this, whatever numbers its threads have.
//!
//! Left out:
//!
//! - at which of two good handlers a fault waits, and in which order;
//! - answers to faults, `REVOKE`, `DESTROY`, `THREAD_STOP`, and handlers set
//!   anew;
//! - handlers that are there and never receive, a second core.

use super::harness::{OK, Outcome, Rig};
use crate::cap::{ObjectId, rights};
use crate::fake::FakeContext;
use crate::object::Object;
use crate::scheduler::{BUDGET_SLOT, NO_SLOT, NONE, State, ThreadId, call};
use crate::space::USER_BASE;
use crate::timer::NEVER;

const B: u64 = BUDGET_SLOT as u64;
const CODE: u64 = USER_BASE as u64;
const STACK_TOP: u64 = USER_BASE as u64 + (1 << 30);
const REGION: u64 = CODE + (1 << 24);
const OWN_PAGES: u64 = CODE + 0x40_0000;
/// The pager's slots: its endpoint and its reply object.
const EP: u64 = 0;
const REPLY: u64 = 1;
/// Where a domain has its capability to receive on endpoint 0.
const RECEIVES_AT: u64 = 10;
const DEADLINE: u64 = 100;

const DOMAINS: usize = 5;
const ENDPOINTS: usize = 4;
/// As a handler or a region's pager: the endpoint that only the pager, a
/// domain of its own, receives on.
const PAGER: usize = ENDPOINTS;

/// What a thread's fault waits for.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    /// Its own handler or its domain's.
    Ordinary,
    /// The pager, as it is in the domain's region.
    Paged,
}

#[derive(Clone, Debug)]
struct Domain {
    /// The domain's handler.
    handler: Option<usize>,
    /// Faults in its region that fail are recovered.
    recovers: bool,
    /// The deadline of the faults in its region.
    deadline: u64,
    /// The pager of its region.
    pager: usize,
    /// Which endpoints it receives on.
    receives: [bool; ENDPOINTS],
}

#[derive(Clone, Debug)]
struct Thread {
    domain: usize,
    handler: Option<usize>,
    fault: Option<Fault>,
}

/// The change after which the kernel is compared with the model.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Change {
    /// The pager exits.
    Exit,
    /// The pager deletes its endpoint, and lives.
    Close,
    /// The deadlines that there are pass, all at once.
    Deadlines,
    /// `DOMAIN_END` of this domain.
    End(usize),
    /// A thread of this domain deletes what it receives on this endpoint with.
    Delete(usize, usize),
}

/// The drawing. Threads are made in the order they are listed, and one made
/// earlier has a higher number.
#[derive(Clone, Debug)]
struct World {
    domains: Vec<Domain>,
    threads: Vec<Thread>,
    /// The order in which the threads that fault do.
    order: Vec<usize>,
    /// The pager has received the first fault that waits for it.
    received: bool,
    /// Pages the pager has mapped, which make its end take more steps.
    mappings: u64,
    change: Change,
}

/// What became of a thread.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Fate {
    Gone,
    Waits,
    Runs,
}

// The model.

#[derive(Clone, Copy, PartialEq, Debug)]
enum Now {
    Gone,
    Runs,
    Ordinary,
    Paged,
    /// An ordinary fault that the pager has received.
    Held,
}

#[derive(Clone)]
struct Model<'a> {
    world: &'a World,
    there: Vec<bool>,
    receives: Vec<[bool; ENDPOINTS]>,
    now: Vec<Now>,
    /// The pager is there, and its endpoint is open.
    pager: bool,
    open: bool,
}

impl<'a> Model<'a> {
    fn of(&self, d: usize) -> impl Iterator<Item = usize> + '_ {
        (0..self.now.len()).filter(move |&t| self.world.threads[t].domain == d)
    }

    fn end(&mut self, d: usize) {
        self.there[d] = false;
        for t in 0..self.now.len() {
            if self.world.threads[t].domain == d {
                self.now[t] = Now::Gone;
            }
        }
    }

    /// Fault `t`, which waits for a pager, fails.
    fn fail(&mut self, t: usize) {
        let recovers = self.world.domains[self.world.threads[t].domain].recovers;
        self.now[t] = if recovers { Now::Runs } else { Now::Ordinary };
    }

    fn paged(&self) -> Vec<(usize, &'a Domain)> {
        (0..self.now.len())
            .filter(|&t| self.now[t] == Now::Paged)
            .map(|t| (t, &self.world.domains[self.world.threads[t].domain]))
            .collect()
    }

    /// Whether anyone at all receives on endpoint `e`.
    fn is_open(&self, e: usize) -> bool {
        if e == PAGER {
            return self.open;
        }
        (0..self.there.len()).any(|d| self.there[d] && self.receives[d][e])
    }

    /// What may be left once the change is done.
    fn change(mut self) -> Vec<Vec<Fate>> {
        match self.world.change {
            Change::Exit => {
                self.pager = false;
                self.open = false;
                // The pager holds what every region is attached with, so none
                // has a pager once it is gone.
                for (t, _) in self.paged() {
                    self.fail(t);
                }
                for t in 0..self.now.len() {
                    if self.now[t] == Now::Held {
                        self.now[t] = Now::Gone;
                        let d = self.world.threads[t].domain;
                        if self.of(d).all(|t| self.now[t] == Now::Gone) {
                            self.end(d);
                        }
                    }
                }
            }
            Change::Close => self.open = false,
            Change::Deadlines => {
                let due = self.paged().into_iter().filter(|(_, domain)| domain.deadline != NEVER);
                let due = due.map(|(t, _)| t).collect();
                let left = self.expire(due);
                return left.iter().map(|now| fates(now)).collect();
            }
            Change::End(d) => self.end(d),
            Change::Delete(d, e) => self.receives[d][e] = false,
        }
        self.settle().iter().map(|now| fates(now)).collect()
    }

    /// The deadlines of the faults `due` have passed. The timers go off one at
    /// a time, in no promised order, and all is settled after each.
    fn expire(self, due: Vec<usize>) -> Vec<Vec<Now>> {
        let due: Vec<usize> = due.into_iter().filter(|&t| self.now[t] == Now::Paged).collect();
        if due.is_empty() {
            return self.settle();
        }
        let mut left = Vec::new();
        for &first in &due {
            let mut next = self.clone();
            next.fail(first);
            for now in next.settle() {
                let mut then = self.clone();
                // Who the settling ended is in `now`.
                then.end_as(&now);
                for now in then.expire(due.iter().copied().filter(|&t| t != first).collect()) {
                    if !left.contains(&now) {
                        left.push(now);
                    }
                }
            }
        }
        left
    }

    /// Takes on the state `now`, which `settle` left.
    fn end_as(&mut self, now: &[Now]) {
        for d in 0..self.there.len() {
            let mut threads = self.of(d).peekable();
            if threads.peek().is_some() && threads.all(|t| now[t] == Now::Gone) {
                drop(threads);
                self.there[d] = false;
            }
        }
        self.now = now.to_vec();
    }

    /// Fails and ends until all that waits can be answered: the states that
    /// may be left.
    fn settle(mut self) -> Vec<Vec<Now>> {
        loop {
            let closed: Vec<usize> = self
                .paged()
                .iter()
                .filter(|(_, domain)| !self.is_open(domain.pager))
                .map(|&(t, _)| t)
                .collect();
            if !closed.is_empty() {
                closed.into_iter().for_each(|t| self.fail(t));
                continue;
            }
            let good = self.good();
            let stuck: Vec<usize> =
                self.paged().iter().filter(|&&(t, _)| !good[t]).map(|&(t, _)| t).collect();
            if !stuck.is_empty() {
                let mut left = Vec::new();
                for t in stuck {
                    let mut next = self.clone();
                    next.fail(t);
                    for now in next.settle() {
                        if !left.contains(&now) {
                            left.push(now);
                        }
                    }
                }
                return left;
            }
            let lost = (0..self.now.len()).find(|&t| self.now[t] != Now::Gone && !good[t]);
            let Some(t) = lost else { return vec![self.now] };
            self.end(self.world.threads[t].domain);
        }
    }

    /// The threads that run, or whose fault can be answered.
    fn good(&self) -> Vec<bool> {
        let mut good = vec![false; self.now.len()];
        loop {
            let before = good.clone();
            for t in 0..good.len() {
                let thread = &self.world.threads[t];
                let domain = &self.world.domains[thread.domain];
                good[t] = match self.now[t] {
                    Now::Gone => false,
                    Now::Runs => true,
                    Now::Paged => self.answers(domain.pager, &before),
                    Now::Held => self.pager,
                    Now::Ordinary => [thread.handler, domain.handler]
                        .into_iter()
                        .flatten()
                        .any(|e| self.answers(e, &before)),
                };
            }
            if good == before {
                return good;
            }
        }
    }

    fn answers(&self, e: usize, good: &[bool]) -> bool {
        if e == PAGER {
            return self.open;
        }
        (0..self.there.len()).any(|d| {
            let empty = !self.world.threads.iter().any(|thread| thread.domain == d);
            self.there[d] && self.receives[d][e] && (empty || self.of(d).any(|t| good[t]))
        })
    }
}

fn fates(now: &[Now]) -> Vec<Fate> {
    let fate = |now: &Now| match now {
        Now::Gone => Fate::Gone,
        Now::Runs => Fate::Runs,
        _ => Fate::Waits,
    };
    now.iter().map(fate).collect()
}

// The kernel.

struct Played {
    rig: Rig,
    ids: Vec<ThreadId>,
}

impl Played {
    /// What has become of the threads. A core that holds one that is ending
    /// finds that out here, and lets it go.
    fn fates(&self) -> Vec<Fate> {
        let fate = |&id: &ThreadId| {
            if !self.rig.scheduler.interrupted(id) {
                return Fate::Gone;
            }
            match self.rig.state(id.slot) {
                State::Sending(_) | State::Calling(_) => Fate::Waits,
                _ => Fate::Runs,
            }
        };
        self.ids.iter().map(fate).collect()
    }
}

/// Whose fault was taken, and what the kernel and the model then left.
type Taken = (usize, Vec<Fate>, Vec<Vec<Fate>>);

/// What the kernel and the model left: after each fault taken where they
/// differ, after the first hold of the change, and when all is done.
#[derive(PartialEq, Debug)]
struct Outcomes {
    taking: Vec<Taken>,
    /// Every region's pager is the one that only the pager's domain receives
    /// on, which the first hold of the change is done with.
    at_once: bool,
    first: Vec<Fate>,
    end: Vec<Fate>,
    /// What the model allows.
    model: Vec<Vec<Fate>>,
}

impl Outcomes {
    fn agree(&self) -> bool {
        self.taking.is_empty()
            && (!self.at_once || self.first == self.end)
            && self.model.contains(&self.end)
    }
}

impl World {
    /// Makes the world, lets the threads fault, and does the change. `None` if
    /// the change cannot be made, as who was to make it is gone or waits.
    fn play(&self) -> Option<Outcomes> {
        let mut rig = Rig::new(4096);
        let endpoint = rig.endpoint();
        let budget = rig.budget(900);
        let p = rig.spawn(&[(endpoint, rights::SEND | rights::RECEIVE | rights::GRANT)], budget);
        assert_eq!(rig.ok(p, call::CREATE, [B, 2, 0, 0])[1], REPLY);
        let domains: Vec<u64> =
            self.domains.iter().map(|_| rig.ok(p, call::DOMAIN_CREATE, [B, 0, 0, 0])[1]).collect();

        // The endpoints. The pager keeps only what it sets handlers with.
        let mut handlers = Vec::new();
        for e in 0..ENDPOINTS {
            let made = rig.ok(p, call::CREATE, [B, 0, 0, 0])[1];
            handlers.push(rig.ok(p, call::DERIVE, [made, rights::SEND, 0, 0])[1]);
            for (d, domain) in self.domains.iter().enumerate() {
                if domain.receives[e] {
                    let args = [domains[d], made, RECEIVES_AT + e as u64, rights::RECEIVE, 0, 0, 0, 0];
                    assert_eq!(rig.call8(p, call::DOMAIN_GIVE, args), Outcome::Reply(OK));
                }
            }
            rig.ok(p, call::DELETE, [made, 0, 0, 0]);
        }
        handlers.push(EP);

        let source = rig.ok(p, call::ALLOCATE, [B, 2, 0, 0])[1];
        for (d, domain) in self.domains.iter().enumerate() {
            if let Some(e) = domain.handler {
                rig.ok(p, call::FAULT_HANDLER, [domains[d], handlers[e], 1, 0]);
            }
            if self.threads.iter().any(|t| t.domain == d && t.fault == Some(Fault::Paged)) {
                let args = [domains[d], REGION, 2, abi::access::READ_WRITE, domain.deadline, 0, 0, 0];
                let Outcome::Reply([_, region, _]) = rig.call8(p, call::REGION_CREATE, args) else {
                    panic!("no region")
                };
                let args = [region, source, NO_SLOT, handlers[domain.pager], 1, 0, 0, 0];
                assert_eq!(rig.call8(p, call::REGION_ATTACH, args), Outcome::Reply(OK));
            }
        }

        let mut ids = Vec::new();
        for thread in &self.threads {
            let made = rig.ok(p, call::THREAD_CREATE, [B, domains[thread.domain], 0, 0])[1];
            rig.ok(p, call::THREAD_START, [made, CODE, STACK_TOP, 0]);
            let object = rig.object_in(p, made).expect("just made");
            let t = match rig.scheduler.global().objects.get(object) {
                Some(&Object::Thread { slot, .. }) => slot,
                _ => panic!("not a thread"),
            };
            let id = rig.scheduler.id(t);
            let run = rig.world.take_run(id).expect("queued by the start");
            assert!(rig.scheduler.admit(run.id(), 0).is_some());
            if let Some(e) = thread.handler {
                rig.ok(p, call::FAULT_HANDLER, [made, handlers[e], 1, 0]);
            }
            rig.ok(p, call::DELETE, [made, 0, 0, 0]);
            if self.domains[thread.domain].recovers {
                rig.ok(t, call::RECOVER, [CODE, CODE + 32, CODE + 128, 0]);
            }
            ids.push(id);
        }
        if self.mappings != 0 {
            let memory = rig.ok(p, call::ALLOCATE, [B, 1, 0, 0])[1];
            for k in 0..self.mappings {
                rig.ok(p, call::MAP, [memory, OWN_PAGES + k * 0x1000, 0, 0]);
            }
        }

        let mut played = Played { rig, ids };
        let (taking, mut states) = self.take_faults(&mut played);
        let held = self.received.then(|| self.receive(&mut played, p, endpoint)).flatten();

        // A fault that the pager has received hangs on its reply object.
        for now in &mut states {
            if let Some(t) = held.filter(|&t| now[t] == Now::Ordinary) {
                now[t] = Now::Held;
            }
        }
        // Who is there now; the states differ only in what a fault waits for.
        let model = self.model(states[0].clone());

        // One hold, where a call takes several.
        played.rig.paused = true;
        let caller = match self.change {
            Change::Exit => {
                assert_eq!(played.rig.call(p, call::EXIT, [0; 4]), Outcome::Ended);
                p
            }
            Change::Close => {
                played.rig.call(p, call::DELETE, [EP, 0, 0, 0]);
                p
            }
            Change::Deadlines => {
                played.rig.advance(DEADLINE);
                p
            }
            Change::End(d) => {
                if !model.there[d] {
                    return None;
                }
                played.rig.call(p, call::DOMAIN_END, [domains[d], 0, 0, 0]);
                p
            }
            Change::Delete(d, e) => {
                let t = model.of(d).find(|&t| model.now[t] == Now::Runs)?;
                let t = played.ids[t].slot;
                played.rig.call(t, call::DELETE, [RECEIVES_AT + e as u64, 0, 0, 0]);
                t
            }
        };
        let first = played.fates();
        if played.rig.working[caller].is_some() {
            played.rig.finish_work(caller);
        }
        while let Some(t) = played.rig.undertaker() {
            played.rig.finish_work(t);
        }
        played.rig.check();
        let mut allowed = Vec::new();
        for now in states {
            for left in self.model(now).change() {
                if !allowed.contains(&left) {
                    allowed.push(left);
                }
            }
        }
        let at_once = self.domains.iter().all(|domain| domain.pager == PAGER);
        Some(Outcomes { taking, at_once, first, end: played.fates(), model: allowed })
    }

    /// The model of this world with its threads in the state `now`.
    fn model(&self, now: Vec<Now>) -> Model<'_> {
        let there = |d: usize| {
            let mut threads = (0..now.len()).filter(|&t| self.threads[t].domain == d).peekable();
            threads.peek().is_none() || threads.any(|t| now[t] != Now::Gone)
        };
        Model {
            world: self,
            there: (0..self.domains.len()).map(there).collect(),
            receives: self.domains.iter().map(|domain| domain.receives).collect(),
            now,
            pager: true,
            open: true,
        }
    }

    /// Lets the threads fault, one at a time: those after which the kernel and
    /// the model differ, and the states the model holds possible at the end.
    /// There are several when the same threads wait in each, but not all for
    /// the same.
    fn take_faults(&self, played: &mut Played) -> (Vec<Taken>, Vec<Vec<Now>>) {
        let mut differ = Vec::new();
        let mut states = vec![vec![Now::Runs; self.threads.len()]];
        for &t in &self.order {
            let id = played.ids[t];
            if !played.rig.scheduler.interrupted(id) {
                continue;
            }
            // Only the instruction of a fault in the region can be recovered.
            let (instruction, address, waits) = match self.threads[t].fault {
                None => continue,
                Some(Fault::Ordinary) => (CODE + 64, 0x1234, Now::Ordinary),
                Some(Fault::Paged) => (CODE + 8, REGION + 11, Now::Paged),
            };
            let context = FakeContext {
                entry: instruction as usize,
                stack: STACK_TOP as usize - 24,
                argument: address as usize,
                result: None,
            };
            let mut next = Vec::new();
            for mut now in states {
                now[t] = waits;
                for left in self.model(now).settle() {
                    if !next.contains(&left) {
                        next.push(left);
                    }
                }
            }
            played.rig.fault_as(id.slot, "write", context);
            let after = played.fates();
            let allowed: Vec<Vec<Fate>> = next.iter().map(|now| fates(now)).collect();
            next.retain(|now| fates(now) == after);
            if next.is_empty() {
                differ.push((t, after.clone(), allowed));
                // Go on from what the kernel left.
                let guess = |t: usize| match (after[t], self.threads[t].fault) {
                    (Fate::Gone, _) => Now::Gone,
                    (Fate::Runs, _) => Now::Runs,
                    (Fate::Waits, Some(Fault::Paged)) => Now::Paged,
                    (Fate::Waits, _) => Now::Ordinary,
                };
                next.push((0..after.len()).map(guess).collect());
            }
            states = next;
        }
        (differ, states)
    }

    /// The pager receives a fault, if one waits for it: whose.
    fn receive(&self, played: &mut Played, p: usize, endpoint: ObjectId) -> Option<usize> {
        let fates = played.fates();
        let slot = |t: usize| played.ids[t].slot;
        let there = |t: &usize| fates[*t] != Fate::Gone;
        (0..fates.len())
            .filter(there)
            .find(|&t| played.rig.state(slot(t)) == State::Sending(endpoint))?;
        let got = played.rig.call(p, call::RECEIVE, [EP | REPLY << 16, 0, NONE, NEVER]);
        assert!(matches!(got, Outcome::Reply(_)));
        (0..fates.len())
            .filter(there)
            .find(|&t| matches!(played.rig.state(played.ids[t].slot), State::Calling(_)))
    }
}

// The worlds.

/// Xorshift: the same worlds on every machine.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn shuffle(&mut self, items: &mut [usize]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }

    fn handler(&mut self, endpoints: usize) -> Option<usize> {
        match self.below(8) {
            0 => None,
            1..=3 => Some(PAGER),
            _ => Some(self.below(endpoints)),
        }
    }
}

fn draw(seed: u64) -> World {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let count = 2 + random.below(DOMAINS - 1);
    let endpoints = 1 + random.below(ENDPOINTS);
    let mut domains: Vec<Domain> = (0..count)
        .map(|_| Domain {
            handler: random.handler(endpoints),
            recovers: random.one_in(3),
            deadline: if random.one_in(4) { NEVER } else { DEADLINE },
            receives: [false; ENDPOINTS],
            pager: PAGER,
        })
        .collect();
    // Every endpoint below `endpoints` is given to some domain, so is open.
    for domain in &mut domains {
        if !random.one_in(2) {
            domain.pager = random.below(endpoints);
        }
    }
    for e in 0..endpoints {
        for _ in 0..1 + random.below(2) {
            domains[random.below(count)].receives[e] = true;
        }
    }
    let mut places = Vec::new();
    for d in 0..count {
        let threads = [0, 1, 1, 1, 1, 1, 2, 2][random.below(8)];
        places.extend((0..threads).map(|_| d));
    }
    random.shuffle(&mut places);
    let threads: Vec<Thread> = places
        .into_iter()
        .map(|domain| Thread {
            domain,
            handler: random.handler(endpoints),
            fault: match random.below(5) {
                0 => None,
                1 | 2 => Some(Fault::Paged),
                _ => Some(Fault::Ordinary),
            },
        })
        .collect();
    let mut order: Vec<usize> = (0..threads.len()).collect();
    random.shuffle(&mut order);
    let held: Vec<(usize, usize)> = (0..count)
        .flat_map(|d| (0..ENDPOINTS).map(move |e| (d, e)))
        .filter(|&(d, e)| domains[d].receives[e])
        .collect();
    let change = match random.below(8) {
        0..=2 => Change::Exit,
        3 => Change::Close,
        4 | 5 => Change::Deadlines,
        6 => Change::End(random.below(count)),
        _ => {
            let (d, e) = held[random.below(held.len())];
            Change::Delete(d, e)
        }
    };
    World {
        domains,
        threads,
        order,
        received: random.one_in(2),
        mappings: if random.one_in(4) { 20 } else { 0 },
        change,
    }
}

/// Plays the worlds of `seeds`, and says all that went wrong at once.
fn compare(seeds: std::ops::RangeInclusive<u64>) {
    let mut wrong = 0;
    let mut played = 0;
    for seed in seeds {
        let world = draw(seed);
        let Some(outcomes) = world.play() else { continue };
        played += 1;
        if !outcomes.agree() {
            wrong += 1;
            if wrong <= 3 {
                println!("world {seed}: {world:#?}\n{outcomes:?}");
            }
        }
    }
    assert!(played > 0);
    assert_eq!(wrong, 0, "of {played} worlds");
}

/// A domain that does not recover, and has no deadline.
fn domain(handler: Option<usize>, receives_on: &[usize]) -> Domain {
    let receives = std::array::from_fn(|e| receives_on.contains(&e));
    Domain { handler, recovers: false, deadline: NEVER, pager: PAGER, receives }
}

/// The pager of this world exits, with its threads made in either order: the
/// model says `expected`, and the kernel leaves it.
fn in_either_order(domains: &[Domain], threads: &[Thread], expected: &[Fate]) {
    for turned in [false, true] {
        let mut world = World {
            domains: domains.to_vec(),
            threads: threads.to_vec(),
            order: (0..threads.len()).collect(),
            received: false,
            mappings: 0,
            change: Change::Exit,
        };
        let mut expected = expected.to_vec();
        if turned {
            world.threads.reverse();
            world.order.reverse();
            expected.reverse();
        }
        let outcomes = world.play().expect("the pager exits");
        assert_eq!(outcomes.model, [expected], "{turned}");
        assert!(outcomes.agree(), "{turned}: {outcomes:?}");
    }
}

/// `s` waits at an endpoint that only `x` answers, and `x` ends with the
/// pager. Its domain's handler is good, so it can still answer `k`, whose
/// fault the pager leaves at the same time: `k` is not to be given up because
/// `s` is not moved yet.
#[test]
fn a_fault_that_has_another_handler_counts_before_it_is_moved() {
    let thread = |domain, handler, fault| Thread { domain, handler, fault };
    let ordinary = Some(Fault::Ordinary);
    in_either_order(
        &[
            domain(Some(1), &[0]),    // s
            domain(None, &[0]),       // x
            domain(Some(0), &[]),     // k
            domain(None, &[1]),       // answers `s`
        ],
        &[
            thread(0, Some(0), ordinary),
            thread(1, Some(PAGER), ordinary),
            thread(2, Some(PAGER), ordinary),
            thread(3, None, None),
        ],
        &[Fate::Waits, Fate::Gone, Fate::Waits, Fate::Runs],
    );
}

/// Two threads lose their pager together, neither recovers, and only the
/// domain of the one can answer the other: neither counts as stuck for the
/// other's sake because its own fault has not been delivered again yet.
#[test]
fn region_faults_that_fail_together_are_both_delivered_again() {
    let thread = |domain, handler, fault| Thread { domain, handler, fault };
    in_either_order(
        &[
            domain(Some(1), &[0]),
            domain(Some(0), &[]),
            domain(None, &[1]),
        ],
        &[
            thread(0, None, Some(Fault::Paged)),
            thread(1, None, Some(Fault::Paged)),
            thread(2, None, None),
        ],
        &[Fate::Waits, Fate::Waits, Fate::Runs],
    );
}

/// `r`'s region fault waits for a pager that only `a`'s domain can be, and
/// then `a` takes a fault that only `r`'s domain handles. The region fault is
/// what fails, and `r`, which then recovers, is there to answer `a`: `a` is
/// not ended for want of a handler before that has been seen.
#[test]
fn a_region_fault_that_nothing_can_answer_fails_before_a_domain_is_ended() {
    let a = Thread { domain: 0, handler: Some(0), fault: Some(Fault::Ordinary) };
    let r = Thread { domain: 1, handler: None, fault: Some(Fault::Paged) };
    let pages = domain(None, &[1]);
    let handles = Domain { pager: 1, recovers: true, ..domain(None, &[0]) };
    // Recovered, or sent on to a handler of its domain's.
    in_either_order(&[pages.clone(), handles.clone()], &[r.clone(), a.clone()], &[Fate::Runs, Fate::Waits]);
    let sent_on = Domain { recovers: false, handler: Some(2), ..handles };
    in_either_order(
        &[pages, sent_on, domain(None, &[2])],
        &[r, a, Thread { domain: 2, handler: None, fault: None }],
        &[Fate::Waits, Fate::Waits, Fate::Runs],
    );
}

#[test]
fn the_kernel_leaves_who_the_model_leaves() {
    compare(1..=if cfg!(miri) { 2 } else { 1_000 });
}

/// As above, for longer: `cargo test -p nacre-core --release -- --ignored
/// the_kernel_leaves`.
#[test]
#[ignore = "takes minutes"]
fn the_kernel_leaves_who_the_model_leaves_in_many_worlds() {
    compare(1..=100_000);
}
