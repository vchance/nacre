//! The retransmission timer's estimator (RFC 6298), in milliseconds.

pub const INITIAL_RTO: u32 = 1_000;
pub const MIN_RTO: u32 = 200;
pub const MAX_RTO: u32 = 60_000;

#[derive(Clone, Copy, Debug)]
pub struct Rtt {
    srtt: Option<u32>,
    rttvar: u32,
    rto: u32,
}

impl Rtt {
    pub const fn new() -> Rtt {
        Rtt { srtt: None, rttvar: 0, rto: INITIAL_RTO }
    }

    /// The timeout before back-off.
    pub fn rto(&self) -> u32 {
        self.rto
    }

    /// A round-trip measurement of a segment that was never retransmitted
    /// (Karn's rule is the caller's).
    pub fn sample(&mut self, r: u32) {
        let r = r.max(1);
        match self.srtt {
            None => {
                self.srtt = Some(r);
                self.rttvar = r / 2;
            }
            Some(s) => {
                let delta = s.abs_diff(r);
                self.rttvar = self.rttvar - self.rttvar / 4 + delta / 4;
                self.srtt = Some(s - s / 8 + r / 8);
            }
        }
        let srtt = self.srtt.unwrap_or(r);
        self.rto = srtt.saturating_add(self.rttvar.saturating_mul(4).max(1)).clamp(MIN_RTO, MAX_RTO);
    }

    /// The timeout after `backoff` doublings.
    pub fn backed_off(&self, backoff: u8) -> u32 {
        let shifted = u64::from(self.rto) << u32::from(backoff.min(16));
        shifted.min(u64::from(MAX_RTO)) as u32
    }
}

impl Default for Rtt {
    fn default() -> Self {
        Rtt::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6298() {
        let mut r = Rtt::new();
        assert_eq!(r.rto(), 1000);
        r.sample(100); // srtt 100, rttvar 50, rto 100 + 200
        assert_eq!(r.rto(), 300);
        r.sample(100); // rttvar 37, srtt 100
        assert_eq!(r.rto(), 100 + 4 * 38);
        assert_eq!(r.backed_off(2), 4 * r.rto());
        assert_eq!(r.backed_off(30), MAX_RTO);
    }

    #[test]
    fn floor() {
        let mut r = Rtt::new();
        for _ in 0..50 {
            r.sample(1);
        }
        assert_eq!(r.rto(), MIN_RTO);
    }
}
