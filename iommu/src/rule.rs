//! Whether a PCI function may be handed to a driver, and with what mark
//! (docs/iommu.md 11.4). The rule is here, in one function, so that it can be
//! read and tested apart from the machine.

use pci::{Address, Function, Header};

use crate::config::Config;
use crate::dmar::{Cover, Dmar};

/// What the kernel knows of the machine's IOMMU.
#[derive(Clone, Copy)]
pub enum Machine<'a> {
    /// The firmware describes none.
    None,
    /// It describes one in a table the kernel could not read: there is one,
    /// and the kernel cannot drive it.
    Unreadable,
    /// The units of `dmar`; `driven[n]` if the kernel runs unit `n`, and
    /// `remapping` if interrupts are remapped on every one of them.
    Units {
        dmar: &'a Dmar,
        driven: &'a [bool],
        remapping: bool,
    },
}

/// Why a function is not handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Reason {
    /// A bridge, or a header the kernel does not know.
    NotEndpoint = 1,
    /// A host bridge: the chipset's own.
    HostBridge = 2,
    /// Behind a bridge: its isolation group is not known without ACS.
    BehindBridge = 3,
    /// One of several functions of a device, which can reach each other.
    MultiFunction = 4,
    /// No IOMMU is in its path and the boot option does not name it.
    NotTrusted = 5,
    /// Firmware reserved memory for it (`RMRR`).
    Reserved = 6,
    /// It is under a unit the kernel cannot drive.
    NotDriven = 7,
    /// The firmware's table puts it under more than one unit.
    Conflict = 8,
}

/// What the rule says of a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Behind unit `unit`, which confines its DMA. `weaker` if nothing
    /// confines the interrupts it can raise.
    Confined { unit: usize, weaker: bool },
    /// No IOMMU in its path, and named at boot: it reaches all of memory.
    Trusted,
    Refused(Reason),
}

/// The rule. `alone` says that the function's device has no other function.
/// `bridge` gives a bridge's secondary and subordinate bus.
pub fn verdict(
    function: &Function,
    alone: bool,
    machine: Machine,
    config: &Config,
    bridge: &impl Fn(Address) -> Option<(u8, u8)>,
) -> Verdict {
    if !matches!(function.header, Header::Endpoint { .. }) {
        return Verdict::Refused(Reason::NotEndpoint);
    }
    // Base class 06, subclass 00.
    if function.class >> 8 == 0x0600 {
        return Verdict::Refused(Reason::HostBridge);
    }
    if function.parent.is_some() {
        return Verdict::Refused(Reason::BehindBridge);
    }
    if !alone || function.address.function() != 0 {
        return Verdict::Refused(Reason::MultiFunction);
    }
    let trusted = || {
        if config.trusts(function.address) {
            Verdict::Trusted
        } else {
            Verdict::Refused(Reason::NotTrusted)
        }
    };
    match machine {
        Machine::None => trusted(),
        Machine::Unreadable => Verdict::Refused(Reason::NotDriven),
        Machine::Units {
            dmar,
            driven,
            remapping,
        } => {
            if dmar.reserved(function.address, bridge) {
                return Verdict::Refused(Reason::Reserved);
            }
            match dmar.cover(function.address, bridge) {
                Cover::None => trusted(),
                Cover::Conflict => Verdict::Refused(Reason::Conflict),
                Cover::Unit(unit) if driven.get(unit) == Some(&true) => Verdict::Confined {
                    unit,
                    weaker: !remapping,
                },
                Cover::Unit(_) => Verdict::Refused(Reason::NotDriven),
            }
        }
    }
}
