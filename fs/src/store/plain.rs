//! `Space` as it was with one map entry a run: what the compact one must do
//! the same as, step by step, the order of allocation included.

use super::Space;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use crate::Error;

/// Free space and blocks waiting for reuse (format note, section 8), with a
/// record of which entries changed since they were last written to the pool
/// tree.
#[derive(Default)]
pub struct Plain {
    pub total: u64,
    free: BTreeMap<u64, u64>,
    pub free_blocks: u64,
    waiting: BTreeMap<(u64, u64), u64>,
    pub waiting_blocks: u64,
    cursor: u64,
    touched_free: BTreeSet<u64>,
    touched_waiting: BTreeSet<(u64, u64)>,
}

impl Plain {
    pub fn new(total: u64) -> Self {
        Self {
            total,
            ..Self::default()
        }
    }

    fn in_range(&self, start: u64, count: u64) -> Result<u64, Error> {
        match start.checked_add(count) {
            Some(end) if count > 0 && end <= self.total => Ok(end),
            _ => Err(Error::Corrupt("block run outside the data area")),
        }
    }

    /// Takes `count` adjoining free blocks: the first run large enough at or
    /// after where the last allocation ended, then from the start.
    pub fn alloc(&mut self, count: u64) -> Option<u64> {
        let fits = |&(_, &length): &(&u64, &u64)| length >= count;
        let (&start, &length) = self
            .free
            .range(self.cursor..)
            .find(fits)
            .or_else(|| self.free.range(..self.cursor).find(fits))?;
        self.free.remove(&start);
        self.touched_free.insert(start);
        if length > count {
            self.free.insert(start + count, length - count);
            self.touched_free.insert(start + count);
        }
        self.cursor = start + count;
        self.free_blocks -= count;
        Some(start)
    }

    /// Whether `start` is already free or waiting. Conversion must not defer
    /// such a block again.
    pub fn is_available(&self, start: u64) -> bool {
        let free = self
            .free
            .range(..=start)
            .next_back()
            .is_some_and(|(&s, &len)| start < s.saturating_add(len));
        free || self.waiting.iter().any(|(&(_, s), &len)| s <= start && start < s.saturating_add(len))
    }

    /// Whether `want` runs of `size` blocks can be cut from the free runs.
    /// If so, any `want` allocations of at most `size` blocks succeed,
    /// whatever runs they are taken from: one allocation takes at most one
    /// such place away.
    pub fn slots(&self, size: u64, want: u64) -> bool {
        let mut found = 0;
        let size = size.max(1);
        for (_, &length) in self.free.range(self.cursor..).chain(self.free.range(..self.cursor)) {
            found += length / size;
            if found >= want {
                return true;
            }
        }
        found >= want
    }

    /// Makes blocks free now. For blocks nothing was written to, and for
    /// waiting runs whose time has come.
    pub fn release(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let before = self.free.range(..=start).next_back().map(|(&s, &l)| (s, l));
        let after = self.free.range(start..).next().map(|(&s, &l)| (s, l));
        if before.is_some_and(|(s, l)| s + l > start) || after.is_some_and(|(s, _)| s < end) {
            return Err(Error::Corrupt("a block was freed twice"));
        }
        let mut first = start;
        let mut length = count;
        if let Some((s, l)) = before.filter(|&(s, l)| s + l == start) {
            self.free.remove(&s);
            first = s;
            length += l;
        }
        if let Some((s, l)) = after.filter(|&(s, _)| s == end) {
            self.free.remove(&s);
            self.touched_free.insert(s);
            length += l;
        }
        self.free.insert(first, length);
        self.touched_free.insert(first);
        self.free_blocks += count;
        Ok(())
    }

    /// Puts blocks freed while making checkpoint `sequence` on the waiting
    /// list. Runs of one checkpoint that adjoin become one, so that a large
    /// file given up takes few entries here and on the disk.
    pub fn defer(&mut self, sequence: u64, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let same = |(&(s, at), &length): (&(u64, u64), &u64)| (s == sequence).then_some((at, length));
        let before = self.waiting.range(..=(sequence, start)).next_back().and_then(same);
        let after = self.waiting.range((sequence, start)..).next().and_then(same);
        if before.is_some_and(|(at, length)| at + length > start) || after.is_some_and(|(at, _)| at < end) {
            return Err(Error::Corrupt("a block was freed twice"));
        }
        let (mut first, mut length) = (start, count);
        if let Some((at, len)) = before.filter(|&(at, len)| at + len == start) {
            first = at;
            length += len;
        }
        if let Some((at, len)) = after.filter(|&(at, _)| at == end) {
            self.waiting.remove(&(sequence, at));
            self.touched_waiting.insert((sequence, at));
            length += len;
        }
        self.waiting.insert((sequence, first), length);
        self.touched_waiting.insert((sequence, first));
        self.waiting_blocks += count;
        Ok(())
    }

    /// The blocks of the runs that have waited since `upto` or earlier.
    pub fn due(&self, upto: u64) -> u64 {
        self.waiting.range(..=(upto, u64::MAX)).map(|(_, &count)| count).sum()
    }

    /// How many runs have waited since `upto` or earlier.
    pub fn due_runs(&self, upto: u64) -> usize {
        self.waiting.range(..=(upto, u64::MAX)).count()
    }

    /// Frees the runs that have waited since checkpoint `upto` or earlier.
    pub fn mature(&mut self, upto: u64) -> Result<(), Error> {
        for _ in 0..crate::store::MATURE_RUNS {
            let Some((&(sequence, start), &count)) = self.waiting.iter().next() else {
                break;
            };
            if sequence > upto {
                break;
            }
            self.waiting.remove(&(sequence, start));
            self.touched_waiting.insert((sequence, start));
            self.waiting_blocks -= count;
            self.release(start, count)?;
        }
        Ok(())
    }

    /// Entries that changed since the last call, with what they are now.
    #[allow(clippy::type_complexity)]
    pub fn take_touched(&mut self) -> (Vec<(u64, Option<u64>)>, Vec<((u64, u64), Option<u64>)>) {
        let free = core::mem::take(&mut self.touched_free);
        let waiting = core::mem::take(&mut self.touched_waiting);
        (
            free.into_iter().map(|k| (k, self.free.get(&k).copied())).collect(),
            waiting.into_iter().map(|k| (k, self.waiting.get(&k).copied())).collect(),
        )
    }

    /// The waiting runs that changed and are not written yet. Each is held
    /// three times until a checkpoint: in the map, here, and then among the
    /// pool tree's changed nodes.
    pub fn unwritten_runs(&self) -> usize {
        self.touched_waiting.len()
    }

    pub fn untouched(&self) -> bool {
        self.touched_free.is_empty() && self.touched_waiting.is_empty()
    }

    /// Loads an entry of the free table as it is on the disk.
    pub fn load_free(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = self.in_range(start, count)?;
        let before = self.free.range(..=start).next_back().map(|(&s, &l)| s + l);
        let after = self.free.range(start..).next().map(|(&s, _)| s);
        if before.is_some_and(|e| e >= start) || after.is_some_and(|s| s <= end) {
            return Err(Error::Corrupt("free runs overlap or touch"));
        }
        self.free.insert(start, count);
        self.free_blocks += count;
        Ok(())
    }

    /// Loads an entry of the waiting table as it is on the disk.
    pub fn load_waiting(&mut self, sequence: u64, start: u64, count: u64) -> Result<(), Error> {
        self.in_range(start, count)?;
        self.waiting.insert((sequence, start), count);
        self.waiting_blocks = self
            .waiting_blocks
            .checked_add(count)
            .ok_or(Error::Corrupt("waiting table"))?;
        Ok(())
    }
}

/// The same random calls on both, comparing every answer and what is written.
#[test]
fn the_compact_maps_do_what_the_plain_ones_did() {
    let mut seed = 7u64;
    let mut r = move |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) % m
    };
    let text = |e: Result<(), Error>| alloc::format!("{e:?}");
    for round in 0..300 {
        // Some drives are longer than a slice can count in one step.
        let total = [200, 5000, 1 << 36][round % 3];
        let (mut new, mut old) = (Space::new(alloc::vec![0..total]), Plain { total, ..Plain::default() });
        let mut held: Vec<(u64, u64)> = Vec::new();
        let mut sequence = 1;
        // Start from tables as a disk would give them.
        let mut at = 0;
        while r(4) != 0 && at < total.min(4000) {
            let count = 1 + r(5);
            if at + count <= total {
                assert_eq!(text(new.load_free(at, count)), text(old.load_free(at, count)));
                assert_eq!(text(new.load_waiting(0, at + count, 1)), text(old.load_waiting(0, at + count, 1)));
                held.push((at + count + 1, 1));
            }
            at += count + 2 + if r(20) == 0 { total / 3 } else { r(4) };
        }
        for step in 0..1500 {
            let most = if r(20) == 0 { total } else { 8 };
            let size = 1 + r(most);
            match r(12) {
                0..=3 => {
                    let got = new.alloc(size);
                    assert_eq!(got, old.alloc(size), "round {round} step {step}");
                    held.extend(got.map(|start| (start, size)));
                }
                4 | 5 if !held.is_empty() => {
                    let (start, count) = held.swap_remove(r(held.len() as u64) as usize);
                    let part = 1 + r(count);
                    held.extend((part < count).then_some((start + part, count.saturating_sub(part))));
                    assert_eq!(text(new.release(start, part)), text(old.release(start, part)));
                }
                6 | 7 if !held.is_empty() => {
                    let (start, count) = held.swap_remove(r(held.len() as u64) as usize);
                    assert_eq!(text(new.defer(sequence, start, count)), text(old.defer(sequence, start, count)));
                }
                8 => {
                    let upto = r(sequence + 1);
                    assert_eq!(text(new.mature(upto)), text(old.mature(upto)));
                    sequence += r(2);
                }
                9 => assert_eq!(new.take_touched(), old.take_touched(), "round {round} step {step}"),
                // What must be refused is refused by both.
                10 => {
                    let start = r(total.min(10_000));
                    if old.is_available(start) {
                        assert_eq!(text(new.release(start, size)), text(old.release(start, size)));
                    }
                }
                _ => sequence += 1,
            }
            let probe = r(total.min(10_000));
            let want = 1 + r(40);
            assert_eq!(new.is_available(probe), old.is_available(probe));
            assert_eq!(new.slots(size.min(64), want), old.slots(size.min(64), want));
            assert_eq!(new.due(probe % (sequence + 1)), old.due(probe % (sequence + 1)));
            assert_eq!(new.due_runs(probe % (sequence + 1)), old.due_runs(probe % (sequence + 1)));
            assert_eq!(new.unwritten_runs(), old.unwritten_runs());
            assert_eq!(new.untouched(), old.untouched());
            assert_eq!((new.free_blocks, new.waiting_blocks), (old.free_blocks, old.waiting_blocks));
        }
        assert_eq!(new.take_touched(), old.take_touched());
    }
}

/// More waits than one call frees, under several sequences; block 0 and the
/// last, inserted in the worst order.
#[test]
fn many_due_at_once() {
    let total = 1 << 20;
    let (mut new, mut old) = (Space::new(alloc::vec![0..total]), Plain { total, ..Plain::default() });
    for (sequence, from) in [(1, 0), (1, 200_000), (2, 400_000), (3, 100_001), (4, total - 20_000)] {
        for n in (0..10_000).rev() {
            assert_eq!(new.load_waiting(sequence, from + n * 2, 1), old.load_waiting(sequence, from + n * 2, 1));
        }
    }
    for (sequence, at) in [(5, total - 1), (5, total)] {
        let (a, b) = (new.load_waiting(sequence, at, 1), old.load_waiting(sequence, at, 1));
        assert_eq!(alloc::format!("{a:?}"), alloc::format!("{b:?}"));
    }
    let mut calls = 0;
    while old.due_runs(9) > 0 {
        assert!(new.has_due(9));
        assert_eq!(new.due_runs(9), old.due_runs(9));
        let (a, b) = (new.mature(9), old.mature(9));
        assert_eq!(alloc::format!("{a:?}"), alloc::format!("{b:?}"));
        assert_eq!(new.take_touched(), old.take_touched());
        assert_eq!((new.free_blocks, new.waiting_blocks), (old.free_blocks, old.waiting_blocks));
        assert_eq!(new.alloc(1), old.alloc(1));
        calls += 1;
    }
    assert!(!new.has_due(9));
    assert!(calls >= 50_000 / crate::store::MATURE_RUNS, "{calls}");
}

/// What is refused is refused with the same error and changes nothing: freed
/// twice, overlapping, touching, outside the data area, and one block waiting
/// under two sequences.
#[test]
fn refusals_leave_both_as_they_were() {
    let same = |new: &mut Space, old: &mut Plain| {
        assert_eq!(new.take_touched(), old.take_touched());
        assert_eq!((new.free_blocks, new.waiting_blocks), (old.free_blocks, old.waiting_blocks));
        for block in 0..101 {
            assert_eq!(new.is_available(block), old.is_available(block), "{block}");
        }
    };
    let (mut new, mut old) = (Space::new(alloc::vec![0..100]), Plain { total: 100, ..Plain::default() });
    macro_rules! both {
        ($call:ident($($a:expr),*)) => {{
            let (a, b) = (new.$call($($a),*), old.$call($($a),*));
            assert_eq!(alloc::format!("{a:?}"), alloc::format!("{b:?}"), stringify!($call($($a),*)));
            same(&mut new, &mut old);
            a.is_ok()
        }};
    }
    assert!(both!(load_free(0, 10)));
    assert!(both!(load_free(20, 10)));
    assert!(both!(load_free(99, 1)));
    for (start, count) in [(5, 1), (10, 5), (19, 1), (30, 1), (100, 1), (98, 1), (50, 0), (u64::MAX, 2)] {
        assert!(!both!(load_free(start, count)), "{start} {count}");
    }
    for (start, count) in [(0, 1), (9, 2), (15, 6), (99, 1), (99, 2), (100, 1)] {
        assert!(!both!(release(start, count)), "{start} {count}");
    }
    assert!(both!(defer(1, 40, 5)));
    assert!(both!(defer(2, 40, 5)));
    for (start, count) in [(40, 1), (44, 2), (39, 2), (100, 1)] {
        assert!(!both!(defer(1, start, count)), "{start} {count}");
    }
    // The second of the two is found out as it matures.
    assert!(!both!(mature(2)));
}
