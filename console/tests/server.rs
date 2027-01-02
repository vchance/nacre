//! One console's requests, waiting reads, watch and reset.

use console::protocol::{
    Chunk, DESK_BADGE, DEVICE_BADGE, DecodeError, Device, Error, KEYS_BADGE, MOUSE_BADGE, Message, Mode, Op, Pointer, Reply, Request, Size, Then,
    WINDOW_BADGE, writes,
};
use console::ask::Question;
use console::{Console, Gate, Handled, Signal, gate};

const SIZE: Size = Size {
    rows: 24,
    columns: 80,
};

struct Test {
    console: Console<u32>,
    out: Vec<u8>,
}

impl Test {
    fn new() -> Test {
        Test {
            console: Console::new(SIZE),
            out: Vec::new(),
        }
    }

    fn send(&mut self, message: Message, cap: Option<u32>) -> Handled<u32> {
        let out = &mut self.out;
        self.console.handle(&message, cap, &mut |b| {
            out.extend_from_slice(b);
            true
        })
    }

    fn call(&mut self, request: Request) -> Handled<u32> {
        self.send(request.encode(), None)
    }

    fn watch(&mut self, cap: u32) -> Handled<u32> {
        let request = Request::Watch {
            interrupt: 1,
            size: 2,
        };
        self.send(request.encode(), Some(cap))
    }

    fn typed(&mut self, bytes: &[u8]) -> Vec<(Option<Reply>, Option<Signal<u32>>)> {
        let out = &mut self.out;
        bytes
            .iter()
            .map(|&b| {
                let typed = self.console.typed(b, &mut |o| {
                    out.extend_from_slice(o);
                    true
                });
                (typed.reader, typed.signal)
            })
            .filter(|t| *t != (None, None))
            .collect()
    }
}

fn input(data: &[u8]) -> Reply {
    Reply::Input {
        data: Chunk::take(data),
        end: false,
        interrupted: false,
    }
}

const READ: Request = Request::Read { max: 24 };

#[test]
fn a_write_gets_carriage_returns_in_line_mode_only() {
    let mut t = Test::new();
    for request in writes(b"a\nb") {
        assert_eq!(t.call(request).reply, Some(Reply::Written(3)));
    }
    t.call(Request::Mode(Mode::RAW));
    t.call(Request::Write(Chunk::take(b"\n")));
    assert_eq!(t.out, b"a\r\nb\n");
    assert_eq!(t.console.counters().bytes_out, 5);
}

#[test]
fn a_short_write_says_how_much_went() {
    let mut console: Console<u32> = Console::new(SIZE);
    let mut room = 4;
    let request = Request::Write(Chunk::take(b"ab\ncd")).encode();
    let handled = console.handle(&request, None, &mut |b| {
        let fits = b.len() <= room;
        if fits {
            room -= b.len();
        }
        fits
    });
    assert_eq!(handled.reply, Some(Reply::Written(3)));
}

#[test]
fn a_read_waits_for_a_line() {
    let mut t = Test::new();
    assert_eq!(t.call(READ).reply, None);
    assert_eq!(
        t.call(READ).reply,
        Some(Reply::Failed {
            op: Some(Op::Read),
            error: Error::Busy
        })
    );
    assert_eq!(t.typed(b"hi\r"), [(Some(input(b"hi\n")), None)]);
    assert!(!t.console.is_reading());
    t.typed(b"there\r");
    assert_eq!(t.call(READ).reply, Some(input(b"there\n")));
}

#[test]
fn a_change_of_mode_wakes_the_reader() {
    let mut t = Test::new();
    t.call(READ);
    t.typed(b"ab");
    let handled = t.call(Request::Mode(Mode::RAW));
    assert_eq!(handled.reply, Some(Reply::Mode(Mode::default())));
    assert_eq!(handled.reader, Some(input(b"ab")));
}

#[test]
fn the_interrupt_goes_to_the_reader_or_else_the_watch() {
    let mut t = Test::new();
    assert_eq!(t.watch(7).reply, Some(Reply::Watching));
    assert_eq!(t.typed(b"\x03"), [(None, Some(Signal { to: 7, bits: 1 }))]);
    t.call(READ);
    let interrupted = Reply::Input {
        data: Chunk::default(),
        end: false,
        interrupted: true,
    };
    assert_eq!(t.typed(b"\x03"), [(Some(interrupted), None)]);
}

/// The key between a program's prompt and its read: the program has written
/// and not yet asked, and nobody watches. The interrupt is not lost.
#[test]
fn an_interrupt_nobody_hears_is_kept_for_the_next_read() {
    let mut t = Test::new();
    t.send(writes(b"type a line: ").next().unwrap().encode(), None);
    assert!(t.typed(b"part\x03").is_empty());
    let interrupted = Reply::Input {
        data: Chunk::default(),
        end: false,
        interrupted: true,
    };
    assert_eq!(t.call(READ).reply, Some(interrupted));
    assert!(!t.console.is_reading());
    // Once: the read after it waits for a line.
    assert_eq!(t.call(READ).reply, None);
    assert_eq!(t.typed(b"line\n"), [(Some(input(b"line\n")), None)]);
    let c = t.console.counters();
    assert_eq!(
        (c.interrupts_read, c.interrupts_watch, c.interrupts_kept),
        (0, 0, 1)
    );
}

/// Several kept are one, and it comes before the lines entered earlier.
#[test]
fn a_kept_interrupt_comes_once_and_first() {
    let mut t = Test::new();
    t.typed(b"one\n\x03\x03");
    let interrupted = Reply::Input {
        data: Chunk::default(),
        end: false,
        interrupted: true,
    };
    assert_eq!(t.call(READ).reply, Some(interrupted));
    assert_eq!(t.call(READ).reply, Some(input(b"one\n")));
    assert_eq!(t.call(READ).reply, None);
}

/// A watch that takes the interrupt hears it: nothing is kept. A reset, by
/// which a lender takes the console back or clears it to lend, forgets one
/// that was kept, and so does raw mode, which has no interrupt.
#[test]
fn a_kept_interrupt_is_for_this_holder_only() {
    let mut t = Test::new();
    t.watch(7);
    assert_eq!(t.typed(b"\x03"), [(None, Some(Signal { to: 7, bits: 1 }))]);
    assert_eq!(t.call(READ).reply, None);
    t.call(Request::Reset);
    t.typed(b"\x03");
    t.call(Request::Reset);
    assert_eq!(t.call(READ).reply, None);
    t.call(Request::Reset);
    t.typed(b"\x03");
    t.call(Request::Mode(Mode::RAW));
    t.call(Request::Mode(Mode::default()));
    assert_eq!(t.call(READ).reply, None);
    let c = t.console.counters();
    assert_eq!(
        (c.interrupts_read, c.interrupts_watch, c.interrupts_kept),
        (0, 1, 2)
    );
}

#[test]
fn size_and_its_notification() {
    let mut t = Test::new();
    t.watch(7);
    assert_eq!(t.console.resized(SIZE), None);
    let size = Size {
        rows: 50,
        columns: 132,
    };
    assert_eq!(t.console.resized(size), Some(Signal { to: 7, bits: 2 }));
    assert_eq!(t.call(Request::Size).reply, Some(Reply::Size(size)));
}

#[test]
fn a_new_watch_releases_the_old_one() {
    let mut t = Test::new();
    assert_eq!(t.watch(7).release, None);
    assert_eq!(t.watch(8).release, Some(7));
    let unwatch = Request::Watch {
        interrupt: 0,
        size: 0,
    };
    assert_eq!(t.call(unwatch).release, Some(8));
    assert!(t.typed(b"\x03").is_empty());
}

#[test]
fn reset_restores_every_setting_and_keeps_input() {
    let mut t = Test::new();
    t.watch(7);
    t.call(Request::Mode(Mode::RAW));
    t.call(Request::Mode(Mode {
        raw: false,
        echo: false,
    }));
    t.typed(b"kept\n");
    let handled = t.call(Request::Reset);
    assert_eq!(handled.reply, Some(Reply::Reset));
    assert_eq!(handled.release, Some(7));
    assert_eq!(t.console.mode(), Mode::default());
    assert_eq!(t.call(READ).reply, Some(input(b"kept\n")));
    assert_eq!(t.console.counters().resets, 1);
}

#[test]
fn reset_ends_a_waiting_read() {
    let mut t = Test::new();
    t.call(READ);
    let handled = t.call(Request::Reset);
    assert_eq!(
        handled.reader,
        Some(Reply::Failed {
            op: Some(Op::Read),
            error: Error::Cancelled
        })
    );
    assert!(!t.console.is_reading());
}

#[test]
fn a_refused_message_changes_nothing_and_releases_its_capability() {
    let mut t = Test::new();
    let mut bad = Request::Mode(Mode::RAW).encode();
    bad.words[3] = 1;
    assert_eq!(
        t.send(bad, None).reply,
        Some(Reply::Failed {
            op: Some(Op::Mode),
            error: Error::Malformed
        })
    );
    assert_eq!(t.console.mode(), Mode::default());

    let mut with_cap = Request::Size.encode();
    with_cap.caps = 1;
    assert_eq!(t.send(with_cap, Some(9)).release, Some(9));

    let other = Message {
        info: 5,
        ..Message::default()
    };
    assert_eq!(
        t.send(other, None).reply,
        Some(Reply::Failed {
            op: None,
            error: Error::Malformed
        })
    );
}

/// `KEYS` is the USB keyboard's driver's alone, and all it may ask.
#[test]
fn keys_come_through_one_badge_and_that_badge_asks_nothing_else() {
    let keys = Request::Keys(Chunk::take(&[0x1e, 0x9e])).encode();
    assert_eq!(gate(KEYS_BADGE, &keys), Gate::Keys(Chunk::take(&[0x1e, 0x9e])));
    let refused = |badge, message: &console::protocol::Message| {
        assert!(
            matches!(gate(badge, message), Gate::Refused(Reply::Failed { error: Error::Malformed, .. })),
            "badge {badge}"
        );
    };
    // No badge but that one: the lender and the shell (0), a lent program (1).
    for badge in [0, 1, 3, u64::MAX] {
        refused(badge, &keys);
        // Nor a `KEYS` that is badly formed.
        let mut bad = keys;
        bad.words[0] = 25;
        refused(badge, &bad);
    }
    let others = [
        Request::Write(Chunk::take(b"x")),
        READ,
        Request::Mode(Mode::RAW),
        Request::Size,
        Request::Watch { interrupt: 1, size: 0 },
        Request::Reset,
    ];
    for request in others {
        refused(KEYS_BADGE, &request.encode());
        assert_eq!(gate(0, &request.encode()), Gate::Client);
    }
    // What is no request of the protocol, such as the root task's counters.
    let mut other = keys;
    other.info = 7;
    refused(KEYS_BADGE, &other);
    assert_eq!(gate(0, &other), Gate::Client);
}

/// Every request under every kind of badge (docs/design-ui.md 2.3).
#[test]
fn every_request_under_every_badge() {
    let requests = [
        Request::Write(Chunk::take(b"x")),
        READ,
        Request::Mode(Mode::RAW),
        Request::Size,
        Request::Watch { interrupt: 1, size: 0 },
        Request::Watch { interrupt: 0, size: 0 },
        Request::Reset,
        Request::Keys(Chunk::take(&[0x1e])),
        Request::Stream,
        Request::Drain { then: Then::Stay },
        Request::Drain { then: Then::Close },
        Request::Drain { then: Then::Drop },
        Request::Picture { bytes: 8192, width: 8, height: 8 },
        Request::Holder(Chunk::take(b"edit")),
        Request::Pointer(Pointer { dx: -3, dy: 700, buttons: 5, gone: false }),
        Request::Device(Device { what: 2, mouse: true, replaces: false, place: 3 }),
    ];
    // Every operation is among them.
    for byte in 1..=255u64 {
        let op = requests.iter().any(|r| r.op() as u64 == byte);
        let mut message = Request::Size.encode();
        message.info = message.info & !0xff | byte;
        assert_eq!(op, Request::decode(&message).err() != Some(DecodeError::Operation), "operation {byte}");
    }
    let is_refused = |got| matches!(got, Gate::Refused(Reply::Failed { error: Error::Malformed, .. }));
    // A window's badges, of the one session and of others, and with every bit.
    let windows = [WINDOW_BADGE, WINDOW_BADGE | 1, WINDOW_BADGE | 2, WINDOW_BADGE | 3, WINDOW_BADGE | 1 << 32, u64::MAX];
    // The STATS request and other labels that are not the protocol's.
    let other = console::protocol::Message { info: 1, ..Default::default() };
    for badge in windows {
        for request in requests {
            assert!(is_refused(gate(badge, &request.encode())), "window {badge:#x} {request:?}");
        }
        assert!(is_refused(gate(badge, &other)), "window {badge:#x}");
    }
    for request in requests {
        let sent = request.encode();
        let keys = matches!(request, Request::Keys(_));
        let picture = matches!(request, Request::Picture { .. });
        let holder = matches!(request, Request::Holder(_));
        let pointer = matches!(request, Request::Pointer(_));
        let got = gate(MOUSE_BADGE, &sent);
        assert!(if pointer { matches!(got, Gate::Pointer(_)) } else { is_refused(got) }, "{request:?}");
        // What is said and asked of devices is the root task's own: the
        // keyboard's driver may not.
        let device = matches!(request, Request::Device(_));
        let got = gate(DEVICE_BADGE, &sent);
        assert!(if device { matches!(got, Gate::Device(_)) } else { is_refused(got) }, "{request:?}");
        let got = gate(KEYS_BADGE, &sent);
        assert!(if keys { matches!(got, Gate::Keys(_)) } else { is_refused(got) }, "{request:?}");
        let got = gate(DESK_BADGE, &sent);
        assert!(if picture { matches!(got, Gate::Picture { .. }) } else { is_refused(got) }, "{request:?}");
        // The lender and the shell.
        let got = gate(0, &sent);
        match request {
            _ if keys || picture || pointer || device => assert!(is_refused(got), "{request:?}"),
            _ if holder => assert_eq!(got, Gate::Holder(Chunk::take(b"edit"))),
            _ => assert_eq!(got, Gate::Client),
        }
        // A lent program, and any other badge.
        for badge in [1, 6, 99] {
            let got = gate(badge, &sent);
            if keys || picture || holder || pointer || device {
                assert!(is_refused(got), "badge {badge} {request:?}");
            } else {
                assert_eq!(got, Gate::Client);
            }
        }
    }
}

/// A badly formed `picture` or `holder` is refused too, and another session's.
#[test]
fn a_session_that_is_not_there_is_refused() {
    for request in [Request::Picture { bytes: 8192, width: 8, height: 8 }, Request::Holder(Chunk::take(b"x"))] {
        let mut sent = request.encode();
        sent.words[0] |= if matches!(request, Request::Holder(_)) { 1 << 32 } else { 1 };
        assert_eq!(Request::decode(&sent), Err(DecodeError::Value));
        for badge in [0, 1, DESK_BADGE] {
            assert!(matches!(gate(badge, &sent), Gate::Refused(_)));
        }
    }
}

#[test]
fn the_server_itself_takes_no_keys() {
    let mut t = Test::new();
    let handled = t.call(Request::Keys(Chunk::take(&[0x1e])));
    assert_eq!(handled.reply, Some(Reply::Failed { op: Some(Op::Keys), error: Error::Malformed }));
}

/// A question waits for a begun line, and a reset takes a line away only from
/// raw mode: the program asks `is_editing` after each before it forgets one.
#[test]
fn a_reset_keeps_a_half_typed_line_and_the_question_keeps_waiting() {
    for (raw, comes) in [(false, false), (true, true)] {
        let mut test = Test::new();
        let mut question = Question::default();
        if raw {
            test.call(Request::Mode(Mode::RAW));
        }
        for &byte in b"ls" {
            question.line(&[byte]);
            test.console.typed(byte, &mut |_| true);
        }
        question.put(Device::default());
        test.call(Request::Reset);
        if !test.console.is_editing() {
            question.line_over();
        }
        assert_eq!(question.to_show().is_some(), comes, "raw {raw}");
    }
}
