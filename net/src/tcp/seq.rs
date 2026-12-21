//! Sequence-number arithmetic modulo 2^32 (RFC 9293 3.4, RFC 1982).

/// A TCP sequence or acknowledgement number. Comparison is by the signed
/// distance, so it is only meaningful between numbers less than 2^31 apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Seq(pub u32);

impl Seq {
    /// `self + n`, wrapping.
    #[must_use]
    pub fn plus(self, n: u32) -> Seq {
        Seq(self.0.wrapping_add(n))
    }

    /// `self + n` for a length that may exceed 32 bits (truncated: callers
    /// bound lengths well below 2^31).
    #[must_use]
    pub fn plus_len(self, n: usize) -> Seq {
        Seq(self.0.wrapping_add(n as u32))
    }

    /// The signed distance `self - other`.
    pub fn minus(self, other: Seq) -> i32 {
        self.0.wrapping_sub(other.0) as i32
    }

    pub fn lt(self, other: Seq) -> bool {
        self.minus(other) < 0
    }

    pub fn le(self, other: Seq) -> bool {
        self.minus(other) <= 0
    }

    pub fn gt(self, other: Seq) -> bool {
        self.minus(other) > 0
    }

    pub fn ge(self, other: Seq) -> bool {
        self.minus(other) >= 0
    }

    #[must_use]
    pub fn max(self, other: Seq) -> Seq {
        if self.ge(other) { self } else { other }
    }

    #[must_use]
    pub fn min_seq(self, other: Seq) -> Seq {
        if self.le(other) { self } else { other }
    }

    /// True if `start <= self < start + len`.
    pub fn within(self, start: Seq, len: u32) -> bool {
        self.0.wrapping_sub(start.0) < len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps() {
        let a = Seq(u32::MAX - 1);
        let b = a.plus(5);
        assert_eq!(b, Seq(3));
        assert!(a.lt(b));
        assert!(b.gt(a));
        assert_eq!(b.minus(a), 5);
        assert!(b.within(a, 6));
        assert!(!b.within(a, 5));
        assert_eq!(a.max(b), b);
    }
}
