use std::string::ToString;
use std::vec::Vec;

use crate::secureboot::{ATTRIBUTES, Answers, NOT_FOUND, Off, State, Unreadable, Variable};

const DEVICE_ERROR: u64 = 1 << 63 | 7;
const TOO_SMALL: u64 = 1 << 63 | 5;
const EVERY: [Variable; 5] = [
    Variable::Missing,
    Variable::Failed(DEVICE_ERROR),
    Variable::Malformed,
    Variable::Is(false),
    Variable::Is(true),
];

fn every_answer() -> Vec<Answers> {
    let mut all = Vec::new();
    for secure_boot in EVERY {
        for setup_mode in EVERY {
            for audit_mode in EVERY {
                for deployed_mode in EVERY {
                    all.push(Answers { secure_boot, setup_mode, audit_mode, deployed_mode });
                }
            }
        }
    }
    all
}

#[test]
fn an_answer_is_a_value_only_if_all_of_it_is_right() {
    for size in 0..4 {
        for attributes in 0..=0xffu32 {
            for value in 0..=255u8 {
                let expected = if size == 1 && attributes == ATTRIBUTES && value < 2 {
                    Variable::Is(value == 1)
                } else {
                    Variable::Malformed
                };
                assert_eq!(Variable::answered(0, size, attributes, value), expected);
            }
        }
    }
    // What comes with a failure is not looked at.
    assert_eq!(Variable::answered(NOT_FOUND, 1, ATTRIBUTES, 0), Variable::Missing);
    // 14 without the high bit is a warning, not "not found".
    for status in [DEVICE_ERROR, TOO_SMALL, 1 << 63 | 26, 1 << 63 | 3, 14, 1, u64::MAX] {
        assert_eq!(Variable::answered(status, 1, ATTRIBUTES, 0), Variable::Failed(status));
    }
}

/// All 625: the file may be read in exactly the two cases in which the
/// firmware checks nothing, and the second only if no companion is there.
#[test]
fn the_file_is_read_only_where_the_firmware_checks_nothing() {
    let all = every_answer();
    assert_eq!(all.len(), 625);
    let mut allowed = 0;
    for a in &all {
        let missing = [a.secure_boot, a.setup_mode, a.audit_mode, a.deployed_mode] == [Variable::Missing; 4];
        let expected = a.secure_boot == Variable::Is(false) || missing;
        let state = State::of(a);
        assert_eq!(state.allows_unsigned(), expected, "{a:?}");
        assert_eq!(state.to_string().starts_with("off"), expected, "{a:?}");
        assert_eq!(state == State::On, a.secure_boot == Variable::Is(true), "{a:?}");
        allowed += usize::from(expected);
    }
    assert_eq!(allowed, 125 + 1);
}

#[test]
fn each_state_has_its_reason() {
    let off = Variable::Is(false);
    let on = Variable::Is(true);
    let gone = Variable::Missing;
    let of = |secure_boot, setup_mode, audit_mode, deployed_mode| {
        State::of(&Answers { secure_boot, setup_mode, audit_mode, deployed_mode })
    };
    assert_eq!(of(gone, gone, gone, gone), State::Off(Off::NoSupport));
    // UEFI before 2.5 has no audit or deployed mode.
    assert_eq!(of(off, on, gone, gone), State::Off(Off::SetupMode));
    assert_eq!(of(off, off, gone, gone), State::Off(Off::Disabled));
    assert_eq!(of(on, off, gone, gone), State::On);
    // Audit mode has SetupMode 1 too.
    assert_eq!(of(off, on, on, off), State::Off(Off::AuditMode));
    assert_eq!(of(off, off, off, on), State::Off(Off::Disabled));
    // The platform key was removed since the start: on until the next one.
    assert_eq!(of(on, on, off, off), State::On);
    for other in [Variable::Failed(DEVICE_ERROR), Variable::Malformed, off, on] {
        assert_eq!(of(gone, other, gone, gone), State::Unreadable(Unreadable::MissingAlone));
        assert_eq!(of(gone, gone, other, gone), State::Unreadable(Unreadable::MissingAlone));
        assert_eq!(of(gone, gone, gone, other), State::Unreadable(Unreadable::MissingAlone));
    }
    assert_eq!(of(Variable::Malformed, off, off, off), State::Unreadable(Unreadable::Malformed));
    let failed = of(Variable::Failed(DEVICE_ERROR), gone, gone, gone);
    assert_eq!(failed, State::Unreadable(Unreadable::Status(DEVICE_ERROR)));
    assert_eq!(failed.to_string(), "unreadable, taken as on (SecureBoot: status 0x8000000000000007)");
    assert!(!State::Unreadable(Unreadable::NoService).allows_unsigned());
}
