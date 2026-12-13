use proptest::prelude::*;

use crate::cap::{Capability, Error, Kind, ObjectId, Rights, SLOTS, Table, descends_from, rights};

fn capability(id: u64, rights: Rights, parent: Option<u64>) -> Capability {
    Capability {
        object: ObjectId(id as usize),
        rights,
        id,
        parent,
        badge: 0,
        kind: Kind::Other,
        slot: 0,
    }
}

#[test]
fn insert_takes_the_lowest_free_slot() {
    let mut table = Table::new();
    assert_eq!(table.insert(capability(1, rights::ALL, None)), Ok(0));
    assert_eq!(table.insert(capability(2, rights::ALL, None)), Ok(1));
    assert!(table.remove(0).is_some());
    assert_eq!(table.insert(capability(3, rights::ALL, None)), Ok(0));
}

#[test]
fn a_table_fills_up_and_says_so() {
    let mut table = Table::new();
    for id in 0..SLOTS as u64 {
        assert!(!table.is_full());
        table.insert(capability(id, 0, None)).unwrap();
    }
    assert!(table.is_full());
    assert_eq!(table.insert(capability(99, 0, None)), Err(Error::Full));
}

#[test]
fn insert_at_refuses_an_occupied_or_missing_slot() {
    let mut table = Table::new();
    table.insert_at(5, capability(1, 0, None)).unwrap();
    assert_eq!(table.insert_at(5, capability(2, 0, None)), Err(Error::Full));
    assert_eq!(
        table.insert_at(SLOTS, capability(2, 0, None)),
        Err(Error::NoCapability)
    );
}

#[test]
fn get_refuses_empty_and_out_of_range_slots() {
    let mut table = Table::new();
    table.insert(capability(1, 0, None)).unwrap();
    assert_eq!(table.get(0).unwrap().id, 1);
    for slot in [1, SLOTS as u64, u64::MAX] {
        assert_eq!(table.get(slot).map(|c| c.id), Err(Error::NoCapability));
    }
}

#[test]
fn derive_keeps_only_rights_that_were_held() {
    let parent = capability(1, rights::SEND | rights::READ, None);
    let child = parent.derive(2, rights::SEND | rights::WRITE);
    assert_eq!(child.rights, rights::SEND);
    assert_eq!(child.parent, Some(1));
    assert_eq!(child.object, parent.object);
}

#[test]
fn a_badge_is_set_once_and_inherited() {
    let plain = capability(1, rights::ALL, None);
    // Zero keeps whatever there is.
    assert_eq!(plain.derive_badged(2, rights::ALL, 0).unwrap().badge, 0);
    let badged = plain.derive_badged(2, rights::SEND, 0b101).unwrap();
    assert_eq!(
        (badged.badge, badged.rights, badged.parent),
        (0b101, rights::SEND, Some(1))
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

#[test]
fn reparent_moves_only_the_children() {
    let mut table = Table::new();
    table.insert(capability(2, 0, Some(1))).unwrap();
    table.insert(capability(3, 0, Some(9))).unwrap();
    table.reparent(1, Some(7));
    let parents: Vec<_> = table.iter().map(|(_, c)| c.parent).collect();
    assert_eq!(parents, [Some(7), Some(9)]);
}

proptest! {
    /// A table behaves like a plain array of optional capabilities.
    #[test]
    fn a_table_matches_a_model(ops in prop::collection::vec((0..4u8, 0..40usize), 0..200)) {
        let mut table = Table::new();
        let mut model: [Option<Capability>; SLOTS] = [None; SLOTS];
        for (n, (op, slot)) in ops.into_iter().enumerate() {
            let c = capability(n as u64 + 1, 1, None);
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

/// Several tables, as the processes' are, with the scheduler's way of deriving
/// and revoking, so the invariants can be checked across all of them.
struct World {
    tables: [Table; 3],
    last_id: u64,
}

impl World {
    fn all(&self) -> impl Iterator<Item = Capability> + '_ {
        self.tables.iter().flat_map(|t| t.iter().map(|(_, c)| c))
    }

    fn delete(&mut self, t: usize, slot: usize) {
        let Some(c) = self.tables[t].remove(slot) else {
            return;
        };
        for table in &mut self.tables {
            table.reparent(c.id, c.parent);
        }
    }

    fn revoke(&mut self, root: u64) -> usize {
        let mut deleted = 0;
        loop {
            let found = self.tables.iter().enumerate().find_map(|(t, table)| {
                table.iter().find_map(|(s, c)| {
                    descends_from(|| self.all(), c.parent, root).then_some((t, s))
                })
            });
            let Some((t, s)) = found else { return deleted };
            self.delete(t, s);
            deleted += 1;
        }
    }

    fn invariants(&self) -> Result<(), TestCaseError> {
        let all: Vec<_> = self.all().collect();
        for (i, c) in all.iter().enumerate() {
            prop_assert!(c.rights & !rights::ALL == 0);
            prop_assert!(all[i + 1..].iter().all(|d| d.id != c.id), "ids are unique");
            if let Some(parent) = c.parent {
                // Deleting reparents, so a parent is always there, and a child
                // never has a right its parent lacks.
                let p = all.iter().find(|d| d.id == parent);
                prop_assert!(p.is_some(), "parent {parent} of {} exists", c.id);
                prop_assert_eq!(c.rights & !p.unwrap().rights, 0);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum Op {
    Derive {
        from: (usize, usize),
        to: usize,
        keep: Rights,
    },
    Delete((usize, usize)),
    Revoke((usize, usize)),
}

fn op() -> impl Strategy<Value = Op> {
    let at = (0..3usize, 0..8usize);
    prop_oneof![
        3 => (at.clone(), 0..3usize, 0..=rights::ALL).prop_map(|(from, to, keep)| Op::Derive { from, to, keep }),
        1 => at.clone().prop_map(Op::Delete),
        1 => at.prop_map(Op::Revoke),
    ]
}

proptest! {
    /// Whatever is derived, deleted and revoked, every parent exists and has all
    /// of a child's rights, and revoking removes exactly the descendants.
    #[test]
    fn derivation_and_revocation_keep_their_invariants(ops in prop::collection::vec(op(), 0..120)) {
        let mut w = World { tables: [Table::new(), Table::new(), Table::new()], last_id: 1 };
        w.tables[0].insert(capability(1, rights::ALL, None)).unwrap();
        for op in ops {
            match op {
                Op::Derive { from: (t, s), to, keep } => {
                    if let Ok(source) = w.tables[t].get(s as u64) {
                        w.last_id += 1;
                        let child = source.derive(w.last_id, keep);
                        prop_assert_eq!(child.rights, source.rights & keep);
                        let _ = w.tables[to].insert(child);
                    }
                }
                Op::Delete((t, s)) => w.delete(t, s),
                Op::Revoke((t, s)) => {
                    if let Ok(root) = w.tables[t].get(s as u64) {
                        let before: Vec<_> = w.all().collect();
                        let expect = before.iter()
                            .filter(|c| descends_from(|| before.iter().copied(), c.parent, root.id))
                            .count();
                        let deleted = w.revoke(root.id);
                        prop_assert_eq!(deleted, expect);
                        let after: Vec<_> = w.all().collect();
                        prop_assert!(after.contains(&root), "the root survives");
                        prop_assert!(after.iter().all(|c| !descends_from(|| after.iter().copied(), c.parent, root.id)));
                        prop_assert_eq!(after.len() + deleted, before.len());
                    }
                }
            }
            w.invariants()?;
        }
    }
}

#[test]
fn descends_from_follows_the_chain() {
    let all = [
        capability(1, 0, None),
        capability(2, 0, Some(1)),
        capability(3, 0, Some(2)),
        capability(4, 0, None),
    ];
    let of = |parent| descends_from(|| all.iter().copied(), parent, 1);
    assert!(of(Some(1)));
    assert!(of(Some(3)));
    assert!(!of(Some(4)));
    assert!(!of(None));
}
