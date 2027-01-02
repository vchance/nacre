//! The search for answerable faults against the first one there was, which
//! swept the tables for each thread in each pass, and so rests on nothing that
//! is kept (`scheduler::answerers`). A child of `scheduler::faults`, so
//! both are at hand. Every search of every test is compared (`check_search`);
//! the tests here put it over states no run of calls would easily reach.

use std::cell::Cell;

use proptest::prelude::*;

use super::*;
use crate::cap::Capability;
use crate::tests::harness::Rig;

std::thread_local! {
    /// How many searches this thread has made.
    static SEARCHES: Cell<usize> = const { Cell::new(0) };
}

impl Search {
    /// The faulted threads whose faults can still be answered, a bit each.
    fn hopeful(&self) -> u64 {
        let good = self.good();
        bits(self.faulted)
            .filter(|&t| self.answerers[t] & good != 0)
            .fold(0, |all, t| all | 1 << t)
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// Panics unless `search`, which was just read, decides as the old search
    /// does, for every question `deliver` and `settle` can put to it: with the
    /// domains that are able, and with those that are good.
    pub(super) fn check_search(&self, search: &Search, asked: Option<Slot>) {
        let _aside = crate::tally::Aside::new();
        SEARCHES.set(SEARCHES.get() + 1);
        let hopeful = self.old_hopeful();
        assert_eq!(search.hopeful(), hopeful, "the hopeful threads");
        for (domains, good) in [(search.able, 0), (search.good(), hopeful)] {
            if let Some(slot) = asked {
                let old = self.old_answerable(slot, Kind::Endpoint, good);
                let new = self.g.answerers.receivers(slot) & domains != 0;
                assert_eq!(new, old, "endpoint {slot}");
            }
            for t in bits(self.s.faulted.load(Relaxed)) {
                let Some(wait) = self.s.threads.wait(t) else {
                    continue;
                };
                let kind = match wait.on {
                    Queued::Senders => Kind::Endpoint,
                    Queued::Reply => Kind::Reply,
                    _ => continue,
                };
                let old = self.old_answerable(wait.slot, kind, good);
                assert_eq!(search.answerers[t] & domains != 0, old, "thread {t}");
            }
        }
    }

    /// Panics unless `lost`, what `lost_fault` chose, is the thread the old
    /// `settle` would have cancelled: which one goes first is part of the
    /// decision.
    pub(super) fn check_lost(&self, lost: Option<usize>) {
        let _aside = crate::tally::Aside::new();
        assert_eq!(lost, self.old_lost(), "the thread to cancel");
    }

    fn old_lost(&self) -> Option<usize> {
        let s = self.s;
        let queued = |t: usize| {
            if s.thread(t).dying {
                return None;
            }
            s.threads.wait(t).filter(|wait| wait.on == Queued::Senders)
        };
        let doubtful = bits(s.faulted.load(Relaxed)).any(|t| {
            queued(t).is_some_and(|wait| !self.old_answerable(wait.slot, Kind::Endpoint, 0))
        });
        if !doubtful {
            return None;
        }
        let good = self.old_hopeful();
        let mut lost: std::vec::Vec<usize> = bits(s.faulted.load(Relaxed) & !good)
            .filter(|&t| queued(t).is_some())
            .collect();
        // Those with no pager first, else by number.
        lost.sort_by_key(|&t| s.thread(t).pager.is_some());
        lost.first().copied()
    }

    fn old_hopeful(&self) -> u64 {
        let s = self.s;
        let mut good = 0;
        loop {
            let before = good;
            for t in bits(s.faulted.load(Relaxed) & !good) {
                let Some(wait) = s.threads.wait(t) else {
                    if self.g.pending[t] == Some(Pending::Redeliver)
                        && self.old_redeliverable(t, good)
                    {
                        good |= 1 << t;
                    }
                    continue;
                };
                let kind = match wait.on {
                    Queued::Senders => Kind::Endpoint,
                    Queued::Reply => Kind::Reply,
                    _ => continue,
                };
                if self.old_answerable(wait.slot, kind, good) {
                    good |= 1 << t;
                }
            }
            if good == before {
                return good;
            }
        }
    }

    /// Whether one of the handlers of thread `t`, which is to be delivered
    /// again, could be answered.
    fn old_redeliverable(&self, t: usize, good: u64) -> bool {
        let (d, own, pager) = {
            let thread = self.s.thread(t);
            (thread.domain, thread.handler, thread.pager)
        };
        let default = self.g.domains[d].as_ref().and_then(|d| d.handler);
        pager.is_none()
            && [own, default].into_iter().flatten().any(|handler| {
                !self.g.closed[usize::from(handler.slot)].load(Relaxed)
                    && self.old_answerable(handler.slot, Kind::Endpoint, good)
            })
    }

    fn old_answerable(&self, slot: Slot, kind: Kind, good: u64) -> bool {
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
                if self.s.faulted.load(Relaxed) & !good & 1 << t == 0 {
                    return true;
                }
            }
            threads == 0
        })
    }
}

/// Few, so that capabilities and waits meet on the same objects.
const OBJECTS: u16 = if MAX_DOMAINS < 4 { 4 } else { MAX_DOMAINS as u16 };

#[derive(Clone, Copy, Debug)]
enum Wait {
    No,
    /// Queued as a sender on an endpoint.
    Send(u16),
    /// Bound to a reply object.
    Reply(u16),
    /// Waiting for nothing: to be delivered again, with this handler of its
    /// own; `paged` while its pager has yet to fail it.
    Again {
        own: Option<u16>,
        paged: bool,
    },
    /// Queued as a receiver, which a search is to pass over.
    Receive(u16),
}

#[derive(Clone, Copy, Debug)]
struct ThreadState {
    alive: bool,
    dying: bool,
    faulted: bool,
    domain: usize,
    wait: Wait,
}

#[derive(Clone, Copy, Debug)]
struct Held {
    domain: usize,
    slot: usize,
    kind: Kind,
    object: u16,
    receive: bool,
    deleting: bool,
}

fn fabricate(threads: &[ThreadState], held: &[Held]) -> Rig {
    fabricate_with(Rig::new(64), threads, held)
}

/// As `fabricate`, with domains that have the default handlers `defaults`, and
/// with those of the endpoints in `closed`, a bit each, closed.
fn fabricate_domains(
    threads: &[ThreadState],
    held: &[Held],
    defaults: &[Option<u16>],
    closed: u64,
) -> Rig {
    let mut rig = Rig::new(4096);
    let budget = rig.budget(2000);
    for _ in 0..MAX_DOMAINS {
        rig.spawn(&[], budget);
    }
    {
        let mut lock = rig.scheduler.lock_slow(None);
        let locked = lock.view();
        for (domain, default) in locked.g.domains.iter_mut().zip(defaults) {
            domain.as_mut().expect("spawned").handler = default.map(handler);
        }
        for (slot, flag) in locked.g.closed.iter().enumerate().take(64) {
            flag.store(closed & 1 << slot != 0, Relaxed);
        }
    }
    fabricate_with(rig, threads, held)
}

fn handler(slot: u16) -> Capability {
    Capability {
        object: cap::DEAD,
        rights: rights::SEND,
        id: u64::MAX,
        badge: 0,
        kind: Kind::Endpoint,
        slot,
    }
}

fn fabricate_with(mut rig: Rig, threads: &[ThreadState], held: &[Held]) -> Rig {
    // Any object: that there is one is what says a pager has yet to fail it.
    let region = rig.endpoint();
    let s = &*rig.scheduler;
    let mut lock = s.lock_slow(None);
    let locked = lock.view();
    for (i, h) in held.iter().enumerate() {
        // Two domains never have the same reply object.
        if h.kind == Kind::Reply && !h.deleting && locked.g.answerers.holder(h.object) != 0 {
            continue;
        }
        let table = &mut locked.tables[h.domain];
        let capability = Capability {
            object: cap::DEAD,
            rights: if h.receive { rights::RECEIVE } else { rights::SEND },
            id: i as u64 + 1,
            badge: 0,
            kind: h.kind,
            slot: h.object,
        };
        if table.insert_at(h.slot, capability).is_err() {
            continue;
        }
        if h.deleting {
            table.set_deleting(h.slot);
        } else {
            locked.g.answerers.gains(h.domain, &capability);
        }
    }
    locked.check_answerers();
    for (t, state) in threads.iter().enumerate() {
        {
            let mut thread = s.thread(t);
            thread.alive = state.alive;
            thread.dying = state.dying;
            thread.domain = state.domain;
        }
        if state.faulted {
            s.faulted.fetch_or(1 << t, Relaxed);
        }
        match state.wait {
            Wait::No => {}
            Wait::Send(slot) => {
                let mut endpoint = s.endpoint(slot);
                endpoint.set_slot(slot);
                endpoint.queue_sender(&s.threads, t, Parcel::EMPTY);
            }
            Wait::Receive(slot) => {
                let mut endpoint = s.endpoint(slot);
                endpoint.set_slot(slot);
                endpoint.queue_receiver(&s.threads, t);
            }
            Wait::Reply(slot) => {
                s.threads.begin_hold(t, slot);
            }
            Wait::Again { own, paged } => {
                let mut thread = s.thread(t);
                thread.handler = own.map(handler);
                thread.pager = paged.then_some(region);
                locked.g.pending[t] = Some(Pending::Redeliver);
            }
        }
    }
    drop(lock);
    rig
}

/// Compares the two searches over `rig`, asking about the endpoints `asked`.
fn compare(rig: &Rig, asked: &[u16]) {
    let mut lock = rig.scheduler.lock_slow(None);
    let locked = lock.view();
    locked.check_lost(locked.lost_fault());
    for &slot in asked {
        locked.check_search(&locked.search(), Some(slot));
        let hopeful = locked.old_hopeful();
        assert_eq!(
            locked.could_be_received(slot),
            locked.old_answerable(slot, Kind::Endpoint, hopeful)
        );
    }
}

fn thread_state() -> impl Strategy<Value = ThreadState> {
    let wait = prop_oneof![
        1 => Just(Wait::No),
        4 => (0..OBJECTS).prop_map(Wait::Send),
        2 => (0..OBJECTS).prop_map(Wait::Reply),
        1 => (0..OBJECTS).prop_map(Wait::Receive),
        2 => (prop::option::of(0..OBJECTS), prop::bool::weighted(0.2))
            .prop_map(|(own, paged)| Wait::Again { own, paged }),
    ];
    (
        prop::bool::weighted(0.9),
        prop::bool::weighted(0.1),
        prop::bool::weighted(0.85),
        0..MAX_DOMAINS,
        wait,
    )
        .prop_map(|(alive, dying, faulted, domain, wait)| ThreadState {
            alive,
            dying,
            faulted,
            domain,
            wait,
        })
}

fn held() -> impl Strategy<Value = Held> {
    let kind = prop_oneof![
        6 => Just(Kind::Endpoint),
        3 => Just(Kind::Reply),
        1 => Just(Kind::Notification),
    ];
    (
        0..MAX_DOMAINS,
        0..cap::SLOTS,
        kind,
        0..OBJECTS,
        prop::bool::weighted(0.8),
        prop::bool::weighted(0.1),
    )
        .prop_map(|(domain, slot, kind, object, receive, deleting)| Held {
            domain,
            slot,
            kind,
            object,
            receive,
            deleting,
        })
}

/// A handler chain through every domain that has a thread: the thread of
/// domain `i` waits on object `i`, which domain `i + 1` can answer. The last
/// one is held by `end`.
fn chain(end: usize, replies: u64) -> (Vec<ThreadState>, Vec<Held>) {
    let links = MAX_DOMAINS.min(MAX_THREADS);
    let replied = |i: usize| replies & 1 << i != 0;
    let threads = (0..links)
        .map(|i| ThreadState {
            alive: true,
            dying: false,
            faulted: true,
            domain: i,
            wait: if replied(i) { Wait::Reply(i as u16) } else { Wait::Send(i as u16) },
        })
        .collect();
    let held = (0..links)
        .map(|i| Held {
            domain: if i + 1 < links { i + 1 } else { end },
            // The last one's holder may hold the one before it in slot 0.
            slot: if i + 1 < links { 0 } else { 1 },
            kind: if replied(i) { Kind::Reply } else { Kind::Endpoint },
            object: i as u16,
            receive: true,
            deleting: false,
        })
        .collect();
    (threads, held)
}

fn hopeful_of(rig: &Rig) -> u64 {
    let mut lock = rig.scheduler.lock_slow(None);
    lock.view().search().hopeful()
}

#[test]
fn a_chain_through_every_domain() {
    let links = MAX_DOMAINS.min(MAX_THREADS);
    let all = u64::MAX >> (64 - links);
    for replies in [0, u64::MAX, 0x5555_5555_5555_5555] {
        // Its end holds itself up: nobody can answer anything.
        let (mut threads, held) = chain(0, replies);
        let rig = fabricate(&threads, &held);
        compare(&rig, &[0, 1]);
        assert_eq!(hopeful_of(&rig), 0);
        // One machine a test thread.
        drop(rig);
        // One free thread in domain 0, and the whole chain can be answered,
        // from its end.
        threads.push(ThreadState {
            alive: true,
            dying: false,
            faulted: false,
            domain: 0,
            wait: Wait::No,
        });
        if threads.len() <= MAX_THREADS {
            let rig = fabricate(&threads, &held);
            compare(&rig, &[0, 1]);
            assert_eq!(hopeful_of(&rig), all);
        }
    }
}

/// One search, however long the chain, and no slot of a table read for it.
#[test]
fn a_long_chain_takes_one_search_and_reads_no_table() {
    // The whole chain can be answered, but only the fixpoint shows it: what
    // `settle` then does is nothing, after one search.
    let (threads, held) = chain(0, 0);
    let mut held = held;
    held.push(Held {
        domain: 0,
        slot: 2,
        kind: Kind::Endpoint,
        object: held[0].object,
        receive: true,
        deleting: false,
    });
    let mut threads = threads;
    threads.truncate(MAX_THREADS - 1);
    threads.push(ThreadState {
        alive: true,
        dying: false,
        faulted: false,
        domain: 0,
        wait: Wait::No,
    });
    let rig = fabricate(&threads, &held);
    let before = SEARCHES.get();
    let (did, _) = crate::tally::watch(|| rig.scheduler.lock_slow(None).view().settle());
    assert_eq!(SEARCHES.get() - before, 1);
    assert_eq!(did.places, 0);
}

#[test]
fn with_no_fault_queued_there_is_no_search() {
    let (mut threads, held) = chain(0, u64::MAX);
    threads[0].faulted = false;
    // Every fault of the chain is bound to a reply object: none is queued.
    let rig = fabricate(&threads, &held);
    let before = SEARCHES.get();
    rig.scheduler.lock_slow(None).view().settle();
    assert_eq!(SEARCHES.get() - before, 0);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 2 } else { 2048 }))]

    /// The square of bits turned round, against the same bit by bit.
    #[test]
    fn a_square_is_turned_as_bit_by_bit(rows in prop::collection::vec(any::<u64>(), MAX_DOMAINS)) {
        let rows: [Domains; MAX_DOMAINS] = core::array::from_fn(|a| rows[a] & ALL);
        let mut turned = rows;
        turn(&mut turned);
        for a in 0..MAX_DOMAINS {
            for b in 0..MAX_DOMAINS {
                prop_assert_eq!(turned[b] >> a & 1, rows[a] >> b & 1, "row {}, bit {}", a, b);
            }
            prop_assert_eq!(turned[a] & !ALL, 0);
        }
    }

    #[test]
    fn any_state_is_decided_as_before(
        threads in prop::collection::vec(thread_state(), 1..=MAX_THREADS),
        held in prop::collection::vec(held(), 0..3 * MAX_DOMAINS),
        asked in 0..OBJECTS,
    ) {
        compare(&fabricate(&threads, &held), &[asked]);
    }

    /// Faults yet to be delivered again, whose domains have default handlers
    /// too, some of the endpoints closed.
    #[test]
    fn faults_to_be_delivered_again_are_decided_as_before(
        threads in prop::collection::vec(thread_state(), 1..=MAX_THREADS),
        held in prop::collection::vec(held(), 0..3 * MAX_DOMAINS),
        defaults in prop::collection::vec(prop::option::of(0..OBJECTS), MAX_DOMAINS),
        closed in any::<u64>(),
        // Few closed: most bits of two words are not set in both.
        also in any::<u64>(),
        asked in 0..OBJECTS,
    ) {
        compare(&fabricate_domains(&threads, &held, &defaults, closed & also), &[asked]);
    }

    /// Chains with some of them broken: links deleted, marked or without
    /// `RECEIVE`, threads free, ending or gone, and further holders.
    #[test]
    fn broken_chains_are_decided_as_before(
        end in 0..MAX_DOMAINS,
        replies in any::<u64>(),
        changes in prop::collection::vec((0..MAX_DOMAINS.min(MAX_THREADS), 0..7u8), 0..6),
        more in prop::collection::vec(held(), 0..4),
        asked in 0..OBJECTS,
    ) {
        let (mut threads, mut held) = chain(end, replies);
        for (i, change) in changes {
            match change {
                0 => held[i].deleting = true,
                1 => held[i].receive = false,
                2 => threads[i].faulted = false,
                3 => threads[i].dying = true,
                4 => threads[i].alive = false,
                5 => held[i].domain = (held[i].domain + 2) % MAX_DOMAINS,
                _ => threads[i].wait = Wait::No,
            }
        }
        held.extend(more);
        compare(&fabricate(&threads, &held), &[asked]);
    }
}
