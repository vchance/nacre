//! Loom models of the random number generator (`entropy`): the cores' keys
//! against the base key they come from, and a reseed against readers.
//!
//! What is new and shared there: the base key and its generation, read by a
//! core that holds only its own state's lock. And of the wall clock
//! (`wallclock`): its two words against the sequence count that makes a
//! reading of them one moment's.

use loom::sync::Arc;
use loom::thread;

use crate::entropy::{Entropy, quality};
use crate::outbox::{Log, Turn};
use crate::serial::Console;
use crate::wallclock::{EARLIEST, STEPS_SHIFT, WallClock, source};

fn seeded() -> Arc<Entropy> {
    let entropy = Entropy::new();
    entropy.mix(quality::CPU_SEED, &[1; 32], 256);
    // The first read's reseed, done here so the models start after it.
    entropy.read(0, 0, false, |_| {}).expect("seeded");
    Arc::new(entropy)
}

/// Two cores take their first keys from the base key at once: they never get
/// the same key, so never the same output, and neither waits for ever.
#[test]
fn loom_two_cores_rekey_from_the_base_and_never_share_output() {
    loom::model(|| {
        let entropy = seeded();
        let readers: Vec<_> = [1, 2]
            .into_iter()
            .map(|core| {
                let entropy = entropy.clone();
                thread::spawn(move || entropy.read(core, 1, false, |_| {}).expect("seeded").0)
            })
            .collect();
        let outputs: Vec<_> = readers.into_iter().map(|t| t.join().expect("reader")).collect();
        assert_ne!(outputs[0], outputs[1]);
        assert_eq!(entropy.totals().reads, 3);
    });
}

/// A reseed while a core reads: the read comes from the old base key or the
/// new, the core's next read after the reseed is from the new, and the
/// outputs are all different.
#[test]
fn loom_a_reseed_races_a_reader() {
    loom::model(|| {
        let entropy = seeded();
        let reader = {
            let entropy = entropy.clone();
            thread::spawn(move || {
                let first = entropy.read(1, 1, false, |_| {}).expect("seeded").0;
                let second = entropy.read(1, 1, false, |_| {}).expect("seeded").0;
                (first, second)
            })
        };
        entropy.mix(quality::DRIVER, &[2; 32], 256);
        entropy.reseed(2);
        let (first, second) = reader.join().expect("reader");
        let rekeys = entropy.totals().rekeys;
        let third = entropy.read(1, 2, false, |_| {}).expect("seeded").0;
        assert!(first != second && second != third && first != third);
        // If the reader's key was older than the reseed, this read replaced it.
        assert!(entropy.totals().rekeys >= rekeys);
        assert_eq!(entropy.totals().reseeds, 3);
    });
}

/// Two cores find a reseed due at the same moment: one does it, and the
/// other reads on.
#[test]
fn loom_one_core_does_a_reseed_that_is_due() {
    loom::model(|| {
        let entropy = seeded();
        let due = crate::entropy::RESEED_FIRST_NS;
        let readers: Vec<_> = [0, 1]
            .into_iter()
            .map(|core| {
                let entropy = entropy.clone();
                thread::spawn(move || {
                    let mut fresh = 0;
                    entropy.read(core, due, false, |_| fresh += 1).expect("seeded");
                    fresh
                })
            })
            .collect();
        let fresh: u32 = readers.into_iter().map(|t| t.join().expect("reader")).sum();
        assert_eq!(fresh, 1);
        assert_eq!(entropy.totals().reseeds, 3);
    });
}

/// A machine that starts unseeded: a core holds a key made before seeding,
/// and reads without allowing weak output while another core seeds the
/// generator. If the read is answered, it is from a key made after seeding:
/// the core made its key again. (`docs/review-entropy-and-queue.md` E1: with
/// `SEEDED` published before the generation, the read could be answered as
/// seeded from the old key.)
#[test]
fn loom_a_seeded_answer_never_comes_from_an_unseeded_key() {
    loom::model(|| {
        let entropy = Arc::new(Entropy::new());
        // Core 1's weak key.
        entropy.read(1, 0, true, |_| {}).expect("weak");
        assert_eq!(entropy.totals().rekeys, 1);
        let seeder = {
            let entropy = entropy.clone();
            thread::spawn(move || entropy.mix(quality::DRIVER, &[2; 32], 256))
        };
        let answered = entropy.read(1, 1, false, |_| {});
        let rekeys = entropy.totals().rekeys;
        seeder.join().expect("seeder");
        match answered {
            Ok((_, word)) => {
                assert_ne!(word & quality::SEEDED, 0);
                assert_eq!(rekeys, 2);
            }
            Err(word) => assert_eq!(word & quality::SEEDED, 0),
        }
    });
}

/// E7 of the review: a `TIME_READ` while the clock is set, twice. Each
/// reading has the time and the step count of one moment (never the time of
/// after a step with the count of before it), and the count never goes back.
/// With the two words loaded one after the other and no sequence count, a
/// reading could pair the new time with the old count, and two readings with
/// the same count could be a step apart.
#[test]
fn loom_a_time_reading_pairs_the_time_with_its_step_count() {
    loom::model(|| {
        let clock = Arc::new(WallClock::new());
        assert!(clock.start(source::PL031, EARLIEST, 0));
        let hour = 3_600_000_000_000;
        let setter = {
            let clock = clock.clone();
            thread::spawn(move || {
                assert!(clock.set(EARLIEST + hour, 0));
                assert!(clock.set(EARLIEST + 2 * hour, 0));
            })
        };
        let moment = |reading: crate::wallclock::Reading| {
            let steps = reading.info >> STEPS_SHIFT;
            // The time at boot is the hour of the step, and the source is
            // the clock's until it is set.
            assert_eq!(reading.boot, EARLIEST + steps * hour, "the time of one step with the count of another");
            let from = if steps == 0 { source::PL031 } else { source::SET };
            assert_eq!(reading.info & crate::wallclock::SOURCE_MASK, from);
            steps
        };
        let first = moment(clock.read(0).expect("started"));
        let second = moment(clock.read(0).expect("started"));
        assert!(second >= first, "the count went back");
        setter.join().expect("setter");
        assert_eq!(moment(clock.read(0).expect("started")), 2);
        assert_eq!(clock.steps(), 2);
    });
}

/// Two programs set the clock at once: both steps are counted, and the clock
/// ends at one of the two times with the count of both. (A reader as well is
/// more threads on one spin lock than loom will explore; a reader against a
/// setter is the model above.)
#[test]
fn loom_two_setters_of_the_clock_are_both_counted() {
    loom::model(|| {
        let clock = Arc::new(WallClock::new());
        assert!(clock.start(source::CMOS, EARLIEST, 0));
        let setters: Vec<_> = [1u64, 2]
            .into_iter()
            .map(|who| {
                let clock = clock.clone();
                thread::spawn(move || assert!(clock.set(EARLIEST + who * 1_000_000, 0)))
            })
            .collect();
        for setter in setters {
            setter.join().expect("setter");
        }
        let last = clock.read(0).expect("started");
        assert_eq!(last.info, source::SET | 2 << STEPS_SHIFT);
        assert!([EARLIEST + 1_000_000, EARLIEST + 2_000_000].contains(&last.boot));
    });
}

/// A call that would be refused races a holder that lets the console go: it
/// gets the lock, or the signal it is owed is noted, whichever core takes it
/// up.
#[test]
fn loom_a_refused_console_call_loses_no_signal() {
    loom::model(|| {
        let console = Arc::new(Console::new());
        let holder = {
            let console = console.clone();
            thread::spawn(move || {
                drop(console.lock());
                console.take_owed()
            })
        };
        let refused = console.try_lock().is_none();
        let holders = holder.join().expect("holder");
        let mine = console.take_owed();
        assert!(!refused || holders || mine, "a signal was lost");
    });
}

/// The same with two holders in turn, the second of which may be what refuses
/// the second try. On loom's mutex in place of the ticket lock, whose holders
/// spinning for each other have no end of interleavings; the test above is on
/// the ticket lock itself.
#[test]
fn loom_a_refused_console_call_between_two_holders() {
    loom::model(|| {
        let console = Arc::new(crate::sync::blocking_locks(Console::new));
        let holders: Vec<_> = (0..2)
            .map(|_| {
                let console = console.clone();
                thread::spawn(move || {
                    drop(console.lock());
                    console.take_owed()
                })
            })
            .collect();
        let refused = console.try_lock().is_none();
        let theirs = holders
            .into_iter()
            .fold(false, |any, t| t.join().expect("holder") || any);
        let mine = console.take_owed();
        assert!(!refused || theirs || mine, "a signal was lost");
    });
}

/// A line appended while a core writes, or gives up writing, is written: by
/// that core, or by the one that appended it when it goes idle.
#[test]
fn loom_nothing_appended_is_left_with_nobody_to_write_it() {
    struct Nothing;
    impl Log for Nothing {
        fn head(&self) -> u64 {
            0
        }
        fn oldest(&self) -> u64 {
            0
        }
        fn byte(&self, _: u64) -> Option<u8> {
            None
        }
    }
    fn write(console: &Console, turn: &Turn) {
        // Bounded: two lines cannot call for more turns than these.
        for _ in 0..3 {
            if !turn.take() {
                break;
            }
            {
                let mut line = console.lock();
                while let Some(piece) = line.next_piece(&Nothing) {
                    let taken = piece.len();
                    line.wrote(taken);
                }
                turn.drained();
            }
            if !turn.give_up() {
                break;
            }
        }
    }
    loom::model(|| {
        let shared = Arc::new((crate::sync::blocking_locks(Console::new), Turn::new()));
        shared.0.lock().out.push(0, 0, b"a\n");
        shared.1.appended();
        let other = {
            let shared = shared.clone();
            thread::spawn(move || write(&shared.0, &shared.1))
        };
        shared.0.lock().out.push(0, 0, b"b\n");
        shared.1.appended();
        write(&shared.0, &shared.1);
        other.join().expect("writer");
        assert!(!shared.0.lock().pending(&Nothing));
        // That something waits may still be said, when a line was written before
        // it was said so: that costs a look and no line.
    });
}
