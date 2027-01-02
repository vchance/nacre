//! The boot options that are about USB (`docs/design-usb.md` 4.2 (5)), read as
//! the other options are: words split by blanks, `#` starts a comment. The
//! other words are not this module's.
//!
//! `nvme=off`: the `full` kernel claims no NVMe drive, and so does any other
//! word with `nvme` in it, in any case, but `nvme=on`: whoever wrote one
//! meant something about the drive. A UTF-8 byte order mark at the start
//! is skipped. `nacre-options=` words are the kernel's own
//! (`iommu::config::root_text`): what became of the file.
//!
//! `usb=off`: no controller is taken. `usb-keyboard=<port path>`: the one port
//! whose keyboard may type: a controller's port, `2`, or a port of a hub,
//! `2.1`. The path is the whole of it: `2` names what is plugged into the
//! computer there, never a keyboard behind a hub on it. **What cannot be
//! understood names no port**: a keyboard has the power of the person at the
//! shell, so a mistake or a second word that says otherwise leaves no keyboard
//! bound, and is said.
//!
//! `usb-net=<port path>`: the one port whose network adapter is served, by the
//! same rule.

use crate::words::{KERNEL, ROOT, asks_no_nvme, is_in};
use crate::bind::PortPath;

/// Why `usb-keyboard=` names no port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not a port path.
    NotAPath,
    /// Two words that do not name the same port.
    Twice,
    /// `usb-net=` is not a port path.
    NetNotAPath,
    /// Two `usb-net=` words that do not name the same port.
    NetTwice,
    /// `usb-mouse=` is not a port path.
    MouseNotAPath,
    /// Two `usb-mouse=` words that do not name the same port.
    MouseTwice,
}

impl Refused {
    /// The sentence for the log.
    pub fn sentence(self) -> &'static str {
        match self {
            Refused::NotAPath => "usb-keyboard= is not a port number; no USB keyboard will type",
            Refused::Twice => "usb-keyboard= is given twice and differs; no USB keyboard will type",
            Refused::NetNotAPath => "usb-net= is not a port number; no USB network adapter is used",
            Refused::NetTwice => "usb-net= is given twice and differs; no USB network adapter is used",
            Refused::MouseNotAPath => "usb-mouse= is not a port number; no USB mouse moves the pointer",
            Refused::MouseTwice => "usb-mouse= is given twice and differs; no USB mouse moves the pointer",
        }
    }
}

/// What the options say of USB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// `usb=off`.
    pub off: bool,
    /// `nvme=off`: not USB's, and here because the root task reads the
    /// options with this.
    pub nvme_off: bool,
    /// The kernel did not open the file: Secure Boot is on, or unknown.
    pub not_opened: bool,
    /// The file was cut short, or could not be read.
    pub cut: bool,
    /// A word that nothing reads: a typing mistake, or a file in another
    /// encoding.
    pub unknown: bool,
    /// The port path `usb-keyboard=` names, if any.
    pub keyboard: Result<Option<PortPath>, Refused>,
    /// The port path `usb-net=` names, if any.
    pub net: Result<Option<PortPath>, Refused>,
    /// The port path `usb-mouse=` names, if any: a mouse has the power of the
    /// person's hand, by the same rule as the keyboard.
    pub mouse: Result<Option<PortPath>, Refused>,
}

/// What one more word naming a port adds to those before it.
fn named(before: Result<Option<PortPath>, Refused>, value: &[u8], bad: Refused, twice: Refused) -> Result<Option<PortPath>, Refused> {
    let port = core::str::from_utf8(value).ok().and_then(PortPath::parse).ok_or(bad);
    match (before, port) {
        (Ok(None), port) => port.map(Some),
        (Ok(Some(before)), Ok(port)) if before == port => Ok(Some(port)),
        (Ok(Some(_)), _) => Err(twice),
        // The first fault stays.
        (refused, _) => refused,
    }
}

/// Reads the options' text.
pub fn parse(text: &[u8]) -> Options {
    let mut options = Options {
        off: false,
        nvme_off: false,
        not_opened: false,
        cut: false,
        unknown: false,
        keyboard: Ok(None),
        net: Ok(None),
        mouse: Ok(None),
    };
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
    for line in text.split(|&b| b == b'\n' || b == b'\r') {
        let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
        for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
            // Whatever else the word is.
            options.nvme_off |= asks_no_nvme(word);
            if word == b"usb=off" {
                options.off = true;
            } else if let Some(value) = word.strip_prefix(b"usb-keyboard=") {
                options.keyboard = named(options.keyboard, value, Refused::NotAPath, Refused::Twice);
                options.unknown |= options.keyboard.is_err();
            } else if let Some(value) = word.strip_prefix(b"usb-net=") {
                options.net = named(options.net, value, Refused::NetNotAPath, Refused::NetTwice);
                options.unknown |= options.net.is_err();
            } else if let Some(value) = word.strip_prefix(b"usb-mouse=") {
                options.mouse = named(options.mouse, value, Refused::MouseNotAPath, Refused::MouseTwice);
                options.unknown |= options.mouse.is_err();
            } else if word == b"nacre-options=secure-boot" {
                options.not_opened = true;
            } else if word == b"nacre-options=cut" || word == b"nacre-options=unread" {
                options.cut = true;
            } else if !word.is_empty() && !is_in(word, KERNEL) && !is_in(word, ROOT) {
                options.unknown = true;
            }
        }
    }
    options
}
