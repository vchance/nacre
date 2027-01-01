//! The random number generator and the wall clock
//! (`docs/entropy-and-time.md`): the primitives against published vectors,
//! the generator's rules, and the four calls on the fake machine.

use proptest::prelude::*;

use super::harness::{Outcome, Rig, failed};
use crate::cap::rights;
use crate::entropy::{
    BYTES, Blake2s, Entropy, RESEED_FIRST_NS, RESEED_NS, SCRUB_BYTES, SEED_BITS, all_one_value, cpu_values_exposed, quality,
    scrub_stack, wipe, wipe_registers, wipe_words,
};
use crate::object::Service;
use crate::scheduler::{BUDGET_SLOT, call, status};
use crate::wallclock::{
    AGREE_NS, Civil, EARLIEST, LATEST, Standing, UNSPECIFIED_ZONE, WallClock, firmware_time, nanoseconds,
    pc_boot_time, source,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// RFC 8439 section 2.3.2, and the all-zero key and nonce (its appendix
/// A.1, vector 1). Both were also made with OpenSSL's `enc -chacha20`.
/// `entropy::chacha20_block` by value.
fn chacha20_block(key: &[u8; 32], counter: u32, nonce: [u32; 3]) -> [u8; 64] {
    let mut block = [0xa5; 64];
    crate::entropy::chacha20_block(key, counter, nonce, &mut block);
    block
}

#[test]
fn chacha20_matches_the_rfc() {
    let key: [u8; 32] = core::array::from_fn(|i| i as u8);
    let block = chacha20_block(&key, 1, [0x0900_0000, 0x4a00_0000, 0]);
    assert_eq!(
        hex(&block),
        "10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e\
         d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e"
    );
    let block = chacha20_block(&[0; 32], 0, [0; 3]);
    assert_eq!(
        hex(&block),
        "76b8e0ada0f13d90405d6ae55386bd28bdd219b8a08ded1aa836efcc8b770dc7\
         da41597c5157488d7724e03fb8d84a376a43b8f41518a11cc387b669b2ee6586"
    );
}

fn blake2s(key: Option<&[u8; 32]>, data: &[u8]) -> String {
    let mut hash = key.map_or_else(Blake2s::new, Blake2s::keyed);
    hash.update(data);
    hex(&hash.finalize())
}

/// RFC 7693 appendix B ("abc"), and three more made with Python's
/// `hashlib.blake2s`: empty, and keyed over one byte and over 200.
#[test]
fn blake2s_matches_the_rfc() {
    assert_eq!(
        blake2s(None, b"abc"),
        "508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982"
    );
    assert_eq!(
        blake2s(None, b""),
        "69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9"
    );
    let key: [u8; 32] = core::array::from_fn(|i| i as u8);
    let data: Vec<u8> = (0..200).map(|i| i as u8).collect();
    assert_eq!(
        blake2s(Some(&key), &data),
        "13c88480a5d00d6c8c7ad2110d76a82d9b70f4fa6696d4e5dd42a066dcaf9920"
    );
    assert_eq!(
        blake2s(Some(&key), &[1]),
        "09bc37a9299f3c678db55bc9964eaae34f83b16a5dca296eb36c95a6837a5924"
    );
}

proptest! {
    /// However the input is cut into updates, the hash is the same.
    #[test]
    fn blake2s_does_not_depend_on_how_it_is_fed(
        data in prop::collection::vec(any::<u8>(), 0..300),
        cuts in prop::collection::vec(0usize..300, 0..6),
        keyed in any::<bool>(),
    ) {
        let key = [7; 32];
        let key = keyed.then_some(&key);
        let whole = blake2s(key, &data);
        let mut hash = key.map_or_else(Blake2s::new, Blake2s::keyed);
        let mut cuts: Vec<usize> = cuts.into_iter().map(|c| c.min(data.len())).collect();
        cuts.sort();
        let mut at = 0;
        for cut in cuts {
            hash.update(&data[at..cut]);
            at = cut;
        }
        hash.update(&data[at..]);
        prop_assert_eq!(hex(&hash.finalize()), whole);
    }
}

fn no_fresh(_: &Entropy) {}

/// A generator seeded from `seed`, as a trusted source would.
fn seeded(seed: &[u8; 32]) -> Entropy {
    let entropy = Entropy::new();
    entropy.mix(quality::CPU_SEED, seed, SEED_BITS);
    entropy
}

#[test]
fn an_unseeded_generator_refuses_unless_weak_output_is_allowed() {
    let entropy = Entropy::new();
    entropy.mix(quality::TIMING, &[1, 2, 3], 0);
    assert_eq!(entropy.read(0, 0, false, no_fresh), Err(quality::TIMING));
    let (bytes, word) = entropy.read(0, 0, true, no_fresh).expect("weak output allowed");
    assert_ne!(bytes, [0; BYTES]);
    assert_eq!(word & quality::SEEDED, 0, "weak output says it is weak");
    let totals = entropy.totals();
    assert_eq!((totals.refused, totals.weak, totals.reads), (1, 1, 1));
}

#[test]
fn credit_seeds_at_256_bits_and_stays() {
    let entropy = Entropy::new();
    entropy.mix(quality::FIRMWARE, &[9; 16], 128);
    assert!(!entropy.seeded());
    // A source cannot vouch for more than eight bits a byte.
    entropy.mix(quality::DEVICE_TREE, &[9; 8], 1000);
    assert!(!entropy.seeded(), "8 bytes gave more than 64 bits");
    entropy.mix(quality::CPU_GENERATOR, &[9; 8], 64);
    assert!(entropy.seeded());
    let want = quality::SEEDED | quality::FIRMWARE | quality::DEVICE_TREE | quality::CPU_GENERATOR;
    assert_eq!(entropy.quality(), want);
    let (_, word) = entropy.read(3, 0, false, no_fresh).expect("seeded");
    // The read's own reseed adds the time.
    assert_eq!(word, want | quality::TIMING);
    entropy.reseed(1);
    assert!(entropy.seeded(), "a reseed with no credit does not unseed");
    assert_eq!(entropy.totals().credited, 256);
}

#[test]
fn uncredited_input_never_seeds() {
    let entropy = Entropy::new();
    for _ in 0..100 {
        entropy.mix(quality::UNCREDITED, &[0xaa; 32], 0);
        entropy.mix(quality::TIMING, &[0xbb; 8], 0);
    }
    entropy.reseed(5);
    assert!(!entropy.seeded());
}

#[test]
fn the_same_inputs_give_the_same_output_and_any_other_input_another() {
    let read = |entropy: &Entropy| entropy.read(0, 0, true, no_fresh).expect("read").0;
    let (a, b) = (seeded(&[1; 32]), seeded(&[1; 32]));
    assert_eq!(read(&a), read(&b), "the generator is a function of its inputs");
    let c = seeded(&[2; 32]);
    assert_ne!(read(&c), read(&seeded(&[1; 32])));
    // An input with no credit still changes what comes out.
    let d = seeded(&[1; 32]);
    d.mix(quality::UNCREDITED, &[0], 0);
    assert_ne!(read(&d), read(&seeded(&[1; 32])));
    // The same bytes from another source, or cut differently, are another
    // input.
    let e = Entropy::new();
    e.mix(quality::FIRMWARE, &[1; 32], SEED_BITS);
    assert_ne!(read(&e), read(&seeded(&[1; 32])));
    let (f, g) = (Entropy::new(), Entropy::new());
    f.mix(quality::TIMING, &[1, 2], 0);
    f.mix(quality::TIMING, &[3], 0);
    g.mix(quality::TIMING, &[1], 0);
    g.mix(quality::TIMING, &[2, 3], 0);
    assert_ne!(read(&f), read(&g));
}

#[test]
fn cores_and_reads_never_repeat() {
    let entropy = seeded(&[3; 32]);
    let mut seen = std::collections::HashSet::new();
    for round in 0..50 {
        for core in 0..4 {
            let (bytes, _) = entropy.read(core, round, false, no_fresh).expect("seeded");
            assert!(seen.insert(bytes), "an output came twice");
        }
    }
    let totals = entropy.totals();
    assert_eq!(totals.reads, 200);
    assert_eq!(totals.rekeys, 4, "a core takes the shared lock once a base key");
}

/// Fast key erasure: the key that made an output is gone when the output is
/// handed over, and the key that is left does not give it.
#[test]
fn the_key_is_erased_by_every_read() {
    let entropy = seeded(&[4; 32]);
    entropy.read(0, 0, false, no_fresh).expect("seeded");
    let before = entropy.key_of(0);
    let (out, _) = entropy.read(0, 0, false, no_fresh).expect("seeded");
    let after = entropy.key_of(0);
    assert_ne!(before, after);
    assert_ne!(out, after);
    // The output was the second half of the old key's block, and the new key
    // its first half.
    let block = chacha20_block(&before, 0, [0; 3]);
    assert_eq!((&block[..32], &block[32..]), (&after[..], &out[..]));
    assert!(!chacha20_block(&after, 0, [0; 3]).windows(32).any(|w| w == out));
}

#[test]
fn a_reseed_is_done_when_due_by_one_reader_and_rekeys_every_core() {
    let entropy = seeded(&[5; 32]);
    let fresh = std::cell::Cell::new(0);
    let read = |core, now| {
        entropy
            .read(core, now, false, |e| {
                fresh.set(fresh.get() + 1);
                e.mix(quality::CPU_SEED, &[fresh.get() as u8; 32], 256);
            })
            .expect("seeded")
            .0
    };
    // The first read reseeds; no other does until the first interval is over.
    read(0, 1000);
    read(1, 2000);
    read(0, RESEED_FIRST_NS);
    assert_eq!(fresh.get(), 1);
    read(1, 1000 + RESEED_FIRST_NS);
    assert_eq!(fresh.get(), 2);
    let rekeys = entropy.totals().rekeys;
    read(0, 1001 + RESEED_FIRST_NS);
    assert_eq!(entropy.totals().rekeys, rekeys + 1, "core 0 took the new base key");
    // Later the interval is the full one.
    let late = 10 * RESEED_NS;
    read(0, late);
    assert_eq!(fresh.get(), 3);
    read(0, late + RESEED_NS - 1);
    assert_eq!(fresh.get(), 3);
    read(0, late + RESEED_NS);
    assert_eq!(fresh.get(), 4);
}

/// A reseed from a pool the attacker knows all of leaves the output unknown
/// to them: the old base key goes into the new one.
#[test]
fn a_reseed_keeps_what_the_base_key_had() {
    let (a, b) = (seeded(&[6; 32]), seeded(&[7; 32]));
    for entropy in [&a, &b] {
        // The pools are now alike: both start again from their own seed, so
        // make them alike by force of a second, known, seeding.
        entropy.read(0, 0, false, no_fresh).expect("seeded");
    }
    a.reseed(99);
    b.reseed(99);
    assert_ne!(
        a.read(0, 100, false, no_fresh).expect("seeded").0,
        b.read(0, 100, false, no_fresh).expect("seeded").0
    );
}

/// Not a proof of anything: a generator that is badly broken (a stuck bit, a
/// short cycle, a repeated block) fails these, and one that is subtly weak
/// passes. The input is fixed, so the test cannot flake.
#[test]
fn output_passes_monobit_and_chi_square() {
    let entropy = seeded(&[8; 32]);
    let mut counts = [0u64; 256];
    let mut ones = 0u64;
    const READS: u64 = 2048;
    for i in 0..READS {
        let (bytes, _) = entropy.read((i % 3) as usize, i, false, no_fresh).expect("seeded");
        for byte in bytes {
            counts[byte as usize] += 1;
            ones += u64::from(byte.count_ones());
        }
    }
    let bytes = READS * BYTES as u64;
    let bits = (8 * bytes) as f64;
    // Within four standard deviations of half.
    assert!((ones as f64 - bits / 2.0).abs() < 4.0 * bits.sqrt() / 2.0, "{ones} ones in {bits} bits");
    let expected = bytes as f64 / 256.0;
    let chi: f64 = counts.iter().map(|&c| (c as f64 - expected).powi(2) / expected).sum();
    // 255 degrees of freedom: mean 255, standard deviation about 22.6.
    assert!((160.0..350.0).contains(&chi), "chi-square {chi}");
}

const ENTROPY: u64 = 0;
const CLOCK: u64 = 1;
const READ_ONLY: u64 = 2;
const WRITE_ONLY: u64 = 3;
const CLOCK_READ_ONLY: u64 = 4;

/// A program holding the generator with every right, the clock with read and
/// write, and weaker capabilities to each.
fn world() -> (Rig, usize) {
    let mut rig = Rig::new(1024);
    let entropy = rig.service(Service::Entropy);
    let clock = rig.service(Service::WallClock);
    let budget = rig.budget(64);
    let p = rig.spawn(
        &[
            (entropy, rights::READ | rights::WRITE | rights::CONTROL),
            (clock, rights::READ | rights::WRITE),
            (entropy, rights::READ),
            (entropy, rights::WRITE),
            (clock, rights::READ),
        ],
        budget,
    );
    (rig, p)
}

fn add(length: u64, credit: u64) -> u64 {
    length | credit << abi::entropy::CREDIT_SHIFT
}

#[test]
fn entropy_read_needs_the_capability_the_right_and_a_seed() {
    let (mut rig, p) = world();
    assert_eq!(rig.call(p, call::ENTROPY_READ, [9, 0, 0, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::ENTROPY_READ, [CLOCK, 0, 0, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(
        rig.call(p, call::ENTROPY_READ, [BUDGET_SLOT as u64, 0, 0, 0]),
        failed(status::NO_CAPABILITY)
    );
    assert_eq!(rig.call(p, call::ENTROPY_READ, [WRITE_ONLY, 0, 0, 0]), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call(p, call::ENTROPY_READ, [ENTROPY, 2, 0, 0]), failed(status::INVALID));
    // Not seeded: refused, with the quality word, and no bytes.
    let Outcome::Reply([refused, word, _]) = rig.call(p, call::ENTROPY_READ, [READ_ONLY, 0, 0, 0])
    else {
        panic!("the call waited");
    };
    assert_eq!((refused, word & quality::SEEDED), (status::NOT_READY, 0));
    assert_eq!(rig.answer(p)[2..], [0; 6]);
    // Weak output, if asked for.
    let weak = rig.ok(p, call::ENTROPY_READ, [READ_ONLY, abi::entropy::ALLOW_WEAK, 0, 0]);
    assert_eq!(weak[1] & quality::SEEDED, 0);
    assert_ne!(rig.answer(p)[2..6], [0; 4]);
    assert_eq!(rig.answer(p)[6..], [0; 2]);
    rig.check();
}

#[test]
fn entropy_add_mixes_and_credits_only_with_control() {
    let (mut rig, p) = world();
    let words = |length, credit| [0, add(length, credit), 1, 2, 3, 4, 0, 0];
    let call = |rig: &mut Rig, slot, length, credit| {
        let mut args = words(length, credit);
        args[0] = slot;
        rig.call8(p, call::ENTROPY_ADD, args)
    };
    assert_eq!(call(&mut rig, READ_ONLY, 32, 0), failed(status::NOT_PERMITTED));
    assert_eq!(call(&mut rig, WRITE_ONLY, 32, 1), failed(status::NOT_PERMITTED));
    assert_eq!(call(&mut rig, CLOCK, 32, 0), failed(status::NO_CAPABILITY));
    assert_eq!(call(&mut rig, ENTROPY, 33, 0), failed(status::INVALID));
    assert_eq!(call(&mut rig, ENTROPY, 4, 33), failed(status::INVALID));
    // Without credit anyone with the write right may add, and it does not seed.
    for _ in 0..20 {
        assert_eq!(call(&mut rig, WRITE_ONLY, 32, 0), failed(status::OK));
    }
    assert!(!rig.scheduler.entropy().seeded());
    assert_eq!(rig.call(p, call::ENTROPY_READ, [ENTROPY, 0, 0, 0]), Outcome::Reply([status::NOT_READY, quality::UNCREDITED | quality::TIMING, 0]));
    // With it, 32 bytes seed.
    assert_eq!(call(&mut rig, ENTROPY, 32, 256), failed(status::OK));
    let read = rig.ok(p, call::ENTROPY_READ, [READ_ONLY, 0, 0, 0]);
    assert_eq!(read[1], quality::SEEDED | quality::DRIVER | quality::UNCREDITED | quality::TIMING);
    let first = rig.answer(p);
    rig.ok(p, call::ENTROPY_READ, [READ_ONLY, 0, 0, 0]);
    assert_ne!(first[2..6], rig.answer(p)[2..6]);
    rig.check();
}

#[test]
fn a_derived_capability_has_no_more_than_it_kept() {
    let (mut rig, p) = world();
    let [_, reader, _] = rig.ok(p, call::DERIVE, [ENTROPY, rights::READ, 0, 0]);
    let mut args = [reader, add(8, 0), 0, 0, 0, 0, 0, 0];
    assert_eq!(rig.call8(p, call::ENTROPY_ADD, args), failed(status::NOT_PERMITTED));
    args[0] = ENTROPY;
    assert_eq!(rig.call8(p, call::ENTROPY_ADD, args), failed(status::OK));
    rig.ok(p, call::ENTROPY_READ, [reader, abi::entropy::ALLOW_WEAK, 0, 0]);
    // Deleting and revoking a service capability frees nothing of the kernel's.
    rig.ok(p, call::DELETE, [reader, 0, 0, 0]);
    rig.ok(p, call::REVOKE, [ENTROPY, 0, 0, 0]);
    rig.ok(p, call::DELETE, [ENTROPY, 0, 0, 0]);
    rig.ok(p, call::ENTROPY_READ, [READ_ONLY, abi::entropy::ALLOW_WEAK, 0, 0]);
    rig.check();
}

#[test]
fn a_time_set_with_its_source_says_how_good_it_is() {
    use abi::time::{BOUND_UNKNOWN, ZONE_CLEAR, standing, zone_word};
    let (mut rig, p) = world();
    let time = EARLIEST + 1_000_000_000;
    let (hour, west) = (zone_word(60), zone_word(-300));
    let from = |slot, wall, source, bound, zone| [slot, wall, source, bound, zone, 0, 0, 0];
    let set = call::TIME_SET_FROM;
    // No time, so no zone to keep beside one.
    assert_eq!(rig.call8(p, set, from(CLOCK, 0, 0, 0, hour)), failed(status::NOT_READY));
    rig.advance(5_000);
    let [_, now, _] = rig.ok(p, call::CLOCK, [0; 4]);
    assert!(rig.scheduler.wall_clock().start(source::CMOS, time, now, standing::CONFIRMED));
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    assert_eq!(rig.answer(p)[5..], [BOUND_UNKNOWN, 0, standing::CONFIRMED]);
    // The zone alone: no step, and what the reading rests on stays.
    assert_eq!(rig.call8(p, set, from(CLOCK, 0, 0, 0, hour)), failed(status::OK));
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    assert_eq!(rig.answer(p)[3], source::CMOS);
    assert_eq!(rig.answer(p)[5..], [BOUND_UNKNOWN, hour, standing::CONFIRMED]);

    // The write right, the sources a program may name, and nothing else.
    let refused = from(CLOCK_READ_ONLY, time, source::NETWORK, 1, 0);
    assert_eq!(rig.call8(p, set, refused), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call8(p, set, from(CLOCK_READ_ONLY, 0, 0, 0, hour)), failed(status::NOT_PERMITTED));
    for bad in [source::NONE, source::FIRMWARE, source::CMOS, source::PL031, 8] {
        assert_eq!(rig.call8(p, set, from(CLOCK, time, bad, 0, 0)), failed(status::INVALID));
    }
    for bad in [
        from(CLOCK, EARLIEST - 1, source::NETWORK, 1, 0),
        from(CLOCK, time, source::NETWORK, 1, 2),
        from(CLOCK, time, source::NETWORK, 1, zone_word(1441)),
        from(CLOCK, 0, source::SET, 0, hour),
        from(CLOCK, 0, 0, 0, 0),
        [CLOCK, time, source::NETWORK, 1, 0, 1, 0, 0],
        [CLOCK, time, source::NETWORK, 1, 0, 0, 1, 0],
        [CLOCK, time, source::NETWORK, 1, 0, 0, 0, 1],
    ] {
        assert_eq!(rig.call8(p, set, bad), failed(status::INVALID));
    }

    // A network time: its bound grows with age, the zone stays, the boot's
    // standing is gone.
    assert_eq!(rig.call8(p, set, from(CLOCK, time, source::NETWORK, 300_000_000, 0)), failed(status::OK));
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    let first = rig.answer(p);
    assert_eq!(first[3], source::NETWORK | 1 << abi::time::STEPS_SHIFT);
    assert_eq!(first[6..], [hour, standing::NONE]);
    rig.advance(20_000_000);
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    let later = rig.answer(p);
    assert!(later[5] > first[5]);
    assert!((later[5] - first[5]).abs_diff((later[2] - first[2]) / abi::time::BOUND_GROWTH) <= 1);

    // A zone can be taken away, but not from a time that rests on it.
    assert_eq!(rig.call8(p, set, from(CLOCK, 0, 0, 0, ZONE_CLEAR)), failed(status::OK));
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    assert_eq!(rig.answer(p)[6], 0);
    assert_eq!(rig.call8(p, set, from(CLOCK, time, source::ZONE, 0, 0)), failed(status::INVALID));
    assert_eq!(rig.call8(p, set, from(CLOCK, time, source::ZONE, 0, west)), failed(status::OK));
    assert_eq!(rig.call8(p, set, from(CLOCK, 0, 0, 0, ZONE_CLEAR)), failed(status::INVALID));
    assert_eq!(rig.call8(p, set, from(CLOCK, 0, 0, 0, hour)), failed(status::INVALID));
    // The old call says nothing of how good the time is, and keeps the zone.
    rig.ok(p, call::TIME_SET, [CLOCK, time, 0, 0]);
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    let old = rig.answer(p);
    assert_eq!(old[3] & abi::time::SOURCE_MASK, source::SET);
    assert_eq!(old[5..], [BOUND_UNKNOWN, west, standing::NONE]);
    rig.check();
}

#[test]
fn the_wall_clock_follows_the_monotonic_clock_until_it_is_set() {
    let (mut rig, p) = world();
    assert_eq!(rig.call(p, call::TIME_READ, [CLOCK, 0, 0, 0]), failed(status::NOT_READY));
    assert_eq!(rig.call(p, call::TIME_READ, [ENTROPY, 0, 0, 0]), failed(status::NO_CAPABILITY));
    rig.advance(5_000);
    let [_, now, _] = rig.ok(p, call::CLOCK, [0; 4]);
    let boot = EARLIEST + 1_000_000_000;
    assert!(rig.scheduler.wall_clock().start(source::PL031, boot + now, now, 0));
    rig.ok(p, call::TIME_READ, [CLOCK_READ_ONLY, 0, 0, 0]);
    let [_, wall, monotonic, info, at_boot, ..] = rig.answer(p);
    assert_eq!((wall - monotonic, info, at_boot), (boot, source::PL031, boot));
    rig.advance(7_000_000);
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    let later = rig.answer(p);
    assert_eq!(later[1] - wall, later[2] - monotonic, "both clocks moved alike");
    assert!(later[2] - monotonic >= 7_000_000);

    // Setting needs the write right, and a time that can be.
    let next = boot + 3_600_000_000_000;
    assert_eq!(rig.call(p, call::TIME_SET, [CLOCK_READ_ONLY, next, 0, 0]), failed(status::NOT_PERMITTED));
    assert_eq!(rig.call(p, call::TIME_SET, [READ_ONLY, next, 0, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::TIME_SET, [CLOCK, EARLIEST - 1, 0, 0]), failed(status::INVALID));
    rig.ok(p, call::TIME_SET, [CLOCK, next, 0, 0]);
    rig.ok(p, call::TIME_READ, [CLOCK_READ_ONLY, 0, 0, 0]);
    let [_, wall, monotonic, info, at_boot, ..] = rig.answer(p);
    assert!(wall >= next && wall - next < 1_000_000, "set, and a little later");
    assert_eq!(info, source::SET | 1 << abi::time::STEPS_SHIFT);
    assert_eq!(at_boot, wall - monotonic);
    // The clock can be put back, which counts as another step; the monotonic
    // clock does not notice.
    rig.ok(p, call::TIME_SET, [CLOCK, boot, 0, 0]);
    rig.ok(p, call::TIME_READ, [CLOCK, 0, 0, 0]);
    let back = rig.answer(p);
    assert!(back[1] < wall && back[2] >= monotonic);
    assert_eq!(back[3] >> abi::time::STEPS_SHIFT, 2);
    assert_eq!(rig.scheduler.wall_clock().reads(), 4);
    rig.check();
}

#[test]
fn a_clock_that_lost_its_battery_is_no_clock() {
    let clock = WallClock::new();
    assert!(!clock.start(source::CMOS, 946_684_800_000_000_000, 5, 0));
    assert_eq!(clock.read(10), None);
    assert!(clock.start(source::CMOS, EARLIEST, 5, 0));
    assert_eq!(clock.read(10).map(|r| r.wall), Some(EARLIEST + 5));
}

fn civil(year: u32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> Option<u64> {
    Civil { year, month, day, hour, minute, second }.unix_seconds()
}

/// The expected values are Python's `calendar.timegm`.
#[test]
fn civil_dates_become_unix_seconds() {
    assert_eq!(civil(1970, 1, 1, 0, 0, 0), Some(0));
    assert_eq!(civil(2000, 3, 1, 0, 0, 0), Some(951_868_800));
    assert_eq!(civil(2024, 2, 29, 12, 34, 56), Some(1_709_210_096));
    assert_eq!(civil(2026, 12, 15, 8, 0, 0), Some(1_797_321_600));
    assert_eq!(civil(2100, 3, 1, 0, 0, 0), Some(4_107_542_400));
    assert_eq!(civil(9999, 12, 31, 23, 59, 59), Some(253_402_300_799));
    assert_eq!(civil(2024, 1, 1, 0, 0, 0).map(|s| s * 1_000_000_000), Some(EARLIEST));
    // A leap second reads as the second before it.
    assert_eq!(civil(2016, 12, 31, 23, 59, 60), civil(2016, 12, 31, 23, 59, 59));
    for bad in [
        civil(1969, 12, 31, 0, 0, 0),
        civil(2023, 2, 29, 0, 0, 0),
        civil(2100, 2, 29, 0, 0, 0),
        civil(2024, 13, 1, 0, 0, 0),
        civil(2024, 0, 1, 0, 0, 0),
        civil(2024, 4, 31, 0, 0, 0),
        civil(2024, 4, 0, 0, 0, 0),
        civil(2024, 4, 1, 24, 0, 0),
        civil(2024, 4, 1, 0, 60, 0),
        civil(2024, 4, 1, 0, 0, 61),
    ] {
        assert_eq!(bad, None);
    }
}

proptest! {
    /// Against counting the days one year and one month at a time.
    #[test]
    fn civil_dates_agree_with_counting(
        year in 1970u32..2400, month in 1u32..=12, day in 1u32..=28,
        hour in 0u32..24, minute in 0u32..60, second in 0u32..60,
    ) {
        let leap = |y: u32| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let mut days = 0u64;
        for y in 1970..year {
            days += if leap(y) { 366 } else { 365 };
        }
        for m in 1..month {
            days += match m {
                2 => if leap(year) { 29 } else { 28 },
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
        }
        days += u64::from(day - 1);
        let want = days * 86_400 + u64::from(hour * 3600 + minute * 60 + second);
        prop_assert_eq!(civil(year, month, day, hour, minute, second), Some(want));
    }
}

/// The loop of `user::entropy::fill` and `fill_weak`, as the library builds
/// it: the file has no dependency but `abi`.
#[path = "../../../rt/src/entropy/fill.rs"]
mod fill;

#[test]
fn a_buffer_filled_across_seeding_is_weak() {
    // The generator is seeded between the first call and the second.
    let entropy = Entropy::new();
    let mut calls = 0;
    let mut out = [0u8; 80];
    let word = fill::fill_from(&mut out, || {
        if calls == 1 {
            entropy.mix(quality::DRIVER, &[7; 32], 256);
        }
        calls += 1;
        entropy.read(0, 1, true, no_fresh).map_err(|_| ())
    })
    .expect("weak output is allowed");
    assert_eq!(calls, 3);
    assert!(entropy.seeded());
    // The last call said seeded; the buffer is not.
    assert_eq!(word & quality::SEEDED, 0);
    // Every source any call named is there.
    assert_ne!(word & quality::DRIVER, 0);
    assert_ne!(word & quality::TIMING, 0);
    assert!(out[..32] != out[32..64] && out[64..] != [0; 16]);

    // Seeded throughout: seeded.
    let word = fill::fill_from(&mut out, || entropy.read(0, 1, false, no_fresh).map_err(|_| ()));
    assert_ne!(word.expect("seeded") & quality::SEEDED, 0);

    // A refusal ends it with nothing written.
    let unseeded = Entropy::new();
    let mut untouched = [0xaa_u8; 40];
    let refused = fill::fill_from(&mut untouched, || unseeded.read(0, 1, false, no_fresh));
    assert!(refused.is_err());
    assert_eq!(untouched, [0xaa; 40]);
}

#[test]
fn a_firmware_time_past_what_the_clock_can_hold_is_no_time() {
    let at = |year, month, day| Civil { year, month, day, hour: 0, minute: 0, second: 0 };
    // 2554-07-21T23:34:33.709551615 is the last nanosecond of a `u64`.
    let last = Civil { year: 2554, month: 7, day: 21, hour: 23, minute: 34, second: 33 };
    assert_eq!(firmware_time(last, 709_551_615, UNSPECIFIED_ZONE), Some((u64::MAX, false)));
    assert_eq!(firmware_time(last, 709_551_616, UNSPECIFIED_ZONE), None);
    // The year the review named (E3), and the last UEFI allows: no panic, no
    // time.
    assert_eq!(firmware_time(at(2555, 1, 1), 0, UNSPECIFIED_ZONE), None);
    assert_eq!(firmware_time(at(9999, 12, 31), 999_999_999, 0), None);
    // A zone can carry a time over either end.
    assert_eq!(firmware_time(last, 709_551_615, 1), None);
    assert_eq!(firmware_time(at(1970, 1, 1), 0, -1), None);
    assert_eq!(firmware_time(at(1970, 1, 1), 0, 1), Some((60_000_000_000, true)));
    // UTC is the time shown plus the zone; a zone of 0 is a zone.
    let noon = Civil { year: 2026, month: 12, day: 15, hour: 12, minute: 0, second: 0 };
    let utc = noon.unix_seconds().expect("a date") * 1_000_000_000;
    assert_eq!(firmware_time(noon, 5, 0), Some((utc + 5, true)));
    assert_eq!(firmware_time(noon, 5, 300), Some((utc + 5 + 300 * 60_000_000_000, true)));
    assert_eq!(firmware_time(noon, 5, -60), Some((utc + 5 - 3_600_000_000_000, true)));
    // No zone, or one that cannot be: the time shown, not vouched for.
    assert_eq!(firmware_time(noon, 0, UNSPECIFIED_ZONE), Some((utc, false)));
    assert_eq!(firmware_time(noon, 0, 1441), Some((utc, false)));
    assert_eq!(firmware_time(noon, 0, i16::MIN), Some((utc, false)));
    // More nanoseconds than a second has are the last of it.
    assert_eq!(firmware_time(noon, u32::MAX, 0), Some((utc + 999_999_999, true)));
    // Not a date.
    assert_eq!(firmware_time(at(2026, 2, 30), 0, 0), None);

    assert_eq!(nanoseconds(18_446_744_073, 709_551_615), Some(u64::MAX));
    assert_eq!(nanoseconds(18_446_744_074, 0), None);
    assert_eq!(nanoseconds(u64::from(u32::MAX), 0), Some(4_294_967_295_000_000_000));
}

proptest! {
    /// No reading of any clock overflows: whatever the firmware says, the
    /// answer is a time or none.
    #[test]
    fn no_firmware_time_panics(
        year in 0u32..=65535, month in 0u32..=255, day in 0u32..=255, hour in 0u32..=255,
        minute in 0u32..=255, second in 0u32..=255, nanosecond: u32, zone: i16,
    ) {
        let shown = Civil { year, month, day, hour, minute, second };
        if let Some((wall, zoned)) = firmware_time(shown, nanosecond, zone) {
            prop_assert!(shown.unix_seconds().is_some());
            prop_assert_eq!(zoned, (-1440..=1440).contains(&zone));
            prop_assert!(wall / 1_000_000_000 <= 18_446_744_073);
        }
    }
}

/// E4 of `docs/review-entropy-and-queue.md`: credit short of a seed was
/// thrown away by any reseed, and any read, even a refused one, could cause
/// one.
#[test]
fn partial_credit_survives_reads_and_reseeds_while_unseeded() {
    // The review's case: half, a refused read (whose reseed is due), half.
    let e = Entropy::new();
    e.mix(quality::DRIVER, &[1; 16], 128);
    assert!(e.read(0, 0, false, no_fresh).is_err());
    e.mix(quality::DRIVER, &[2; 16], 128);
    assert!(e.seeded());
    assert!(e.read(0, 1, false, no_fresh).is_ok());

    // In pieces of a few bits, with refused reads, weak reads and reseeds
    // falling due between them, and an explicit reseed.
    let e = Entropy::new();
    let mut now = 0;
    for piece in 0..32u8 {
        assert!(!e.seeded(), "seeded after {piece} pieces of 8 bits");
        e.mix(quality::DRIVER, &[piece], 8);
        now += RESEED_NS + 1;
        // Refused until the last piece makes the seed whole.
        assert_eq!(e.read(0, now, false, no_fresh).is_ok(), piece == 31);
        assert!(e.read(1, now, true, no_fresh).is_ok());
        e.reseed(now);
    }
    assert!(e.seeded());
    let totals = e.totals();
    assert_eq!(totals.credited, 256);
    assert_eq!(totals.refused, 31);
    assert_eq!(totals.weak, 31);
    // Before seeding the pool was extracted once, for core 1's first weak
    // key, and no reseed by time extracted it again: core 1 kept that key
    // through 31 rounds. Then the piece that seeded (an extraction), the
    // reseed by time of the read after it, and the explicit one; core 0's
    // first key and core 1's second were made from the seeded base key.
    assert_eq!(totals.reseeds, 4);
    assert_eq!(totals.rekeys, 3);

    // Uncredited input, however much and however often, is still no seed.
    let e = Entropy::new();
    for round in 0..64u64 {
        e.mix(quality::UNCREDITED, &[9; 32], 0);
        e.reseed(round * RESEED_NS);
    }
    e.mix(quality::DRIVER, &[1; 31], 248);
    assert!(!e.seeded());
    e.mix(quality::DRIVER, &[1], 8);
    assert!(e.seeded());
}

/// Once seeded, a reseed still extracts, and credit starts again: seeding is
/// not undone, and the count does not grow without bound.
#[test]
fn a_seeded_generator_still_reseeds_by_time() {
    let e = seeded(&[3; 32]);
    let before = e.totals().reseeds;
    assert!(e.read(0, 0, false, no_fresh).is_ok());
    assert_eq!(e.totals().reseeds, before + 1);
    let key = e.key_of(0);
    assert!(e.read(0, RESEED_NS, false, no_fresh).is_ok());
    assert_eq!(e.totals().reseeds, before + 2);
    assert_eq!(e.totals().rekeys, 2);
    assert_ne!(e.key_of(0), key);
}

/// E5: the wipes are writes, and what they wipe is zero after them.
#[test]
fn wipes_zero_what_they_are_given() {
    let mut bytes = [0xa5u8; 67];
    wipe(&mut bytes[1..66]);
    assert_eq!((bytes[0], bytes[66]), (0xa5, 0xa5));
    assert!(bytes[1..66].iter().all(|&b| b == 0));
    let mut words = [0xdead_beefu32; 16];
    wipe_words(&mut words[..15]);
    assert_eq!(words[15], 0xdead_beef);
    assert!(words[..15].iter().all(|&w| w == 0));
    let mut registers = [u64::MAX; 8];
    wipe_registers(&mut registers);
    assert_eq!(registers, [0; 8]);
    wipe(&mut []);
    // The scrub returns, and is under a page.
    scrub_stack();
    assert!(SCRUB_BYTES >= 1024 && SCRUB_BYTES < 4096 && SCRUB_BYTES % 8 == 0);
}

/// An address just under the caller's frame: where the frame of the next
/// function it calls will start.
#[cfg(not(miri))]
#[inline(never)]
fn stack_here() -> usize {
    let marker = 0u8;
    core::hint::black_box(&marker as *const u8) as usize
}

/// Whether `needle` is in the `depth` bytes of stack under `top`: what calls
/// that have returned left there. Reads memory no object owns, which only a
/// test may do.
#[cfg(not(miri))]
#[inline(never)]
fn left_on_the_stack(needle: &[u8], top: usize, depth: usize) -> bool {
    let mut at = top - depth;
    while at + needle.len() <= top {
        let mut same = true;
        for (i, &byte) in needle.iter().enumerate() {
            // SAFETY: not sound by the language's rules (the bytes belong to
            // no live object, or to this frame); on the host it reads this
            // thread's own stack, which is mapped: the calls under test have
            // just used it. The test is skipped under Miri, which would
            // rightly refuse.
            same &= unsafe { core::ptr::read_volatile((at + i) as *const u8) } == byte;
        }
        if same {
            return true;
        }
        at += 1;
    }
    false
}

/// E5: after a read, the stack it used holds neither the bytes given nor the
/// key that gave them nor the key kept; and the same search does find a key
/// left by a call that is not scrubbed after, and does not once it is
/// scrubbed, so the search can find something and the scrub removes it.
///
/// What this shows is limited. The search is for 32 bytes together, so it
/// does not see a key spilled a word at a time; on the machine this was
/// written on, the read passes with the named wipes alone. Only what lies
/// within `SCRUB_BYTES` is looked at, and this build is the host's, not the
/// kernel's: that the release kernel has the wipes and the scrubs, and that
/// its calls stay within the scrub, is `scripts/check-wipe.py`'s to check.
#[cfg(not(miri))]
#[test]
fn a_read_leaves_no_key_or_output_on_the_stack() {
    // The key is left 512 bytes and more down, clear of the frame of the
    // search itself, which runs where these calls ran.
    #[inline(never)]
    fn careless(key: &[u8; 32], block: &mut [u8; 64]) {
        let mut spacer = [0u8; 512];
        core::hint::black_box(&mut spacer);
        leaves_a_copy(key, block);
        core::hint::black_box(&mut spacer);
    }
    #[inline(never)]
    fn leaves_a_copy(key: &[u8; 32], block: &mut [u8; 64]) {
        let mut copy = core::hint::black_box(*key);
        crate::entropy::chacha20_block(core::hint::black_box(&copy), 0, [0; 3], block);
        core::hint::black_box(&mut copy);
    }
    let top = stack_here();
    let reach = SCRUB_BYTES - 64;
    let key = *b"a key that must not be left here";
    let mut block = [0; 64];
    careless(&key, &mut block);
    assert!(left_on_the_stack(&key, top, reach), "the search does not find what is there");
    careless(&key, &mut block);
    scrub_stack();
    assert!(!left_on_the_stack(&key, top, reach), "the scrub left the key");

    // What the next read will use and give, worked out first, and what that
    // left on the stack scrubbed.
    let entropy = seeded(&[5; 32]);
    let mut out = [0; BYTES];
    entropy.read_into(0, 0, false, no_fresh, &mut out).expect("seeded");
    let old = entropy.key_of(0);
    let expected = chacha20_block(&old, 0, [0; 3]);
    scrub_stack();
    entropy.read_into(0, 0, false, no_fresh, &mut out).expect("seeded");
    // Looked for at once: nothing runs between that could leave them there.
    let found_old = left_on_the_stack(&old, top, reach);
    let found_new = left_on_the_stack(&expected[..32], top, reach);
    let found_out = left_on_the_stack(&expected[32..], top, reach);
    assert_eq!(out, expected[32..]);
    assert_eq!(entropy.key_of(0), expected[..32]);
    assert!(!found_old, "the key that gave the output was left on the stack");
    assert!(!found_new, "the new key was left on the stack");
    assert!(!found_out, "the output was left on the stack");
}

/// The Intel CPUs whose `RDRAND` and `RDSEED` another core can see, by Linux's
/// list: each of them, and its neighbours that are not on it.
#[test]
fn cpus_whose_random_numbers_other_cores_see() {
    let listed = [
        0x3a, 0x3c, 0x3d, 0x45, 0x46, 0x47, 0x4e, 0x5e, 0x7e, 0x8a, 0x8e, 0x96, 0x9c, 0x9e, 0xa5, 0xa6,
    ];
    for model in 0..=0xff {
        assert_eq!(cpu_values_exposed(6, model, 1), listed.contains(&model), "model {model:#x}");
        assert!(!cpu_values_exposed(5, model, 1) && !cpu_values_exposed(15, model, 1), "another family, {model:#x}");
    }
    // The first Comet Lake for laptops is not affected; every stepping of the others is.
    assert!(!cpu_values_exposed(6, 0xa6, 0));
    for model in listed {
        assert!(model == 0xa6 || (0..16).all(|stepping| cpu_values_exposed(6, model, stepping)));
    }
}

/// E6: what the boot code asks of a firmware or device-tree seed before it
/// credits it.
#[test]
fn a_boot_seed_that_is_all_one_value_is_no_seed() {
    // What a firmware that filled nothing, a seed zeroed in place and a
    // consumed `kaslr-seed` look like.
    assert!(all_one_value(&[]));
    assert!(all_one_value(&[0; 32]));
    assert!(all_one_value(&[0; 8]));
    assert!(all_one_value(&[0xff; 64]));
    assert!(all_one_value(&[0x5a]));
    // Any byte that differs makes it a seed, wherever it is.
    for at in 0..32 {
        let mut seed = [0u8; 32];
        seed[at] = 1;
        assert!(!all_one_value(&seed), "byte {at}");
    }
    assert!(!all_one_value(b"thirty-two bytes from a firmware"));
    // As the boot code uses it: a real seed is credited in full and seeds; a
    // refused one is not mixed, and the generator says it is not seeded.
    let credit = |seed: &[u8]| {
        let entropy = Entropy::new();
        if !all_one_value(seed) {
            entropy.mix(quality::FIRMWARE, seed, 8 * seed.len() as u64);
        }
        (entropy.seeded(), entropy.quality() & quality::FIRMWARE != 0)
    };
    assert_eq!(credit(b"thirty-two bytes from a firmware"), (true, true));
    assert_eq!(credit(&[0; 32]), (false, false));
}

/// E7: a reading is the time and the step count of one moment, whatever a
/// setter on another thread is doing; and the count counts every set.
#[test]
fn readings_pair_the_time_with_its_step_count_while_the_clock_is_set() {
    let clock = WallClock::new();
    assert!(clock.start(source::PL031, EARLIEST, 0, 0));
    let second = 1_000_000_000;
    let sets = if cfg!(miri) { 200u64 } else { 20_000 };
    // Every word of step `n` says `n`: any other pairing is two moments.
    let growth = abi::time::BOUND_GROWTH;
    let zone = |step: u64| abi::time::zone_word((step % 1000) as i16);
    let late = 1 << 40;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for step in 1..=sets {
                let at = step * growth;
                let wall = EARLIEST + step * second + at;
                assert!(clock.set_from(wall, at, source::NETWORK, step * 1000, zone(step)));
            }
        });
        for _ in 0..2 {
            scope.spawn(|| {
                let mut last = 0;
                while last < sets {
                    let reading = clock.read(late).expect("started");
                    let steps = reading.info >> abi::time::STEPS_SHIFT;
                    assert_eq!(reading.boot, EARLIEST + steps * second);
                    assert_eq!(reading.wall, reading.boot + late);
                    if steps != 0 {
                        assert_eq!(reading.bound, steps * 1000 + late / growth - steps);
                        assert_eq!(reading.zone, zone(steps));
                    }
                    assert!(steps >= last, "the count went back");
                    last = steps;
                }
            });
        }
    });
    assert_eq!(clock.steps(), sets);
}

#[test]
fn the_clock_is_not_set_to_a_time_it_could_not_carry() {
    let clock = WallClock::new();
    assert!(!clock.set(LATEST, 0));
    assert!(!clock.set(u64::MAX, 0));
    assert!(!clock.set(EARLIEST - 1, 0));
    assert_eq!(clock.read(0), None);
    assert_eq!(clock.steps(), 0);
    assert!(clock.set(LATEST - 1, 5));
    // The reading moves on from there, and does not saturate for centuries.
    let reading = clock.read(1_000_000_000).expect("set");
    assert_eq!(reading.wall, LATEST - 1 - 5 + 1_000_000_000);
    assert_eq!(reading.info, source::SET | 1 << abi::time::STEPS_SHIFT);
    // Through the call: `INVALID`, and the count is not moved.
    let (mut rig, p) = world();
    assert_eq!(rig.call(p, call::TIME_SET, [CLOCK, u64::MAX, 0, 0]), failed(status::INVALID));
    assert_eq!(rig.call(p, call::TIME_SET, [CLOCK, LATEST, 0, 0]), failed(status::INVALID));
    let args = [CLOCK, LATEST, source::NETWORK, 1, 0, 0, 0, 0];
    assert_eq!(rig.call8(p, call::TIME_SET_FROM, args), failed(status::INVALID));
    assert_eq!(rig.scheduler.wall_clock().steps(), 0);
    rig.check();
    // A bound as large as there is stays there.
    assert!(clock.set_from(EARLIEST, 0, source::NETWORK, u64::MAX - 1, 0));
    assert_eq!(clock.read(1 << 40).expect("set").bound, u64::MAX);
}

/// E8: what a PC's boot time rests on. The firmware's time is the CMOS
/// clock's own, so agreement shows nothing unless the firmware gave a zone.
#[test]
fn the_cmos_clock_is_confirmed_only_by_a_firmware_time_with_a_zone() {
    let wall = EARLIEST + 86_400_000_000_000;
    let minute = 60_000_000_000;
    // The firmware read its time at 1 s on the monotonic clock; the CMOS
    // clock is read a minute later.
    let (at, now) = (1_000_000_000, 61_000_000_000);
    let cmos = Some((wall + minute, now));

    // The same time and a zone: confirmed, and the fresher reading is used.
    let chosen = pc_boot_time(Some((wall, at, true)), cmos);
    assert_eq!(chosen, Some((source::CMOS, wall + minute, now, Standing::Confirmed)));
    assert!(Standing::Confirmed.note().contains("confirmed") && !Standing::Confirmed.note().contains("unconfirmed"));
    // The same time and no zone (what most firmware gives): the CMOS clock,
    // and nothing is said to be confirmed.
    let chosen = pc_boot_time(Some((wall, at, false)), cmos);
    assert_eq!(chosen, Some((source::CMOS, wall + minute, now, Standing::Unconfirmed)));
    assert_eq!(Standing::Unconfirmed.note(), ", taken to be UTC: unconfirmed (firmware gave no zone)");
    // A clock kept in local time, two hours from the firmware's UTC: the
    // firmware's time, and the log says the clock does not agree.
    let local = Some((wall + minute - 7_200_000_000_000, now));
    assert_eq!(pc_boot_time(Some((wall, at, true)), local), Some((source::FIRMWARE, wall, at, Standing::DisagreesZoned)));
    assert_eq!(
        pc_boot_time(Some((wall, at, false)), local),
        Some((source::FIRMWARE, wall, at, Standing::DisagreesUnzoned))
    );
    // The edge of agreement, either side.
    for (off, agrees) in [(AGREE_NS, true), (AGREE_NS + 1, false)] {
        for cmos in [(wall + minute + off, now), (wall + minute - off, now)] {
            let (from, ..) = pc_boot_time(Some((wall, at, true)), Some(cmos)).expect("a time");
            assert_eq!(from == source::CMOS, agrees);
        }
    }
    // One of the two only.
    assert_eq!(pc_boot_time(None, cmos), Some((source::CMOS, wall + minute, now, Standing::CmosAlone)));
    assert_eq!(pc_boot_time(Some((wall, at, true)), None), Some((source::FIRMWARE, wall, at, Standing::FirmwareZoned)));
    assert_eq!(
        pc_boot_time(Some((wall, at, false)), None),
        Some((source::FIRMWARE, wall, at, Standing::FirmwareUnzoned))
    );
    assert_eq!(pc_boot_time(None, None), None);
    // No standing but `Confirmed` says "confirmed" without "un".
    for standing in [
        Standing::CmosAlone,
        Standing::Unconfirmed,
        Standing::FirmwareZoned,
        Standing::FirmwareUnzoned,
        Standing::DisagreesZoned,
        Standing::DisagreesUnzoned,
    ] {
        assert!(!standing.note().replace("unconfirmed", "").contains("confirmed"), "{standing:?}");
    }
    // Nothing overflows at the ends.
    assert!(pc_boot_time(Some((u64::MAX, 0, false)), Some((0, u64::MAX))).is_some());
    assert!(pc_boot_time(Some((0, u64::MAX, true)), Some((u64::MAX, 0))).is_some());
}

/// Nit 3 of the review: what `ENTROPY_ADD` does not take must be zero, so
/// that it can be given a meaning later.
#[test]
fn entropy_add_refuses_anything_in_what_it_does_not_take() {
    let (mut rig, p) = world();
    let mut call = |length, words: [u64; 6]| {
        let [a, b, c, d, e, f] = words;
        let outcome = rig.call8(p, call::ENTROPY_ADD, [ENTROPY, add(length, 0), a, b, c, d, e, f]);
        (outcome, rig.scheduler.entropy().totals().mixed)
    };
    let (ok, invalid) = (failed(status::OK), failed(status::INVALID));
    // The four bytes asked for, and nothing after them.
    assert_eq!(call(4, [0xffff_ffff, 0, 0, 0, 0, 0]), (ok, 1));
    // A bit in the fifth byte, in the last byte, and in each word after.
    assert_eq!(call(4, [0x1_ffff_ffff, 0, 0, 0, 0, 0]), (invalid, 1));
    assert_eq!(call(4, [0xffff_ffff, 0, 0, 1 << 63, 0, 0]), (invalid, 1));
    assert_eq!(call(32, [1, 2, 3, 4, 1, 0]), (invalid, 1));
    assert_eq!(call(32, [1, 2, 3, 4, 0, 1]), (invalid, 1));
    assert_eq!(call(32, [1, 2, 3, u64::MAX, 0, 0]), (ok, 2));
    // No bytes is a call like any other: the capability is checked, and the
    // words must be zero.
    assert_eq!(call(0, [0; 6]), (ok, 3));
    assert_eq!(call(0, [1, 0, 0, 0, 0, 0]), (invalid, 3));
    assert_eq!(call(31, [u64::MAX, u64::MAX, u64::MAX, u64::MAX >> 8, 0, 0]), (ok, 4));
    assert_eq!(call(31, [u64::MAX, u64::MAX, u64::MAX, u64::MAX, 0, 0]), (invalid, 4));
    rig.check();
}

/// Nits 1 and 2: an empty buffer is still one call, so the capability and
/// the generator's state are checked.
#[test]
fn an_empty_fill_still_asks() {
    let unseeded = Entropy::new();
    let mut calls = 0;
    let refused = fill::fill_from(&mut [], || {
        calls += 1;
        unseeded.read(0, 1, false, no_fresh)
    });
    assert_eq!((refused.is_err(), calls), (true, 1));
    let entropy = seeded(&[4; 32]);
    let word = fill::fill_from(&mut [], || entropy.read(0, 1, false, no_fresh));
    assert_ne!(word.expect("seeded") & quality::SEEDED, 0);
    assert_eq!(entropy.totals().reads, 1);
}

/// A program with the print service (slot 0, `WRITE`), a read-only one (1),
/// a badged one (2, the badge `shell`), and a page of its own at `TEXT`.
const TEXT: u64 = crate::space::USER_BASE as u64 + 0x10_0000;

fn printer() -> (Rig, usize) {
    let mut rig = Rig::new(1024);
    let print = rig.service(Service::Print);
    let entropy = rig.service(Service::Entropy);
    let memory = rig.memory(1);
    let budget = rig.budget(64);
    let p = rig.spawn(
        &[
            (print, rights::WRITE),
            (print, rights::READ),
            (memory, rights::READ | rights::WRITE),
            (entropy, rights::READ),
        ],
        budget,
    );
    rig.ok(p, call::MAP, [2, TEXT, abi::access::READ_WRITE, 0]);
    rig.ok(p, call::DERIVE, [0, rights::WRITE, abi::print::badge("shell"), 4]);
    (rig, p)
}

fn put(rig: &Rig, p: usize, bytes: &[u8]) {
    let object = rig.object_in(p, 2).unwrap();
    let frame = rig.scheduler.global().objects.get(object).unwrap().page_address(0);
    // SAFETY: the test's own page, mapped by the fake machine.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), crate::fake::host(frame) as *mut u8, bytes.len()) };
}

#[test]
fn print_needs_the_service_and_the_right() {
    let (mut rig, p) = printer();
    put(&rig, p, b"hello\n");
    assert_eq!(rig.call(p, call::PRINT, [9, TEXT, 6, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::PRINT, [3, TEXT, 6, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::PRINT, [2, TEXT, 6, 0]), failed(status::NO_CAPABILITY));
    assert_eq!(rig.call(p, call::PRINT, [1, TEXT, 6, 0]), failed(status::NOT_PERMITTED));
    assert!(rig.world.output().is_empty());
    rig.ok(p, call::PRINT, [0, TEXT, 6, 0]);
    assert_eq!(rig.world.output(), b"hello\n");
}

#[test]
fn an_unbadged_capability_prints_as_it_is_to_a_limit() {
    let (mut rig, p) = printer();
    put(&rig, p, b"\x1b[2Jroot: x");
    rig.ok(p, call::PRINT, [0, TEXT, 11, 0]);
    assert_eq!(rig.world.output(), b"\x1b[2Jroot: x");
    assert_eq!(rig.call(p, call::PRINT, [0, TEXT, 257, 0]), failed(status::BAD_ADDRESS));
    assert_eq!(rig.call(p, call::PRINT, [0, TEXT + 4090, 10, 0]), failed(status::BAD_ADDRESS));
    assert_eq!(rig.call(p, call::PRINT, [0, 8, 4, 0]), failed(status::BAD_ADDRESS));
}

#[test]
fn a_badged_capability_prints_tagged_lines_and_nothing_else() {
    let (mut rig, p) = printer();
    put(&rig, p, b"hi\tthere");
    rig.ok(p, call::PRINT, [4, TEXT, 8, 0]);
    // The line is open: the next call from the same badge goes on from there.
    assert_eq!(rig.world.output(), b"[shell] hi\tthere");
    // Escapes, a carriage return, bytes from 0x80 up and a delete are `?`: it
    // cannot clear the screen, overwrite its tag or pass for the kernel's.
    put(&rig, p, b"\x1b[2J\rroot: \x9b\xc3\xa9\x7f\n");
    rig.ok(p, call::PRINT, [4, TEXT, 16, 0]);
    assert_eq!(rig.world.output(), b"[shell] hi\tthere?[2J?root: ????\n".as_slice());
    // At most 256 bytes, as without a badge.
    assert_eq!(rig.call(p, call::PRINT, [4, TEXT, 257, 0]), failed(status::BAD_ADDRESS));
    rig.ok(p, call::PRINT, [4, TEXT, 32, 0]);
}

#[test]
fn a_badged_capability_keeps_its_badge() {
    let (mut rig, p) = printer();
    // Another badge is refused, and none keeps it.
    let other = rig.call(p, call::DERIVE, [4, rights::WRITE, abi::print::badge("root"), 0]);
    assert!(matches!(other, Outcome::Reply([status, ..]) if status != status::OK), "{other:?}");
    let kept = rig.ok(p, call::DERIVE, [4, rights::WRITE, 0, 0])[1];
    assert_eq!(rig.badge_in(p, kept), Some(abi::print::badge("shell")));
    put(&rig, p, b"x");
    rig.ok(p, call::PRINT, [kept, TEXT, 1, 0]);
    assert_eq!(rig.world.output(), b"[shell] x");
}

#[test]
fn a_line_is_tagged_once_and_ended_by_whoever_comes_between() {
    let (mut rig, p) = printer();
    let root = rig.ok(p, call::DERIVE, [0, rights::WRITE, abi::print::badge("root"), 0])[1];
    put(&rig, p, b"ab");
    rig.ok(p, call::PRINT, [4, TEXT, 2, 0]);
    put(&rig, p, b"cd\n");
    rig.ok(p, call::PRINT, [4, TEXT, 3, 0]);
    assert_eq!(rig.world.output(), b"[shell] abcd\n");
    // Another badge ends an open line and starts its own.
    put(&rig, p, b"x");
    rig.ok(p, call::PRINT, [4, TEXT, 1, 0]);
    put(&rig, p, b"y\n");
    rig.ok(p, call::PRINT, [root, TEXT, 2, 0]);
    assert_eq!(&rig.world.output()[13..], b"[shell] x\r\n[root] y\n".as_slice());
    // So does a line of the kernel's, or an untagged print.
    put(&rig, p, b"z");
    rig.ok(p, call::PRINT, [4, TEXT, 1, 0]);
    rig.ok(p, call::PRINT, [0, TEXT, 0, 0]);
    assert!(rig.world.output().ends_with(b"[shell] z\r\n"));
    // A badged call with nothing in it writes nothing, tag included.
    let before = rig.world.output().len();
    rig.ok(p, call::PRINT, [4, TEXT, 0, 0]);
    assert_eq!(rig.world.output().len(), before);
}

#[test]
fn a_badged_call_takes_one_line_and_says_how_much() {
    let (mut rig, p) = printer();
    // A line break in the middle of a piece does not start a line with no name.
    put(&rig, p, b"a\nroot: b\n");
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 10, 0])[1], 2);
    assert_eq!(rig.world.output(), b"[shell] a\n");
    put(&rig, p, b"root: b\n");
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 8, 0])[1], 8);
    assert_eq!(rig.world.output(), b"[shell] a\n[shell] root: b\n");
    // A break first, and several in a row: one at a time.
    let before = rig.world.output().len();
    put(&rig, p, b"\nroot: x\n");
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 10, 0])[1], 1);
    put(&rig, p, b"\n\n\n");
    for _ in 0..3 {
        assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 3, 0])[1], 1);
    }
    assert_eq!(&rig.world.output()[before..], b"[shell] \n[shell] \n[shell] \n[shell] \n".as_slice());
    // Without a badge it takes all, and says so.
    put(&rig, p, b"a\nroot: b\n");
    assert_eq!(rig.ok(p, call::PRINT, [0, TEXT, 10, 0])[1], 10);
}

#[test]
fn an_open_line_is_ended_at_256_bytes_and_the_next_has_its_name() {
    let (mut rig, p) = printer();
    put(&rig, p, &[b'x'; 32]);
    for _ in 0..8 {
        assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 32, 0])[1], 32);
    }
    rig.ok(p, call::PRINT, [4, TEXT, 32, 0]);
    let output = rig.world.output();
    // One tag, 256 bytes, an end, and a tag of the next line.
    assert!(output.starts_with(b"[shell] xxxx"));
    assert_eq!(output.windows(7).filter(|w| *w == b"[shell]").count(), 2);
    assert!(output.ends_with(b"\r\n[shell] xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"));
}

#[test]
fn a_line_ends_at_256_bytes_of_text_not_after_them() {
    let (mut rig, p) = printer();
    put(&rig, p, &[b'y'; 32]);
    // Eight pieces of 30 are 240; the next may take only the 16 that are left.
    for _ in 0..8 {
        assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 30, 0])[1], 30);
    }
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 32, 0])[1], 16);
    // The next starts a line with its name and takes its 32.
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 32, 0])[1], 32);
    let output = rig.world.output();
    assert_eq!(output.windows(7).filter(|w| *w == b"[shell]").count(), 2);
    let first = output.split(|&b| b == b'\r').next().unwrap();
    // The tag is "[shell] ": 8 bytes, then exactly 256 of text.
    assert_eq!(first.len(), 8 + 256);
}

#[test]
fn empty_text_through_a_print_capability_takes_nothing() {
    let (mut rig, p) = printer();
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 0, 0])[1], 0);
    assert_eq!(rig.ok(p, call::PRINT, [0, TEXT, 0, 0])[1], 0);
}

/// Every order of eight kinds of write, up to five of them (two under Miri), with a serial port
/// that takes 0, 1, 2 or all the bytes of a write: two badged writers (`a`,
/// `b`), an unbadged one (`z`), a line of the kernel's (`q`), the console
/// program (`c`). What the serial line carries and what the screen shows must
/// keep a driver's text on rows that begin with its own name, and the console's
/// text must go out in a bounded number of calls when the port takes any byte.
#[test]
fn whoever_writes_in_whatever_order_a_drivers_text_is_on_rows_with_its_own_name() {
    let mut rig = Rig::new(2048);
    let control = rig.control();
    let print = rig.service(Service::Print);
    let memory = rig.memory(1);
    let budget = rig.budget(64);
    let p = rig.spawn(
        &[(control, rights::CONTROL), (print, rights::WRITE), (memory, rights::READ | rights::WRITE)],
        budget,
    );
    rig.ok(p, call::MAP, [2, TEXT, abi::access::READ_WRITE, 0]);
    rig.ok(p, call::DERIVE, [1, rights::WRITE, abi::print::badge("AA"), 3]);
    rig.ok(p, call::DERIVE, [1, rights::WRITE, abi::print::badge("BB"), 4]);
    let (a, b) = (3, 4);
    let unbadged = 1;
    let port = rig.ok(p, call::PORTS_CREATE, [0, 0x3f8, 8, 0])[1];

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Print(u64, &'static [u8]),
        Kernel,
        Console(&'static [u8]),
    }
    let steps = [
        Step::Print(a, b"a"),
        Step::Print(a, b"a\n"),
        Step::Print(b, b"b"),
        Step::Print(unbadged, b"z\n"),
        Step::Kernel,
        Step::Console(b"c"),
        Step::Console(b"c\n"),
        // Only asking whether the line was cut: it writes and ends nothing.
        Step::Console(b""),
    ];
    let words = |bytes: &[u8]| {
        let mut all = [0u8; 16];
        all[..bytes.len()].copy_from_slice(bytes);
        [0, 8].map(|at| u64::from_le_bytes(all[at..at + 8].try_into().unwrap()))
    };
    let rows = |stream: &[u8]| -> Vec<Vec<u8>> {
        let clean: Vec<u8> = stream.iter().copied().filter(|&byte| byte != b'\r').collect();
        clean.split(|&byte| byte == b'\n').map(<[u8]>::to_vec).collect()
    };
    let has = |row: &[u8], byte: u8| row.contains(&byte);
    let check = |stream: &[u8], what: &str, trail: &str| {
        for row in rows(stream) {
            let shown = String::from_utf8_lossy(&row).into_owned();
            if has(&row, b'a') {
                assert!(row.starts_with(b"[AA] "), "{what}: row {shown:?} has a's text with no name: {trail}");
                assert!(!has(&row, b'b') && !has(&row, b'z') && !has(&row, b'c') && !has(&row, b'q'), "{what}: {shown:?}: {trail}");
            }
            if has(&row, b'b') {
                assert!(row.starts_with(b"[BB] "), "{what}: row {shown:?} has b's text with no name: {trail}");
                assert!(!has(&row, b'a') && !has(&row, b'z') && !has(&row, b'c') && !has(&row, b'q'), "{what}: {shown:?}: {trail}");
            }
            if has(&row, b'z') {
                assert!(!has(&row, b'a') && !has(&row, b'b') && !has(&row, b'c'), "{what}: {shown:?}: {trail}");
            }
            if has(&row, b'c') {
                assert!(!has(&row, b'a') && !has(&row, b'b') && !has(&row, b'z'), "{what}: {shown:?}: {trail}");
            }
            if has(&row, b'q') {
                assert!(row.starts_with(b"[kernel] "), "{what}: {shown:?}: {trail}");
            }
        }
    };
    let console = |rig: &mut Rig, text: &[u8], all: bool| {
        let mut rest = text;
        let mut calls = 0;
        // With a port that takes something a call, it goes out in a few calls.
        // An empty write is one call.
        while (!rest.is_empty() || calls == 0) && calls < 8 {
            let [low, high] = words(rest);
            let r = rig.ok(p, call::CONSOLE_WRITE, [port, rest.len() as u64, low, high]);
            rest = &rest[(r[1] as usize).min(rest.len())..];
            calls += 1;
            if !all {
                return true;
            }
        }
        rest.is_empty()
    };
    let kinds = steps.len();
    // Under Miri two sizes of port.
    let ports: &[usize] = if cfg!(miri) { &[0, 1] } else { &[0, 1, 2, usize::MAX] };
    for &takes in ports {
        for depth in 1..=if cfg!(miri) { 2u32 } else { 5 } {
            for mut code in 0..kinds.pow(depth) {
                let mut sequence = Vec::new();
                for _ in 0..depth {
                    sequence.push(steps[code % kinds]);
                    code /= kinds;
                }
                rig.world.serial_takes(takes);
                rig.world.clear_streams();
                for step in &sequence {
                    match *step {
                        Step::Print(slot, text) => {
                            let mut rest = text;
                            while !rest.is_empty() {
                                put(&rig, p, rest);
                                let r = rig.ok(p, call::PRINT, [slot, TEXT, rest.len() as u64, 0]);
                                assert!(r[1] > 0);
                                rest = &rest[r[1] as usize..];
                            }
                        }
                        Step::Kernel => rig.scheduler.log(format_args!("q")),
                        Step::Console(text) => {
                            assert!(console(&mut rig, text, takes >= 1), "{sequence:?}, port takes {takes}: the console's text did not go out in 8 calls");
                        }
                    }
                }
                let trail = format!("{sequence:?}, port takes {takes}");
                check(&rig.world.trace(), "serial", &trail);
                check(&rig.world.screen(), "screen", &trail);
                // Back to a clean line: the kernel's line ends whatever is open,
                // and a console call takes the note that the line was cut.
                rig.world.serial_takes(usize::MAX);
                rig.scheduler.log(format_args!("q"));
                let [low, high] = words(b"");
                rig.ok(p, call::CONSOLE_WRITE, [port, 0, low, high]);
            }
        }
    }
    rig.check();
}

#[test]
fn a_line_of_200_characters_goes_in_one_call_and_nobody_breaks_it() {
    let (mut rig, p) = printer();
    let mut line = vec![b'a'; 200];
    line.push(b'\n');
    // The page holds it: one call takes all of it, the newline too.
    put(&rig, p, &line);
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 201, 0])[1], 201);
    // Another badge and the unbadged one after it: each its own line.
    put(&rig, p, b"b\n");
    rig.ok(p, call::DERIVE, [0, rights::WRITE, abi::print::badge("other"), 5]);
    assert_eq!(rig.ok(p, call::PRINT, [5, TEXT, 2, 0])[1], 2);
    assert_eq!(rig.ok(p, call::PRINT, [0, TEXT, 2, 0])[1], 2);
    let output = rig.world.output();
    let mut want = b"[shell] ".to_vec();
    want.extend_from_slice(&line);
    assert!(output.starts_with(&want), "the line is whole and first");
    assert!(output.ends_with(b"[other] b\nb\n"));
}

#[test]
fn a_line_of_200_with_no_end_stays_open_and_an_unbadged_print_ends_it_whole() {
    let (mut rig, p) = printer();
    put(&rig, p, &[b'c'; 200]);
    assert_eq!(rig.ok(p, call::PRINT, [4, TEXT, 200, 0])[1], 200);
    // An unbadged print, empty or not, is someone else writing: it ends the line.
    put(&rig, p, b"z\n");
    rig.ok(p, call::PRINT, [0, TEXT, 2, 0]);
    let output = rig.world.output();
    assert!(output.starts_with(b"[shell] cccc"));
    assert!(output.windows(6).any(|w| w == b"cc\r\nz\n"), "ended whole");
}
