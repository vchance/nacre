//! The kernel's boot options (docs/iommu.md 11.5): text from a file beside the
//! kernel, or from the device tree's `bootargs`.
//!
//! Words are separated by spaces, tabs or line ends; `#` begins a comment that
//! runs to the end of its line. Three words are understood:
//!
//! ```text
//! trusted-dma=0000:00:03.0,01:00.0
//! hot-plug-ports=00:1d.0
//! shared-groups=off
//! ```
//!
//! the first two each a list of PCI functions as `segment:bus:device.function` in
//! hexadecimal, the segment optional (0). A list with anything wrong in it
//! names nothing: half a list of devices allowed to write all of memory is
//! not a thing to guess at.
//!
//! `hot-plug-ports` names root ports whose slot is Hot-Plug Capable behind
//! which an endpoint found at boot may still be handed out (the owner's
//! decision, `docs/design-nvme.md` section 12); without it, it is not.
//!
//! `shared-groups=off` gives back the rule that hands out no function of a
//! shared isolation group (`docs/design-shared-groups.md`; the owner's
//! decision of 2026-12-25 is that without it one may be). It only narrows,
//! so it is read the other way from the lists: what could have been meant to
//! say it turns sharing off. That is any word not understood that has `share`
//! or `group` in it, in any case, and any byte that is not ASCII, which a text
//! saved in another encoding has, after a UTF-8 byte order mark at the start.
//! Once off it stays off: no later word turns it on again.

use pci::Address;

/// The most devices the option names.
pub const TRUSTED: usize = 8;

/// What the options say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    trusted: [Option<Address>; TRUSTED],
    hot_plug: [Option<Address>; TRUSTED],
    shared: bool,
    /// Words that were not understood, or were wrong: reported at boot.
    pub ignored: usize,
    /// The root task's words (`nacre_usb::words::ROOT`), which a USB kernel's reads and checks: any
    /// other kernel reports them with `ignored`.
    pub usb_words: usize,
}

impl Config {
    /// What a machine with no options has.
    pub const NONE: Config = Config {
        trusted: [None; TRUSTED],
        hot_plug: [None; TRUSTED],
        shared: true,
        ignored: 0,
        usb_words: 0,
    };

    /// Reads `text`. It never fails: what it does not understand it counts.
    pub fn parse(text: &[u8]) -> Config {
        let mut config = Config::NONE;
        let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
        // NULs at the end close a string; one inside is UTF-16, or unknown.
        let end = text.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1);
        if text[..end].iter().any(|&b| b == 0 || !b.is_ascii()) {
            config.shared = false;
        }
        for line in text.split(|&b| b == b'\n' || b == b'\r') {
            let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
            for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
                if word.is_empty() {
                    continue;
                }
                // Of the lists, said twice, the later one stands.
                if word == b"shared-groups=off" {
                    config.shared = false;
                } else if word == b"shared-groups=on" {
                    // The default, and no word takes `off` back.
                } else if let Some(Some(trusted)) = word.strip_prefix(b"trusted-dma=").map(list) {
                    config.trusted = trusted;
                } else if nacre_usb::words::is_in(word, nacre_usb::words::ROOT) {
                    // The root task's (docs/design-usb.md U9; `nvme=off`:
                    // docs/design-one-kernel.md 11).
                    config.usb_words += 1;
                    if holds(word, b"share") || holds(word, b"group") {
                        config.shared = false;
                    }
                } else if let Some(Some(ports)) = word.strip_prefix(b"hot-plug-ports=").map(list) {
                    config.hot_plug = ports;
                } else {
                    config.ignored += 1;
                    if holds(word, b"share") || holds(word, b"group") {
                        config.shared = false;
                    }
                }
            }
        }
        config
    }

    /// The functions named as trusted-DMA devices.
    pub fn trusted(&self) -> impl Iterator<Item = Address> + '_ {
        self.trusted.iter().flatten().copied()
    }

    /// Whether `function` is named.
    pub fn trusts(&self, function: Address) -> bool {
        self.trusted().any(|named| named == function)
    }

    /// Whether one function of a shared group may be handed out
    /// ([`crate::share`]). True without an option.
    pub fn shared_groups(&self) -> bool {
        self.shared
    }

    /// Turns sharing off whatever the words said: the options were cut
    /// short, and what was cut off may have been the word that turns it off.
    pub fn no_sharing(&mut self) {
        self.shared = false;
    }

    /// Whether the root port `port` is named in `hot-plug-ports`.
    pub fn allows_hot_plug(&self, port: Address) -> bool {
        self.hot_plug.iter().flatten().any(|&named| named == port)
    }
}

/// Whether the text asks for no NVMe drive: any word beginning `nvme`, in any
/// case, but `nvme=on` (`nacre_usb::options` reads by the same rule).
pub fn asks_nvme_off(text: &[u8]) -> bool {
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
    text.split(|&b| b == b'\n' || b == b'\r').any(|line| {
        let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
        line.split(|&b| b == b' ' || b == b'\t' || b == 0).any(|word| {
            word.get(..4).is_some_and(|start| start.eq_ignore_ascii_case(b"nvme")) && word != b"nvme=on"
        })
    })
}

/// What became of the options file.
#[derive(Clone, Copy, Debug, Default)]
pub struct File {
    /// Secure Boot is on, or unknown: it was not opened.
    pub not_opened: bool,
    /// It is longer than what is kept.
    pub cut: bool,
    /// It is there and could not be read.
    pub unread: bool,
}

/// The options as the root task of `full` is given them: `text`, the file's or
/// the image's own; `nvme=off` again if the image's own asks for it, so that a
/// file cannot take that back; and a word for what became of the file. Each
/// addition is a line of its own, after a comment or a word cut in two.
/// Returns the length in `out`; what does not fit is left out from the front
/// of `text`'s end, never an addition.
pub fn root_text(text: &[u8], built_in: &[u8], file: File, out: &mut [u8]) -> usize {
    let mut additions: [&[u8]; 3] = [b""; 3];
    if asks_nvme_off(built_in) {
        additions[0] = b"\nnvme=off";
    }
    if file.not_opened {
        additions[1] = b"\nnacre-options=secure-boot";
    }
    if file.unread {
        additions[2] = b"\nnacre-options=unread";
    } else if file.cut {
        additions[2] = b"\nnacre-options=cut";
    }
    let added: usize = additions.iter().map(|one| one.len()).sum();
    let mut length = text.len().min(out.len().saturating_sub(added));
    out[..length].copy_from_slice(&text[..length]);
    for one in additions {
        let end = (length + one.len()).min(out.len());
        out[length..end].copy_from_slice(&one[..end - length]);
        length = end;
    }
    length
}

/// Whether `part` is in `word`, whatever the case of its letters.
fn holds(word: &[u8], part: &[u8]) -> bool {
    word.windows(part.len()).any(|at| at.eq_ignore_ascii_case(part))
}

fn list(text: &[u8]) -> Option<[Option<Address>; TRUSTED]> {
    let mut named = [None; TRUSTED];
    let mut count = 0;
    for item in text.split(|&b| b == b',') {
        let address = function(item)?;
        if named[..count].contains(&Some(address)) {
            continue;
        }
        *named.get_mut(count)? = Some(address);
        count += 1;
    }
    Some(named)
}

/// `ssss:bb:dd.f` or `bb:dd.f`.
fn function(text: &[u8]) -> Option<Address> {
    let mut parts = text.rsplit(|&b| b == b':');
    let last = parts.next()?;
    let bus = hex(parts.next()?, 2)?;
    let segment = match parts.next() {
        Some(segment) => hex(segment, 4)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    let mut halves = last.split(|&b| b == b'.');
    let device = hex(halves.next()?, 2)?;
    let function = hex(halves.next()?, 1)?;
    if halves.next().is_some() {
        return None;
    }
    Address::new(segment as u16, bus as u8, u8::try_from(device).ok()?, function as u8)
}

/// A hexadecimal number of 1 to `digits` digits.
fn hex(text: &[u8], digits: usize) -> Option<u32> {
    if text.is_empty() || text.len() > digits {
        return None;
    }
    text.iter().try_fold(0u32, |value, &b| {
        Some(value << 4 | (b as char).to_digit(16)?)
    })
}
