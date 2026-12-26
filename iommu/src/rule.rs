//! Whether a PCI function may be handed to a driver, and with what mark
//! (docs/iommu.md 11.4, docs/design-nvme.md K1). The rule is here, in one
//! function, so that it can be read and tested apart from the machine.
//!
//! A function is handed out only if its isolation group is proved to hold it
//! alone. Two shapes are proved:
//!
//! * an endpoint on a root bus, function 0 of a device with no other
//!   function: its group is itself;
//! * an endpoint behind a **root port** that is itself on a root bus, where
//!   the port is function 0 of a device with no other function, the port's
//!   secondary bus is its only bus (nothing deeper), and the endpoint is the
//!   only function found on it. Its group is the port and the endpoint. The
//!   port is never handed out (it is not an endpoint), so the group holds at
//!   most one function that can be, and the once-a-boot rule
//!   (`quality::SPENT`) makes that once a boot.
//!
//! That a device has no other function is asked of functions 1 to 7
//! themselves, whatever function 0 says ([`siblings`]): at boot and at the
//! claim, and behind a root port at the attach too. A function that answers
//! nothing cannot be found.
//!
//! Handing out one function of a shared group, with the others held off, is
//! [`crate::share`]; handing out behind a root port that shares its device is
//! [`crate::ports`], which the kernel does not use yet.
//!
//! Anything else, a switch, a bridge with other functions, a second function
//! behind the port, a port whose kind or buses the kernel cannot read, or a
//! machine with more functions than the kernel keeps, stays not handed out:
//! what the rule cannot prove, it refuses.

use pci::{Address, Below, ConfigRead, ConfigWrite, Function, Header, PortType, capabilities, express, extended_capabilities};

use crate::config::Config;
use crate::dmar::{Cover, Dmar, UNITS};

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
    /// Behind a bridge that is not a root port on a root bus with one bus
    /// below it (a switch, a PCI bridge, a deeper tree): its group is not
    /// known.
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
    /// Its root port is one of several functions of a device: what is
    /// behind the others shares its group.
    SharedPort = 9,
    /// Something else is behind its root port, or may be: another function
    /// on the port's bus, or more functions on the machine than the kernel
    /// keeps.
    SharedGroup = 10,
    /// Its root port could not be set to isolate it and forward its
    /// requests (ACS, command register), or it or the endpoint no longer
    /// read as they did at boot ([`unchanged`]).
    PortRefused = 11,
    /// Its root port's slot can take a device out and another in (Hot-Plug
    /// Capable), and the boot options do not name the port.
    HotPlug = 12,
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

/// The ACS control bits the kernel turns on in a root port before an
/// endpoint behind it is handed out (PCIe 6.0, 7.7.8): Source Validation,
/// Translation Blocking, Request Redirect, Completion Redirect, Upstream
/// Forwarding. Those the port's capability lacks are not asked for. Every
/// other control bit is cleared, among them P2P Egress Control (bit 5) and
/// Direct Translated P2P (bit 6), which firmware may have turned on and
/// which would let requests past the redirects.
pub const ACS_ISOLATE: u16 = 1 << 0 | 1 << 1 | 1 << 2 | 1 << 3 | 1 << 4;
/// The extended capability ID of ACS.
const ACS: u16 = 0x0d;

/// A bridge's ACS capability: where it is, and its capability and control
/// registers as one word (control in the high half), as read at boot or as
/// [`isolate`] left them. `word` is all ones if they could not be read, or do
/// not look as `layout` says they must: then nothing is written there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Acs {
    pub offset: u16,
    pub word: u32,
    pub layout: Layout,
}

/// Where the ACS capability and control registers are, from the capability's
/// offset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    /// As PCIe has it: two halves of the word at 4.
    #[default]
    Standard,
    /// The root ports of Intel's 100 and 200 series chipsets
    /// ([`intel_pch`]): a word each, capability at 4, control at 8.
    IntelPch,
}

/// Whether a root port of these IDs lays ACS out as [`Layout::IntelPch`].
/// The list is closed: nothing is written at another offset than the
/// standard's in a device not named here (docs/design-shared-ports.md 3.4).
pub(crate) fn intel_pch(vendor: u16, device: u16) -> bool {
    vendor == 0x8086
        && matches!(
            device,
            // 100 series and C230 series, root ports 1 to 16 and 17 to 20.
            0xa110..=0xa11f | 0xa167..=0xa16a
            // 200 series, root ports 1 to 16 and 17 to 24.
            | 0xa290..=0xa29f | 0xa2e7..=0xa2ee
            // The mobile parts of that time (Sunrise Point-LP).
            | 0x9d10..=0x9d1b
        )
}

/// The capability and control of the ACS capability at `offset` of `at`, as
/// one word, control in the high half; all ones if they cannot be read.
///
/// The [`Layout::IntelPch`] registers are believed only if they look like
/// that: room for both, no other capability starting in them, nothing in the
/// high half of the capability word (where the standard has its control
/// register), no reserved capability bit, no egress vector without egress
/// control, and no control bit that the capability does not offer. Else all
/// ones.
pub(crate) fn acs_word(config: &impl ConfigRead, at: Address, offset: u16, layout: Layout) -> u32 {
    let last = match layout {
        Layout::Standard => 0x1000 - 8,
        Layout::IntelPch => 0x1000 - 12,
    };
    if offset > last {
        return u32::MAX;
    }
    if layout == Layout::Standard {
        return config.read(at, offset + 4);
    }
    let header = config.read(at, offset);
    let next = (header >> 20) as u16 & !3;
    let capability = config.read(at, offset + 4);
    let control = config.read(at, offset + 8);
    let looks = !(offset + 4..offset + 12).contains(&next)
        && capability & 0xffff_0080 == 0
        && (capability & 1 << 5 != 0 || capability & 0xff00 == 0)
        && control & !(capability & 0x7f) == 0;
    if looks { capability | control << 16 } else { u32::MAX }
}

/// What the kernel read of a function at boot, and what became of it. All but
/// `siblings` is of a bridge only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Port {
    /// Its PCI Express capability says it is a root port.
    pub root: bool,
    /// A function other than device 0 function 0 answers on its secondary
    /// bus, listed by the walk or not ([`hidden`]).
    pub hidden: bool,
    /// Another function of its own device answers, whether or not
    /// function 0 says it has others ([`siblings`]).
    pub siblings: bool,
    /// Its PCI Express capability says it has a slot, and the slot is
    /// Hot-Plug Capable (PCIe 6.0, 7.5.3.9), or the slot's capabilities read
    /// as all ones.
    pub hot_plug: bool,
    /// Its ACS capability, if it has one.
    pub acs: Option<Acs>,
    /// [`isolate`] set it up, and it took the settings.
    pub isolated: bool,
    /// The kernel set it to isolate and forward for an endpoint behind it
    /// ([`isolate`]), and it did not take the settings, or it changed.
    pub refused: bool,
}

/// Reads what the rule needs of the function `bridge`, at boot. Of anything
/// but a bridge, that is only whether it has siblings.
pub fn port(config: &impl ConfigRead, bridge: &Function) -> Port {
    let siblings = siblings(config, bridge);
    if !matches!(bridge.header, Header::Bridge { .. }) {
        return Port { siblings, ..Port::default() };
    }
    let at = bridge.address;
    let express = capabilities(config, bridge).find_map(|cap| express(config, bridge, cap));
    // PCI Express Capabilities bit 8, Slot Implemented; Slot Capabilities
    // bit 6, Hot-Plug Capable.
    let hot_plug = express.is_some_and(|e| {
        let offset = u16::from(e.offset);
        config.read(at, offset) >> 16 & 1 << 8 != 0 && {
            let slot = config.read(at, offset + 0x14);
            slot == u32::MAX || slot & 1 << 6 != 0
        }
    });
    let root = express.is_some_and(|e| e.port == PortType::RootPort);
    let layout = if root && intel_pch(bridge.vendor, bridge.device) {
        Layout::IntelPch
    } else {
        Layout::Standard
    };
    let acs = extended_capabilities(config, bridge).find(|cap| cap.id == ACS).map(|cap| Acs {
        offset: cap.offset,
        word: acs_word(config, at, cap.offset, layout),
        layout,
    });
    Port {
        root,
        hidden: hidden(config, bridge),
        siblings,
        hot_plug,
        acs,
        isolated: false,
        refused: false,
    }
}

/// Whether the root port `port` and the endpoint `endpoint` behind it still
/// read as the boot walk found them and as `snapshot` (the port's [`Port`])
/// says: the same vendor, device, class and header type of each, the port's
/// primary, secondary and subordinate bus, and all [`port`] reads again: no
/// function on its bus but the endpoint, none beside it in its device, the
/// same slot, the same ACS capability and control (as boot left it, or as
/// [`isolate`] set it). Once [`isolate`] has set it up, it still forwards.
/// Anything else, a bus widened or a bridge or another function where the
/// walk found none, and the snapshot the rule judged is not the machine.
pub fn unchanged(config: &impl ConfigRead, port: &Function, endpoint: &Function, snapshot: &Port) -> bool {
    let Header::Bridge { secondary, subordinate } = port.header else {
        return false;
    };
    let same = |f: &Function, kind: u8| {
        let at = f.address;
        config.read(at, 0) == u32::from(f.device) << 16 | u32::from(f.vendor)
            && config.read(at, 8) >> 8 == f.class
            // The multi-function bit is not compared: functions 1 to 7 are
            // asked anyway (`hidden`, `siblings`).
            && (config.read(at, 0x0c) >> 16) as u8 & 0x7f == kind
    };
    let buses = u32::from(subordinate) << 16 | u32::from(secondary) << 8 | u32::from(port.address.bus());
    let now = Port {
        isolated: snapshot.isolated,
        refused: snapshot.refused,
        ..self::port(config, port)
    };
    matches!(endpoint.header, Header::Endpoint { .. })
        && endpoint.parent == Some(port.address)
        && endpoint.address.bus() == secondary
        && same(endpoint, 0)
        && same(port, 1)
        && config.read(port.address, 0x18) & 0x00ff_ffff == buses
        && now == *snapshot
        && (!snapshot.isolated || config.read(port.address, 4) & 6 == 6)
}

/// Whether nothing is at `at`: its ID register reads as all ones. Any other
/// answer is a function, also one the walk does not list (vendor 0, or 1 for
/// "not ready yet").
pub(crate) fn absent(config: &impl ConfigRead, at: Address) -> bool {
    config.read(at, 0) == u32::MAX
}

/// Whether another function of the device of `function` answers. The walk
/// looks for them only if function 0's header says it has others
/// (`pci::enumerate`); an endpoint that does not say so may still have one
/// that reaches it past the IOMMU, and a port may share its device with
/// another port, and what is behind that one with what is behind it.
///
/// If `function` itself is silent, that the others are shows nothing, and it
/// counts as `true`. So does a device that answers alike at every function
/// number, as one of conventional PCI may.
pub fn siblings(config: &impl ConfigRead, function: &Function) -> bool {
    ask(config, function).is_err()
}

/// Asks the other functions of the device of `function`, as [`siblings`]
/// says: [`Unprepared::Sibling`] if one answers, [`Unprepared::Silent`] if
/// none does and `function` does not either. It is asked last, so that it
/// answered after the others were silent.
fn ask(config: &impl ConfigRead, function: &Function) -> Result<(), Unprepared> {
    let at = function.address;
    let other = |f| Address::new(at.segment(), at.bus(), at.device(), f);
    if (0..8).filter(|&f| f != at.function()).any(|f| other(f).is_none_or(|other| !absent(config, other))) {
        return Err(Unprepared::Sibling);
    }
    if absent(config, at) {
        return Err(Unprepared::Silent);
    }
    Ok(())
}

/// Why a function the rule lets out is not handed out at a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unprepared {
    /// Another function of its device answered. For the rest of the boot.
    Sibling,
    /// It did not answer itself. A later claim asks again.
    Silent,
    /// Its root port, or what is behind that, is not as it was at boot, or
    /// the port did not take its settings. For the rest of the boot.
    Port,
}

/// Before `function`, which the rule lets out, is handed out, at every claim.
/// `holder` is what the claim rests on and `facts` what is known of that: the
/// root port above `function`, which is checked and set up ([`isolate`]), or,
/// on a root bus, `function` itself, whose device is asked again for a sibling
/// that appeared since the boot walk. What refuses it for the boot is kept in
/// `facts`, where the rule sees it. Any other `holder` is refused.
pub fn prepare(config: &mut impl ConfigWrite, holder: &Function, function: &Function, facts: &mut Port) -> Result<(), Unprepared> {
    match function.parent {
        None if holder.address == function.address => {
            let asked = ask(config, function);
            facts.siblings |= asked == Err(Unprepared::Sibling);
            if facts.siblings { Err(Unprepared::Sibling) } else { asked }
        }
        Some(port) if holder.address == port && !facts.refused => {
            facts.refused = !isolate(config, holder, function, facts);
            if facts.refused { Err(Unprepared::Port) } else { Ok(()) }
        }
        _ => Err(Unprepared::Port),
    }
}

/// Whether a function other than device 0 function 0 answers behind the
/// root port `port`, including those the walk (`pci::enumerate`) does not
/// look for: functions 1 to 7 of device 0 whether or not function 0 says it
/// has others, and, when the port forwards ARI (alternative routing-ID)
/// requests, every other routing ID of its secondary bus, functions 8 to 255
/// of an ARI device. Without ARI forwarding, devices 1 to 31 are not asked:
/// below a root port they may alias device 0. A Device Control 2 that reads
/// as all ones counts as forwarding.
pub fn hidden(config: &impl ConfigRead, port: &Function) -> bool {
    let Header::Bridge { secondary, .. } = port.header else {
        return false;
    };
    let segment = port.address.segment();
    let present = |devfn: u8| {
        Address::new(segment, secondary, devfn >> 3, devfn & 7).is_none_or(|at| !absent(config, at))
    };
    let last = if ari_forwarding(config, port) { 255 } else { 7 };
    (1..=last).any(present)
}

/// Whether the port forwards ARI requests: Device Control 2, bit 5, ARI
/// Forwarding Enable (PCIe 6.0, 7.5.3.16). A Device Control 2 that reads as
/// all ones counts as forwarding.
pub(crate) fn ari_forwarding(config: &impl ConfigRead, port: &Function) -> bool {
    match capabilities(config, port).find_map(|cap| express(config, port, cap)) {
        Some(e) if e.version >= 2 => {
            let control = config.read(port.address, u16::from(e.offset) + 0x28);
            control == u32::MAX || control & 1 << 5 != 0
        }
        _ => false,
    }
}

/// Sets the root port `port` up for an endpoint behind it, before that
/// endpoint is handed out: its ACS control set to exactly the bits of
/// [`ACS_ISOLATE`] its capability has, every other bit clear, if it has ACS;
/// then memory and bus-master forwarding
/// (command bits 1 and 2), without which a bridge passes neither the
/// driver's register accesses down nor the device's DMA up. Each is read
/// back: `false` if any did not take. Without ACS the group rule alone holds
/// (docs/design-nvme.md decision 2).
///
/// First, and before anything is written, the port and `endpoint` are
/// checked against `snapshot`, the port's [`Port`] ([`unchanged`]): `false`
/// if they differ. On success `snapshot` records the ACS control written and
/// that the port is isolated.
pub fn isolate(config: &mut impl ConfigWrite, port: &Function, endpoint: &Function, snapshot: &mut Port) -> bool {
    if !unchanged(config, port, endpoint, snapshot) {
        return false;
    }
    let at = port.address;
    let mut took = true;
    if let Some(acs) = &mut snapshot.acs {
        // As read just now by `unchanged`.
        if acs.word == u32::MAX {
            return false;
        }
        took &= write_acs(config, at, acs);
    }
    // The high half is the status register, whose bits are cleared by writing
    // ones: zeros leave it alone.
    let command = config.read(at, 4);
    if command == u32::MAX {
        return false;
    }
    config.write(at, 4, command & 0xffff | 6);
    took &= config.read(at, 4) & 6 == 6;
    snapshot.isolated = took;
    took
}

/// Writes the ACS control of the port at `at` to the bits of [`ACS_ISOLATE`]
/// that `acs.word`, just read and not all ones, says it has, and reads it
/// back into `acs.word`. `false` if it did not take.
pub(crate) fn write_acs(config: &mut impl ConfigWrite, at: Address, acs: &mut Acs) -> bool {
    let want = acs.word as u16 & ACS_ISOLATE;
    // The control register is written whole: what firmware set beyond `want`
    // goes. In the standard layout the low half of its word, the capability
    // register, is read-only and written as it reads.
    let wanted = acs.word & 0xffff | u32::from(want) << 16;
    match acs.layout {
        Layout::Standard => config.write(at, acs.offset + 4, wanted),
        Layout::IntelPch => config.write(at, acs.offset + 8, u32::from(want)),
    }
    acs.word = acs_word(config, at, acs.offset, acs.layout);
    acs.word == wanted
}

/// The functions the kernel found at boot, as the rule needs them.
pub trait Tree {
    /// Every function found and kept, in any order.
    fn functions(&self) -> impl Iterator<Item = Function> + '_;
    /// Every function found was kept: none is missing from `functions`.
    fn complete(&self) -> bool;
    /// What is known of the function at `at` ([`port`]).
    fn port(&self, at: Address) -> Port;
}

/// The function at `at`.
fn find(tree: &impl Tree, at: Address) -> Option<Function> {
    tree.functions().find(|f| f.address == at)
}

/// The function at `at` is the only one of its device the walk listed.
fn listed_alone(tree: &impl Tree, at: Address) -> bool {
    let same = |f: &Function| {
        let a = f.address;
        (a.segment(), a.bus(), a.device()) == (at.segment(), at.bus(), at.device())
    };
    tree.functions().filter(same).count() == 1
}

/// The function at `at` is function 0 of a device with no other function:
/// the walk listed none, and none answered.
pub fn alone(tree: &impl Tree, at: Address) -> bool {
    at.function() == 0 && listed_alone(tree, at) && !tree.port(at).siblings
}

/// The function at `at` looks alone in the walk's list and is not: another
/// function of its device answered.
pub fn unlisted(tree: &impl Tree, at: Address) -> bool {
    listed_alone(tree, at) && tree.port(at).siblings
}

/// The secondary and subordinate bus of the bridge at `at`.
pub fn bridge(tree: &impl Tree, at: Address) -> Option<(u8, u8)> {
    match find(tree, at)?.header {
        Header::Bridge { secondary, subordinate } => Some((secondary, subordinate)),
        _ => None,
    }
}

/// Whether `bus` is in the range of a bridge of the segment other than the
/// root port `port`. The port is on a root bus, so no bridge is above it: the
/// bus numbers contradict each other, and where a request for that bus goes is
/// not known.
pub(crate) fn overlapped(tree: &impl Tree, port: Address, bus: u8) -> bool {
    tree.functions().any(|f| {
        f.address != port
            && f.address.segment() == port.segment()
            && matches!(f.header, Header::Bridge { secondary, subordinate } if (secondary..=subordinate).contains(&bus))
    })
}

/// For an endpoint behind the bridge at `parent`: `Ok` if its group is
/// proved to be that bridge, a root port, and itself.
/// With `beside`, a port that shares its device is not refused for that: the
/// caller judges the others ([`crate::ports`]).
fn behind_root_port(function: &Function, parent: Address, config: &Config, tree: &impl Tree, beside: bool) -> Result<(), Reason> {
    let port = find(tree, parent).ok_or(Reason::BehindBridge)?;
    let Header::Bridge { secondary, subordinate } = port.header else {
        return Err(Reason::BehindBridge);
    };
    // A root port on a root bus, which the walk followed, with one bus below.
    let facts = tree.port(parent);
    if port.parent.is_some()
        || port.below != Below::Scanned
        || !facts.root
        || port.address.segment() != function.address.segment()
        || function.address.bus() != secondary
        || subordinate != secondary
        || overlapped(tree, parent, secondary)
    {
        return Err(Reason::BehindBridge);
    }
    if !beside && !alone(tree, parent) {
        return Err(Reason::SharedPort);
    }
    let segment = function.address.segment();
    let others = tree.functions().any(|f| {
        f.address != function.address
            && (f.parent == Some(parent)
                || (f.address.segment() == segment && f.address.bus() == secondary))
    });
    if others || facts.hidden || !tree.complete() {
        return Err(Reason::SharedGroup);
    }
    // A slot that takes a device out and another in: what the rule judged
    // at boot may not be what is there at the claim. Only a port the owner
    // names, with the endpoint there at boot (it is, or it would not be
    // judged), and checked again at the claim and the attach (`unchanged`).
    if facts.hot_plug && !config.allows_hot_plug(parent) {
        return Err(Reason::HotPlug);
    }
    if facts.refused {
        return Err(Reason::PortRefused);
    }
    Ok(())
}

/// The rule.
pub fn verdict(function: &Function, machine: Machine, config: &Config, tree: &impl Tree) -> Verdict {
    judge(function, machine, config, tree, false)
}

/// The rule, with `beside` as [`behind_root_port`] takes it.
pub(crate) fn judge(function: &Function, machine: Machine, config: &Config, tree: &impl Tree, beside: bool) -> Verdict {
    if !matches!(function.header, Header::Endpoint { .. }) {
        return Verdict::Refused(Reason::NotEndpoint);
    }
    // Base class 06, subclass 00.
    if function.class >> 8 == 0x0600 {
        return Verdict::Refused(Reason::HostBridge);
    }
    if let Some(parent) = function.parent
        && let Err(reason) = behind_root_port(function, parent, config, tree, beside)
    {
        return Verdict::Refused(reason);
    }
    if !alone(tree, function.address) {
        return Verdict::Refused(Reason::MultiFunction);
    }
    let trusted = || {
        if config.trusts(function.address) {
            Verdict::Trusted
        } else {
            Verdict::Refused(Reason::NotTrusted)
        }
    };
    let bridge = |at| bridge(tree, at);
    match machine {
        Machine::None => trusted(),
        Machine::Unreadable => Verdict::Refused(Reason::NotDriven),
        Machine::Units {
            dmar,
            driven,
            remapping,
        } => {
            // A region naming the port itself, as an endpoint, counts too.
            if dmar.reserved(function.address, &bridge)
                || function.parent.is_some_and(|port| dmar.reserved(port, &bridge))
            {
                return Verdict::Refused(Reason::Reserved);
            }
            let cover = dmar.cover(function.address, &bridge);
            // The table must put the port under the unit it puts the
            // endpoint under: else it contradicts itself about the path.
            if let Some(port) = function.parent
                && dmar.cover(port, &bridge) != cover
            {
                return Verdict::Refused(Reason::Conflict);
            }
            match cover {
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

/// The buses behind root ports that need a context table at unit `unit`:
/// those of the endpoints the rule would hand out, confined by that unit,
/// were every unit driven. Each bus is visited once.
pub fn context_buses(dmar: &Dmar, config: &Config, tree: &impl Tree, unit: usize, mut visit: impl FnMut(u8)) {
    let driven = [true; UNITS];
    let machine = Machine::Units {
        dmar,
        driven: &driven[..dmar.units().len()],
        remapping: true,
    };
    let mut seen = [false; 256];
    for function in tree.functions().filter(|f| f.parent.is_some()) {
        let bus = function.address.bus();
        if matches!(verdict(&function, machine, config, tree), Verdict::Confined { unit: u, .. } if u == unit)
            && !seen[usize::from(bus)]
        {
            seen[usize::from(bus)] = true;
            visit(bus);
        }
    }
}
