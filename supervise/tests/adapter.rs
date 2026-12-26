//! `netroot`'s side of the adapter against a `usbroot` that answers as
//! `docs/design-usb.md` 7.4 says.

use nacre_supervise::MS;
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
