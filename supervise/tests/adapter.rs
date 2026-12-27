//! `netroot`'s side of the adapter against a `usbroot` that answers as
//! `docs/design-usb.md` 7.4 says.

use nacre_supervise::{MAX_RESTARTS, MS};
use nacre_supervise::adapter::*;

const S: u64 = 1_000 * MS;

#[derive(Default)]
struct Usbroot {
    /// An adapter is on the port.
    plugged: bool,
    off: bool,
    /// One of its own drivers is starting: no new offer.
    starting: bool,
    ended: bool,
    silent: bool,
    /// The current session; 0 for none.
    current: u64,
    badges: u64,
    /// The answer to the next `HERE` is not received.
    lose_here: bool,
    heard: Vec<(Say, u64)>,
}

impl Usbroot {
    fn serve(&mut self, say: Say, session: u64) -> Reply {
        if self.ended {
            return Reply::Gone;
        }
        if self.silent {
            return Reply::Silent;
        }
        self.heard.push((say, session));
        if matches!(say, Say::Count | Say::Free | Say::Leave) && session == self.current {
            self.current = 0;
        }
        let answer = if !self.plugged {
            self.current = 0;
            Answer::None
        } else if self.off {
            Answer::Off
        } else if self.current != 0 && session == self.current {
            Answer::Same
        } else if self.current != 0 {
            // It did not get the offer: unbound, and offered again later.
            self.current = 0;
            Answer::Later
        } else if self.starting || say != Say::Ask {
            // A report is answered, not offered to: there is a back-off.
            Answer::Later
        } else {
            self.badges += 1;
            self.current = self.badges;
            if std::mem::take(&mut self.lose_here) {
                return Reply::Silent;
            }
            Answer::Here(self.current)
        };
        Reply::Answer(answer)
    }
}

/// Does what the adapter says at `now`, calls answered by `root`, and returns
/// what was not a call. `net` joins at once.
fn run(a: &mut Adapter, root: &mut Usbroot, now: u64) -> Vec<Do> {
    let mut did = Vec::new();
    for _ in 0..20 {
        match a.next(now) {
            None => return did,
            Some(Do::Call(say, session)) => {
                let reply = root.serve(say, session);
                a.answered(say, reply, now);
            }
            Some(Do::Over) => {
                did.push(Do::Over);
                return did;
            }
            Some(what) => {
                did.push(what);
                if what == Do::Join {
                    a.joined();
                }
                if what == Do::Fail {
                    a.ended(false, true, now);
                }
            }
        }
    }
    panic!("no end: {did:?}");
}

/// An adapter with `usbnet` serving and `net` attached, at 2 s.
fn up() -> (Adapter, Usbroot) {
    let mut a = Adapter::new();
    let mut root = Usbroot {
        plugged: true,
        ..Usbroot::default()
    };
    assert_eq!(run(&mut a, &mut root, 0), [Do::Start]);
    assert!(!a.serving());
    a.ready(S);
    assert_eq!(run(&mut a, &mut root, S), [Do::Join]);
    assert!(a.serving());
    assert_eq!(root.heard.last(), Some(&(Say::Ready, 1)));
    assert_eq!(run(&mut a, &mut root, 2 * S), []);
    assert_eq!(root.heard.last(), Some(&(Say::Ask, 1)));
    (a, root)
}

#[test]
fn asked_once_a_second_and_no_offer_while_usbroot_starts_a_driver() {
    let mut a = Adapter::new();
    let mut root = Usbroot {
        plugged: true,
        starting: true,
        ..Usbroot::default()
    };
    assert_eq!(run(&mut a, &mut root, 0), []);
    assert_eq!(run(&mut a, &mut root, S / 2), []);
    assert_eq!(root.heard.len(), 1);
    assert_eq!(a.due(), S);
    root.starting = false;
    assert_eq!(run(&mut a, &mut root, S), [Do::Start]);
    assert_eq!(a.due(), S + ASK_NS);
}

#[test]
fn pulled_and_put_back() {
    let (mut a, mut root) = up();
    root.plugged = false;
    assert_eq!(run(&mut a, &mut root, 3 * S), [Do::Stop, Do::NetDown]);
    assert!(!a.serving());
    // Told once.
    assert_eq!(run(&mut a, &mut root, 4 * S), []);
    root.plugged = true;
    assert_eq!(run(&mut a, &mut root, 5 * S), [Do::Start]);
    assert_eq!(root.current, 2);
}

#[test]
fn a_port_turned_off_is_waited_out() {
    let (mut a, mut root) = up();
    root.off = true;
    assert_eq!(run(&mut a, &mut root, 3 * S), [Do::Stop, Do::NetDown]);
    assert_eq!(run(&mut a, &mut root, 4 * S), []);
    root.off = false;
    root.current = 0;
    assert_eq!(run(&mut a, &mut root, 5 * S), [Do::Start]);
}

#[test]
fn what_an_end_counts_as() {
    // Serving with net attached: a failure, unless it says it is none, or
    // the controller ended under it.
    for (again, lives, say) in [
        (false, true, Say::Count),
        (true, true, Say::Free),
        (false, false, Say::Free),
    ] {
        let (mut a, mut root) = up();
        a.ended(again, lives, 3 * S);
        assert_eq!(run(&mut a, &mut root, 3 * S), [], "{say:?}");
        assert!(root.heard.contains(&(say, 1)), "{say:?} {:?}", root.heard);
        // The next offer follows the report.
        assert_eq!(run(&mut a, &mut root, 4 * S), [Do::Start]);
    }
    // No net attached: not counted.
    let (mut a, mut root) = up();
    a.net_ended();
    a.ended(false, true, 3 * S);
    run(&mut a, &mut root, 3 * S);
    assert!(root.heard.contains(&(Say::Free, 1)));
}

#[test]
fn a_usbnet_that_does_not_start_is_ended_and_counted() {
    let mut a = Adapter::new();
    let mut root = Usbroot {
        plugged: true,
        ..Usbroot::default()
    };
    assert_eq!(run(&mut a, &mut root, 0), [Do::Start]);
    assert_eq!(run(&mut a, &mut root, READY_NS - 1), []);
    assert_eq!(run(&mut a, &mut root, READY_NS), [Do::Fail]);
    run(&mut a, &mut root, READY_NS);
    assert!(root.heard.contains(&(Say::Count, 1)));
}

#[test]
fn a_report_is_sent_until_it_is_answered() {
    let (mut a, mut root) = up();
    root.silent = true;
    a.ended(false, true, 3 * S);
    let mut calls = 0;
    for k in 3..6 {
        while let Some(Do::Call(say, session)) = a.next(k * S) {
            assert_eq!((say, session), (Say::Count, 1));
            a.answered(say, root.serve(say, session), k * S);
            calls += 1;
        }
    }
    assert_eq!(calls, 3);
    root.silent = false;
    run(&mut a, &mut root, 6 * S);
    run(&mut a, &mut root, 7 * S);
    let counts = root.heard.iter().filter(|h| h.0 == Say::Count).count();
    assert_eq!(counts, 1);
}

#[test]
fn starts_of_usbnet_are_a_second_apart() {
    // A `usbroot` that offers without end, a new session with every answer.
    let mut a = Adapter::new();
    let (mut session, mut starts) = (0, Vec::new());
    for tick in 0..100u64 {
        let now = tick * 100 * MS;
        for _ in 0..4 {
            match a.next(now) {
                Some(Do::Call(say, _)) => {
                    session += 1;
                    a.answered(say, Reply::Answer(Answer::Here(session)), now);
                }
                Some(Do::Start) => {
                    starts.push(now);
                    // It is ready at once, which is reported at once.
                    a.ready(now);
                }
                _ => {}
            }
        }
    }
    assert!(starts.len() >= 4, "{starts:?}");
    assert!(
        starts.windows(2).all(|w| w[1] - w[0] >= START_NS),
        "{starts:?}"
    );
}

#[test]
fn an_offer_that_was_not_received_is_made_again() {
    let mut a = Adapter::new();
    let mut root = Usbroot {
        plugged: true,
        lose_here: true,
        ..Usbroot::default()
    };
    assert_eq!(run(&mut a, &mut root, 0), []);
    // An ask that names no session while one is current.
    assert_eq!(run(&mut a, &mut root, S), []);
    assert_eq!(root.current, 0);
    assert_eq!(run(&mut a, &mut root, 2 * S), [Do::Start]);
    assert_eq!(root.current, 2);
}

#[test]
fn a_newer_offer_replaces_what_runs() {
    let (mut a, mut root) = up();
    // Another instance of `xhci`: the session is another.
    root.current = 0;
    assert_eq!(run(&mut a, &mut root, 3 * S), [Do::Stop, Do::Start]);
    assert!(root.heard.iter().all(|h| h.0 != Say::Count));
}

#[test]
fn usbroot_gone_leaves_usbnet_while_xhci_lives() {
    let (mut a, mut root) = up();
    root.ended = true;
    assert_eq!(run(&mut a, &mut root, 3 * S), [Do::Probe]);
    assert!(a.serving());
    a.probed(true);
    assert_eq!(a.next(3 * S), None);
    assert_eq!(a.due(), 3 * S + PROBE_NS);
    assert_eq!(a.next(4 * S), Some(Do::Probe));
    a.probed(false);
    assert_eq!(run(&mut a, &mut root, 4 * S), [Do::Stop, Do::NetDown, Do::Over]);
    assert_eq!(a.next(99 * S), Some(Do::Over));
}

#[test]
fn usbroot_gone_and_then_usbnet() {
    let (mut a, mut root) = up();
    root.ended = true;
    run(&mut a, &mut root, 3 * S);
    a.ended(false, true, 4 * S);
    assert_eq!(run(&mut a, &mut root, 4 * S), [Do::NetDown, Do::Over]);
}

#[test]
fn usbroot_gone_with_no_adapter() {
    let mut a = Adapter::new();
    let mut root = Usbroot {
        ended: true,
        ..Usbroot::default()
    };
    assert_eq!(run(&mut a, &mut root, 0), [Do::Over]);
}

#[test]
fn a_network_given_up_leaves_the_adapter() {
    let (mut a, mut root) = up();
    root.silent = true;
    a.given_up(3 * S);
    assert_eq!(run(&mut a, &mut root, 3 * S), [Do::Stop]);
    root.silent = false;
    assert_eq!(run(&mut a, &mut root, 4 * S), [Do::Over]);
    assert_eq!(root.heard.last(), Some(&(Say::Leave, 0)));
}

#[test]
fn the_words_of_the_link() {
    for say in [Say::Ask, Say::Ready, Say::Count, Say::Free, Say::Leave] {
        assert_eq!(Say::from_word(say.word()), Some(say));
    }
    assert_eq!(Say::from_word(5), None);
    for answer in [
        Answer::None,
        Answer::Same,
        Answer::Here(7),
        Answer::Later,
        Answer::Off,
    ] {
        assert_eq!(Answer::read(answer.label(), 7), Some(answer));
    }
    assert_eq!((Answer::read(2, 0), Answer::read(5, 1)), (None, None));
}

/// `netroot`'s side against `usbroot`'s own decisions.
struct Both {
    netroot: Adapter,
    port: Port,
    seen: Seen,
    bind: Bind,
    lose: bool,
    heard: Vec<(Say, u64)>,
    turned_off: bool,
}

impl Both {
    fn new() -> Both {
        Both {
            netroot: Adapter::new(),
            port: Port::new().unwrap(),
            seen: Seen {
                adapter: Some((1, 1)),
                listed: true,
                busy: false,
            },
            bind: Bind::Ok,
            lose: false,
            heard: Vec::new(),
            turned_off: false,
        }
    }

    fn serve(&mut self, say: Say, named: u64, now: u64) -> Reply {
        self.heard.push((say, named));
        let mut answer = match self.port.heard(say, named, now, self.seen) {
            Serve::Answer(answer) => answer,
            Serve::Bind(_) => self.port.bound(self.bind, now),
        };
        if matches!(answer, Answer::Here(_)) && std::mem::take(&mut self.lose) {
            self.port.lost();
            return Reply::Silent;
        }
        // `UNBIND` is answered at once here.
        if self.port.unbind().is_some() {
            self.port.unbound();
        }
        self.turned_off |= self.port.take_turn_off();
        if let Answer::Here(0) = answer {
            answer = Answer::Later;
        }
        Reply::Answer(answer)
    }

    fn run(&mut self, now: u64) -> Vec<Do> {
        let mut did = Vec::new();
        for _ in 0..20 {
            match self.netroot.next(now) {
                None => break,
                Some(Do::Call(say, named)) => {
                    let reply = self.serve(say, named, now);
                    self.netroot.answered(say, reply, now);
                }
                Some(Do::Over) => {
                    did.push(Do::Over);
                    break;
                }
                Some(what) => did.push(what),
            }
        }
        did
    }
}

#[test]
fn a_usbnet_that_ends_on_every_attach_turns_the_port_off() {
    let mut both = Both::new();
    let mut starts = 0;
    for second in 0..600u64 {
        let now = second * S;
        if both.run(now).contains(&Do::Start) {
            starts += 1;
            both.netroot.ready(now);
            assert_eq!(both.run(now), [Do::Join]);
            // `net` is asked, and `usbnet` ends before it has attached.
            both.netroot.asked();
            both.netroot.ended(false, true, now);
        }
    }
    assert!(both.turned_off);
    assert_eq!(starts, MAX_RESTARTS + 1);
    assert_eq!(both.heard.last(), Some(&(Say::Ask, 0)));
    // Until a new connection.
    both.seen.adapter = None;
    both.port.listed(both.seen, 601 * S);
    both.seen.adapter = Some((2, 9));
    both.port.listed(both.seen, 602 * S);
    assert_eq!(both.run(603 * S), [Do::Start]);
}

/// An adapter whose `usbnet` of session 1 said `READY` at 0.
fn ready_at_0() -> Adapter {
    let mut a = Adapter::new();
    a.answered(Say::Ask, Reply::Answer(Answer::Here(1)), 0);
    assert_eq!(a.next(0), Some(Do::Start));
    a.ready(0);
    a
}

/// What is said of session 1 when `usbnet` ends at `now`.
fn said_of_an_end(a: &mut Adapter, now: u64) -> Say {
    a.ended(false, true, now);
    for _ in 0..4 {
        if let Some(Do::Call(say, 1)) = a.next(now) {
            return say;
        }
    }
    panic!("nothing said")
}

#[test]
fn a_net_started_before_the_join_is_taken_is_not_joined_again() {
    let mut a = ready_at_0();
    a.joined();
    assert_eq!(a.next(0), Some(Do::Call(Say::Ready, 1)));
}

#[test]
fn a_usbnet_that_ends_as_net_attaches_is_counted() {
    // Long after `READY`, so that only the asking makes it a failure.
    let late = EARLY_NS + S;
    assert_eq!(said_of_an_end(&mut ready_at_0(), late), Say::Free);
    let mut a = ready_at_0();
    a.asked();
    assert_eq!(said_of_an_end(&mut a, late), Say::Count);
    let mut a = ready_at_0();
    a.asked();
    a.net_ended();
    assert_eq!(said_of_an_end(&mut a, late), Say::Free);
}

#[test]
fn an_end_soon_after_ready_is_counted_unless_net_ended() {
    assert_eq!(said_of_an_end(&mut ready_at_0(), EARLY_NS - 1), Say::Count);
    assert_eq!(said_of_an_end(&mut ready_at_0(), EARLY_NS), Say::Free);
    let mut a = ready_at_0();
    a.net_ended();
    assert_eq!(said_of_an_end(&mut a, S), Say::Free);
}

#[test]
fn later_for_the_session_that_runs_ends_it() {
    let mut a = ready_at_0();
    a.joined();
    a.answered(Say::Ask, Reply::Answer(Answer::Later), S);
    assert_eq!(a.next(S), Some(Do::Stop));
    assert_eq!(a.next(S), Some(Do::NetDown));
    assert!(!a.serving());
}

#[test]
fn whose_a_failed_attach_is() {
    assert_eq!(blame(true, true, None, true), Blame::Adapter);
    assert_eq!(blame(false, false, None, false), Blame::Adapter);
    assert_eq!(blame(false, true, None, false), Blame::Hung);
    assert_eq!(blame(false, true, None, true), Blame::Net);
    // `net` ended by itself, long before its own patience: no sign of life is
    // owed by a `usbnet` it never asked.
    assert_eq!(blame(false, true, Some(0), false), Blame::Net);
    assert_eq!(blame(false, true, Some(NET_ATTACH_NS / 2), false), Blame::Net);
    // One that waited its patience out and then ended says what a hang says.
    assert_eq!(blame(false, true, Some(NET_ATTACH_NS), false), Blame::Hung);
    // The adapter's end comes first.
    assert_eq!(blame(true, true, Some(0), false), Blame::Adapter);
}

#[test]
fn only_an_answer_says_that_a_session_is_over() {
    assert!(still_current(Reply::Answer(Answer::Same)));
    assert!(still_current(Reply::Silent));
    assert!(still_current(Reply::Gone));
    for other in [Answer::None, Answer::Off, Answer::Later, Answer::Here(2)] {
        assert!(!still_current(Reply::Answer(other)), "{other:?}");
    }
}

#[test]
fn what_usbroot_answers() {
    let mut port = Port::new().unwrap();
    let there = Seen {
        adapter: Some((1, 1)),
        listed: true,
        busy: false,
    };
    let busy = Seen { busy: true, ..there };
    let unread = Seen::default();
    let none = Seen {
        adapter: None,
        ..there
    };
    let said = |port: &mut Port, say, named, seen| port.heard(say, named, S, seen);
    assert_eq!(said(&mut port, Say::Ask, 0, unread), Serve::Answer(Answer::Later));
    assert_eq!(said(&mut port, Say::Ask, 0, none), Serve::Answer(Answer::None));
    assert_eq!(said(&mut port, Say::Ask, 0, busy), Serve::Answer(Answer::Later));
    let Serve::Bind(badge) = said(&mut port, Say::Ask, 0, there) else {
        panic!()
    };
    assert_eq!(port.bound(Bind::Ok, S), Answer::Here(badge));
    // The current session is SAME also while a driver starts, and a report is
    // taken then.
    assert_eq!(said(&mut port, Say::Ask, badge, busy), Serve::Answer(Answer::Same));
    assert_eq!(said(&mut port, Say::Ready, badge, busy), Serve::Answer(Answer::Same));
    // A report of another session changes nothing.
    assert_eq!(said(&mut port, Say::Count, badge - 1, there), Serve::Answer(Answer::Later));
    assert_eq!(port.unbind(), None);
    // An ask that names an older one: unbound, and no new one before that is
    // done.
    assert_eq!(said(&mut port, Say::Ask, 0, there), Serve::Answer(Answer::Later));
    assert_eq!(port.unbind(), Some(badge));
    assert_eq!(said(&mut port, Say::Ask, 0, there), Serve::Answer(Answer::Later));
    port.unbound();
    let Serve::Bind(next) = said(&mut port, Say::Ask, 0, there) else {
        panic!()
    };
    assert!(next > badge);
    assert_eq!(port.bound(Bind::Later, S), Answer::Later);
    assert_eq!(said(&mut port, Say::Ask, 0, there), Serve::Answer(Answer::Later));
    assert!(matches!(port.heard(Say::Ask, 0, 2 * S, there), Serve::Bind(_)));
    assert_eq!(port.bound(Bind::Ok, 2 * S), Answer::Here(next + 1));
    assert_eq!(said(&mut port, Say::Leave, 0, there), Serve::Answer(Answer::None));
    assert_eq!(port.unbind(), Some(next + 1));
    port.unbound();
    assert_eq!(said(&mut port, Say::Ask, 0, there), Serve::Answer(Answer::None));
}

#[test]
fn pulls_and_resets_are_counted_once_a_connection() {
    let seen = |adapter| Seen {
        adapter,
        listed: true,
        busy: false,
    };
    // Ten pulls, one after the other: never off.
    let mut port = Port::new().unwrap();
    for n in 1..=10u32 {
        let now = u64::from(n) * S;
        port.listed(seen(Some((n, n))), now);
        assert!(matches!(port.heard(Say::Ask, 0, now, seen(Some((n, n)))), Serve::Bind(_)), "{n}");
        port.bound(Bind::Ok, now);
        port.listed(seen(None), now);
        assert!(port.unbind().is_some());
        port.unbound();
        assert!(!port.take_turn_off());
    }
    // Reset again and again on one connection: off at the limit.
    let mut port = Port::new().unwrap();
    let mut off = 0;
    for n in 1..=10u32 {
        let now = u64::from(n) * 20 * S;
        port.listed(seen(Some((1, n))), now);
        if let Serve::Bind(_) = port.heard(Say::Ask, 0, now, seen(Some((1, n)))) {
            port.bound(Bind::Ok, now);
        }
        port.listed(seen(Some((1, n + 1))), now);
        port.unbound();
        if port.take_turn_off() {
            off = n;
            break;
        }
    }
    assert_eq!(off, MAX_RESTARTS as u32 + 1);
    // A new controller's driver is told again.
    port.new_instance();
    assert!(port.take_turn_off());
    assert_eq!(port.heard(Say::Ask, 0, 500 * S, seen(None)), Serve::Answer(Answer::Off));
}

#[test]
fn an_offer_lost_is_nobodys_failure() {
    let mut both = Both::new();
    for second in 0..60u64 {
        both.lose = true;
        assert_eq!(both.run(second * S), []);
    }
    assert!(!both.turned_off);
    both.lose = false;
    let did: Vec<Do> = (60..63).flat_map(|second| both.run(second * S)).collect();
    assert_eq!(did, [Do::Start]);
}

#[test]
fn the_reset_that_follows_a_counted_failure_is_not_another() {
    let seen = |generation| Seen {
        adapter: Some((1, generation)),
        listed: true,
        busy: false,
    };
    let mut port = Port::new().unwrap();
    let mut counted = 0;
    let mut generation = 1;
    while !port.take_turn_off() {
        let start = u64::from(generation) * 100 * S;
        let offer = |port: &mut Port, generation, now| {
            let Serve::Bind(badge) = port.heard(Say::Ask, 0, now, seen(generation)) else {
                panic!("no offer")
            };
            port.bound(Bind::Ok, now);
            badge
        };
        // Its driver ends, and the next is offered before the device is reset.
        let badge = offer(&mut port, generation, start);
        port.heard(Say::Count, badge, start, seen(generation));
        port.unbound();
        counted += 1;
        if port.take_turn_off() {
            break;
        }
        offer(&mut port, generation, start + 40 * S);
        generation += 1;
        port.listed(seen(generation), start + 41 * S);
        port.unbound();
    }
    assert_eq!(counted, MAX_RESTARTS + 1);
}

#[test]
fn a_device_that_is_not_there_is_nobodys_failure() {
    let mut port = Port::new().unwrap();
    let there = Seen {
        adapter: Some((1, 1)),
        listed: true,
        busy: false,
    };
    for n in 1..=20u64 {
        let now = n * 100 * S;
        assert!(matches!(port.heard(Say::Ask, 0, now, there), Serve::Bind(_)), "{n}");
        assert_eq!(port.bound(Bind::Gone, now), Answer::None);
        assert!(!port.take_turn_off());
    }
}

#[test]
fn a_port_turned_off_for_dma_faults_says_so_until_a_failure_turns_it_off() {
    let seen = |connection| Seen { adapter: Some((connection, 1)), listed: true, busy: false };
    let mut port = Port::new().unwrap();
    assert!(!port.drove() && !port.off_for_faults());
    assert!(matches!(port.heard(Say::Ask, 0, S, seen(1)), Serve::Bind(_)));
    port.bound(Bind::Ok, S);
    assert!(port.drove());
    port.turn_off();
    assert!(port.take_turn_off() && port.off_for_faults());
    // A new `xhci` is told again, for the same reason.
    port.new_instance();
    assert!(!port.drove() && port.take_turn_off() && port.off_for_faults());
    // A new connection, whose driver keeps failing.
    port.listed(seen(2), 2 * S);
    for n in 0..=MAX_RESTARTS as u64 {
        assert!(matches!(port.heard(Say::Ask, 0, (3 + n * 40) * S, seen(2)), Serve::Bind(_)), "{n}");
        port.bound(Bind::Failed, (3 + n * 40) * S);
    }
    assert!(port.take_turn_off() && !port.off_for_faults());
}

#[test]
fn the_third_time_net_is_given_up_is_for_the_boot() {
    let mut limits = Limits::new();
    assert_eq!(NET_LIMITS, 3);
    assert_eq!([limits.reached(), limits.reached()], [true, true]);
    assert_eq!([limits.reached(), limits.reached()], [false, false]);
}

#[test]
fn nothing_is_shelved_where_usbnet_is_gone_or_usbroot_is() {
    // `usbnet` ended just before: nothing is held, so whoever counts it does so
    // here and not at the end of a connection.
    let (mut a, mut root) = up();
    a.ended(false, true, 3 * S);
    a.shelve();
    assert!(!a.shelved() && !a.over());
    assert_eq!(run(&mut a, &mut root, 3 * S), []);
    // `usbroot` ended: no connection is heard of again.
    let (mut a, mut root) = up();
    root.ended = true;
    run(&mut a, &mut root, 3 * S);
    assert!(!a.over());
    a.shelve();
    assert!(a.over() && !a.shelved());
    assert_eq!(run(&mut a, &mut root, 4 * S).first(), Some(&Do::Stop));
    // And where it ends with a session held.
    let (mut a, mut root) = up();
    a.shelve();
    run(&mut a, &mut root, 3 * S);
    root.ended = true;
    run(&mut a, &mut root, 4 * S);
    assert!(a.over() && !a.shelved());
}

#[test]
fn a_shelved_session_is_held_until_its_connection_ends() {
    let mut both = Both::new();
    assert_eq!(both.run(0), [Do::Start]);
    both.netroot.ready(S);
    assert_eq!(both.run(S), [Do::Join]);
    both.netroot.asked();
    // `net` is given up on it: `usbnet` ends, and that is all.
    both.netroot.shelve();
    assert!(both.netroot.shelved());
    assert_eq!(both.run(2 * S), [Do::Stop]);
    both.netroot.net_ended();
    both.netroot.ended(false, true, 2 * S);
    for n in 3..200 {
        assert_eq!(both.run(n * S), [], "{n}");
    }
    assert!(both.netroot.shelved() && !both.netroot.serving());
    // Nothing was counted, and the port is as it was.
    assert!(both.heard.iter().all(|&(say, _)| matches!(say, Say::Ask | Say::Ready)));
    assert!(!both.turned_off);
    // Pulled and plugged in again, or another: a session like the first.
    both.seen.adapter = None;
    both.port.listed(both.seen, 200 * S);
    both.port.unbound();
    both.run(201 * S);
    assert!(!both.netroot.shelved());
    both.seen.adapter = Some((2, 2));
    both.port.listed(both.seen, 202 * S);
    let did: Vec<Do> = (203..210).flat_map(|n| both.run(n * S)).collect();
    assert_eq!(did.first(), Some(&Do::Start), "{did:?}");
    assert!(!both.turned_off);
}

#[test]
fn a_replug_between_two_looks_ends_the_shelving() {
    let mut both = Both::new();
    both.run(0);
    both.netroot.ready(S);
    both.run(S);
    both.netroot.shelve();
    both.run(2 * S);
    // Another connection by the next look, with no look that saw none.
    both.seen.adapter = Some((2, 2));
    both.port.listed(both.seen, 3 * S);
    both.port.unbound();
    let did: Vec<Do> = (4..10).flat_map(|n| both.run(n * S)).collect();
    assert!(!both.netroot.shelved());
    assert!(did.contains(&Do::Start), "{did:?}");
}
