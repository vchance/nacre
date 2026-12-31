//! A sorted map from a block number to a count, in little memory: the maps of
//! free and waiting space have an entry for every run, and a pool in very
//! many pieces has more of them than a map of one entry each fits.
//!
//! Entries lie in sorted slices of at most [`SLICE`], each with the block its
//! own are counted from, 8 bytes an entry.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// The most entries of one slice. An insertion moves at most this many.
const SLICE: usize = 256;

/// An entry: its block less the slice's base, and its count.
#[derive(Clone, Copy)]
struct Entry {
    at: u32,
    count: u32,
}

#[derive(Default)]
pub(crate) struct Runs {
    /// By base. Every block of a slice is at least its base, less than the
    /// next slice's base, and within `u32` of it. No slice is empty.
    slices: BTreeMap<u64, Vec<Entry>>,
    len: usize,
    /// The counts that do not fit an entry, whose own count is then 0: a
    /// run of 16 TiB or more, on a drive that has one.
    long: BTreeMap<u64, u64>,
}

impl Runs {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The block and count an entry of the slice at `base` stands for.
    fn entry(&self, base: u64, e: &Entry) -> (u64, u64) {
        let at = base + u64::from(e.at);
        let count = if e.count == 0 { self.long[&at] } else { u64::from(e.count) };
        (at, count)
    }

    /// The base of the slice where `start` is, or would be.
    fn slice_of(&self, start: u64) -> Option<u64> {
        self.slices
            .range(..=start)
            .next_back()
            .or_else(|| self.slices.iter().next())
            .map(|(&base, _)| base)
    }

    fn find(base: u64, entries: &[Entry], start: u64) -> Result<usize, usize> {
        match start.checked_sub(base) {
            None => Err(0),
            Some(at) => entries.binary_search_by_key(&at, |e| u64::from(e.at)),
        }
    }

    pub fn get(&self, start: u64) -> Option<u64> {
        let base = self.slice_of(start)?;
        let entries = &self.slices[&base];
        Self::find(base, entries, start).ok().map(|n| self.entry(base, &entries[n]).1)
    }

    /// Sets the count at `start`, which is not 0.
    pub fn insert(&mut self, start: u64, count: u64) {
        debug_assert!(count > 0);
        let count = match u32::try_from(count) {
            Ok(short) => {
                self.long.remove(&start);
                short
            }
            Err(_) => {
                self.long.insert(start, count);
                0
            }
        };
        let Some(mut base) = self.slice_of(start) else {
            self.slices.insert(start, alloc::vec![Entry { at: 0, count }]);
            self.len = 1;
            return;
        };
        let last = self.slices[&base].last().map_or(0, |e| base + u64::from(e.at));
        // What cannot be counted from this base has a slice of its own, or
        // the slice a new base.
        if start.saturating_sub(base) > u64::from(u32::MAX) {
            self.slices.insert(start, alloc::vec![Entry { at: 0, count }]);
            self.len += 1;
            return;
        }
        if start < base {
            let mut entries = self.slices.remove(&base).expect("the slice found");
            if last - start > u64::from(u32::MAX) {
                self.slices.insert(base, entries);
                self.slices.insert(start, alloc::vec![Entry { at: 0, count }]);
                self.len += 1;
                return;
            }
            let shift = (base - start) as u32;
            entries.iter_mut().for_each(|e| e.at += shift);
            base = start;
            self.slices.insert(base, entries);
        }
        let entries = self.slices.get_mut(&base).expect("the slice found");
        match Self::find(base, entries, start) {
            Ok(n) => entries[n].count = count,
            Err(n) => {
                if entries.len() == entries.capacity() {
                    entries.reserve_exact(32.min(SLICE + 1 - entries.len()));
                }
                entries.insert(n, Entry { at: (start - base) as u32, count });
                self.len += 1;
                if entries.len() > SLICE {
                    // Entries that come in order leave full slices behind
                    // them.
                    let half = if n == SLICE { SLICE } else { SLICE / 2 };
                    let mut upper: Vec<Entry> = entries.split_off(half);
                    entries.shrink_to_fit();
                    let first = upper[0].at;
                    upper.iter_mut().for_each(|e| e.at -= first);
                    self.slices.insert(base + u64::from(first), upper);
                }
            }
        }
    }

    pub fn remove(&mut self, start: u64) -> Option<u64> {
        let base = self.slice_of(start)?;
        let entries = self.slices.get_mut(&base)?;
        let n = Self::find(base, entries, start).ok()?;
        let short = entries.remove(n).count;
        self.len -= 1;
        let left = entries.len();
        if left == 0 {
            self.slices.remove(&base);
        } else {
            if entries.capacity() > left + 64 {
                entries.shrink_to(left + 32);
            }
            // Any two neighbours left with few entries between them become
            // one, whichever of them lost an entry.
            if left < SLICE / 2 {
                self.join(base);
                if let Some((&before, _)) = self.slices.range(..base).next_back() {
                    self.join(before);
                }
            }
        }
        match short {
            0 => self.long.remove(&start),
            short => Some(u64::from(short)),
        }
    }

    /// Joins the small slice at `base` to the one after it, so that removals
    /// do not leave many slices nearly empty.
    fn join(&mut self, base: u64) {
        let Some((&next, more)) = self.slices.range(base + 1..).next() else {
            return;
        };
        let last = more.last().map_or(0, |e| next + u64::from(e.at));
        if self.slices[&base].len() + more.len() > SLICE / 4 * 3 || last - base > u64::from(u32::MAX) {
            return;
        }
        let more = self.slices.remove(&next).expect("the slice seen");
        let shift = (next - base) as u32;
        let entries = self.slices.get_mut(&base).expect("the slice seen");
        entries.reserve_exact(more.len());
        entries.extend(more.iter().map(|e| Entry { at: e.at + shift, count: e.count }));
    }

    /// The last entry at or before `start`.
    pub fn at_or_before(&self, start: u64) -> Option<(u64, u64)> {
        let (&base, entries) = self.slices.range(..=start).next_back()?;
        let n = match Self::find(base, entries, start) {
            Ok(n) => n + 1,
            Err(n) => n,
        };
        // The slice's first entry may lie past its base.
        match n.checked_sub(1) {
            Some(n) => Some(self.entry(base, &entries[n])),
            None => {
                let (&base, entries) = self.slices.range(..base).next_back()?;
                entries.last().map(|e| self.entry(base, e))
            }
        }
    }

    /// The entries from `start` on, in order.
    pub fn from(&self, start: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let first = self.slices.range(..=start).next_back().map_or(0, |(&base, _)| base);
        self.slices
            .range(first..)
            .flat_map(move |(&base, entries)| entries.iter().map(move |e| self.entry(base, e)))
            .skip_while(move |&(at, _)| at < start)
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.from(0)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// Removing three of every four entries does not leave the rest in
    /// slices that are mostly room.
    #[test]
    fn little_room_is_kept_for_entries_gone() {
        for keep in [|n: u64| n % 4 == 0, |n: u64| n % 40 == 0, |n: u64| (n / 256) % 2 == 0 || n % 256 == 0] {
            let mut runs = Runs::default();
            (0..100_000).for_each(|n| runs.insert(n * 2, 1));
            (0..100_000).filter(|&n| !keep(n)).for_each(|n| assert_eq!(runs.remove(n * 2), Some(1)));
            let room: usize = runs.slices.values().map(Vec::capacity).sum();
            assert!(room <= runs.len() * 2, "room for {room}, {} entries", runs.len());
        }
    }

    /// What a run costs and what an operation takes, under changing use: run
    /// with `--ignored --nocapture`, release.
    #[test]
    #[ignore = "a measurement"]
    fn measured() {
        const N: u64 = 600_000;
        let mut seed = 1u64;
        let mut r = move |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % m
        };
        // The entries' room, and 48 bytes a slice for the tree that holds them.
        let say = |runs: &Runs, what: &str, ops: u64, from: std::time::Instant| {
            let room: usize = runs.slices.values().map(Vec::capacity).sum();
            let bytes = room * size_of::<Entry>() + runs.slices.len() * 48;
            let full = runs.len as f64 / (runs.slices.len() * SLICE) as f64;
            std::println!(
                "{what}: {} runs, {:.2} bytes a run, slices {:.0}% full, {:.0} ns an operation",
                runs.len, bytes as f64 / runs.len as f64, full * 100.0, from.elapsed().as_nanos() as f64 / ops as f64
            );
        };
        let mut runs = Runs::default();
        let mut from = std::time::Instant::now();
        (0..N).for_each(|n| runs.insert(n * 16, 1));
        say(&runs, "made in order", N, from);
        // One run goes and another comes, anywhere: a drive in use.
        let churn = |runs: &mut Runs, ops: u64, r: &mut dyn FnMut(u64) -> u64| {
            for _ in 0..ops / 2 {
                let at = runs.from(r(N * 16)).next().map_or(0, |e| e.0);
                runs.remove(at);
                let mut new = r(N * 16);
                while runs.get(new).is_some() {
                    new = r(N * 16);
                }
                runs.insert(new, 1);
            }
        };
        for round in 1..=4 {
            from = std::time::Instant::now();
            churn(&mut runs, N, &mut r);
            say(&runs, &std::format!("changed {round} times over"), N, from);
        }
        // Half go, then more use.
        let all: Vec<u64> = runs.iter().map(|e| e.0).collect();
        from = std::time::Instant::now();
        let mut gone = 0;
        for &at in &all {
            if r(2) == 0 {
                runs.remove(at);
                gone += 1;
            }
        }
        say(&runs, "half gone", gone, from);
        from = std::time::Instant::now();
        churn(&mut runs, N, &mut r);
        say(&runs, "half gone, changed", N, from);
        // Three of four of those, and they come back in other places.
        let all: Vec<u64> = runs.iter().map(|e| e.0).collect();
        for &at in &all {
            if r(4) != 0 {
                runs.remove(at);
            }
        }
        say(&runs, "three of four gone", 1, std::time::Instant::now());
        from = std::time::Instant::now();
        let mut grown = 0;
        while runs.len() < N as usize {
            let new = r(N * 16);
            if runs.get(new).is_none() {
                runs.insert(new, 1);
                grown += 1;
            }
        }
        say(&runs, "grown again", grown, from);
    }

    #[test]
    fn the_same_as_a_map_of_one_entry_each() {
        let mut seed = 1u64;
        let mut r = move |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % m
        };
        // Near each other, and further apart than a slice can count.
        for round in 0..60 {
            let (mut runs, mut map) = (Runs::default(), BTreeMap::new());
            let far = [1, 1, 1 << 33][round % 3];
            let span = [64, 2000, 100_000][r(3) as usize];
            let mut ordered = 0;
            for step in 0..6000 {
                let at = match r(8) {
                    0 => {
                        ordered += 1;
                        ordered
                    }
                    _ => r(span),
                } + r(3) * far * u64::from(far > 1);
                // Mostly grow, then mostly shrink.
                let grow = if step < 3500 { 7 } else { 2 };
                if r(10) < grow {
                    let count = 1 + r(1000) + if r(50) == 0 { r(3) << 32 } else { 0 };
                    runs.insert(at, count);
                    map.insert(at, count);
                } else {
                    let at = map.range(at..).next().map_or(at, |e| *e.0);
                    assert_eq!(runs.remove(at), map.remove(&at), "round {round} step {step}");
                }
                let probe = r(span) + r(3) * far * u64::from(far > 1);
                assert_eq!(runs.len(), map.len());
                assert_eq!(runs.get(probe), map.get(&probe).copied());
                assert_eq!(runs.at_or_before(probe), map.range(..=probe).next_back().map(|(&a, &c)| (a, c)), "round {round} step {step}");
                assert_eq!(runs.from(probe).next(), map.range(probe..).next().map(|(&a, &c)| (a, c)), "round {round} step {step}");
                if step % 500 == 0 {
                    assert!(runs.iter().eq(map.iter().map(|(&a, &c)| (a, c))));
                }
            }
        }
    }
}
