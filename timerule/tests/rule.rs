use nacre_timerule::{BOUND_MOST, Clock, Guard, REPORT, Report, Verdict, WALK_MOST};

const S: u64 = 1_000_000_000;
const T: u64 = 1_800_000_000 * S;
const B: u64 = S / 10;
const DAY: u64 = 86_400 * S;

/// The verdict of a guard that has not set the clock yet.
fn first(clock: Clock, time: u64, bound: u64) -> Verdict {
    Guard::new(T - DAY).report(clock, time, bound, 0)
}

fn network(now: u64, bound: u64) -> Clock {
    Clock::Network { now, bound }
}

/// What an answer gives when one direction was held back `held`: sent when it was `now - held`... and so half of it out.
fn held_back(now: u64, held: u64) -> (u64, u64) {
    (now + held / 2, held / 2)
}

#[test]
fn the_rule() {
    let set = Verdict::Set { time: T, bound: B };
    assert_eq!(first(Clock::None, T, B), set);
    assert_eq!(first(Clock::Unproven(T + 3600 * S), T, B), set);
    assert_eq!(first(Clock::None, T - 2 * DAY, B), Verdict::BelowFloor);
    assert_eq!(first(Clock::None, T, BOUND_MOST + 1), Verdict::Uncertain);
    assert_eq!(first(Clock::Typed(T + 60 * S), T, B), set);
    assert_eq!(first(Clock::Typed(T + 600 * S), T, B), Verdict::TypedStays);
    assert_eq!(first(network(T + S / 4, S / 5), T, B), Verdict::Keep);
    assert_eq!(first(network(T + 2 * S, S / 5), T, B), set);
    assert_eq!(first(network(T + 2000 * S, S / 5), T, B), Verdict::TooLarge);
    // Both bounds too small, by less than is worth a step: the time stays and the bound grows.
    assert_eq!(first(network(T + 3 * B, B), T, B), Verdict::Set { time: T + 3 * B, bound: 4 * B });
    // A poor answer does not move a clock it agrees with.
    assert_eq!(first(network(T + S * 9 / 10, S / 5), T, BOUND_MOST), Verdict::Keep);
    // Days without an answer: the bound has grown, and a good answer is taken.
    assert_eq!(first(network(T + 8 * S, 20 * S), T, B), set);
    assert_eq!(first(network(T + B, 20 * S), T, B), set);
}

#[test]
fn a_held_answer_spoils_no_clock() {
    for held in [10 * S, 2 * S, S] {
        let mut guard = Guard::new(0);
        for hour in 1..=100 {
            let now = T + hour * 3600 * S;
            let (time, bound) = held_back(now, held);
            let got = guard.report(network(now, S / 5), time, bound, hour * 3600 * S);
            assert!(matches!(got, Verdict::Keep | Verdict::Uncertain), "held {held}: {got:?}");
        }
    }
    // Our bound past that of the held answer: it is taken, and the clock is out by no more than it then says.
    let (time, bound) = held_back(T, 18 * S / 10);
    assert_eq!(first(network(T, 2 * S), time, bound), Verdict::Set { time, bound });
    assert!(time.abs_diff(T) <= bound);
}

#[test]
fn a_year_of_drift_never_runs_out() {
    let mut guard = Guard::new(0);
    // 100 ppm fast, asked once an hour: 0.36 s each time, and a set each time it passes 0.5 s.
    let mut out = 0;
    let mut sets = 0;
    for hour in 1..=24 * 365 {
        out += 36 * S / 100;
        let now = T + hour * 3600 * S;
        match guard.report(network(now + out, 36 * S / 100 + B), now, B, hour * 3600 * S) {
            Verdict::Set { time, .. } if time == now => (out, sets) = (0, sets + 1),
            Verdict::Set { .. } | Verdict::Keep => {}
            other => panic!("hour {hour}: {other:?}"),
        }
        assert!(out < S, "hour {hour}: out by {out}");
    }
    assert!(sets > 4000);
}

#[test]
fn a_year_of_walking_gets_so_far_and_no_further() {
    let mut guard = Guard::new(0);
    let year = 365 * DAY;
    let mut now = T;
    let mut walked = 0;
    let mut monotonic = 0;
    assert!(matches!(guard.report(Clock::None, now, B, monotonic), Verdict::Set { .. }));
    // Every minute, as far on as one step may go.
    while monotonic < year {
        monotonic += 60 * S;
        now += 60 * S;
        match guard.report(network(now, B), now + 999 * S, B, monotonic) {
            Verdict::Set { time, .. } => {
                walked += time - now;
                now = time;
            }
            Verdict::Walked => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(walked <= WALK_MOST + year / 5000, "{walked}");
    // A typed time is left, and walking it in small steps ends the same way.
    assert_eq!(guard.report(Clock::Typed(now), now + 600 * S, B, monotonic), Verdict::TypedStays);
}

#[test]
fn the_floor_only_rises() {
    let mut guard = Guard::new(T);
    guard.raise_floor(T - DAY);
    assert_eq!(guard.report(Clock::None, T - S, B, 0), Verdict::BelowFloor);
    guard.raise_floor(T + DAY);
    assert_eq!(guard.report(Clock::None, T + S, B, 0), Verdict::BelowFloor);
}

#[test]
fn a_report_has_every_word_checked() {
    let report = Report { offset: T, bound: B };
    let read = |label, words| Report::unpack(label, words, 5, T, T + DAY);
    assert_eq!(read(REPORT, report.pack()), Some(report));
    assert_eq!(read(REPORT + 1, report.pack()), None);
    let [kind, offset, bound, spare] = report.pack();
    for words in [
        [kind + 1, offset, bound, spare],
        [kind, u64::MAX, bound, spare],
        [kind, offset - 6, bound, spare],
        [kind, offset + DAY, bound, spare],
        [kind, offset, 0, spare],
        [kind, offset, BOUND_MOST + 1, spare],
        [kind, offset, bound, 1],
    ] {
        assert_eq!(read(REPORT, words), None, "{words:?}");
    }
}
