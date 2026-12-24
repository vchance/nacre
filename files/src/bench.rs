//! The arithmetic of the storage bench (`docs/storage-bench.md`): what the
//! program measures is read off clocks it owns; the figures it prints are
//! worked out here, so that `cargo test` pins them.

/// The transfer sizes the bench writes and reads a file with, in bytes. The
/// largest is a whole session buffer.
pub const SIZES: [usize; 3] = [4096, 16384, 65536];
/// What the bench writes, and reads back, at each size.
pub const PHASE_BYTES: u64 = 2 << 20;
/// How many durable commits the latency run makes.
pub const COMMITS: usize = 64;
/// How many lone durable commits the bench makes after an idle period each.
pub const IDLE_COMMITS: usize = 16;

/// The median, the 90th percentile and the largest of some times.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spread {
    /// How many.
    pub count: usize,
    /// The middle one (the lower of the two in the middle, for an even count).
    pub median: u64,
    /// The smallest value that at least nine tenths of them are not above.
    pub p90: u64,
    /// The largest.
    pub max: u64,
}

/// Sorts `samples` and says how they spread; `None` for no samples.
pub fn spread(samples: &mut [u64]) -> Option<Spread> {
    let count = samples.len();
    if count == 0 {
        return None;
    }
    samples.sort_unstable();
    Some(Spread { count, median: samples[(count - 1) / 2], p90: samples[(count * 9).div_ceil(10) - 1], max: samples[count - 1] })
}

/// KiB a second for `bytes` in `nanoseconds`; 0 when no time passed (a clock
/// too coarse to say).
pub fn kib_per_second(bytes: u64, nanoseconds: u64) -> u64 {
    if nanoseconds == 0 {
        return 0;
    }
    (u128::from(bytes) * 1_000_000_000 / 1024 / u128::from(nanoseconds)) as u64
}

/// The byte the bench puts at `offset` of a file written with `size`-byte
/// requests, so that a read can tell it from another size's file and from
/// zeros.
pub fn pattern(size: usize, offset: u64) -> u8 {
    (offset ^ (offset >> 8) ^ (offset >> 17) ^ (size as u64 >> 12)) as u8 | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spread_of_nothing_is_none() {
        assert_eq!(spread(&mut []), None);
    }

    #[test]
    fn spread_of_one() {
        assert_eq!(spread(&mut [7]), Some(Spread { count: 1, median: 7, p90: 7, max: 7 }));
    }

    #[test]
    fn spread_is_ordered_and_sorts_its_input() {
        let mut samples = [9, 1, 5, 3, 7, 2, 8, 4, 6, 10];
        let s = spread(&mut samples).unwrap();
        assert_eq!((s.median, s.p90, s.max), (5, 9, 10));
        assert!(s.median <= s.p90 && s.p90 <= s.max);
    }

    #[test]
    fn spread_of_sixty_four() {
        let mut samples: [u64; COMMITS] = core::array::from_fn(|i| (COMMITS - i) as u64);
        let s = spread(&mut samples).unwrap();
        assert_eq!((s.count, s.median, s.p90, s.max), (64, 32, 58, 64));
    }

    #[test]
    fn rates() {
        assert_eq!(kib_per_second(1 << 20, 1_000_000_000), 1024);
        assert_eq!(kib_per_second(2 << 20, 500_000_000), 4096);
        assert_eq!(kib_per_second(1 << 20, 0), 0);
        // No overflow at the extreme.
        assert!(kib_per_second(u64::MAX, 1) > 0);
    }

    #[test]
    fn pattern_is_never_zero_and_differs_by_size() {
        assert!((0..70_000u64).all(|o| pattern(4096, o) != 0));
        assert!((0..4096u64).any(|o| pattern(4096, o) != pattern(16384, o)));
    }
}
