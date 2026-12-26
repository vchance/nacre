//! Handing out behind root ports that are functions of one device
//! (docs/design-shared-ports.md, the strong case of 4.1).
//!
//! The proof is made port by port: every port of the device either redirects
//! all requests to the root complex (ACS), or passes none up at all (bus
//! mastering off). The first is asked of the port the function is behind, and
//! either of each other.
//!
//! * [`Device::read`]: the port device, at boot. It writes nothing.
//! * [`verdict`]: the table. Behind a port alone in its device, and with
//!   `shared-groups=off`, it is [`rule::verdict`]'s answer.
//! * [`claim`]: compares with boot, sets the other ports, then the function's
//!   own ([`rule::isolate`]), and reads all back.
//! * [`attach`]: reads all of it again, and writes nothing.
//! * [`decide`]: which of the rules a function is under. The kernel and the
//!   hardware report ask this and no other.
//!
//! The weak case (4.2), where the function's own port has no ACS, is not
//! built: it is refused. Nor is a function of a multi-function card behind
//! such a port ([`crate::share`] asks for a port alone in its device).

use core::fmt;

use pci::{Address, Below, ConfigRead, ConfigWrite, Function, Header};

use crate::config::Config;
use crate::dmar::{Cover, Dmar, UNITS};
use crate::rule::{self, ACS_ISOLATE, Machine, Port, Reason, Tree, Verdict};
use crate::share::{self, Group};

/// The most port devices kept: a PC has at most 32 bridges, and a port device
/// here has two or more. Behind one past these, today's answers hold.
pub const DEVICES: usize = 16;

/// The functions of a port device.
const FUNCTIONS: usize = 8;

/// The ACS bits a port must have to count as redirecting: [`ACS_ISOLATE`]
/// but Upstream Forwarding, which Intel does not offer before the 500 series.
/// That bit concerns only a request whose target is behind the port it comes
/// in by. Behind the port of a function handed out here there is that function
/// alone ([`rule`] refuses a second one and a switch), so there is no such
/// target but itself. Where the bit is offered it is turned on all the same.
const NEEDED: u16 = ACS_ISOLATE & !(1 << 4);

/// A function of the port device, as read at boot.
#[derive(Clone, Copy, Debug)]
struct Side {
    at: Address,
    /// Registers 0x00 and 0x08, the header type without the multi-function
    /// bit, the bus numbers, the two BARs of a bridge and its expansion ROM
    /// register.
    id: u32,
    class: u32,
    header: u8,
    buses: u32,
    bars: [u32; 2],
    rom: u32,
    /// What the walk made of it; `None` if it did not keep it as it reads.
    below: Option<Below>,
    /// Something answers on its secondary bus that the walk did not list.
    unlisted: bool,
    facts: Port,
    /// The kernel has set it: its ACS control, or its bus mastering off.
    set: bool,
}

impl Side {
    /// All of [`NEEDED`] is in its ACS capability.
    fn has_acs(&self) -> bool {
        self.facts.acs.is_some_and(|acs| acs.word != u32::MAX && acs.word as u16 & NEEDED == NEEDED)
    }

    /// It is made safe by redirecting; else by bus mastering off.
    fn redirects(&self) -> bool {
        self.has_acs() && self.below == Some(Below::Scanned)
    }

    fn secondary_subordinate(&self) -> (u8, u8) {
        ((self.buses >> 8) as u8, (self.buses >> 16) as u8)
    }
}

/// What has become of a port device since the boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// Nothing behind it was claimed.
    #[default]
    Free,
    /// Its ports are set, and endpoints behind those with ACS are handed out.
    Open,
    /// The first claim did not hold. Nothing behind it is handed out.
    Refused,
    /// It changed after a claim. Everything attached behind it is to be
    /// detached, and nothing is handed out again.
    Marked,
}

impl Refusal {
    /// The `dma::reason` number.
    pub fn code(self) -> u64 {
        match self {
            Refusal::Rule(reason) => reason as u64,
            Refusal::Changed => share::Refusal::Changed.code(),
        }
    }
}

/// The root ports of one device, and what has become of them. The only holder
/// of their [`Port`] facts: the kernel keeps one for each such device, under
/// one lock.
#[derive(Clone, Copy, Debug)]
pub struct Device {
    sides: [Option<Side>; FUNCTIONS],
    state: State,
}

/// Why nothing is handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Rule(Reason),
    /// The port device changed after a claim (`GROUP_CHANGED`).
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Today's rule: the function is not behind a port that shares its
    /// device, or sharing is off.
    Alone(Verdict),
    /// Confined by `unit`, behind such a port: hand it out only through
    /// [`claim`].
    Out { unit: usize, weaker: bool },
    Refused(Refusal),
}

impl Device {
    /// The device of the port at `port`, read from configuration space: every
    /// function is asked, whatever function 0 says. `None` if the port does
    /// not answer; it is asked last.
    pub fn read(config: &impl ConfigRead, tree: &impl Tree, port: Address) -> Option<Device> {
        let mut sides = [None; FUNCTIONS];
        for (number, side) in sides.iter_mut().enumerate() {
            let at = Address::new(port.segment(), port.bus(), port.device(), number as u8)?;
            if !rule::absent(config, at) {
                *side = Some(read_side(config, tree, at));
            }
        }
        if rule::absent(config, port) || sides[usize::from(port.function())].is_none() {
            return None;
        }
        Some(Device { sides, state: State::Free })
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Whether the port at `port` is one of these.
    pub fn holds(&self, port: Address) -> bool {
        self.side(port).is_some()
    }

    /// The first function of the device that answered at boot.
    pub fn address(&self) -> Option<Address> {
        self.sides.iter().flatten().next().map(|side| side.at)
    }

    /// The ports whose bus mastering the kernel turned off, for the log.
    pub fn closed(&self) -> Closed<'_> {
        Closed(self)
    }

    fn side(&self, port: Address) -> Option<&Side> {
        self.sides.iter().flatten().find(|s| s.at == port)
    }

    /// Every function, its IDs, class, header, bus numbers, BARs and ROM
    /// register are as at boot, and none appeared or vanished. Each port that was set still
    /// holds: one that redirects has on exactly the bits of [`ACS_ISOLATE`] it
    /// offers, a closed one
    /// does not forward. One not yet set has the ACS word of boot. What is
    /// behind the ports is not looked at.
    fn intact(&self, config: &impl ConfigRead) -> bool {
        let Some(first) = self.sides.iter().flatten().next() else {
            return false;
        };
        let a = first.at;
        self.sides.iter().enumerate().all(|(number, side)| {
            let Some(at) = Address::new(a.segment(), a.bus(), a.device(), number as u8) else {
                return false;
            };
            let Some(side) = side else {
                return rule::absent(config, at);
            };
            if config.read(at, 0x00) != side.id
                || config.read(at, 0x08) != side.class
                || (config.read(at, 0x0c) >> 16) as u8 & 0x7f != side.header
                || config.read(at, 0x18) & 0x00ff_ffff != side.buses
                || [config.read(at, 0x10), config.read(at, 0x14)] != side.bars
                || config.read(at, 0x38) != side.rom
            {
                return false;
            }
            let acs_now = || {
                side.facts.acs.is_some_and(|acs| {
                    // The capability is still where it was.
                    config.read(at, acs.offset) as u16 == 0x000d
                        && rule::acs_word(config, at, acs.offset, acs.layout) == acs.word
                })
            };
            match (side.set, side.redirects()) {
                (true, false) => {
                    let command = config.read(at, 0x04);
                    command != u32::MAX && command & 4 == 0
                }
                (true, true) => {
                    acs_now()
                        && side.facts.acs.is_some_and(|acs| (acs.word >> 16) as u16 == acs.word as u16 & ACS_ISOLATE)
                }
                (false, _) => side.facts.acs.is_none() || acs_now(),
            }
        })
    }

    /// Makes every port but `own` safe, in function order, and reads each
    /// back. `false` at the first that does not take it.
    fn secure(&mut self, config: &mut impl ConfigWrite, own: Address) -> bool {
        for side in self.sides.iter_mut().flatten().filter(|s| s.at != own) {
            let took = if side.redirects() {
                side.facts.acs.as_mut().is_some_and(|acs| rule::write_acs(config, side.at, acs))
            } else {
                // The high half is the status register, cleared by writing
                // ones: zeros leave it alone. Memory decoding stays.
                let command = config.read(side.at, 0x04);
                if command != u32::MAX {
                    config.write(side.at, 0x04, command & 0xffff & !4);
                }
                let now = config.read(side.at, 0x04);
                now != u32::MAX && now & 4 == 0
            };
            if !took {
                return false;
            }
            side.set = true;
        }
        true
    }

    /// [`rule::isolate`] of the port `function` is behind.
    fn isolate(&mut self, config: &mut impl ConfigWrite, tree: &impl Tree, function: &Function) -> bool {
        let Some(port) = tree.functions().find(|f| Some(f.address) == function.parent) else {
            return false;
        };
        let Some(side) = self.sides.iter_mut().flatten().find(|s| s.at == port.address) else {
            return false;
        };
        let took = rule::isolate(config, &port, function, &mut side.facts);
        side.set |= took;
        side.facts.refused |= !took;
        took
    }

    /// The port above `function` and `function` still read as at boot, or as
    /// the port was set ([`rule::unchanged`]). Else that port alone is
    /// refused for the boot: what is behind it is the change.
    fn own_holds(&mut self, config: &impl ConfigRead, tree: &impl Tree, function: &Function) -> bool {
        let Some(port) = tree.functions().find(|f| Some(f.address) == function.parent) else {
            return false;
        };
        let Some(side) = self.sides.iter_mut().flatten().find(|s| s.at == port.address) else {
            return false;
        };
        let holds = !side.facts.refused && rule::unchanged(config, &port, function, &side.facts);
        side.facts.refused |= !holds;
        holds
    }
}

/// A port as lines name it, with no segment.
struct Name(Address);

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.0.bus(), self.0.device(), self.0.function())
    }
}

/// What the rule makes of each port (6.4): which redirect, and which are
/// closed upwards at the first claim, with why.
impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("root ports of one device: isolate")?;
        let mut any = false;
        for side in self.sides.iter().flatten().filter(|s| s.redirects()) {
            write!(f, "{} {}", if any { "," } else { "" }, Name(side.at))?;
            any = true;
        }
        if !any {
            f.write_str(" none")?;
        }
        let others = || self.sides.iter().flatten().filter(|s| !s.redirects());
        for (n, side) in others().enumerate() {
            f.write_str(if n == 0 { "; closed upwards once a device behind another is claimed: " } else { ", " })?;
            let why = if !side.facts.root {
                "not a root port"
            } else if side.facts.acs.is_none() {
                "no ACS"
            } else if !side.has_acs() {
                "not all of ACS"
            } else {
                "no bus number"
            };
            write!(f, "{} ({why})", Name(side.at))?;
        }
        Ok(())
    }
}

/// [`Device::closed`].
pub struct Closed<'a>(&'a Device);

impl fmt::Display for Closed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut any = false;
        for side in self.0.sides.iter().flatten().filter(|s| s.set && !s.redirects()) {
            write!(f, "{}{}", if any { ", " } else { "" }, Name(side.at))?;
            any = true;
        }
        if !any {
            f.write_str("none")?;
        }
        Ok(())
    }
}

/// The port above `function` whose device needs a [`Device`]: `function` is an
/// endpoint behind a bridge on a root bus that shares its device.
pub fn shared_port(function: &Function, tree: &impl Tree) -> Option<Address> {
    if !matches!(function.header, Header::Endpoint { .. }) {
        return None;
    }
    let parent = function.parent?;
    let port = tree.functions().find(|f| f.address == parent)?;
    (port.parent.is_none() && !rule::alone(tree, parent)).then_some(parent)
}

/// Which rule a function is under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Today's rule, or that of shared groups ([`share::verdict`]).
    Group(share::Answer),
    /// That of ports which share a device: never [`Answer::Alone`].
    Port(Answer),
}

/// The one place that says which rule `function` is under, so that no function
/// is ever handed out by two. `group` and `state` are as [`share::verdict`]
/// takes them, `device` as [`verdict`] does.
///
/// Ports are asked only where today's rule refuses the function for its port
/// being one of several (`SHARED_PORT`). A second function behind that port,
/// or in the function's own device, keeps that answer: a card of several
/// functions behind such a port would need both kinds of claim at once, which
/// is not built.
pub fn decide(
    function: &Function,
    machine: Machine,
    config: &Config,
    tree: &impl Tree,
    group: Option<&Group>,
    state: share::State,
    device: Option<&Device>,
) -> Decision {
    let grouped = share::verdict(function, machine, config, tree, group, state);
    if grouped != share::Answer::Alone(Verdict::Refused(Reason::SharedPort)) {
        return Decision::Group(grouped);
    }
    match verdict(function, machine, config, tree, device) {
        Answer::Alone(_) | Answer::Refused(Refusal::Rule(Reason::SharedGroup | Reason::MultiFunction)) => {
            Decision::Group(grouped)
        }
        answer => Decision::Port(answer),
    }
}

fn read_side(config: &impl ConfigRead, tree: &impl Tree, at: Address) -> Side {
    let id = config.read(at, 0x00);
    let class = config.read(at, 0x08);
    let header = (config.read(at, 0x0c) >> 16) as u8 & 0x7f;
    let kept = tree.functions().find(|f| {
        f.address == at
            && u32::from(f.device) << 16 | u32::from(f.vendor) == id
            && f.class << 8 | u32::from(f.revision) == class
    });
    let mut side = Side {
        at,
        id,
        class,
        header,
        buses: config.read(at, 0x18) & 0x00ff_ffff,
        bars: [config.read(at, 0x10), config.read(at, 0x14)],
        rom: config.read(at, 0x38),
        below: kept.map(|f| f.below),
        unlisted: false,
        facts: kept.map_or_else(Port::default, |_| tree.port(at)),
        set: false,
    };
    if let Some(port) = kept
        && let Header::Bridge { secondary, .. } = port.header
        && port.below == Below::Scanned
    {
        // As `rule::hidden` asks, but a function the walk lists does not
        // count.
        let last = if rule::ari_forwarding(config, &port) { 255 } else { 7 };
        side.unlisted = (0..=last).any(|devfn: u8| {
            Address::new(at.segment(), secondary, devfn >> 3, devfn & 7).is_some_and(|there| {
                !rule::absent(config, there) && !tree.functions().any(|f| f.address == there)
            })
        });
    }
    side
}

/// Whether what is behind `side`, which would be closed, is nothing, or under
/// driven units with no reserved memory. Else firmware may be using it.
fn closable(side: &Side, dmar: &Dmar, driven: &[bool], tree: &impl Tree) -> bool {
    match side.below {
        // No bus number: nobody can use what is behind it.
        Some(Below::Unnumbered) => true,
        Some(Below::Scanned) => {
            let bridge = |at| rule::bridge(tree, at);
            let (secondary, subordinate) = side.secondary_subordinate();
            let behind = |f: &Function| {
                f.address.segment() == side.at.segment() && (secondary..=subordinate).contains(&f.address.bus())
            };
            !side.unlisted
                && !dmar.reserved(side.at, &bridge)
                && tree.functions().filter(behind).all(|f| {
                    !dmar.reserved(f.address, &bridge)
                        && matches!(dmar.cover(f.address, &bridge), Cover::Unit(u) if driven.get(u) == Some(&true))
                })
        }
        _ => false,
    }
}

/// The table of section 4. `device` is what [`Device::read`] said at boot of
/// the device of the port above `function`, with what has become of it.
pub fn verdict(
    function: &Function,
    machine: Machine,
    config: &Config,
    tree: &impl Tree,
    device: Option<&Device>,
) -> Answer {
    let today = Answer::Alone(rule::verdict(function, machine, config, tree));
    let refused = |reason| Answer::Refused(Refusal::Rule(reason));
    // Row 1, and what is no endpoint behind a port that shares its device.
    if !config.shared_groups()
        || !matches!(function.header, Header::Endpoint { .. })
        || function.class >> 8 == 0x0600
    {
        return today;
    }
    let Some(parent) = function.parent.filter(|&parent| !rule::alone(tree, parent)) else {
        return today;
    };
    let Some(device) = device else {
        return today;
    };
    let Some(own) = device.side(parent) else {
        return today;
    };
    // Row 3, first: with functions missing, nothing below can be asked.
    if !tree.complete() {
        return refused(Reason::SharedPort);
    }
    // Rows 2 and 7.
    let (unit, weaker) = match rule::judge(function, machine, config, tree, true) {
        Verdict::Confined { unit, weaker } => (unit, weaker),
        Verdict::Trusted => return refused(Reason::SharedPort),
        Verdict::Refused(reason) => return refused(reason),
    };
    let Machine::Units { dmar, driven, .. } = machine else {
        return refused(Reason::SharedPort);
    };
    // Rows 3 and 4: each function that answered is a root port, which is only
    // said of a bridge the walk kept; and the walk kept none that did not
    // answer.
    let ports = device.sides.iter().flatten().all(|s| s.facts.root);
    let listed = tree.functions().all(|f| {
        let (a, p) = (f.address, parent);
        (a.segment(), a.bus(), a.device()) != (p.segment(), p.bus(), p.device()) || device.holds(a)
    });
    if !ports || !listed {
        return refused(Reason::SharedPort);
    }
    // Row 5: the function's own port redirects, and no port of the device
    // has registers or a ROM in memory, which a request might reach without
    // being redirected (a ROM's enable is bit 0).
    let mapped = device.sides.iter().flatten().any(|s| s.bars != [0, 0] || s.rom & 1 != 0);
    if !own.redirects() || mapped {
        return refused(Reason::SharedPort);
    }
    // Row 6.
    let safe = device
        .sides
        .iter()
        .flatten()
        .filter(|s| s.at != parent)
        .all(|s| s.redirects() || closable(s, dmar, driven, tree));
    if !safe {
        return refused(Reason::SharedPort);
    }
    // Row 8, and what a claim found.
    match device.state {
        State::Marked => return Answer::Refused(Refusal::Changed),
        State::Refused => return refused(Reason::PortRefused),
        State::Free | State::Open => {}
    }
    if own.facts.refused {
        return refused(Reason::PortRefused);
    }
    Answer::Out { unit, weaker }
}

/// Claims `function`, which [`verdict`] answered `Out` for; anything else is
/// refused and nothing is written.
///
/// The first claim of the device: all of it is compared with boot, then every
/// other port is made safe, then the function's own port is set
/// ([`rule::isolate`]), and all is read back. So the own port never forwards
/// beside an open one. A port that changed, or a failure once anything is
/// written, refuses the whole device for the boot; a function that does not
/// read as at boot, seen before that, refuses its port alone.
///
/// A later claim compares, and writes only to the function's own port if no
/// claim has set it up to forward. A change of the ports marks the device; a
/// change of the function itself, or a port that will not forward, refuses
/// that port.
pub fn claim(
    config: &mut impl ConfigWrite,
    function: &Function,
    machine: Machine,
    options: &Config,
    tree: &impl Tree,
    device: &mut Device,
) -> Result<(), Refusal> {
    match verdict(function, machine, options, tree, Some(device)) {
        Answer::Out { .. } => {}
        Answer::Refused(refusal) => return Err(refusal),
        Answer::Alone(_) => return Err(Refusal::Rule(Reason::SharedPort)),
    }
    let Some(own) = function.parent else {
        return Err(Refusal::Rule(Reason::SharedPort));
    };
    let refused = Err(Refusal::Rule(Reason::PortRefused));
    if device.state == State::Free {
        if !device.intact(config) {
            device.state = State::Refused;
            return refused;
        }
        // Nothing is written yet: what is wrong with this function or its
        // port is theirs alone, and the next claim is the first again.
        if !device.own_holds(config, tree, function) {
            return refused;
        }
        let took = device.secure(config, own)
            && device.intact(config)
            && device.isolate(config, tree, function)
            && device.intact(config);
        device.state = if took { State::Open } else { State::Refused };
        return if took { Ok(()) } else { refused };
    }
    if !device.intact(config) {
        device.state = State::Marked;
        return Err(Refusal::Changed);
    }
    let in_use = device.side(own).is_some_and(|s| s.facts.isolated);
    let took = if in_use {
        device.own_holds(config, tree, function)
    } else {
        device.isolate(config, tree, function)
    };
    // The isolation of what is in use rests on the ports: after a write to
    // one, or a failed one, they are read again.
    if !device.intact(config) {
        device.state = State::Marked;
        return Err(Refusal::Changed);
    }
    if took { Ok(()) } else { refused }
}

/// At each attach, of a function claimed: the ports of the device are as they
/// were set, and the function and its own port as at boot. Nothing is written.
pub fn attach(
    config: &impl ConfigRead,
    function: &Function,
    tree: &impl Tree,
    device: &mut Device,
) -> Result<(), Refusal> {
    match device.state {
        State::Marked => return Err(Refusal::Changed),
        State::Refused => return Err(Refusal::Rule(Reason::PortRefused)),
        State::Free => return Err(Refusal::Rule(Reason::SharedPort)),
        State::Open => {}
    }
    if !device.intact(config) {
        device.state = State::Marked;
        return Err(Refusal::Changed);
    }
    let claimed = function.parent.and_then(|port| device.side(port)).is_some_and(|s| s.facts.isolated);
    if !claimed || !device.own_holds(config, tree, function) {
        return Err(Refusal::Rule(Reason::PortRefused));
    }
    Ok(())
}

/// The buses behind root ports that need a context table at unit `unit`:
/// first those of [`share::context_buses`], with today's before the shared
/// cards', then those allowed only here. A unit has few tables, and a bus
/// newly allowed must not take the one a disk's bus had.
pub fn context_buses<'a, 'b>(
    dmar: &Dmar,
    config: &Config,
    tree: &impl Tree,
    group: impl Fn(&Function) -> Option<&'a Group>,
    device: impl Fn(&Function) -> Option<&'b Device>,
    unit: usize,
    mut visit: impl FnMut(u8),
) {
    let mut seen = [false; 256];
    let mut once = |bus: u8| {
        if !seen[usize::from(bus)] {
            seen[usize::from(bus)] = true;
            visit(bus);
        }
    };
    rule::context_buses(dmar, config, tree, unit, &mut once);
    share::context_buses(dmar, config, tree, group, unit, &mut once);
    let driven = [true; UNITS];
    let machine = Machine::Units {
        dmar,
        driven: &driven[..dmar.units().len()],
        remapping: true,
    };
    for function in tree.functions().filter(|f| f.parent.is_some()) {
        if matches!(verdict(&function, machine, config, tree, device(&function)), Answer::Out { unit: u, .. } if u == unit) {
            once(function.address.bus());
        }
    }
}
