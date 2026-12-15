//! The wait queues on their own, then against a plain model: lists in vectors,
//! scanned from the front, which is obviously right and slow.

use proptest::prelude::*;

use crate::ipc::{Endpoint, Notification, Parcel, Threads, Transfer, Window};

/// A window of `len` slots from slot 0.
fn window(len: u8) -> Window {
    Window { len, base: 0 }
}

const N: usize = 6;

fn parcel(message: u64) -> Parcel {
    Parcel {
        badge: message ^ 0xb,
        ..Parcel::word(message)
    }
}

#[test]
fn senders_and_receivers_are_served_in_the_order_they_came() {
    let mut threads = Threads::<N>::new();
    let mut endpoint = Endpoint::new();
    assert!(endpoint.is_idle());
    for (t, message) in [(2, 20), (0, 0), (4, 40)] {
        endpoint.queue_sender(&mut threads, t, parcel(message));
    }
    assert_eq!(endpoint.receiver(&threads), None);
    assert!(!endpoint.is_idle());
    for expected in [(2, 20), (0, 0), (4, 40)] {
        let (t, taken) = endpoint.take_sender(&mut threads).unwrap();
        assert_eq!((t, taken.words[0]), expected);
    }
    assert_eq!(endpoint.take_sender(&mut threads), None);
    for t in [5, 1, 3] {
        endpoint.queue_receiver(&mut threads, t);
    }
    assert_eq!(endpoint.receiver(&threads), Some(5));
    // Looking does not take.
    assert_eq!(endpoint.receiver(&threads), Some(5));
    for expected in [5, 1, 3] {
        assert_eq!(endpoint.take_receiver(&mut threads), Some(expected));
    }
    assert!(endpoint.is_idle());
}

#[test]
fn a_sender_carries_what_it_was_sending() {
    let mut threads = Threads::<N>::new();
    let mut endpoint = Endpoint::new();
    let transfer = Some(Transfer {
        slot: 3,
        id: 9,
        rights: 5,
    });
    endpoint.queue_sender(
        &mut threads,
        1,
        Parcel {
            transfers: [None, transfer, None, None],
            badge: 6,
            call: true,
            accept: window(2),
            ..Parcel::word(77)
        },
    );
    assert_eq!(threads.parcel(1).words[0], 77);
    let (_, taken) = endpoint.take_sender(&mut threads).unwrap();
    assert_eq!(taken.transfers[1], transfer);
    assert_eq!(taken.badge, 6);
    assert!(taken.call);
    assert_eq!(taken.accept, window(2));
}

#[test]
fn a_thread_leaves_from_the_middle_and_the_rest_keep_their_order() {
    let mut threads = Threads::<N>::new();
    let mut endpoint = Endpoint::new();
    for t in 0..4 {
        endpoint.queue_receiver(&mut threads, t);
    }
    assert!(endpoint.remove(&mut threads, 1));
    // It is gone from the queue; it is not in a second one.
    assert!(!endpoint.remove(&mut threads, 1));
    assert!(endpoint.remove(&mut threads, 3));
    assert!(endpoint.remove(&mut threads, 0));
    assert_eq!(endpoint.take_receiver(&mut threads), Some(2));
    assert_eq!(endpoint.take_receiver(&mut threads), None);
    // Joining again after leaving works.
    endpoint.queue_receiver(&mut threads, 1);
    assert_eq!(endpoint.take_receiver(&mut threads), Some(1));
}

#[test]
fn an_endpoint_does_not_remove_a_thread_that_waits_elsewhere() {
    let mut threads = Threads::<N>::new();
    let mut one = Endpoint::new();
    let mut notification = Notification::new();
    notification.queue_waiter(&mut threads, 0, 0);
    assert!(!one.remove(&mut threads, 0));
    assert!(threads.is_queued(0));
    assert!(notification.remove(&mut threads, 0));
    assert!(!notification.remove(&mut threads, 0));
    assert!(!threads.is_queued(0));
}

#[test]
fn signals_collect_and_wake_the_longest_waiter_that_wants_them() {
    let mut threads = Threads::<N>::new();
    let mut n = Notification::new();
    n.signal(0b101);
    assert_eq!(n.pending(), 0b101);
    assert_eq!(n.take(0b100), 0b100);
    assert_eq!(n.take(0), 0b001);
    assert_eq!(n.take(0), 0);

    // 3 wants bit 1, 2 wants anything, 5 wants bits 1 and 2.
    n.queue_waiter(&mut threads, 3, 0b010);
    n.queue_waiter(&mut threads, 2, 0);
    n.queue_waiter(&mut threads, 5, 0b110);
    n.signal(0b100);
    // 3 does not want bit 2, so 2, the next, takes everything pending.
    assert_eq!(n.next_waiter(&mut threads), Some((2, 0b100)));
    assert_eq!(n.next_waiter(&mut threads), None);
    n.signal(0b010);
    assert_eq!(n.next_waiter(&mut threads), Some((3, 0b010)));
    assert_eq!(n.next_waiter(&mut threads), None);
    n.signal(0b1000);
    // Nobody wants it; it stays.
    assert_eq!(n.next_waiter(&mut threads), None);
    assert_eq!(n.pending(), 0b1000);
    assert!(!n.is_idle());
    assert!(n.remove(&mut threads, 5));
    assert!(n.is_idle());
}

#[test]
fn one_signal_can_wake_several_waiters_with_different_masks() {
    let mut threads = Threads::<N>::new();
    let mut n = Notification::new();
    n.queue_waiter(&mut threads, 0, 0b01);
    n.queue_waiter(&mut threads, 1, 0b10);
    n.signal(0b11);
    assert_eq!(n.next_waiter(&mut threads), Some((0, 0b01)));
    assert_eq!(n.next_waiter(&mut threads), Some((1, 0b10)));
    assert_eq!(n.next_waiter(&mut threads), None);
    assert_eq!(n.pending(), 0);
}

#[test]
fn a_wake_up_with_an_old_epoch_finds_the_thread_gone_from_that_wait() {
    let mut threads = Threads::<N>::new();
    let mut endpoint = Endpoint::new();
    let first = endpoint.queue_receiver(&mut threads, 4);
    assert!(threads.is_waiting(4, first));
    assert_eq!(threads.epoch(4), first);
    endpoint.take_receiver(&mut threads);
    assert!(!threads.is_waiting(4, first));
    // Waiting again is a new wait: the old epoch must not reach it.
    let second = endpoint.queue_receiver(&mut threads, 4);
    assert!(second > first);
    assert!(!threads.is_waiting(4, first));
    assert!(threads.is_waiting(4, second));
    assert!(!threads.is_waiting(3, second));
    endpoint.remove(&mut threads, 4);
    assert!(!threads.is_waiting(4, second));
}

#[test]
fn a_caller_whose_message_is_taken_waits_on_in_the_same_wait() {
    let mut threads = Threads::<N>::new();
    let mut endpoint = Endpoint::new();
    let call = Parcel {
        call: true,
        ..Parcel::word(5)
    };
    let epoch = endpoint.queue_sender(&mut threads, 2, call);
    let (caller, _) = endpoint.take_sender(&mut threads).unwrap();
    assert!(!threads.is_queued(caller));
    // It waits on for the answer: the epoch, which a deadline names, is the same.
    threads.hold(caller, 0);
    assert!(threads.is_waiting(2, epoch));
    assert!(threads.is_queued(2));
    assert!(endpoint.is_idle());
    assert!(threads.release_hold(2));
    assert!(!threads.is_waiting(2, epoch));
    assert!(!threads.release_hold(2));
    // A call that finds its server waiting begins a wait of its own.
    let second = threads.begin_hold(2, 0);
    assert!(second > epoch);
    assert!(threads.is_waiting(2, second));
    assert!(!threads.is_waiting(2, epoch));
}

#[test]
fn a_reply_is_armed_bound_and_cleared() {
    use crate::ipc::{Reply, ReplyState};
    let mut reply = Reply::new();
    assert_eq!(reply.state(), ReplyState::Idle);
    reply.arm(3, window(2));
    assert_eq!((reply.state(), reply.accept()), (ReplyState::Armed(3), window(2)));
    reply.bind(1, window(4));
    assert_eq!((reply.state(), reply.accept()), (ReplyState::Bound(1), window(4)));
    reply.clear();
    assert_eq!((reply.state(), reply.accept()), (ReplyState::Idle, Window::NONE));
}

#[test]
#[should_panic(expected = "a thread waits once")]
fn a_thread_cannot_wait_twice() {
    let mut threads = Threads::<N>::new();
    let mut endpoint = Endpoint::new();
    endpoint.queue_receiver(&mut threads, 0);
    endpoint.queue_receiver(&mut threads, 0);
}

/// One thing a thread can do.
#[derive(Clone, Copy, Debug)]
enum Op {
    Send {
        endpoint: usize,
        message: u64,
    },
    /// A send whose receiver cannot take what it carries.
    SendRefused {
        endpoint: usize,
    },
    Receive {
        endpoint: usize,
    },
    /// A send whose sender then waits for its answer.
    Call {
        endpoint: usize,
        message: u64,
    },
    Signal {
        notification: usize,
        bits: u64,
    },
    Wait {
        notification: usize,
        mask: u64,
    },
    /// Whatever the thread waits on is lost to it.
    Lose,
}

/// What the model says one waiting thread is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waits {
    Sending(usize, u64),
    Receiving(usize),
    Waiting(usize, u64),
    /// A caller whose message was taken, waiting for the answer.
    Holding,
}

/// The same machine as plain vectors scanned from the front.
#[derive(Default)]
struct Model {
    waits: [Option<(Waits, u64)>; N],
    /// Who joined each wait, oldest first.
    order: Vec<usize>,
    bits: [u64; 2],
    epochs: [u64; N],
    /// Whether the thread's latest send was a call.
    calls: [bool; N],
}

impl Model {
    /// The threads waiting in the way `of` says, oldest first.
    fn queue(&self, of: impl Fn(Waits) -> bool) -> Vec<usize> {
        self.order
            .iter()
            .copied()
            .filter(|&t| self.waits[t].is_some_and(|(w, _)| of(w)))
            .collect()
    }

    fn join(&mut self, t: usize, wait: Waits) -> u64 {
        self.epochs[t] += 1;
        self.waits[t] = Some((wait, self.epochs[t]));
        self.order.push(t);
        self.epochs[t]
    }

    fn leave(&mut self, t: usize) {
        self.waits[t] = None;
        self.order.retain(|&u| u != t);
    }
}

/// Everything the two sides did, to compare.
#[derive(Debug, PartialEq, Eq)]
enum Did {
    Nothing,
    Queued(u64),
    /// A thread was woken, with this message or these bits.
    Woke(usize, u64),
    WokePair {
        sender: usize,
        message: u64,
    },
    /// A call was taken: the caller waits on, in the same wait.
    TookCall {
        caller: usize,
        message: u64,
        epoch: u64,
    },
    /// A call met a waiting receiver, which was woken, and the caller waits.
    MetCall {
        receiver: usize,
        message: u64,
        epoch: u64,
    },
    Collected(u64),
    WokeAll(Vec<(usize, u64)>),
    Lost(bool),
}

fn real(
    threads: &mut Threads<N>,
    endpoints: &mut [Endpoint; 2],
    notifications: &mut [Notification; 2],
    t: usize,
    waiting: Option<Waits>,
    op: Op,
) -> Did {
    match op {
        Op::Send { endpoint, message } => {
            let queue = &mut endpoints[endpoint];
            if let Some(receiver) = queue.receiver(threads) {
                queue.take_receiver(threads);
                Did::Woke(receiver, message)
            } else {
                Did::Queued(queue.queue_sender(threads, t, parcel(message)))
            }
        }
        Op::SendRefused { endpoint } => {
            let _ = endpoints[endpoint].receiver(threads);
            Did::Nothing
        }
        Op::Receive { endpoint } => {
            let queue = &mut endpoints[endpoint];
            match queue.take_sender(threads) {
                Some((sender, parcel)) if parcel.call => {
                    let epoch = threads.epoch(sender);
                    threads.hold(sender, 0);
                    Did::TookCall {
                        caller: sender,
                        message: parcel.words[0],
                        epoch,
                    }
                }
                Some((sender, parcel)) => Did::WokePair {
                    sender,
                    message: parcel.words[0],
                },
                None => Did::Queued(queue.queue_receiver(threads, t)),
            }
        }
        Op::Call { endpoint, message } => {
            let queue = &mut endpoints[endpoint];
            if let Some(receiver) = queue.receiver(threads) {
                queue.take_receiver(threads);
                Did::MetCall {
                    receiver,
                    message,
                    epoch: threads.begin_hold(t, 0),
                }
            } else {
                let call = Parcel {
                    call: true,
                    ..parcel(message)
                };
                Did::Queued(queue.queue_sender(threads, t, call))
            }
        }
        Op::Signal { notification, bits } => {
            let n = &mut notifications[notification];
            n.signal(bits);
            let mut woken = Vec::new();
            while let Some(wake) = n.next_waiter(threads) {
                woken.push(wake);
            }
            Did::WokeAll(woken)
        }
        Op::Wait { notification, mask } => {
            let n = &mut notifications[notification];
            match n.take(mask) {
                0 => Did::Queued(n.queue_waiter(threads, t, mask)),
                bits => Did::Collected(bits),
            }
        }
        Op::Lose => {
            // The caller knows which object a thread waits on.
            let removed = match waiting {
                Some(Waits::Sending(e, _) | Waits::Receiving(e)) => endpoints[e].remove(threads, t),
                Some(Waits::Waiting(n, _)) => notifications[n].remove(threads, t),
                Some(Waits::Holding) => threads.release_hold(t),
                None => false,
            };
            Did::Lost(removed)
        }
    }
}

fn model(m: &mut Model, t: usize, op: Op) -> Did {
    match op {
        Op::Send { endpoint, message } => {
            let receivers = m.queue(|w| w == Waits::Receiving(endpoint));
            if let Some(&receiver) = receivers.first() {
                m.leave(receiver);
                Did::Woke(receiver, message)
            } else {
                m.calls[t] = false;
                Did::Queued(m.join(t, Waits::Sending(endpoint, message)))
            }
        }
        Op::SendRefused { .. } => Did::Nothing,
        Op::Call { endpoint, message } => {
            let receivers = m.queue(|w| w == Waits::Receiving(endpoint));
            m.calls[t] = true;
            if let Some(&receiver) = receivers.first() {
                m.leave(receiver);
                let epoch = m.join(t, Waits::Holding);
                Did::MetCall {
                    receiver,
                    message,
                    epoch,
                }
            } else {
                Did::Queued(m.join(t, Waits::Sending(endpoint, message)))
            }
        }
        Op::Receive { endpoint } => {
            let senders = m.queue(|w| matches!(w, Waits::Sending(e, _) if e == endpoint));
            if let Some(&sender) = senders.first() {
                let Some((Waits::Sending(_, message), epoch)) = m.waits[sender] else {
                    unreachable!()
                };
                m.leave(sender);
                if m.calls[sender] {
                    // It stays in the same wait, now for the answer.
                    m.waits[sender] = Some((Waits::Holding, epoch));
                    Did::TookCall {
                        caller: sender,
                        message,
                        epoch,
                    }
                } else {
                    Did::WokePair { sender, message }
                }
            } else {
                Did::Queued(m.join(t, Waits::Receiving(endpoint)))
            }
        }
        Op::Signal { notification, bits } => {
            m.bits[notification] |= bits;
            let mut woken = Vec::new();
            loop {
                let waiters = m.queue(|w| matches!(w, Waits::Waiting(n, _) if n == notification));
                let next = waiters.into_iter().find_map(|w| {
                    let Some((Waits::Waiting(_, mask), _)) = m.waits[w] else {
                        unreachable!()
                    };
                    let wanted = if mask == 0 { u64::MAX } else { mask };
                    (m.bits[notification] & wanted != 0).then_some((w, wanted))
                });
                let Some((w, wanted)) = next else { break };
                let taken = m.bits[notification] & wanted;
                m.bits[notification] &= !taken;
                m.leave(w);
                woken.push((w, taken));
            }
            Did::WokeAll(woken)
        }
        Op::Wait { notification, mask } => {
            let wanted = if mask == 0 { u64::MAX } else { mask };
            let taken = m.bits[notification] & wanted;
            if taken != 0 {
                m.bits[notification] &= !taken;
                Did::Collected(taken)
            } else {
                Did::Queued(m.join(t, Waits::Waiting(notification, mask)))
            }
        }
        Op::Lose => {
            let was = m.waits[t].is_some();
            m.leave(t);
            Did::Lost(was)
        }
    }
}

fn op_from((kind, object, value): (u8, u8, u64)) -> Op {
    let object = usize::from(object % 2);
    // Few distinct bits, so signals and masks often meet.
    let bits = value & 0b1111;
    match kind % 10 {
        8 => Op::Call {
            endpoint: object,
            message: value,
        },
        0 | 1 => Op::Send {
            endpoint: object,
            message: value,
        },
        2 => Op::Receive { endpoint: object },
        3 => Op::SendRefused { endpoint: object },
        4 | 5 => Op::Signal {
            notification: object,
            bits,
        },
        6 => Op::Wait {
            notification: object,
            mask: (value >> 8) & 0b1111,
        },
        _ => Op::Lose,
    }
}

proptest! {
    /// Any sequence of calls by threads that are not blocked gives the same
    /// answers as the model, leaves the same threads blocked, and every wake
    /// ends the epoch it ended and no other.
    #[test]
    fn the_queues_behave_like_the_plain_model(
        steps in proptest::collection::vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<u64>()), 1..400),
    ) {
        let mut threads = Threads::<N>::new();
        let mut endpoints = [Endpoint::new(); 2];
        let mut notifications = [Notification::new(); 2];
        let mut m = Model::default();
        for (who, kind, object, value) in steps {
            let t = usize::from(who) % N;
            let op = op_from((kind, object, value));
            // Only a thread that waits can lose what it waits on; only one
            // that does not can start a call.
            let blocked = m.waits[t].is_some();
            if blocked != matches!(op, Op::Lose) {
                continue;
            }
            let was = m.waits;
            let waiting = m.waits[t].map(|(w, _)| w);
            let a = real(&mut threads, &mut endpoints, &mut notifications, t, waiting, op);
            let b = model(&mut m, t, op);
            prop_assert_eq!(&a, &b);
            for u in 0..N {
                let now = m.waits[u];
                prop_assert_eq!(threads.is_queued(u), now.is_some());
                match (was[u], now) {
                    // Still in the same wait.
                    (Some((_, e)), Some((_, f))) if e == f => {
                        prop_assert!(threads.is_waiting(u, e));
                    }
                    // Woken: that wait is over.
                    (Some((_, e)), _) => prop_assert!(!threads.is_waiting(u, e)),
                    _ => {}
                }
                if let Some((_, e)) = now {
                    prop_assert!(threads.is_waiting(u, e));
                    prop_assert_eq!(threads.epoch(u), e);
                }
            }
            let idle = endpoints.iter().all(Endpoint::is_idle)
                && notifications.iter().all(Notification::is_idle);
            // Callers that wait for an answer are in no list.
            prop_assert_eq!(
                idle,
                m.waits
                    .iter()
                    .all(|w| matches!(w, None | Some((Waits::Holding, _))))
            );
            for (n, notification) in notifications.iter().enumerate() {
                prop_assert_eq!(notification.pending(), m.bits[n]);
            }
        }
    }
}
