//! The boot options that are about USB (`docs/design-usb.md` 4.2 (5)), read as
//! the other options are: words split by blanks, `#` starts a comment. The
//! other words are not this module's.
//!
//! `usb=off`: no controller is taken. `usb-keyboard=<port path>`: the one port
//! whose keyboard may type: a controller's port, `2`, or a port of a hub,
//! `2.1`. The path is the whole of it: `2` names what is plugged into the
//! computer there, never a keyboard behind a hub on it. **What cannot be
//! understood names no port**: a keyboard has the power of the person at the
//! shell, so a mistake or a second word that says otherwise leaves no keyboard
//! bound, and is said.

use crate::bind::PortPath;

/// Why `usb-keyboard=` names no port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not a port path.
    NotAPath,
    /// Two words that do not name the same port.
    Twice,
}

impl Refused {
    /// The sentence for the log.
    pub fn sentence(self) -> &'static str {
        match self {
            Refused::NotAPath => "usb-keyboard= is not a port number; no USB keyboard will type",
            Refused::Twice => "usb-keyboard= is given twice and differs; no USB keyboard will type",
        }
    }
}

/// What the options say of USB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// `usb=off`.
    pub off: bool,
    /// The port path `usb-keyboard=` names, if any.
    pub keyboard: Result<Option<PortPath>, Refused>,
}

/// Reads the options' text.
pub fn parse(text: &[u8]) -> Options {
    let mut options = Options {
        off: false,
        keyboard: Ok(None),
    };
    for line in text.split(|&b| b == b'\n' || b == b'\r') {
        let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
        for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
            if word == b"usb=off" {
                options.off = true;
            } else if let Some(value) = word.strip_prefix(b"usb-keyboard=") {
                let port = core::str::from_utf8(value).ok().and_then(PortPath::parse).ok_or(Refused::NotAPath);
                options.keyboard = match (options.keyboard, port) {
                    (Ok(None), port) => port.map(Some),
                    (Ok(Some(before)), Ok(port)) if before == port => Ok(Some(port)),
                    (Ok(Some(_)), _) => Err(Refused::Twice),
                    // The first fault stays.
                    (refused, _) => refused,
                };
            }
        }
    }
    options
}
