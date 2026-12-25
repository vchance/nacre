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
//! so it is read the other way from the lists: any word that begins with
//! `shared-group` and is not exactly `shared-groups=on` turns sharing off.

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
}

impl Config {
    /// What a machine with no options has.
    pub const NONE: Config = Config {
        trusted: [None; TRUSTED],
        hot_plug: [None; TRUSTED],
        shared: true,
        ignored: 0,
    };

    /// Reads `text`. It never fails: what it does not understand it counts.
    pub fn parse(text: &[u8]) -> Config {
        let mut config = Config::NONE;
        for line in text.split(|&b| b == b'\n' || b == b'\r') {
            let line = line.split(|&b| b == b'#').next().unwrap_or(&[]);
            for word in line.split(|&b| b == b' ' || b == b'\t' || b == 0) {
                if word.is_empty() {
                    continue;
                }
                // Said twice: the later one stands.
                if word.starts_with(b"shared-group") {
                    config.shared = word == b"shared-groups=on";
                    if !config.shared && word != b"shared-groups=off" {
                        config.ignored += 1;
                    }
                } else if let Some(Some(trusted)) = word.strip_prefix(b"trusted-dma=").map(list) {
                    config.trusted = trusted;
                } else if let Some(Some(ports)) = word.strip_prefix(b"hot-plug-ports=").map(list) {
                    config.hot_plug = ports;
                } else {
                    config.ignored += 1;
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

    /// Whether the root port `port` is named in `hot-plug-ports`.
    pub fn allows_hot_plug(&self, port: Address) -> bool {
        self.hot_plug.iter().flatten().any(|&named| named == port)
    }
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
