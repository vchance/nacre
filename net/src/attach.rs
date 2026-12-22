//! What the service does when root says its driver was replaced (`REATTACH`,
//! `docs/restart-w1.md`), as pure decisions the program applies and the host
//! tests check.

use crate::proto::Status;
use crate::Mac;

/// What the service knows when `REATTACH` arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Know {
    /// The call came through root's `REATTACH` capability.
    pub from_root: bool,
    /// The driver's bell failed: the driver ended and the ring is not used.
    pub lost: bool,
    /// The driver said the device is retired (`GONE`): every request fails.
    pub gone: bool,
    /// The driver's bell still reaches a notification.
    pub bell_alive: bool,
}

/// What to do about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Not root's call: refuse, touch nothing.
    Deny,
    /// The device is retired: no driver will serve. Answer `Gone`, so root
    /// runs the cascade.
    Gone,
    /// Nothing was lost and the driver still answers: there is nothing to
    /// attach to. Answer `Busy` (a failure for root, which then runs the
    /// cascade rather than say the network was rewired).
    Busy,
    /// Lay the ring out again and `ATTACH`.
    Attach,
}

/// The answer to `REATTACH` before any state changes.
pub fn plan(k: Know) -> Plan {
    if !k.from_root {
        Plan::Deny
    } else if k.gone {
        Plan::Gone
    } else if !k.lost && k.bell_alive {
        Plan::Busy
    } else {
        Plan::Attach
    }
}

/// The status a plan that does not attach answers with.
pub fn status(p: Plan) -> Option<Status> {
    match p {
        Plan::Deny => Some(Status::Denied),
        Plan::Gone => Some(Status::Gone),
        Plan::Busy => Some(Status::Full),
        Plan::Attach => None,
    }
}

/// Whether a new driver's answer may be joined: the same function, so the
/// same MAC the stack runs on.
pub fn may_join(ours: Mac, theirs: Mac) -> bool {
    ours == theirs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(from_root: bool, lost: bool, gone: bool, bell_alive: bool) -> Know {
        Know { from_root, lost, gone, bell_alive }
    }

    #[test]
    fn only_root_may_ask() {
        for lost in [false, true] {
            for gone in [false, true] {
                for alive in [false, true] {
                    assert_eq!(plan(k(false, lost, gone, alive)), Plan::Deny);
                }
            }
        }
        assert_eq!(status(Plan::Deny), Some(Status::Denied));
    }

    #[test]
    fn a_retired_device_survives_no_reattach() {
        for lost in [false, true] {
            for alive in [false, true] {
                assert_eq!(plan(k(true, lost, true, alive)), Plan::Gone);
            }
        }
        assert_eq!(status(Plan::Gone), Some(Status::Gone));
    }

    #[test]
    fn a_driver_that_still_answers_is_busy_not_ok() {
        assert_eq!(plan(k(true, false, false, true)), Plan::Busy);
        assert_ne!(status(Plan::Busy), Some(Status::Ok));
        assert!(status(Plan::Busy).is_some());
    }

    #[test]
    fn a_lost_or_silent_driver_is_attached_to() {
        assert_eq!(plan(k(true, true, false, true)), Plan::Attach);
        assert_eq!(plan(k(true, true, false, false)), Plan::Attach);
        assert_eq!(plan(k(true, false, false, false)), Plan::Attach);
        assert_eq!(status(Plan::Attach), None);
    }

    #[test]
    fn another_function_is_not_joined() {
        let a = Mac([2, 0, 0, 0, 0, 1]);
        assert!(may_join(a, a));
        assert!(!may_join(a, Mac([2, 0, 0, 0, 0, 2])));
    }
}
