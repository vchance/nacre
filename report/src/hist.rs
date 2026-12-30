//! A log-linear histogram of times in nanoseconds, for the real-time report
//! (`docs/realtime-measurement.md`): 16 buckets to each power of two, so a
//! quantile read from it is high by at most a sixteenth. The counts are the
//! caller's: this is only the arithmetic, shared by the kernel and the program
//! that measures (the kernel includes this file by path).

/// Counts a histogram has. The last takes everything from about 16 s up.
pub const BUCKETS: usize = 512;

/// The bucket `ns` is counted in.
pub fn bucket(ns: u64) -> usize {
    if ns < 16 {
        return ns as usize;
    }
    let power = 63 - ns.leading_zeros() as usize;
    ((power - 3) * 16 + (ns >> (power - 4)) as usize % 16).min(BUCKETS - 1)
}

/// The largest time counted in bucket `index`.
pub fn upper(index: usize) -> u64 {
    if index < 16 {
        return index as u64;
    }
    let power = index / 16 + 3;
    ((16 + (index % 16) as u64 + 1) << (power - 4)) - 1
}

/// The smallest time that `per_mille` thousandths of the `total` samples in
/// `counts` do not exceed, as far as a bucket tells it, and never above `max`,
/// the largest sample. 0 without samples.
pub fn quantile(counts: impl Iterator<Item = u64>, total: u64, per_mille: u64, max: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    let rank = (u128::from(total) * u128::from(per_mille)).div_ceil(1000).max(1);
    let mut seen = 0u128;
    for (index, count) in counts.enumerate() {
        seen += u128::from(count);
        if seen >= rank {
            return if index + 1 == BUCKETS { max } else { upper(index).min(max) };
        }
    }
    max
}
