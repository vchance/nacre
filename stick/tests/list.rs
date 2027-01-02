//! `nacre_stick::list`: the question "which sticks are there", and what the shell believes of an answer.

use nacre_stick::list::{decode, encode, state, why, Listed, MOST};

fn one(state: u8) -> Listed {
    Listed { place: 0x0102, speed: 4, state, why: why::NOT_NAMED, vendor: 0x0781, product: 0x5581 }
}

#[test]
fn an_answer_is_what_was_put_in_it() {
    for at in 0..MOST {
        let sent = one(state::WAITS);
        assert_eq!(decode(encode(MOST, at, &sent, false)), Some((MOST, at, sent, false)));
        assert_eq!(decode(encode(MOST, at, &sent, true)), Some((MOST, at, sent, true)));
    }
    // Fewer than the most are all there are.
    assert_eq!(decode(encode(2, 0, &one(state::WAITS), true)), None);
}

#[test]
fn an_answer_that_is_not_one_is_refused() {
    let good = encode(3, 1, &one(state::REFUSED), false);
    assert!(decode(good).is_some());
    // More sticks than the most, a number past the count, bits where there are none, an unknown state, a speed that is none.
    let mut bad = good;
    bad[0] = MOST as u64 + 1;
    assert_eq!(decode(bad), None);
    let mut bad = good;
    bad[0] = 3 | 3 << 8;
    assert_eq!(decode(bad), None);
    let mut bad = good;
    bad[0] |= 1 << 16;
    assert_eq!(decode(bad), None);
    let mut bad = good;
    bad[3] = 1;
    assert_eq!(decode(bad), None);
    let mut bad = good;
    bad[1] |= 1 << 56;
    assert_eq!(decode(bad), None);
    let mut bad = good;
    bad[2] |= 1 << 32;
    assert_eq!(decode(bad), None);
    assert_eq!(decode(encode(1, 0, &Listed { state: state::PENDING + 1, ..one(0) }, false)), None);
    assert_eq!(decode(encode(1, 0, &Listed { speed: 5, ..one(0) }, false)), None);
    assert_eq!(decode([0; 4]), None);
}
