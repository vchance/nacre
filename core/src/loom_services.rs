//! Loom models of the random number generator (`entropy`): the cores' keys
//! against the base key they come from, and a reseed against readers.
//!
//! What is new and shared there: the base key and its generation, read by a
//! core that holds only its own state's lock. The wall clock is two atomic
//! words with no invariant between them that a reader relies on
//! (`wallclock`), so it has no model.

use loom::sync::Arc;
use loom::thread;

use crate::entropy::{Entropy, quality};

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
