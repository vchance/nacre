use proptest::prelude::*;

use crate::cap::{Capability, Error, Kind, ObjectId, Rights, SLOTS, Table, rights};

fn capability(id: u64, rights: Rights) -> Capability {
    Capability {
        object: ObjectId(id as usize),
        rights,
        id,
        badge: 0,
        kind: Kind::Other,
        slot: 0,
    }
}

#[test]
fn insert_takes_the_lowest_free_slot() {
    let mut table = Table::new();
    assert_eq!(table.insert(capability(1, rights::ALL)), Ok(0));
    assert_eq!(table.insert(capability(2, rights::ALL)), Ok(1));
    assert!(table.remove(0).is_some());
    assert_eq!(table.insert(capability(3, rights::ALL)), Ok(0));
}

#[test]
fn a_table_fills_up_and_says_so() {
    let mut table = Table::new();
    for id in 0..SLOTS as u64 {
        assert!(!table.is_full());
        table.insert(capability(id, 0)).unwrap();
    }
    assert!(table.is_full());
    assert_eq!(table.insert(capability(99, 0)), Err(Error::Full));
}

#[test]
fn insert_at_refuses_an_occupied_or_missing_slot() {
    let mut table = Table::new();
    table.insert_at(5, capability(1, 0)).unwrap();
    assert_eq!(table.insert_at(5, capability(2, 0)), Err(Error::Full));
    assert_eq!(
        table.insert_at(SLOTS, capability(2, 0)),
        Err(Error::NoCapability)
    );
}

#[test]
fn get_refuses_empty_and_out_of_range_slots() {
    let mut table = Table::new();
    table.insert(capability(1, 0)).unwrap();
    assert_eq!(table.get(0).unwrap().id, 1);
    for slot in [1, SLOTS as u64, u64::MAX] {
        assert_eq!(table.get(slot).map(|c| c.id), Err(Error::NoCapability));
    }
}

#[test]
fn derive_keeps_only_rights_that_were_held() {
    let parent = capability(1, rights::SEND | rights::READ);
    let child = parent.derive(2, rights::SEND | rights::WRITE);
    assert_eq!(child.rights, rights::SEND);
    assert_eq!(child.object, parent.object);
}

#[test]
fn a_badge_is_set_once_and_inherited() {
    let plain = capability(1, rights::ALL);
    // Zero keeps whatever there is.
    assert_eq!(plain.derive_badged(2, rights::ALL, 0).unwrap().badge, 0);
    let badged = plain.derive_badged(2, rights::SEND, 0b101).unwrap();
    assert_eq!(
        (badged.badge, badged.rights),
        (0b101, rights::SEND)
    );
    // A badged capability cannot be given another, or the same again.
    assert_eq!(badged.derive_badged(3, rights::ALL, 0b101), None);
    assert_eq!(badged.derive_badged(3, rights::ALL, 7), None);
    // It can be derived from with no badge, which keeps its own, whatever the
    // rights, and so can what is derived from that.
    let child = badged.derive_badged(3, rights::ALL, 0).unwrap();
    assert_eq!(child.badge, 0b101);
    assert_eq!(child.derive(4, 0).badge, 0b101);
    // The source is not changed.
    assert_eq!(plain.badge, 0);
}

proptest! {
    /// A table behaves like a plain array of optional capabilities.
    #[test]
    fn a_table_matches_a_model(ops in prop::collection::vec((0..4u8, 0..40usize), 0..200)) {
        let mut table = Table::new();
        let mut model: [Option<Capability>; SLOTS] = [None; SLOTS];
        for (n, (op, slot)) in ops.into_iter().enumerate() {
            let c = capability(n as u64 + 1, 1);
            match op {
                0 => {
                    let expect = model.iter().position(Option::is_none);
                    let got = table.insert(c);
                    match expect {
                        Some(i) => { model[i] = Some(c); prop_assert_eq!(got, Ok(i)); }
                        None => prop_assert_eq!(got, Err(Error::Full)),
                    }
                }
                1 => {
                    let got = table.insert_at(slot, c);
                    match model.get_mut(slot) {
                        None => prop_assert_eq!(got, Err(Error::NoCapability)),
                        Some(e) if e.is_some() => prop_assert_eq!(got, Err(Error::Full)),
                        Some(e) => { *e = Some(c); prop_assert_eq!(got, Ok(())); }
                    }
                }
                2 => {
                    let expect = model.get_mut(slot).and_then(Option::take);
                    prop_assert_eq!(table.remove(slot), expect);
                }
                _ => {
                    let expect = model.get(slot).copied().flatten().ok_or(Error::NoCapability);
                    prop_assert_eq!(table.get(slot as u64), expect);
                }
            }
            prop_assert_eq!(table.is_full(), model.iter().all(Option::is_some));
            let listed: Vec<_> = table.iter().collect();
            let expect: Vec<_> = model.iter().enumerate().filter_map(|(i, c)| Some((i, (*c)?))).collect();
            prop_assert_eq!(listed, expect);
        }
    }
}
