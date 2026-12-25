//! What the root task decides about the stick on a port and about `xhci`'s
//! signals (`docs/design-usb.md` 6.5): what counts as a failure, when the
//! record of one is cleared, and which signal wins.
//!
//! A device's generation is new after every reset, so it says nothing of
//! whether the stick was taken out. The port's count of connections does. A
//! failure is counted against the connection, whatever ended the driver, and a
//! new connection starts with a clean record: a stick pulled out is never more
//! than one failure, which the next one does not inherit.

use crate::{Action, Spec, Supervisor};

/// DMA faults that end the controller's driver: fewer than its limit, so that
/// the stick's port is off before USB is.
pub const FAULTS: usize = 3;
/// How long one of them counts, as [`crate`]'s own window.
const FAULTS_NS: u64 = 600_000_000_000;

/// What follows a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Another driver, no sooner than this.
    Retry(u64),
    /// The port is to be turned off. The record is clean again.
    TurnOff,
}

/// The record of the stick on one port.
pub struct Stick {
    policy: Supervisor<1>,
    /// The connection the record is of; `None`: the next one seen.
    connection: Option<u32>,
    /// When the controller's driver ended with faults, the latest last.
    faults: [u64; FAULTS],
}

fn policy() -> Option<Supervisor<1>> {
    Supervisor::new([Spec { max_instance: 0xfffe, depends_on: 0 }])
}

impl Stick {
    /// A clean record. `None` if there is no policy.
    pub fn new() -> Option<Stick> {
        Some(Stick { policy: policy()?, connection: None, faults: [0; FAULTS] })
    }

    fn clear(&mut self) {
        // It was made once from the same, so it can be made.
        if let Some(clean) = policy() {
            self.policy = clean;
        }
        self.faults = [0; FAULTS];
    }

    /// The stick listed now came on `connection`. `true`: it is another than
    /// the record's, which starts anew.
    pub fn listed(&mut self, connection: u32) -> bool {
        let new = self.connection.is_some_and(|c| c != connection);
        if new {
            self.clear();
        }
        self.connection = Some(connection);
        new
    }

    /// A new controller's driver counts connections from the start: the next
    /// one seen is taken for the one the record is of.
    pub fn new_instance(&mut self) {
        self.connection = None;
    }

    /// A driver is started.
    pub fn started(&mut self) {
        self.policy.started(0);
    }

    /// It serves.
    pub fn ready(&mut self, now: u64) {
        self.policy.ready(0, now);
    }

    /// The driver ended, did not start or could not serve.
    pub fn failed(&mut self, now: u64) -> Next {
        // `xhci` can end before the driver that follows a failure was started:
        // that is one more failure, not the limit.
        self.policy.started(0);
        if let Action::Restart { not_before_ns, .. } = self.policy.died(0, now)[0] {
            return Next::Retry(not_before_ns);
        }
        self.clear();
        Next::TurnOff
    }

    /// The controller's driver ended with DMA faults while this stick was
    /// driven.
    pub fn faulted(&mut self, now: u64) -> Next {
        self.faults.rotate_left(1);
        self.faults[FAULTS - 1] = now.max(1);
        let oldest = self.faults[0];
        if oldest != 0 && now.saturating_sub(oldest) < FAULTS_NS {
            self.clear();
            return Next::TurnOff;
        }
        self.failed(now)
    }
}

/// The signals of one instance of `xhci` that were taken and not yet acted on.
/// A wait takes every bit, so what is not looked at at once is kept here.
#[derive(Default)]
pub struct Signals {
    pending: u64,
}

impl Signals {
    /// Keeps what a wait returned.
    pub fn take(&mut self, bits: u64) {
        self.pending |= bits;
    }

    /// Whether any of `mask` has come, ever: for the bits that end the
    /// instance.
    pub fn has(&self, mask: u64) -> bool {
        self.pending & mask != 0
    }

    /// Whether any of `mask` has come since the last time this said so.
    pub fn consume(&mut self, mask: u64) -> bool {
        let had = self.has(mask);
        self.pending &= !mask;
        had
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MS;

    fn off(next: Next) -> bool {
        next == Next::TurnOff
    }

    #[test]
    fn a_stick_that_is_reset_keeps_its_record_and_the_port_goes_off() {
        let mut stick = Stick::new().unwrap();
        let mut now = 1;
        let mut failures = 0;
        loop {
            // The same connection under one name after another.
            assert!(!stick.listed(7));
            stick.started();
            stick.ready(now);
            now += 5_000 * MS;
            failures += 1;
            if off(stick.failed(now)) {
                break;
            }
            assert!(failures < 20);
        }
        assert_eq!(failures, crate::MAX_RESTARTS + 1);
    }

    #[test]
    fn a_new_connection_starts_clean() {
        let mut stick = Stick::new().unwrap();
        for connection in 0..50 {
            stick.listed(connection);
            assert!(!off(stick.failed(u64::from(connection) * MS + 1)), "{connection}");
        }
    }

    #[test]
    fn a_new_instance_takes_the_first_it_sees_for_the_same() {
        let mut stick = Stick::new().unwrap();
        stick.listed(9);
        stick.new_instance();
        assert!(!stick.listed(1));
        assert!(stick.listed(2));
    }

    #[test]
    fn the_sticks_port_is_off_before_the_controllers_driver_is_given_up() {
        let (mut xhci, mut stick) = (policy().unwrap(), Stick::new().unwrap());
        let mut now = 1;
        for death in 1.. {
            xhci.ready(0, now);
            stick.started();
            stick.ready(now);
            now += 5_000 * MS;
            // `reap` counts the stick first, then `run` counts `xhci`.
            let port_off = off(stick.faulted(now));
            let given_up = !matches!(xhci.died(0, now)[0], Action::Restart { .. });
            assert!(!given_up, "the port alone was to be off");
            if port_off {
                assert_eq!(death, FAULTS);
                break;
            }
            xhci.started(0);
        }
    }

    #[test]
    fn a_failure_and_a_fault_before_the_next_driver_are_two_failures() {
        let mut stick = Stick::new().unwrap();
        stick.listed(1);
        stick.started();
        stick.ready(1);
        assert!(!off(stick.failed(5_000 * MS)));
        // `xhci` ends before another driver was started.
        assert!(!off(stick.faulted(5_050 * MS)));
    }

    #[test]
    fn faults_are_counted_across_the_controllers_drivers() {
        let mut stick = Stick::new().unwrap();
        for death in 1..=FAULTS as u64 {
            stick.new_instance();
            assert!(!stick.listed(1));
            stick.started();
            stick.ready(death * 5_000 * MS);
            assert_eq!(off(stick.faulted((death * 5_000 + 2_000) * MS)), death == FAULTS as u64);
        }
    }

    #[test]
    fn a_signal_that_is_not_looked_at_is_not_lost() {
        let mut signals = Signals::default();
        signals.take(0b101);
        assert!(signals.consume(0b001));
        assert!(!signals.consume(0b001));
        signals.take(0b010);
        assert!(signals.has(0b100));
        assert!(signals.has(0b100));
    }
}
