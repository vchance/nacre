use nacre_timerule::{AHEAD_MOST, BOUND_MOST, Clock, Guard, REPORT, Report, Verdict, WALK_MOST};

const S: u64 = 1_000_000_000;
const T: u64 = 1_800_000_000 * S;
const B: u64 = S / 10;
const DAY: u64 = 86_400 * S;

fn report(time: u64, monotonic: u64, bound: u64) -> Report {
    Report::new(time - monotonic, bound).expect("a bound that is taken")
}

/// The verdict of a guard that has not set the clock yet.
fn first(clock: Clock, time: u64, bound: u64) -> Verdict {
    Guard::new(T - DAY).report(clock, report(time, 0, bound), 0)
}

fn taken(verdict: Verdict) -> bool {
    matches!(verdict, Verdict::Set { .. })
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
    assert_eq!(Report::new(T, BOUND_MOST + 1), None);
    assert_eq!(first(Clock::None, T, 1), Verdict::Set { time: T, bound: S / 1000 });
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
        let mut guard = Guard::new(T - DAY);
        for hour in 1..=100 {
            let now = T + hour * 3600 * S;
            let (time, bound) = held_back(now, held);
            // Over the most a report may say, there is no report at all.
            let Some(answer) = Report::new(time - hour * 3600 * S, bound) else { continue };
            let got = guard.report(network(now, S / 5), answer, hour * 3600 * S);
            assert_eq!(got, Verdict::Keep, "held {held}");
        }
    }
    // Our bound past that of the held answer: it is taken, and the clock is out by no more than it then says.
    let (time, bound) = held_back(T, 18 * S / 10);
    assert_eq!(first(network(T, 2 * S), time, bound), Verdict::Set { time, bound });
    assert!(time.abs_diff(T) <= bound);
}

#[test]
fn a_year_of_drift_never_runs_out() {
    let mut guard = Guard::new(T - DAY);
    // 100 ppm fast, asked once an hour: 0.36 s each time, and a set each time it passes 0.5 s.
    let mut out = 0;
    let mut sets = 0;
    for hour in 1..=24 * 365 {
        out += 36 * S / 100;
        let now = T + hour * 3600 * S;
        match guard.report(network(now + out, 36 * S / 100 + B), report(now, hour * 3600 * S, B), hour * 3600 * S) {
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
    let mut guard = Guard::new(T - DAY);
    let year = 365 * DAY;
    let mut now = T;
    let mut walked = 0;
    let mut monotonic = 0;
    assert!(matches!(guard.report(Clock::None, report(now, monotonic, B), monotonic), Verdict::Set { .. }));
    // Every minute, as far on as one step may go.
    while monotonic < year {
        monotonic += 60 * S;
        now += 60 * S;
        match guard.report(network(now, B), report(now + 999 * S, monotonic, B), monotonic) {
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
    assert_eq!(guard.report(Clock::Typed(now), report(now + 600 * S, monotonic, B), monotonic), Verdict::TypedStays);
}

#[test]
fn the_floor_rises_but_not_past_all_reason_and_a_person_lowers_it() {
    let mut guard = Guard::new(T);
    guard.saved(T - DAY);
    assert_eq!(guard.report(Clock::None, report(T - S, 0, B), 0), Verdict::BelowFloor);
    guard.saved(T + 30 * DAY);
    assert_eq!(guard.report(Clock::None, report(T + DAY, 0, B), 0), Verdict::BelowFloor);
    // `date auto` keeps the saved floor; `date set` to an earlier time brings it down.
    guard.auto();
    assert_eq!(guard.floor(), T + 30 * DAY);
    guard.person_set(T + DAY, 0);
    assert_eq!(guard.floor(), T + DAY);
    assert!(taken(guard.report(Clock::Typed(T + DAY), report(T + DAY + S, 0, B), 0)));
    // A saved time out of all reason is not a floor, and a first time like it is not taken.
    guard.saved(T + AHEAD_MOST + S);
    assert_eq!(guard.floor(), T + DAY);
    assert_eq!(Guard::new(T).report(Clock::None, report(T + AHEAD_MOST + S, 0, B), 0), Verdict::TooFar);
}

#[test]
fn the_network_goes_three_minutes_from_what_was_typed_and_no_further() {
    let mut guard = Guard::new(T - DAY);
    guard.person_set(T, 0);
    // In steps, as a liar would: never more than 180 s from what was typed.
    let mut now = T;
    for _ in 0..100 {
        match guard.report(network(now, B), report(now + 50 * S, 0, B), 0) {
            Verdict::Set { time, .. } => now = time,
            other => assert_eq!(other, Verdict::TypedStays),
        }
    }
    assert!(now <= T + 180 * S, "{}", now - T);
    // Drift is allowed for: ten days on, a clock 100 ppm out is still followed.
    let later = 10 * DAY;
    assert!(taken(guard.report(network(T + later, 100 * S), report(T + later + 86 * S + 100 * S, later, B), later)));
    // The person asks: the network's time, by any amount, once.
    guard.auto();
    assert!(taken(guard.report(network(now, B), report(now + 9000 * S, 0, B), 0)));
}

#[test]
fn a_person_overrules_what_was_used_up() {
    let mut guard = Guard::new(T - DAY);
    assert!(taken(guard.report(Clock::None, report(T, 0, B), 0)));
    assert!(taken(guard.report(network(T, B), report(T + 999 * S, 0, B), 0)));
    assert_eq!(guard.report(network(T + 999 * S, B), report(T, 0, B), 0), Verdict::Walked);
    assert_eq!(guard.report(network(T + 9999 * S, B), report(T, 0, B), 0), Verdict::TooLarge);
    // A sender that has been started again gets nothing new: the rule is root's and stays.
    assert_eq!(guard.report(network(T + 999 * S, B), report(T, 0, B), 0), Verdict::Walked);
    guard.auto();
    assert!(taken(guard.report(network(T + 9999 * S, B), report(T, 0, B), 0)));
    guard.person_set(T + 5000 * S, 0);
    assert!(taken(guard.report(Clock::Typed(T + 5000 * S), report(T + 5001 * S, 0, B), 0)));
}

#[test]
fn a_report_has_every_word_checked() {
    let sent = Report::new(T, B).expect("a bound that is taken");
    let read = |label, words| Report::unpack(label, words, 5, T, T + DAY);
    assert_eq!(read(REPORT, sent.pack()), Some(sent));
    assert_eq!(read(REPORT + 1, sent.pack()), None);
    let [kind, offset, bound, spare] = sent.pack();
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

mod wire {
    use nacre_timerule::wire::*;

    #[test]
    fn a_status_is_read_back_and_nothing_else_is() {
        for status in [
            Status::NotAsked,
            Status::Asking,
            Status::Agreed { bound: 5, seconds: 1_800_000_000 },
            Status::OnlyOne(1),
            Status::Disagree { a: 1, b: 2 },
            Status::Slow { who: 0, millis: 2500 },
            Status::Refused { who: 1, why: Why::OtherPort },
            Status::Stopped(0),
            Status::Rate(1),
        ] {
            assert_eq!(Status::unpack(status.pack()), Some(status));
            let mut spare = status.pack();
            spare[3] = 1;
            assert_eq!(Status::unpack(spare), None);
        }
        assert_eq!(Status::unpack([8, 0, 0, 0]), None);
        assert_eq!(Status::unpack([3, 2, 0, 0]), None, "there are two operators");
        assert_eq!(Status::unpack([6, 0, 6, 0]), None);
        assert_eq!(Status::unpack([0, 1, 0, 0]), None);
    }

    #[test]
    fn a_name_goes_in_chunks_and_comes_out_whole() {
        let name: Vec<u8> = (0..NAME_MOST).map(|k| b'a' + (k % 26) as u8).collect();
        let mut back = [0u8; NAME_MOST];
        for index in 0..CHUNKS {
            assert!(put_chunk(&mut back, index, pack_chunk(&name, index)));
        }
        assert_eq!(back.to_vec(), name);
        assert!(!put_chunk(&mut back, CHUNKS, [0; 3]));
        assert_eq!(pack_chunk(b"x", 5), [0; 3]);
    }

    #[test]
    fn settings_are_checked() {
        assert_eq!(unpack_settings(pack_settings(3, true, false, [4, 253])), Some((3, true, false, [4, 253])));
        assert_eq!(unpack_settings([0, 4, 0, 0]), None);
        assert_eq!(unpack_settings([0, 0, 254, 0]), None);
        assert_eq!(unpack_settings([0, 0, 1 << 40, 0]), None);
    }
}

#[test]
fn one_operator_alone_only_makes_the_clock_surer() {
    let mut guard = Guard::new(T - DAY);
    let agreed = guard.report(Clock::None, report(T, 0, S / 5), 0);
    assert!(taken(agreed));
    let alone = |offset: u64, bound: u64| Report::alone(offset, bound).expect("a bound that is taken");
    // Within its bound, and surer: the clock stays where it is, with the smaller bound.
    let verdict = guard.report(network(T, S / 5), alone(T - 100 * S + S / 100, S / 20), 100 * S);
    assert_eq!(verdict, Verdict::Set { time: T, bound: S / 20 + S / 100 });
    // Not surer, or not containing the clock: nothing moves.
    assert_eq!(guard.report(network(T + 200 * S, S / 20), alone(T, S / 5), 200 * S), Verdict::Keep);
    assert_eq!(guard.report(network(T + 300 * S, S / 5), alone(T + 100 * S, S / 20), 300 * S), Verdict::Keep);
    // Never a first time, and never where the clock is not the network's.
    for clock in [Clock::None, Clock::Unproven(T), Clock::Typed(T)] {
        assert_eq!(Guard::new(T - DAY).report(clock, alone(T, S / 20), 0), Verdict::Keep);
    }
    // Nor before the network has set the clock in this start.
    assert_eq!(Guard::new(T - DAY).report(network(T, S / 5), alone(T, S / 20), 0), Verdict::Keep);
}

#[test]
fn the_build_s_date_is_read() {
    assert_eq!(nacre_timerule::published("x=1\npublished=2027-03-01\n"), Some(1_803_859_200 * S));
    assert_eq!(nacre_timerule::published("published=1970-01-01"), None);
    assert_eq!(nacre_timerule::published("published=2027-13-01"), None);
    assert_eq!(nacre_timerule::published("nothing"), None);
}
