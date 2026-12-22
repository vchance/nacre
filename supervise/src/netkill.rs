//! The options of the network restart test (`net-restart-test`, stage N6;
//! `docs/restart-n6.md`): which service the root task ends, and what the test
//! client (`netcheck`) is told. `kill-seed=N` and `service-kills=N` are read
//! by [`crate::kills::parse_options`]; this adds `net-kill=net|vnet`.

/// Which service the test ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// `net`, the stack: `vnet` waits for the next `ATTACH`.
    Net,
    /// `vnet`, the driver: `net` is restarted with it (a cascade).
    Vnet,
}

/// The target the options text names: `net-kill=net` (the default) or
/// `net-kill=vnet`. `Err` for any other value. Words are split as
/// [`crate::kills::parse_options`] splits them; a word it does not know is
/// ignored.
pub fn parse_target(text: &[u8]) -> Result<Target, &'static str> {
    let mut target = Target::Net;
    for line in text.split(|&b| b == b'\n' || b == b'\r') {
        let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
        for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
            if let Some(v) = word.strip_prefix(b"net-kill=") {
                target = match v {
                    b"net" => Target::Net,
                    b"vnet" => Target::Vnet,
                    _ => return Err("net-kill is not net or vnet"),
                };
            }
        }
    }
    Ok(target)
}

/// Whether `net` is to survive an end of `vnet`: `net-rewire=on` (the
/// default: the root task has `net` attach to the new driver, 
/// `docs/restart-w1.md`) or `net-rewire=off` (the cascade of
/// `docs/restart-n6.md`: `net` is ended and restarted with `vnet`). `Err`
/// for any other value. Words are split as [`parse_target`] splits them.
pub fn parse_rewire(text: &[u8]) -> Result<bool, &'static str> {
    let mut rewire = true;
    for line in text.split(|&b| b == b'\n' || b == b'\r') {
        let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
        for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
            if let Some(v) = word.strip_prefix(b"net-rewire=") {
                rewire = match v {
                    b"on" => true,
                    b"off" => false,
                    _ => return Err("net-rewire is not on or off"),
                };
            }
        }
    }
    Ok(rewire)
}

/// The client's argument bit that says the service is to survive the end of
/// `vnet` (see [`parse_rewire`]): the client then keeps one TCP connection
/// and its session across every end.
pub const REWIRE_BIT: u64 = 1 << 17;

/// The test client's argument value that selects the restart role.
pub const ROLE: u64 = 3;

/// The client's argument: the role in the low byte, the kills (at most
/// [`crate::kills::MOST_KILLS`]) above it, one bit for the target, and the
/// seed (at most 32 bits) in the top half.
pub const fn client_argument(kills: u32, seed: u64, target: Target) -> u64 {
    let vnet = matches!(target, Target::Vnet) as u64;
    ROLE | (kills as u64 & 0xff) << 8 | vnet << 16 | (seed & 0xffff_ffff) << 32
}

/// What [`client_argument`] packed: `None` if the role is not the restart's.
pub const fn split_client_argument(argument: u64) -> Option<(u32, u64, Target)> {
    if argument & 0xff != ROLE {
        return None;
    }
    let target = if argument >> 16 & 1 == 1 { Target::Vnet } else { Target::Net };
    Some(((argument >> 8 & 0xff) as u32, argument >> 32, target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_is_net_unless_the_text_says_vnet() {
        assert_eq!(parse_target(b""), Ok(Target::Net));
        assert_eq!(parse_target(b"kill-seed=3 service-kills=2"), Ok(Target::Net));
        assert_eq!(parse_target(b"kill-seed=3 net-kill=vnet\n"), Ok(Target::Vnet));
        assert_eq!(parse_target(b"net-kill=net # vnet"), Ok(Target::Net));
        assert!(parse_target(b"net-kill=files").is_err());
        assert!(parse_target(b"net-kill=").is_err());
    }

    #[test]
    fn rewire_is_on_unless_the_text_says_off() {
        assert_eq!(parse_rewire(b""), Ok(true));
        assert_eq!(parse_rewire(b"kill-seed=3 net-kill=vnet"), Ok(true));
        assert_eq!(parse_rewire(b"net-rewire=off net-kill=vnet\n"), Ok(false));
        assert_eq!(parse_rewire(b"net-rewire=off # on"), Ok(false));
        assert_eq!(parse_rewire(b"net-rewire=off net-rewire=on"), Ok(true));
        assert!(parse_rewire(b"net-rewire=").is_err());
        assert!(parse_rewire(b"net-rewire=yes").is_err());
    }

    #[test]
    fn the_rewire_bit_does_not_disturb_the_client_argument() {
        let a = client_argument(3, 7, Target::Vnet) | REWIRE_BIT;
        assert_eq!(split_client_argument(a), Some((3, 7, Target::Vnet)));
    }

    #[test]
    fn the_client_argument_round_trips() {
        for target in [Target::Net, Target::Vnet] {
            for (kills, seed) in [(0, 0), (3, 7), (5, 0xffff_ffff)] {
                let a = client_argument(kills, seed, target);
                assert_eq!(split_client_argument(a), Some((kills, seed, target)));
            }
        }
        // The plain roles of the client are not the restart's.
        for plain in [0, 1, 2] {
            assert_eq!(split_client_argument(plain), None);
        }
    }
}
