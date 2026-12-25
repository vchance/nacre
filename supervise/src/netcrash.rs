//! The names that ask the network services to fault, in the test build
//! `net-crash-test` alone (`docs/design-net-supervisor.md` section 7):
//! `crash-net-<s>.test` and `crash-vnet-<s>.test`, `s` seconds from 0 to 60.

use crate::netkill::Target;

/// The longest delay a name may ask for, in seconds.
pub const MOST_SECONDS: u64 = 60;

/// Which service `name` asks to fault and after how many seconds; `None` for
/// every other name.
pub fn parse(name: &[u8]) -> Option<(Target, u64)> {
    let rest = name.strip_prefix(b"crash-")?.strip_suffix(b".test")?;
    let (target, digits) = match rest.strip_prefix(b"net-") {
        Some(digits) => (Target::Net, digits),
        None => (Target::Vnet, rest.strip_prefix(b"vnet-")?),
    };
    if digits.is_empty() || digits.len() > 2 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let seconds = digits.iter().fold(0, |n, &d| n * 10 + u64::from(d - b'0'));
    (seconds <= MOST_SECONDS).then_some((target, seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_names() {
        assert_eq!(parse(b"crash-net-0.test"), Some((Target::Net, 0)));
        assert_eq!(parse(b"crash-net-4.test"), Some((Target::Net, 4)));
        assert_eq!(parse(b"crash-vnet-60.test"), Some((Target::Vnet, 60)));
    }

    #[test]
    fn every_other_name_is_a_name() {
        for name in [
            &b""[..], b"crash-net-.test", b"crash-net-61.test", b"crash-net-004.test", b"crash-net-+4.test",
            b"crash-net-4.test.", b"crash-net-4", b"a.crash-net-4.test", b"crash-4.test", b"crash-netx-4.test",
            b"example.test",
        ] {
            assert_eq!(parse(name), None, "{name:?}");
        }
    }
}
