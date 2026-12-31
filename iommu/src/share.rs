//! One function of a shared isolation group, with every other member held off
//! (docs/design-shared-groups.md sections 5 and 6).
//!
//! * [`read`]: the group of a function, from configuration space.
//! * [`verdict`]: the table. Where the group is the function alone, and with
//!   `shared-groups=off`, it is [`rule::verdict`]'s answer.
//! * [`plan`]: which writes hold the other members off, and what must read
//!   back. [`hold_off`] makes them, [`held`] reads them back.
//! * [`claim`] and [`attach`]: the above against what is there now, and the
//!   [`State`] of a group over a boot.
//!
//! What protects the kernel's memory is the IOMMU, as for any function. What
//! keeps the handed-out function's driver from its neighbours is that they
//! answer no memory requests, and nothing shows that a vendor left no other
//! way between them (section 3). So both lists here name what is allowed:
//! a class nobody has thought about refuses the whole group.

use core::fmt;

use pci::{Address, ConfigRead, ConfigWrite, Function, Header};

use crate::config::Config;
use crate::dmar::{Cover, Dmar, UNITS};
use crate::rule::{self, Machine, Port, Reason, Tree, Verdict};

/// The most members a group has, the root port not counted: the functions of
/// one device. More, as with ARI, refuses the group.
pub const MEMBERS: usize = 8;

/// The most writes a plan has: four for each member but the one handed out.
pub const STEPS: usize = 4 * (MEMBERS - 1);

const COMMAND: u16 = 0x04;
/// I/O Space, Memory Space and Bus Master Enable.
const DECODE: u32 = 0x0007;
/// Interrupt Disable.
const NO_INTX: u32 = 0x0400;
/// Parity Error Response and SERR# Enable: what reports errors.
const ERRORS: u32 = 0x0140;

/// What was read of a member. Two reads of an unchanged function are equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    pub at: Address,
    /// Configuration registers 0x00 and 0x08: vendor, device, revision,
    /// class.
    id: u32,
    class: u32,
    /// The header type byte.
    header: u8,
    /// Something of it could not be read: an ID that is not one, a register
    /// of all ones, or a capability list that does not end.
    unreadable: bool,
    /// It has a pin interrupt, so Interrupt Disable must take.
    pin: bool,
    /// Where its MSI, MSI-X and ATS capabilities are.
    msi: Option<u16>,
    msix: Option<u16>,
    ats: Option<u16>,
    /// Its own ARI capability names a next function above 7.
    beyond: bool,
    /// Its SR-IOV capability has virtual functions on, or cannot be read.
    virtual_functions: bool,
    /// The kernel uses it (its BAR holds the screen, or the like).
    used: bool,
}

impl Member {
    /// Its vendor and device IDs.
    pub fn ids(&self) -> (u16, u16) {
        (self.id as u16, (self.id >> 16) as u16)
    }

    /// Base class, subclass and programming interface.
    pub fn class(&self) -> u32 {
        self.class >> 8
    }
}

/// The functions that share an isolation group on one bus: those of one
/// device on a root bus, or all that answer behind a root port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    /// The root port above them.
    pub port: Option<Address>,
    /// The port forwards ARI requests.
    ari: bool,
    /// By function number.
    members: [Option<Member>; MEMBERS],
}

impl Group {
    pub fn members(&self) -> impl Iterator<Item = &Member> + '_ {
        self.members.iter().flatten()
    }

    /// The member at `at`.
    pub fn member(&self, at: Address) -> Option<&Member> {
        self.members().find(|m| m.at == at)
    }
}

/// The group of `function`, `port` being the bridge it is behind, read from
/// configuration space: every function of its device is asked, whatever
/// function 0 says. `None` if `port` is not its bridge, or `function` does
/// not answer. It is asked last, so that it answered after the others were
/// silent.
///
/// `used` says which functions the kernel itself uses. Behind a root port
/// only device 0 is asked; a port that forwards ARI is noted and refused.
pub fn read(
    config: &impl ConfigRead,
    function: &Function,
    port: Option<&Function>,
    used: impl Fn(Address) -> bool,
) -> Option<Group> {
    if function.parent != port.map(|p| p.address) {
        return None;
    }
    let at = function.address;
    let mut members = [None; MEMBERS];
    for (number, slot) in members.iter_mut().enumerate() {
        let other = Address::new(at.segment(), at.bus(), at.device(), number as u8)?;
        if !rule::absent(config, other) {
            *slot = Some(member(config, other, used(other)));
        }
    }
    if rule::absent(config, at) || members[usize::from(at.function())].is_none() {
        return None;
    }
    Some(Group {
        port: function.parent,
        ari: port.is_some_and(|port| rule::ari_forwarding(config, port))
            || members.iter().flatten().any(|member: &Member| member.beyond),
        members,
    })
}

fn member(config: &impl ConfigRead, at: Address, used: bool) -> Member {
    let id = config.read(at, 0x00);
    let class = config.read(at, 0x08);
    let header = (config.read(at, 0x0c) >> 16) as u8;
    let pin = (config.read(at, 0x3c) >> 8) as u8;
    let mut member = Member {
        at,
        id,
        class,
        header,
        unreadable: matches!(id as u16, 0 | 1 | 0xffff)
            || class >> 8 == 0x00ff_ffff
            || header == 0xff,
        pin: pin != 0,
        msi: None,
        msix: None,
        ats: None,
        beyond: false,
        virtual_functions: false,
        used,
    };
    if lists(config, &mut member).is_none() {
        member.unreadable = true;
    }
    member
}

/// Follows both capability lists. `None` if either is not sound: all ones, a
/// pointer into the header, a loop, or a capability twice of those the plan
/// switches off. A list cut short would leave a switch on.
///
/// The extended list is read only of a function with a PCI Express
/// capability: without one there is no extended configuration space, and
/// neither SR-IOV nor ATS.
fn lists(config: &impl ConfigRead, member: &mut Member) -> Option<()> {
    let at = member.at;
    let status = config.read(at, COMMAND);
    if status == u32::MAX {
        return None;
    }
    let mut express = false;
    if status >> 16 & 0x10 != 0 {
        let mut next = config.read(at, 0x34) as u8 & !3;
        let mut seen = 0u64;
        while next != 0 {
            let offset = u16::from(next);
            if next < 0x40 || seen & 1 << (next / 4) != 0 {
                return None;
            }
            seen |= 1 << (next / 4);
            let word = config.read(at, offset);
            if word == u32::MAX || word as u8 == 0xff {
                return None;
            }
            match word as u8 {
                0x05 if member.msi.replace(offset).is_some() => return None,
                0x11 if member.msix.replace(offset).is_some() => return None,
                0x10 => express = true,
                _ => {}
            }
            next = (word >> 8) as u8 & !3;
        }
    }
    if !express {
        return Some(());
    }
    let mut next = 0x100u16;
    let mut seen = [0u64; 16];
    let mut iov = false;
    while next != 0 {
        let (index, bit) = (usize::from(next / 4 / 64), 1u64 << (next / 4 % 64));
        if next < 0x100 || seen[index] & bit != 0 {
            return None;
        }
        seen[index] |= bit;
        let word = config.read(at, next);
        if word == u32::MAX {
            return None;
        }
        match word as u16 {
            0x0f if member.ats.replace(next).is_some() => return None,
            // ARI: the Next Function Number is bits 15 to 8 of the word
            // after the header. Above 7, this is a function of more than the
            // eight that are asked.
            0x0e => {
                if next > 0xff8 {
                    return None;
                }
                let word = config.read(at, next + 4);
                if word == u32::MAX {
                    return None;
                }
                member.beyond |= (word >> 8) as u8 > 7;
            }
            // SR-IOV Control is at 8; bit 0 is VF Enable.
            0x10 => {
                if iov || next > 0xff0 {
                    return None;
                }
                iov = true;
                let control = config.read(at, next + 8);
                member.virtual_functions = control == u32::MAX || control & 1 != 0;
            }
            _ => {}
        }
        next = (word >> 20) as u16 & !3;
    }
    // A capability at the very end has no room for its control register.
    if member.ats.is_some_and(|at| at > 0xff8) {
        return None;
    }
    Some(())
}

/// Members that may never share a group (section 5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Never {
    /// Class 0600: the chipset itself.
    HostBridge,
    /// 0601: firmware, embedded controller, keyboard.
    FirmwareBridge,
    /// Any other bridge: it leads elsewhere.
    Bridge,
    /// 0c05: memory modules' chips, sensors, chargers.
    Smbus,
    /// 0c80: the firmware's own storage.
    SerialBus,
    /// 0780 on a root bus: a second computer with its own access.
    ManagementEngine,
    /// 0580 and 0880, "other": often chipset control registers.
    Unnamed,
    /// The kernel would lose it.
    UsedByKernel,
}

fn never(member: &Member, on_root_bus: bool) -> Option<Never> {
    if member.used {
        return Some(Never::UsedByKernel);
    }
    Some(match member.class() >> 8 {
        0x0600 => Never::HostBridge,
        0x0601 => Never::FirmwareBridge,
        0x0602..=0x06ff => Never::Bridge,
        0x0c05 => Never::Smbus,
        0x0c80 => Never::SerialBus,
        0x0780 if on_root_bus => Never::ManagementEngine,
        0x0580 | 0x0880 => Never::Unnamed,
        // A bridge header, whatever class it claims.
        _ if !member.unreadable && member.header & 0x7f != 0 => Never::Bridge,
        _ => return None,
    })
}

/// The registers of an xHCI controller that [`usb_check`] may ask for are
/// all below this many bytes.
pub const USB_REGISTERS: usize = 0x1_0000;

/// The class of an xHCI: a USB host controller with programming interface
/// `30`.
pub const XHCI: u32 = 0x0c_0330;

/// What an xHCI's registers say of the firmware ([`usb_check`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Usb {
    /// Nothing may be written to the controller unless this is true.
    pub let_go: bool,
    /// `USBLEGSUP` and `USBLEGCTLSTS`, if it has the capability and both
    /// were read.
    pub legacy: Option<(u32, u32)>,
    /// Where the registers say where `USBCMD` and `USBSTS` are.
    pub operational: Option<Operational>,
    /// Why nothing that can be relied on was read.
    pub unread: Option<Unread>,
}

/// `USBCMD` and `USBSTS`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Operational(pub u32, pub u32);

impl fmt::Display for Operational {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let Operational(command, status) = *self;
        // HCHalted, bit 0 of USBSTS.
        let halted = if status & 1 != 0 { "halted" } else { "running" };
        write!(f, "USBCMD {command:#010x} USBSTS {status:#010x} ({halted})")
    }
}

/// Why a controller's switches could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unread {
    /// Not of programming interface `30`: its switches are elsewhere.
    NotXhci,
    /// The command register has memory decoding off.
    NotDecoding,
    /// The first BAR is not a memory BAR of whole pages.
    NoBar,
    /// The BAR lies past what the processor can address.
    TooHigh,
    /// The BAR lies on RAM, on registers the kernel uses, or on another
    /// function's BAR (`pci::judge`).
    OnMemory,
    AllOnes,
    AllZeros,
    /// No list of capabilities, though every xHCI has one.
    EmptyList,
    /// A list with an entry that is none, that does not end or leaves the
    /// registers.
    BrokenList,
}

impl Usb {
    /// Nothing was read, and why.
    pub const fn unread(why: Unread) -> Usb {
        Usb { let_go: false, legacy: None, operational: None, unread: Some(why) }
    }
}

/// `USBLEGCTLSTS`'s interrupts to the firmware: the bit and what raises it.
const ARMS: [(u32, &str); 5] =
    [(0, "USB event"), (4, "host system error"), (13, "OS ownership"), (14, "PCI command"), (15, "BAR")];

/// What one line says of a controller's switches: what is set, or why nothing
/// was read. `operational` is said apart, to keep the line short.
impl fmt::Display for Usb {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if let Some(why) = self.unread {
            f.write_str(match why {
                Unread::NotXhci => "not an xHCI",
                Unread::NotDecoding => "not decoding memory",
                Unread::NoBar => "no usable BAR",
                Unread::TooHigh => "its BAR is past the processor's addresses",
                Unread::OnMemory => "its BAR lies on memory or on another's registers",
                Unread::AllOnes => "its registers read all ones",
                Unread::AllZeros => "its registers read all zeros",
                Unread::EmptyList => "its capability list is empty",
                Unread::BrokenList => "its capability list is broken",
            })?;
        } else if let Some((support, control)) = self.legacy {
            write!(f, "USBLEGSUP {support:#010x} USBLEGCTLSTS {control:#010x}, ")?;
            f.write_str(if support & 1 << 16 != 0 { "firmware owns it" } else { "firmware does not own it" })?;
            f.write_str("; armed:")?;
            let mut armed = ARMS.iter().filter(|(bit, _)| control & 1 << bit != 0).peekable();
            if armed.peek().is_none() {
                f.write_str(" none")?;
            }
            for (n, (bit, what)) in armed.enumerate() {
                write!(f, "{} {what} ({bit})", if n == 0 { "" } else { "," })?;
            }
        } else {
            f.write_str("no legacy support capability")?;
        }
        Ok(())
    }
}

/// What [`after_reading`] says as it goes, each before what follows it.
pub enum Stage<T> {
    /// The switches of the controller at this address are about to be read.
    Reading(Address),
    /// What was read of them.
    Read(Address, T),
    /// The last word before anything is written, with or without a controller
    /// to read.
    Writing,
    /// A second reading, just before the writes, no longer let go.
    Changed(Address, T),
}

/// The order of a claim that writes to USB controllers: each of `asked` is
/// read and what was read is said; then, after the last word, all are read
/// again, silently, under the hold the writes are made under, so that nothing
/// (a log line that calls the firmware) comes between a reading and the writes
/// that rely on it. `None`: one is not let go of, which was said with nothing
/// held, and nothing was written. `say` is never called with the hold taken.
pub fn after_reading<G, T, R>(
    asked: &[Option<(Address, u8)>],
    mut hold: impl FnMut() -> G,
    mut read: impl FnMut(&mut G, Address, u8) -> T,
    let_go: impl Fn(&T) -> bool,
    mut say: impl FnMut(Stage<T>),
    write: impl FnOnce(&mut G) -> R,
) -> Option<R> {
    let each = || asked.iter().flatten().copied();
    for (at, interface) in each() {
        say(Stage::Reading(at));
        let found = read(&mut hold(), at, interface);
        let may = let_go(&found);
        say(Stage::Read(at, found));
        if !may {
            return None;
        }
    }
    say(Stage::Writing);
    let mut held = hold();
    for (at, interface) in each() {
        let found = read(&mut held, at, interface);
        if !let_go(&found) {
            drop(held);
            say(Stage::Changed(at, found));
            return None;
        }
    }
    Some(write(&mut held))
}

/// Whether a USB host controller of programming interface `interface` may be
/// written to or switched off: **only if its registers show that the firmware
/// has no claim on it.** A firmware that still drives a controller (keyboard
/// emulation) may have a system management interrupt on writes of its command
/// register or of a BAR, and writing would raise what nobody can clear.
///
/// Only xHCI is read (`xHCI` 7.1). Its Legacy Support capability, if it has
/// one, must show the firmware not owning it and no interrupt to the firmware
/// enabled; an owner that is the operating system, as after our own driver,
/// does not count against it. Any other controller, registers that read all
/// ones or all zeros, and a list that is empty (every xHCI names its ports'
/// protocols there) or does not end, refuse. `read` reads 32 bits of the
/// controller's first memory BAR, at an offset below [`USB_REGISTERS`].
/// Nothing is written.
pub fn usb_check(interface: u8, read: impl Fn(usize) -> u32) -> Usb {
    if interface != 0x30 {
        return Usb::unread(Unread::NotXhci);
    }
    // CAPLENGTH and HCIVERSION, then HCCPARAMS1: the extended capabilities,
    // in dwords from the BAR.
    let (version, capabilities) = (read(0), read(0x10));
    if version == u32::MAX || capabilities == u32::MAX {
        return Usb::unread(Unread::AllOnes);
    }
    if version == 0 {
        return Usb::unread(Unread::AllZeros);
    }
    // The operational registers begin CAPLENGTH bytes in: USBCMD, USBSTS.
    // Read for the line that says what is there; they decide nothing.
    let start = (version & 0xff) as usize;
    let operational = (start >= 0x20 && start.is_multiple_of(4) && start + 8 <= USB_REGISTERS)
        .then(|| Operational(read(start), read(start + 4)));
    let broken = |why| Usb { operational, ..Usb::unread(why) };
    let found = |let_go, legacy| Usb { let_go, legacy, operational, unread: None };
    let mut at = (capabilities >> 16) as usize * 4;
    if at == 0 {
        return broken(Unread::EmptyList);
    }
    for _ in 0..64 {
        if at + 8 > USB_REGISTERS {
            break;
        }
        let word = read(at);
        // Capability ID 0 is reserved.
        if word == u32::MAX || word & 0xff == 0 {
            break;
        }
        if word & 0xff == 1 {
            // USBLEGSUP bit 16: the firmware owns it. USBLEGCTLSTS bits 0, 4,
            // 13, 14 and 15 enable interrupts to the firmware.
            let control = read(at + 4);
            let let_go = word & 1 << 16 == 0 && control & 0xe011 == 0;
            return found(let_go, Some((word, control)));
        }
        let next = (word >> 8 & 0xff) as usize * 4;
        if next == 0 {
            return found(true, None);
        }
        at += next;
    }
    broken(Unread::BrokenList)
}

/// [`Usb::let_go`] of [`usb_check`].
pub fn usb_let_go(interface: u8, read: impl Fn(usize) -> u32) -> bool {
    usb_check(interface, read).let_go
}

/// The USB controllers whose switches are read before a claim of `function`
/// writes anything, each with its programming interface: itself if it is an
/// xHCI, alone or not, and each controller of its group that would be
/// switched off. In a group already claimed by it, as when a claim failed
/// after its siblings were switched off and is tried again, nothing is
/// switched off and they are not asked: they decode nothing by then.
pub fn usb_to_ask<'a>(
    function: &'a Function,
    group: Option<&'a Group>,
    state: State,
) -> impl Iterator<Item = (Address, u8)> + 'a {
    let own = (function.class == XHCI).then_some((function.address, XHCI as u8));
    let others = group
        .filter(|_| state != State::Claimed(function.address))
        .into_iter()
        .flat_map(Group::members)
        .filter(|member| member.at != function.address && member.class() >> 8 == XHCI >> 8)
        .map(|member| (member.at, member.class() as u8));
    own.into_iter().chain(others)
}

/// Whether a member of this class (24 bits) may be held off. Each is a device
/// that does nothing for the machine while it answers nothing, as far as we
/// know (section 5.3 has the reason for each, and why storage and display are
/// not here).
pub fn may_hold_off(class: u32) -> bool {
    let base = class >> 16;
    // Network, multimedia, wireless; RAM; an xHCI. No other function of class
    // 0c03: USB4 and Thunderbolt (0c0340) make new paths on the bus, and an
    // older controller's firmware switches are not read ([`usb_check`]).
    matches!(base, 0x02 | 0x04 | 0x0d) || class >> 8 == 0x0500 || class == XHCI
}

/// Whether a member of this class may be handed out: network functions and
/// xHCI. No other function of class 0c03 ([`may_hold_off`]).
pub fn may_hand_out(class: u32) -> bool {
    class >> 16 == 0x02 || class == XHCI
}

/// Why a group is not shared at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsafe {
    /// A member is not among the functions the kernel found and kept, or
    /// differs from what it kept, or not every function was kept.
    NotKept,
    /// The port forwards ARI, or a member names a function above 7: there may
    /// be more members than are asked.
    Ari,
    Never(Address, Never),
    Unreadable(Address),
    VirtualFunctions(Address),
    /// Its class is not one that may be held off.
    NotListed(Address),
    /// Interrupts are not remapped: a member could raise another's.
    Interrupts,
}

/// Why no member, or not this one, is handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A row of today's rule that holds for a group too.
    Rule(Reason),
    Unsafe(Unsafe),
    /// The group changed, or a member did not switch off or is on again. For
    /// the rest of the boot.
    Changed,
    /// This member is only ever held off, or another one was claimed first.
    HeldOff,
}

impl Refusal {
    /// The number `PCI_INFO` gives for it (`abi::dma::reason`).
    pub fn code(self) -> u64 {
        match self {
            Refusal::Rule(reason) => reason as u64,
            Refusal::Unsafe(_) => 13,
            Refusal::Changed => 14,
            Refusal::HeldOff => 15,
        }
    }
}

/// `bus:device.function`, as a line prints it.
struct Bdf(Address);

impl fmt::Display for Bdf {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.0.bus(), self.0.device(), self.0.function())
    }
}

/// Why, in words.
impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Refusal::Changed => f.write_str("the group changed since boot, or a function did not stay switched off"),
            Refusal::HeldOff => f.write_str("another function of it was claimed, or this one is only ever switched off"),
            Refusal::Rule(reason) => f.write_str(match reason {
                Reason::NotTrusted => "there is no IOMMU in its path",
                Reason::Reserved => "firmware reserved memory for one of them (RMRR)",
                Reason::NotDriven => "its IOMMU is not driven",
                Reason::Conflict => "the firmware's tables do not put them all under one IOMMU",
                Reason::HotPlug => "the root port's slot can be plugged while running",
                Reason::PortRefused => "the root port did not keep its settings",
                _ => return write!(f, "{reason:?}"),
            }),
            Refusal::Unsafe(why) => match why {
                Unsafe::NotKept => f.write_str("they are not what was found when the machine was listed"),
                Unsafe::Ari => f.write_str("ARI: the port forwards it or a function names one above 7, so there may be more than can be asked"),
                Unsafe::Interrupts => f.write_str("interrupts are not remapped, so one could raise another's"),
                Unsafe::Unreadable(at) => write!(f, "what {} says of itself cannot be read to the end", Bdf(at)),
                Unsafe::VirtualFunctions(at) => write!(f, "{} has virtual functions on", Bdf(at)),
                Unsafe::NotListed(at) => write!(f, "{} is of a kind that is not on the list of those that may be switched off", Bdf(at)),
                Unsafe::Never(at, never) => write!(f, "{} {}", Bdf(at), match never {
                    Never::HostBridge => "is the host bridge",
                    Never::FirmwareBridge => "is the bridge to the firmware's buses",
                    Never::Bridge => "is a bridge",
                    Never::Smbus => "is the SMBus controller",
                    Never::SerialBus => "is the firmware's own serial bus",
                    Never::ManagementEngine => "is the management engine",
                    Never::Unnamed => "does not say what it is",
                    Never::UsedByKernel => "is in use by the kernel (the screen)",
                }),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The function shares no group, or cannot be judged as a member of one:
    /// today's rule.
    Alone(Verdict),
    /// Confined by `unit`, one function of a shared group: hand it out only
    /// through [`claim`].
    Shared { unit: usize },
    Refused(Refusal),
}

/// What has become of a group since the boot. It is never `Free` again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Free,
    /// The function at this address was claimed; the others are held off.
    Claimed(Address),
    /// It changed. Nothing of it is handed out again.
    Marked,
}

/// Whether what `group` says of itself allows any sharing. The rows that need
/// the machine and the tree are [`verdict`]'s.
fn sound(group: &Group) -> Result<(), Unsafe> {
    if group.ari {
        return Err(Unsafe::Ari);
    }
    let root = group.port.is_none();
    // What may never share is said first, whatever else is wrong.
    for m in group.members() {
        if let Some(why) = never(m, root) {
            return Err(Unsafe::Never(m.at, why));
        }
    }
    for m in group.members() {
        if m.unreadable {
            return Err(Unsafe::Unreadable(m.at));
        }
        if m.virtual_functions {
            return Err(Unsafe::VirtualFunctions(m.at));
        }
        if !may_hold_off(m.class()) {
            return Err(Unsafe::NotListed(m.at));
        }
    }
    Ok(())
}

/// The members of `group` are the functions the walk found there, as it found
/// them, and it kept every function.
fn kept(group: &Group, function: &Function, tree: &impl Tree) -> bool {
    let at = function.address;
    let there = |f: &Function| {
        let a = f.address;
        (group.port.is_some() && f.parent == group.port)
            || (a.segment() == at.segment()
                && a.bus() == at.bus()
                && (group.port.is_some() || a.device() == at.device()))
    };
    tree.complete()
        && tree.functions().filter(there).all(|f| group.member(f.address).is_some())
        && group.members().all(|m| {
            tree.functions().any(|f| {
                f.address == m.at
                    && f.parent == group.port
                    && u32::from(f.device) << 16 | u32::from(f.vendor) == m.id
                    && f.class << 8 | u32::from(f.revision) == m.class
                    && matches!(f.header, Header::Endpoint { .. }) == (m.header & 0x7f == 0)
            })
        })
}

/// Whether the group behind `parent` is known: a root port on a root bus,
/// alone in its device, followed by the walk, with one bus below it. As
/// today's rule asks.
fn root_port(function: &Function, parent: Address, tree: &impl Tree) -> Option<()> {
    let port = tree.functions().find(|f| f.address == parent)?;
    let Header::Bridge { secondary, subordinate } = port.header else {
        return None;
    };
    (port.parent.is_none()
        && port.below == pci::Below::Scanned
        && tree.port(parent).root
        && parent.segment() == function.address.segment()
        && function.address.bus() == secondary
        && subordinate == secondary
        && !rule::overlapped(tree, parent, secondary)
        && rule::alone(tree, parent))
    .then_some(())
}

/// The table of section 5.2. `group` is what [`read`] said at boot of
/// `function`'s group, `state` what has become of it.
pub fn verdict(
    function: &Function,
    machine: Machine,
    config: &Config,
    tree: &impl Tree,
    group: Option<&Group>,
    state: State,
) -> Answer {
    let today = Answer::Alone(rule::verdict(function, machine, config, tree));
    // Rows 0 to 2: sharing is off, not an endpoint or a host bridge, or the
    // group is not known.
    if !config.shared_groups()
        || !matches!(function.header, Header::Endpoint { .. })
        || function.class >> 8 == 0x0600
    {
        return today;
    }
    if let Some(parent) = function.parent
        && root_port(function, parent, tree).is_none()
    {
        return today;
    }
    let Some(group) = group else {
        return today;
    };
    let Some(own) = group.member(function.address).filter(|_| group.port == function.parent) else {
        return today;
    };
    // Row 3: nothing answers beside it. Behind a port that forwards ARI,
    // today's rule asks every routing ID of the bus itself.
    if group.members().count() == 1 {
        return today;
    }
    match shared(function, own, machine, tree, group, state) {
        Ok(unit) => Answer::Shared { unit },
        Err(refusal) => Answer::Refused(refusal),
    }
}

fn shared(
    function: &Function,
    own: &Member,
    machine: Machine,
    tree: &impl Tree,
    group: &Group,
    state: State,
) -> Result<usize, Refusal> {
    sound(group).map_err(Refusal::Unsafe)?;
    if !kept(group, function, tree) {
        return Err(Refusal::Unsafe(Unsafe::NotKept));
    }
    let unit = unit_of(machine, tree, group)?;
    let facts = group.port.map(|port| tree.port(port));
    if facts.is_some_and(|port| port.hot_plug) {
        // Whatever `hot-plug-ports=` says: the members would not be these.
        return Err(Refusal::Rule(Reason::HotPlug));
    }
    if facts.is_some_and(|port| port.refused) {
        return Err(Refusal::Rule(Reason::PortRefused));
    }
    match state {
        State::Marked => return Err(Refusal::Changed),
        State::Claimed(owner) if owner != function.address => return Err(Refusal::HeldOff),
        _ => {}
    }
    if !may_hand_out(own.class()) {
        return Err(Refusal::HeldOff);
    }
    Ok(unit)
}

/// The unit that confines every member and the port, if the kernel drives it
/// and remaps interrupts. No boot option makes a member trusted.
fn unit_of(machine: Machine, tree: &impl Tree, group: &Group) -> Result<usize, Refusal> {
    let (dmar, driven, remapping): (&Dmar, &[bool], bool) = match machine {
        Machine::None => return Err(Refusal::Rule(Reason::NotTrusted)),
        Machine::Unreadable => return Err(Refusal::Rule(Reason::NotDriven)),
        Machine::Units { dmar, driven, remapping } => (dmar, driven, remapping),
    };
    let bridge = |at| rule::bridge(tree, at);
    let all = || group.members().map(|m| m.at).chain(group.port);
    if all().any(|at| dmar.reserved(at, &bridge)) {
        return Err(Refusal::Rule(Reason::Reserved));
    }
    let mut covers = all().map(|at| dmar.cover(at, &bridge));
    let first = covers.next().unwrap_or(Cover::None);
    if covers.any(|cover| cover != first) {
        return Err(Refusal::Rule(Reason::Conflict));
    }
    let unit = match first {
        Cover::None => return Err(Refusal::Rule(Reason::NotTrusted)),
        Cover::Conflict => return Err(Refusal::Rule(Reason::Conflict)),
        Cover::Unit(unit) if driven.get(unit) == Some(&true) => unit,
        Cover::Unit(_) => return Err(Refusal::Rule(Reason::NotDriven)),
    };
    if !remapping {
        return Err(Refusal::Unsafe(Unsafe::Interrupts));
    }
    Ok(unit)
}

/// As [`rule::context_buses`], with the buses of the shared cards behind root
/// ports that would be handed out from: `group` is the boot group of a
/// function.
pub fn context_buses<'a>(
    dmar: &Dmar,
    config: &Config,
    tree: &impl Tree,
    group: impl Fn(&Function) -> Option<&'a Group>,
    unit: usize,
    mut visit: impl FnMut(u8),
) {
    let driven = [true; UNITS];
    let machine = Machine::Units {
        dmar,
        driven: &driven[..dmar.units().len()],
        remapping: true,
    };
    let mut seen = [false; 256];
    // What is handed out alone first: where the tables run out, it is a
    // shared function that goes without, never one handed out before there
    // was sharing.
    for shared in [false, true] {
        for function in tree.functions().filter(|f| f.parent.is_some()) {
            let bus = usize::from(function.address.bus());
            let at = verdict(&function, machine, config, tree, group(&function), State::Free);
            let wanted = match at {
                Answer::Alone(Verdict::Confined { unit: u, .. }) => !shared && u == unit,
                Answer::Shared { unit: u } => shared && u == unit,
                _ => false,
            };
            if wanted && !seen[bus] {
                seen[bus] = true;
                visit(function.address.bus());
            }
        }
    }
}

/// One write of a plan, and what must read back after all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub at: Address,
    pub offset: u16,
    /// Of the dword as read, what is written back.
    pub keep: u32,
    /// Set in what is written.
    pub set: u32,
    /// The bits that must read as `set` has them.
    pub check: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    steps: [Option<Step>; STEPS],
}

impl Plan {
    /// In the order they are made.
    pub fn steps(&self) -> impl Iterator<Item = &Step> + '_ {
        self.steps.iter().flatten()
    }
}

/// How every member of `group` but `keep` is switched off. For each, in this
/// order: the command register (no I/O, no memory, no bus mastering, no
/// parity or system errors reported, Interrupt Disable), which stops it at once; then MSI, MSI-X and ATS off.
/// No BAR is touched, and no power state.
pub fn plan(group: &Group, keep: Address) -> Plan {
    let mut steps = [None; STEPS];
    let others = group.members().filter(|m| m.at != keep);
    let all = others.flat_map(|m| {
        let at = m.at;
        // The high half is the status register, cleared by writing ones:
        // zeros leave it alone.
        let command = Step {
            at,
            offset: COMMAND,
            keep: 0xffff & !(DECODE | ERRORS),
            set: NO_INTX,
            check: DECODE | ERRORS | if m.pin { NO_INTX } else { 0 },
        };
        // The enable bit of the word a capability begins (MSI, MSI-X) or of
        // the one after its header (ATS).
        let off = move |offset: u16, bit: u32| Step {
            at,
            offset,
            keep: !bit,
            set: 0,
            check: bit,
        };
        [
            Some(command),
            m.msi.map(|cap| off(cap, 1 << 16)),
            m.msix.map(|cap| off(cap, 1 << 31)),
            m.ats.map(|cap| off(cap + 4, 1 << 31)),
        ]
        .into_iter()
        .flatten()
    });
    for (slot, step) in steps.iter_mut().zip(all) {
        *slot = Some(step);
    }
    Plan { steps }
}

/// Makes the writes of `plan`. A register that reads as all ones is not
/// written, and fails [`held`].
pub fn hold_off(config: &mut impl ConfigWrite, plan: &Plan) {
    for step in plan.steps() {
        let old = config.read(step.at, step.offset);
        if old != u32::MAX {
            config.write(step.at, step.offset, old & step.keep | step.set);
        }
    }
}

/// Whether every switch of `plan` reads as off.
pub fn held(config: &impl ConfigRead, plan: &Plan) -> bool {
    plan.steps().all(|step| {
        let now = config.read(step.at, step.offset);
        now != u32::MAX && now & step.check == step.set & step.check
    })
}

/// What a claim or an attach works on.
pub struct Claim<'a> {
    pub function: &'a Function,
    /// The root port above it and what is known of that, as for
    /// [`rule::isolate`].
    pub port: Option<(&'a Function, &'a mut Port)>,
    /// The group as read at boot.
    pub group: &'a Group,
}

/// The group, and the port above it, read now as they did at boot.
fn unchanged(config: &impl ConfigRead, claim: &Claim, used: &impl Fn(Address) -> bool) -> bool {
    let port = claim.port.as_ref().map(|(port, _)| *port);
    read(config, claim.function, port, used) == Some(*claim.group)
        && claim
            .port
            .as_ref()
            .is_none_or(|(port, facts)| rule::unchanged(config, port, claim.function, facts))
}

/// Claims `claim.function`, which [`verdict`] answered `Shared` for. The
/// first claim decides the group for the boot: everything is compared with
/// boot, every other member is switched off, the port is set to isolate
/// ([`rule::isolate`]), and all is read back. Anything that did not take, or
/// changed, marks the group; nothing is switched on again.
///
/// Once claimed, a claim of any member compares and reads back again: of the
/// owner it succeeds, of another it is [`Refusal::HeldOff`]. On
/// [`State::Marked`] the kernel detaches what is attached.
pub fn claim(
    config: &mut impl ConfigWrite,
    mut claim: Claim,
    state: &mut State,
    used: impl Fn(Address) -> bool,
) -> Result<(), Refusal> {
    if *state != State::Free {
        return attach(config, claim, state, used);
    }
    let at = claim.function.address;
    let group = claim.group;
    // Nothing is written for a claim the table would not have allowed.
    sound(group).map_err(Refusal::Unsafe)?;
    if !group.member(at).is_some_and(|own| may_hand_out(own.class())) {
        return Err(Refusal::HeldOff);
    }
    let plan = plan(group, at);
    let mut took = unchanged(config, &claim, &used);
    if took {
        hold_off(config, &plan);
        if let Some((port, facts)) = &mut claim.port {
            facts.refused = facts.refused || !rule::isolate(config, port, claim.function, facts);
            took = !facts.refused;
        }
        took &= held(config, &plan) && unchanged(config, &claim, &used);
    }
    *state = if took { State::Claimed(at) } else { State::Marked };
    if took { Ok(()) } else { Err(Refusal::Changed) }
}

/// At each attach: the group is as at boot and every other member still off.
/// Nothing is written.
pub fn attach(
    config: &impl ConfigRead,
    claim: Claim,
    state: &mut State,
    used: impl Fn(Address) -> bool,
) -> Result<(), Refusal> {
    let owner = match *state {
        State::Marked => return Err(Refusal::Changed),
        State::Free => return Err(Refusal::HeldOff),
        State::Claimed(owner) => owner,
    };
    // The owner's plan, whichever member the caller asks about: the owner is
    // the one not held off.
    let off = held(config, &plan(claim.group, owner));
    // A claim of another function while the owner says nothing, as during its
    // own reset: refused, and nothing is concluded. The owner's next attach
    // reads all of it.
    if off && claim.function.address != owner && rule::absent(config, owner) {
        return Err(Refusal::HeldOff);
    }
    if !off || !unchanged(config, &claim, &used) {
        *state = State::Marked;
        return Err(Refusal::Changed);
    }
    if owner != claim.function.address {
        return Err(Refusal::HeldOff);
    }
    Ok(())
}
