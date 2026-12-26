//! What differs between controllers, as `xhci` tells the root task
//! (`user::link::usb::ABOUT`, `docs/design-usb.md` 10.7): numbers in the four
//! words of one answer, and the lines that say them. Both programs say them
//! from here, so the words are the same. The answer is input from a driver
//! that is not trusted: [`About::from_words`] takes only what can be.

use core::fmt::Arguments;

/// The longest hand-off a driver may claim, in ms.
const HANDOFF_MOST_MS: u64 = 600_000;
/// Scratchpad pages a controller can ask for (`HCSPARAMS2`).
const SCRATCHPADS_MOST: u16 = 1023;
const ADDRESSES_64: u8 = 1;
const MESSAGE: u8 = 2;
const FIRMWARE_SHIFT: u8 = 2;

/// The root ports of one revision of USB: how many, the first and the last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ports {
    /// How many; 0 for none, and then the others are 0.
    pub count: u8,
    /// The lowest port number.
    pub first: u8,
    /// The highest.
    pub last: u8,
}

/// How the firmware gave the controller up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Firmware {
    /// There was nothing to hand over.
    #[default]
    None,
    /// It let go.
    Released,
    /// It did not, and the controller was taken from it.
    Taken,
}

/// One controller's details.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct About {
    /// `HCIVERSION`, in BCD.
    pub version: u16,
    pub ports: u8,
    pub slots: u8,
    pub scratchpads: u16,
    /// 32 or 64.
    pub context_bytes: u8,
    pub addresses_64: bool,
    pub usb2: Ports,
    pub usb3: Ports,
    /// Where in the registers the Legacy Support capability is.
    pub legacy: Option<u32>,
    pub firmware: Firmware,
    pub firmware_ms: u32,
    /// It interrupts with a message; else it is looked at on a timer.
    pub message: bool,
}

impl About {
    /// The answer's words.
    pub fn words(&self) -> [u64; 4] {
        let flags = if self.addresses_64 { ADDRESSES_64 } else { 0 }
            | if self.message { MESSAGE } else { 0 }
            | (self.firmware as u8) << FIRMWARE_SHIFT;
        let ports =
            |p: Ports| u64::from(p.count) | u64::from(p.first) << 8 | u64::from(p.last) << 16;
        [
            u64::from(self.version)
                | u64::from(self.ports) << 16
                | u64::from(self.slots) << 24
                | u64::from(self.scratchpads) << 32
                | u64::from(self.context_bytes) << 48
                | u64::from(flags) << 56,
            ports(self.usb2) | ports(self.usb3) << 24,
            u64::from(self.legacy.unwrap_or(0)),
            u64::from(self.firmware_ms),
        ]
    }

    /// What `words` say of a controller whose registers take `registers`
    /// bytes, or `None` if no controller can be so.
    pub fn from_words(words: [u64; 4], registers: usize) -> Option<About> {
        let [first, two, legacy, ms] = words;
        let flags = (first >> 56) as u8;
        let ports = (first >> 16) as u8;
        let of = |at: u64| {
            let p = Ports {
                count: at as u8,
                first: (at >> 8) as u8,
                last: (at >> 16) as u8,
            };
            let can = match p.count {
                0 => p.first == 0 && p.last == 0,
                n => {
                    p.first >= 1
                        && p.first <= p.last
                        && p.last <= ports
                        && n - 1 <= p.last - p.first
                }
            };
            can.then_some(p)
        };
        let about = About {
            version: first as u16,
            ports,
            slots: (first >> 24) as u8,
            scratchpads: (first >> 32) as u16,
            context_bytes: (first >> 48) as u8,
            addresses_64: flags & ADDRESSES_64 != 0,
            usb2: of(two)?,
            usb3: of(two >> 24)?,
            legacy: match u32::try_from(legacy).ok()? {
                0 => None,
                // A capability's place: past the fixed registers, a word's
                // multiple, and inside what there is.
                at if at >= 32 && at % 4 == 0 && (at as usize).checked_add(4)? <= registers => {
                    Some(at)
                }
                _ => return None,
            },
            firmware: match flags >> FIRMWARE_SHIFT {
                0 => Firmware::None,
                1 => Firmware::Released,
                2 => Firmware::Taken,
                _ => return None,
            },
            firmware_ms: (ms <= HANDOFF_MOST_MS).then_some(ms as u32)?,
            message: flags & MESSAGE != 0,
        };
        let can = about.ports >= 1
            && about.slots >= 1
            && about.scratchpads <= SCRATCHPADS_MOST
            && matches!(about.context_bytes, 32 | 64)
            && two >> 48 == 0
            && u16::from(about.usb2.count) + u16::from(about.usb3.count) <= u16::from(ports);
        can.then_some(about)
    }

    /// The lines about its capabilities.
    pub fn capability_lines(&self, mut say: impl FnMut(Arguments<'_>)) {
        say(format_args!(
            "capability: xHCI {:x}.{:02x}, {} ports, {} slots, {} scratchpad pages, contexts of {} bytes, {}-bit",
            self.version >> 8,
            self.version & 0xff,
            self.ports,
            self.slots,
            self.scratchpads,
            self.context_bytes,
            if self.addresses_64 { 64 } else { 32 }
        ));
        for (ports, name) in [(self.usb2, "USB 2"), (self.usb3, "USB 3")] {
            if ports.count != 0 {
                say(format_args!(
                    "capability: {name} ports: {}, from {} to {}",
                    ports.count, ports.first, ports.last
                ));
            }
        }
        match self.legacy {
            Some(at) => say(format_args!("capability: Legacy Support at {at:#x}")),
            None => say(format_args!("capability: no Legacy Support")),
        }
    }

    /// The line about the firmware's hand-off.
    pub fn firmware_line(&self, mut say: impl FnMut(Arguments<'_>)) {
        let ms = self.firmware_ms;
        match self.firmware {
            Firmware::None => say(format_args!("firmware: there is nothing to hand over")),
            Firmware::Released => say(format_args!(
                "firmware: let go of the controller after {ms} ms"
            )),
            Firmware::Taken => say(format_args!(
                "firmware: did NOT let go in {ms} ms; the controller was taken from it"
            )),
        }
    }

    /// The line about its interrupt.
    pub fn interrupt_line(&self, mut say: impl FnMut(Arguments<'_>)) {
        let how = if self.message {
            "a message"
        } else {
            "no message; looked for on a timer"
        };
        say(format_args!("interrupt: {how}"));
    }
}
