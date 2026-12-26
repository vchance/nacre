//! What the boot options ask of the root task in the kernel `usb-restart-test`
//! (`docs/design-usb.md` U6), and when its kills come: from the seed alone, so
//! that a failing run can be repeated.

use crate::kills::mix;

/// The test that is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Test {
    /// `xhci` and `usbdisk` are ended by the seed.
    Kill,
    /// Each of them hangs once.
    Hang,
    /// The controller is halted, then one that does not halt is pretended.
    Halt,
    /// `usbdisk` is ended until its port is turned off.
    Off,
    /// Every Disable Slot is refused; the script pulls the stick.
    Slot,
    /// `xhci` makes DMA faults until the stick's port is turned off.
    Fault,
}

/// Reads `usb-test=kill|hang|halt|off|slot|fault`, as the other options are read: words
/// split by blanks, `#` starts a comment. `Ok(None)`: no word.
pub fn parse(text: &[u8]) -> Result<Option<Test>, &'static str> {
    let mut test = None;
    for line in text.split(|&b| b == b'\n' || b == b'\r') {
        let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
        for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
            if let Some(value) = word.strip_prefix(b"usb-test=") {
                test = Some(match value {
                    b"kill" => Test::Kill,
                    b"hang" => Test::Hang,
                    b"halt" => Test::Halt,
                    b"off" => Test::Off,
                    b"slot" => Test::Slot,
                    b"fault" => Test::Fault,
                    _ => return Err("usb-test is not kill, hang, halt, off, slot or fault"),
                });
            }
        }
    }
    Ok(test)
}

/// Which program the `n`-th kill ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The controller's program.
    Xhci,
    /// The stick's.
    Disk,
}

/// When a kill comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    /// After this many reads that were answered, then this many microseconds.
    Reads(u64, u64),
    /// This many nanoseconds after the kill before it, whatever is going on
    /// then: an enumeration, a bind, a driver's start.
    After(u64),
}

/// The two take turns, so that both are ended.
pub fn target(seed: u64, n: u32) -> Target {
    if (seed.wrapping_add(u64::from(n))) % 2 == 0 {
        Target::Xhci
    } else {
        Target::Disk
    }
}

/// The first comes among reads; each later one among reads or during the
/// recovery from the one before.
pub fn moment(seed: u64, n: u32) -> Moment {
    let word = mix(seed ^ 0x05b0, u64::from(n));
    if n == 0 || word & 1 == 0 {
        Moment::Reads(1 + (word >> 8) % 8, (word >> 16) % 12 * 1000)
    } else {
        Moment::After((word >> 8) % 1000 * 1_000_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_word() {
        assert_eq!(parse(b"kill-seed=1 usb-test=hang\n"), Ok(Some(Test::Hang)));
        assert_eq!(parse(b"# usb-test=hang\nkill-seed=1"), Ok(None));
        assert!(parse(b"usb-test=other").is_err());
    }

    #[test]
    fn both_programs_are_ended_at_both_kinds_of_moment() {
        for seed in 0..64 {
            assert_ne!(target(seed, 0), target(seed, 1), "{seed}");
            assert!(matches!(moment(seed, 0), Moment::Reads(..)));
        }
        assert!((0..64).any(|seed| matches!(moment(seed, 1), Moment::Reads(..))));
        assert!((0..64).any(|seed| matches!(moment(seed, 1), Moment::After(_))));
    }
}
