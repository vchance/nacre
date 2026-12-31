//! One function of a shared group, the others held off
//! (docs/design-shared-groups.md sections 5 to 7), on configuration spaces
//! made up here. A test per row of the table, each with the case that passes
//! and fails if the row goes.

mod space;

use std::cell::Cell;

use iommu::config::Config;
use iommu::dmar::Dmar;
use iommu::rule::{self, Machine, Port, Reason, Tree, Verdict};
use iommu::share::{self, Answer, Claim, Group, Never, Refusal, Stage, State, Unsafe};
use pci::{Address, ConfigRead, ConfigWrite, Function};
use proptest::prelude::*;
use space::*;

const NET: u32 = 0x02_0000;
const XHCI: u32 = 0x0c_0330;
const RAM: u32 = 0x05_0000;
const SATA: u32 = 0x01_0601;

/// The device the tests share: 00:10 on the root bus.
fn f(function: u8) -> Address {
    at(0, 0x10, function)
}

fn unused(_: Address) -> bool {
    false
}

/// A device on the root bus with these classes, functions 0 upwards, and
/// function 0 saying there are more.
fn device(classes: &[u32]) -> Space {
    let mut s = Space::default();
    for (n, &class) in classes.iter().enumerate() {
        s.endpoint(f(n as u8), (0x8086, 0x100 + n as u16), class, n == 0);
    }
    s
}

/// A card behind the root port 00:1d.0 with these classes.
fn card(classes: &[u32]) -> Space {
    let mut s = Space::default();
    s.root_port(at(0, 0x1d, 0), 1, ACS_ALL, false);
    for (n, &class) in classes.iter().enumerate() {
        s.endpoint(at(1, 0, n as u8), (0x10de, 0x200 + n as u16), class, n == 0 && classes.len() > 1);
    }
    s
}

fn find(tree: &Found, at: Address) -> Function {
    *tree.functions.iter().find(|f| f.address == at).expect("found")
}

/// The boot: the walk, and the group of `of` with `used`.
struct Boot {
    tree: Found,
    function: Function,
    group: Option<Group>,
}

impl Boot {
    fn with(space: &Space, of: Address, used: impl Fn(Address) -> bool) -> Boot {
        let tree = walk(space, 0x49);
        let function = find(&tree, of);
        let port = function.parent.map(|p| find(&tree, p));
        let group = share::read(space, &function, port.as_ref(), used);
        Boot { tree, function, group }
    }

    fn new(space: &Space, of: Address) -> Boot {
        Boot::with(space, of, unused)
    }

    fn answer_of(&self, machine: Machine, config: &Config, state: State) -> Answer {
        share::verdict(&self.function, machine, config, &self.tree, self.group.as_ref(), state)
    }

    /// Under units of `dmar`, all driven but those with reserved memory.
    fn under(&self, dmar: &Dmar, state: State) -> Answer {
        let driven = driven(dmar, &self.tree);
        let machine = Machine::Units { dmar, driven: &driven, remapping: true };
        self.answer_of(machine, &Config::NONE, state)
    }

    fn answer(&self) -> Answer {
        self.under(&catch_all(None), State::Free)
    }

    fn facts(&self) -> Port {
        self.function.parent.map_or_else(Port::default, |p| self.tree.port(p))
    }

    /// A claim (or with `attach` an attach) of the function, on `space`.
    fn run(&self, space: &mut Space, facts: &mut Port, state: &mut State, attach: bool, used: fn(Address) -> bool) -> Result<(), Refusal> {
        let port = self.function.parent.map(|p| find(&self.tree, p));
        let claim = Claim {
            function: &self.function,
            port: port.as_ref().map(|p| (p, facts)),
            group: self.group.as_ref().expect("a group"),
        };
        if attach {
            share::attach(space, claim, state, used)
        } else {
            share::claim(space, claim, state, used)
        }
    }

    fn claim(&self, space: &mut Space, state: &mut State) -> Result<(), Refusal> {
        self.run(space, &mut self.facts(), state, false, unused)
    }
}

const SHARED: Answer = Answer::Shared { unit: 0 };

fn unsafe_(why: Unsafe) -> Answer {
    Answer::Refused(Refusal::Unsafe(why))
}

fn refused(reason: Reason) -> Answer {
    Answer::Refused(Refusal::Rule(reason))
}

fn today(reason: Reason) -> Answer {
    Answer::Alone(Verdict::Refused(reason))
}

fn command(s: &Space, at: Address) -> u32 {
    s.read(at, 4) & 0xffff
}

// ---- The laptop -------------------------------------------------------------

/// Every function of the laptop against the table of section 7.1.
#[test]
fn the_laptop_as_section_7_1_says() {
    let space = laptop();
    let dmar = laptop_dmar();
    let of = |bus, device, function| Boot::new(&space, at(bus, device, function)).under(&dmar, State::Free);
    let shared = Answer::Shared { unit: 2 };
    let held = Answer::Refused(Refusal::HeldOff);
    let never = |m, function, why| unsafe_(Unsafe::Never(at(0, m, function), why));

    // The USB controller, the SRAM beside it, the Wi-Fi.
    assert_eq!(of(0, 0x14, 0), shared);
    assert_eq!(of(0, 0x14, 2), held);
    assert_eq!(of(0, 0x14, 3), shared);
    // The USB-C controller beside Thunderbolt, which is not on the list.
    for function in [0, 2] {
        assert_eq!(of(0, 0x0d, function), unsafe_(Unsafe::NotListed(at(0, 0x0d, 2))));
    }
    // The management engine and its serial line.
    for function in [0, 3] {
        assert_eq!(of(0, 0x16, function), never(0x16, 0, Never::ManagementEngine));
    }
    // eSPI, audio, SMBus, flash and the wired port.
    for function in [0, 3, 4, 5, 6] {
        assert_eq!(of(0, 0x1f, function), never(0x1f, 0, Never::FirmwareBridge), "00:1f.{function}");
    }
    // The card reader, the graphics, and what was handed out already.
    assert_eq!(of(0x0a, 0, 0), today(Reason::SharedPort));
    assert_eq!(of(0, 2, 0), today(Reason::Reserved));
    let unit_2 = Answer::Alone(Verdict::Confined { unit: 2, weaker: false });
    for (bus, device) in [(5, 0), (1, 0), (0, 4)] {
        assert_eq!(of(bus, device, 0), unit_2);
    }
}

/// The wired port stays refused for each of its neighbours by itself, and
/// would not be without them.
#[test]
fn the_laptops_wired_port_is_refused_for_each_neighbour() {
    let without = |gone: &[u8]| {
        let mut s = laptop();
        for &function in gone {
            let there = at(0, 0x1f, function);
            s.registers.get_mut().retain(|&(a, _), _| a != there);
        }
        // Something must be at function 0 for the walk to ask the others.
        if gone.contains(&0) {
            s.endpoint(at(0, 0x1f, 0), (0x8086, 0x43c9), 0x04_0100, true);
        }
        Boot::new(&s, at(0, 0x1f, 6)).under(&laptop_dmar(), State::Free)
    };
    let never = |function, why| unsafe_(Unsafe::Never(at(0, 0x1f, function), why));
    assert_eq!(without(&[]), never(0, Never::FirmwareBridge));
    assert_eq!(without(&[0]), never(4, Never::Smbus));
    assert_eq!(without(&[0, 4]), never(5, Never::SerialBus));
    assert_eq!(without(&[0, 5]), never(4, Never::Smbus));
    assert_eq!(without(&[4, 5]), never(0, Never::FirmwareBridge));
    // With none of the three, the audio and the port may share.
    assert_eq!(without(&[0, 4, 5]), Answer::Shared { unit: 2 });
}

#[test]
fn the_laptops_first_claim_decides() {
    let dmar = laptop_dmar();
    let (usb, sram, wifi) = (at(0, 0x14, 0), at(0, 0x14, 2), at(0, 0x14, 3));
    for (first, second) in [(usb, wifi), (wifi, usb)] {
        let mut space = laptop();
        // Firmware left them all on.
        for at in [usb, sram, wifi] {
            space.set(at, 4, 7);
        }
        let boots = [first, second, sram].map(|of| Boot::new(&space, of));
        let mut state = State::Free;
        assert_eq!(boots[0].claim(&mut space, &mut state), Ok(()));
        assert_eq!(state, State::Claimed(first));
        assert_eq!(command(&space, first), 7, "the claimed one is not touched");
        for other in [second, sram] {
            assert_eq!(command(&space, other), 0x0400, "held off");
        }
        for other in &boots[1..] {
            assert_eq!(other.under(&dmar, state), Answer::Refused(Refusal::HeldOff));
            assert_eq!(other.claim(&mut space, &mut state), Err(Refusal::HeldOff));
            assert_eq!(state, State::Claimed(first));
        }
        assert_eq!(boots[0].under(&dmar, state), Answer::Shared { unit: 2 });
        assert_eq!(boots[0].run(&mut space, &mut boots[0].facts(), &mut state, true, unused), Ok(()));
        // The other group of the machine is its own, and not shared.
        let other = unsafe_(Unsafe::NotListed(at(0, 0x0d, 2)));
        assert_eq!(Boot::new(&space, at(0, 0x0d, 0)).under(&dmar, State::Free), other);
    }
}

// ---- Sharing off ------------------------------------------------------------

#[test]
fn shared_groups_off_is_todays_rule() {
    let space = laptop();
    let dmar = laptop_dmar();
    let off = Config::parse(b"shared-groups=off");
    for function in walk(&space, 0x49).functions {
        let boot = Boot::new(&space, function.address);
        let driven = driven(&dmar, &boot.tree);
        let machine = Machine::Units { dmar: &dmar, driven: &driven, remapping: true };
        let was = rule::verdict(&function, machine, &Config::NONE, &boot.tree);
        for state in [State::Free, State::Marked, State::Claimed(function.address)] {
            assert_eq!(boot.answer_of(machine, &off, state), Answer::Alone(was), "{:?}", function.address);
        }
    }
}

#[test]
fn a_function_that_shares_nothing_keeps_todays_answer() {
    // Alone, on the root bus and behind a port, also without interrupt
    // remapping, marked or trusted: the group rows do not apply.
    for (space, of) in [(device(&[SATA]), f(0)), (card(&[SATA]), at(1, 0, 0))] {
        let boot = Boot::new(&space, of);
        assert_eq!(boot.under(&catch_all(None), State::Marked), Answer::Alone(CONFINED));
        let dmar = catch_all(None);
        let machine = Machine::Units { dmar: &dmar, driven: &[true], remapping: false };
        let weaker = Verdict::Confined { unit: 0, weaker: true };
        assert_eq!(boot.answer_of(machine, &Config::NONE, State::Free), Answer::Alone(weaker));
        let named = Config::parse(format!("trusted-dma={:02x}:{:02x}.0", of.bus(), of.device()).as_bytes());
        assert_eq!(boot.answer_of(Machine::None, &named, State::Free), Answer::Alone(Verdict::Trusted));
    }
    // A bridge and a host bridge beside others: rows 1.
    for class in [0x06_0000, 0x06_0400] {
        let space = device(&[class, NET]);
        let boot = Boot::new(&space, f(0));
        let why = if class == 0x06_0000 { Reason::HostBridge } else { Reason::MultiFunction };
        let expected = if why == Reason::HostBridge { today(why) } else { unsafe_(Unsafe::Never(f(0), Never::Bridge)) };
        assert_eq!(boot.answer(), expected);
    }
}

// ---- Who may be a member, and who may be handed out -------------------------

#[test]
fn members_that_may_never_share() {
    for (class, why) in [
        (0x06_0000, Never::HostBridge),
        (0x06_0100, Never::FirmwareBridge),
        (0x06_0200, Never::Bridge),
        (0x06_0400, Never::Bridge),
        (0x06_8000, Never::Bridge),
        (0x0c_0500, Never::Smbus),
        (0x0c_8000, Never::SerialBus),
        (0x07_8000, Never::ManagementEngine),
        (0x05_8000, Never::Unnamed),
        (0x08_8000, Never::Unnamed),
    ] {
        let boot = Boot::new(&device(&[NET, class]), f(0));
        assert_eq!(boot.answer(), unsafe_(Unsafe::Never(f(1), why)), "{class:#x}");
        // It comes before a class that is only not listed, and before what
        // the machine lacks.
        let boot = Boot::new(&device(&[NET, SATA, class]), f(0));
        assert_eq!(boot.answer_of(Machine::None, &Config::NONE, State::Marked), unsafe_(Unsafe::Never(f(2), why)));
    }
    // A bridge header, whatever class it claims.
    let mut s = device(&[NET, NET]);
    s.set(f(1), 0x0c, 1 << 16);
    assert_eq!(Boot::new(&s, f(0)).answer(), unsafe_(Unsafe::Never(f(1), Never::Bridge)));
    // What the kernel uses, a member or the function itself.
    for used in [f(0), f(1)] {
        let boot = Boot::with(&device(&[NET, XHCI]), f(0), move |at| at == used);
        assert_eq!(boot.answer(), unsafe_(Unsafe::Never(used, Never::UsedByKernel)));
    }
    // The management engine's class behind a port is no engine, but no
    // listed class either.
    let boot = Boot::new(&card(&[NET, 0x07_8000]), at(1, 0, 0));
    assert_eq!(boot.answer(), unsafe_(Unsafe::NotListed(at(1, 0, 1))));
}

#[test]
fn the_two_class_lists() {
    // (class, may be held off, may be handed out)
    let classes: &[(u32, bool, bool)] = &[
        (0x02_0000, true, true),
        (0x02_8000, true, true),
        (0x02_0700, true, true),
        (0x0c_0300, false, false),
        (0x0c_0310, false, false),
        (0x0c_0320, false, false),
        (0x0c_0330, true, true),
        // USB4 and Thunderbolt, a USB device controller, one unnamed.
        (0x0c_0340, false, false),
        (0x0c_03fe, false, false),
        (0x0c_0380, false, false),
        (0x05_0000, true, false),
        (0x04_0000, true, false),
        (0x04_0100, true, false),
        (0x04_0300, true, false),
        (0x0d_0000, true, false),
        (0x0d_1100, true, false),
        (0x0d_8000, true, false),
        // Storage and display: refused.
        (0x01_0000, false, false),
        (0x01_0601, false, false),
        (0x01_0802, false, false),
        (0x03_0000, false, false),
        (0x03_8000, false, false),
        // Unknown and everything else.
        (0x00_0000, false, false),
        (0x00_ff00, false, false),
        (0x07_0002, false, false),
        (0x08_0501, false, false),
        (0x0c_0000, false, false),
        (0x0c_0400, false, false),
        (0x0c_0700, false, false),
        (0x10_8000, false, false),
        (0x11_8000, false, false),
        (0x12_0000, false, false),
        (0xff_0000, false, false),
    ];
    for &(class, holds, hands) in classes {
        assert_eq!((share::may_hold_off(class), share::may_hand_out(class)), (holds, hands), "{class:#08x}");
        // As a sibling of a network function.
        let boot = Boot::new(&device(&[NET, class]), f(0));
        let sibling = if holds { SHARED } else { unsafe_(Unsafe::NotListed(f(1))) };
        assert_eq!(boot.answer(), sibling, "{class:#08x}");
        // As the one asked for.
        let boot = Boot::new(&device(&[class, RAM]), f(0));
        let own = match (holds, hands) {
            (_, true) => SHARED,
            (true, false) => Answer::Refused(Refusal::HeldOff),
            (false, _) => unsafe_(Unsafe::NotListed(f(0))),
        };
        assert_eq!(boot.answer(), own, "{class:#08x}");
    }
}

// ---- What cannot be read ----------------------------------------------------

/// Function 1 of a network and USB device, with a PCI Express capability at
/// 0x40.
fn express_pair() -> Space {
    let mut s = device(&[NET, XHCI]);
    s.set(f(1), 4, 0x0010_0000);
    s.set(f(1), 0x34, 0x40);
    s.set(f(1), 0x40, 0x0002_0010);
    s
}

#[test]
fn a_member_that_cannot_be_read_refuses_the_group() {
    let answer = |s: &Space| {
        // The walk does not list an ID that is none, so ask for function 0.
        Boot::new(s, f(0)).answer()
    };
    assert_eq!(answer(&express_pair()), SHARED);
    let unreadable = unsafe_(Unsafe::Unreadable(f(1)));
    let changes: &[(&str, Change)] = &[
        ("vendor 0", |s| s.set(f(1), 0, 0x0100_0000)),
        ("vendor 1", |s| s.set(f(1), 0, 0xffff_0001)),
        ("vendor ffff", |s| s.set(f(1), 0, 0x0100_ffff)),
        ("class all ones", |s| s.set(f(1), 8, 0xffff_ff00)),
        ("class register all ones", |s| s.set(f(1), 8, u32::MAX)),
        ("header all ones", |s| s.set(f(1), 0x0c, 0x00ff_0000)),
        ("command all ones", |s| s.set(f(1), 4, u32::MAX)),
        ("pointer into the header", |s| s.set(f(1), 0x34, 0x20)),
        ("a list that loops", |s| s.set(f(1), 0x40, 0x0002_4010)),
        ("an entry all ones", |s| s.set(f(1), 0x40, u32::MAX)),
        ("an ID of ff", |s| s.set(f(1), 0x40, 0x0000_00ff)),
        ("two MSI", |s| {
            s.set(f(1), 0x40, 0x0002_5010);
            s.set(f(1), 0x50, 0x6005);
            s.set(f(1), 0x60, 0x0005);
        }),
        ("two MSI-X", |s| {
            s.set(f(1), 0x40, 0x0002_5010);
            s.set(f(1), 0x50, 0x6011);
            s.set(f(1), 0x60, 0x0011);
        }),
        ("extended space all ones", |s| s.set(f(1), 0x100, u32::MAX)),
        ("extended loop", |s| s.set(f(1), 0x100, 0x1001_0001)),
        ("extended loop of two", |s| {
            s.set(f(1), 0x100, 0x1401_0001);
            s.set(f(1), 0x140, 0x1001_0001);
        }),
        ("extended next below 0x100", |s| s.set(f(1), 0x100, 0x0801_0001)),
        ("extended entry all ones", |s| {
            s.set(f(1), 0x100, 0x1401_0001);
            s.set(f(1), 0x140, u32::MAX);
        }),
        ("two ATS", |s| {
            s.set(f(1), 0x100, 0x1401_000f);
            s.set(f(1), 0x140, 0x0001_000f);
        }),
        ("ATS with no room", |s| {
            s.set(f(1), 0x100, 0xffc1_0001);
            s.set(f(1), 0xffc, 0x0001_000f);
        }),
        ("two SR-IOV", |s| {
            s.set(f(1), 0x100, 0x1401_0010);
            s.set(f(1), 0x140, 0x0001_0010);
        }),
        ("SR-IOV with no room", |s| {
            s.set(f(1), 0x100, 0xffc1_0001);
            s.set(f(1), 0xffc, 0x0001_0010);
        }),
    ];
    for (what, change) in changes {
        let mut s = express_pair();
        change(&mut s);
        // The function itself: one the walk lists whatever it answers.
        let tree = walk(&express_pair(), 255);
        let own = find(&tree, f(0));
        let group = share::read(&s, &own, None, unused);
        let machine_dmar = catch_all(None);
        let machine = Machine::Units { dmar: &machine_dmar, driven: &[true], remapping: true };
        let got = share::verdict(&own, machine, &Config::NONE, &tree, group.as_ref(), State::Free);
        assert_eq!(got, unreadable, "{what}");
    }
    // Without a PCI Express capability there is no extended space, and its
    // all ones say nothing.
    let mut s = express_pair();
    s.set(f(1), 0x40, 0x0000_0001);
    s.set(f(1), 0x100, u32::MAX);
    assert_eq!(answer(&s), SHARED);
}

#[test]
fn virtual_functions_that_are_on_refuse_the_group() {
    for (control, expected) in [
        (0, SHARED),
        (0x0000_0008, SHARED),
        (1, unsafe_(Unsafe::VirtualFunctions(f(1)))),
        (u32::MAX, unsafe_(Unsafe::VirtualFunctions(f(1)))),
    ] {
        let mut s = express_pair();
        s.set(f(1), 0x100, 0x0001_0010);
        s.set(f(1), 0x108, control);
        assert_eq!(Boot::new(&s, f(0)).answer(), expected, "{control:#x}");
    }
}

#[test]
fn the_function_itself_is_asked_last() {
    struct Fading(Space, Cell<usize>);
    impl ConfigRead for Fading {
        fn read(&self, at: Address, offset: u16) -> u32 {
            let left = self.1.get();
            self.1.set(left.saturating_sub(1));
            if left == 0 { u32::MAX } else { self.0.read(at, offset) }
        }
    }
    let tree = walk(&device(&[NET, XHCI]), 255);
    let own = find(&tree, f(0));
    let whole = Fading(device(&[NET, XHCI]), Cell::new(1000));
    let group = share::read(&whole, &own, None, unused);
    let reads = 1000 - whole.1.get();
    for left in 0..reads {
        let fading = Fading(device(&[NET, XHCI]), Cell::new(left));
        assert_ne!(share::read(&fading, &own, None, unused), group, "silent after {left}");
    }
    // The last read is of the function itself.
    let fading = Fading(device(&[NET, XHCI]), Cell::new(reads - 1));
    assert_eq!(share::read(&fading, &own, None, unused), None);
    // Its port is not its bridge.
    let card = walk(&card(&[NET]), 255);
    assert_eq!(share::read(&whole, &own, Some(&card.functions[0]), unused), None);
}

// ---- What the walk found ----------------------------------------------------

#[test]
fn every_member_is_one_the_kernel_kept() {
    let not_kept = unsafe_(Unsafe::NotKept);
    // A function that appeared between the walk and the group's reading.
    let tree = walk(&device(&[NET, XHCI]), 255);
    let later = device(&[NET, XHCI, RAM]);
    let own = find(&tree, f(0));
    let ask = |tree: &Found, space: &Space| {
        let group = share::read(space, &own, None, unused);
        let dmar = catch_all(None);
        let machine = Machine::Units { dmar: &dmar, driven: &[true], remapping: true };
        share::verdict(&own, machine, &Config::NONE, tree, group.as_ref(), State::Free)
    };
    assert_eq!(ask(&tree, &device(&[NET, XHCI])), SHARED);
    assert_eq!(ask(&tree, &later), not_kept);
    // One that vanished, two left.
    let three = walk(&later, 255);
    assert_eq!(ask(&three, &device(&[NET, XHCI])), not_kept);
    // One that reads differently: vendor or device, class, header kind.
    for change in [
        (|s: &mut Space| s.set(f(1), 0, 0x0101_1234)) as fn(&mut Space),
        |s| s.set(f(1), 0, 0x0999_8086),
        |s| s.set(f(1), 8, NET << 8),
        |s| s.set(f(1), 8, XHCI << 8 | 1),
    ] {
        let mut s = device(&[NET, XHCI]);
        change(&mut s);
        assert_eq!(ask(&tree, &s), not_kept);
    }
    // More functions than the kernel keeps.
    let mut short = walk(&device(&[NET, XHCI]), 255);
    short.complete = false;
    assert_eq!(ask(&short, &device(&[NET, XHCI])), not_kept);
    // Function 0 does not say it has others: the walk lists it alone. So
    // also a device that answers alike at every number.
    let mut quiet = device(&[NET, NET]);
    quiet.set(f(0), 0x0c, 0);
    let boot = Boot::new(&quiet, f(0));
    assert_eq!(boot.tree.functions.len(), 1);
    assert_eq!(boot.answer(), not_kept);
    // Down to one function since the walk: today's rule, which refuses.
    assert_eq!(ask(&tree, &device(&[NET])), today(Reason::MultiFunction));
}

#[test]
fn a_card_behind_a_root_port() {
    let space = card(&[NET, XHCI]);
    let (net, usb) = (at(1, 0, 0), at(1, 0, 1));
    for of in [net, usb] {
        assert_eq!(Boot::new(&space, of).answer(), SHARED);
    }
    // The claim sets the port up and holds the other function off.
    let mut space = card(&[NET, XHCI]);
    space.set(net, 4, 7);
    let boot = Boot::new(&space, usb);
    let mut facts = boot.facts();
    let mut state = State::Free;
    assert_eq!(boot.run(&mut space, &mut facts, &mut state, false, unused), Ok(()));
    assert_eq!(state, State::Claimed(usb));
    assert!(facts.isolated);
    assert_eq!(space.read(at(0, 0x1d, 0), 0x104) >> 16, u32::from(ACS_ALL));
    assert_eq!(command(&space, at(0, 0x1d, 0)), 7);
    assert_eq!(command(&space, net), 0x0400);
    assert_eq!(boot.run(&mut space, &mut facts, &mut state, true, unused), Ok(()));
    // The port changes later: the attach marks the group.
    space.set(at(0, 0x1d, 0), 0x104, u32::from(ACS_ALL));
    assert_eq!(boot.run(&mut space, &mut facts, &mut state, true, unused), Err(Refusal::Changed));
    assert_eq!(state, State::Marked);
}

#[test]
fn a_port_that_does_not_take_its_settings_marks_the_group() {
    let mut space = card(&[NET, XHCI]);
    space.writable.insert((at(0, 0x1d, 0), 0x104), 0);
    let boot = Boot::new(&space, at(1, 0, 0));
    let mut facts = boot.facts();
    let mut state = State::Free;
    assert_eq!(boot.run(&mut space, &mut facts, &mut state, false, unused), Err(Refusal::Changed));
    assert!(facts.refused && state == State::Marked);
    // And the rule then refuses the port.
    let mut tree = walk(&space, 255);
    tree.ports.insert(at(0, 0x1d, 0), Port { refused: true, ..tree.port(at(0, 0x1d, 0)) });
    let refused_boot = Boot { tree, ..boot };
    assert_eq!(refused_boot.answer(), refused(Reason::PortRefused));
    // A port that refused before stays so, whatever it takes now.
    let mut space = card(&[NET, XHCI]);
    let boot = Boot::new(&space, at(1, 0, 0));
    let mut facts = Port { refused: true, ..boot.facts() };
    let mut state = State::Free;
    assert_eq!(boot.run(&mut space, &mut facts, &mut state, false, unused), Err(Refusal::Changed));
    assert_eq!(state, State::Marked);
}

#[test]
fn a_card_that_cannot_be_judged_is_refused() {
    // ARI forwarding: there may be functions 8 and up.
    let mut s = card(&[NET, XHCI]);
    s.set(at(0, 0x1d, 0), 0x40 + 0x28, 1 << 5);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), unsafe_(Unsafe::Ari));
    // With one function at 0 to 7 the answer is today's: alone it is handed
    // out, and with one above 7 it is not.
    let mut s = card(&[NET]);
    s.set(at(0, 0x1d, 0), 0x40 + 0x28, 1 << 5);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), Answer::Alone(CONFINED));
    s.endpoint(at(1, 1, 0), (0x10de, 1), NET, false);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), today(Reason::SharedGroup));
    // A hot-plug slot, also with the port named.
    let mut s = card(&[NET, XHCI]);
    s.slot(at(0, 0x1d, 0), true);
    let boot = Boot::new(&s, at(1, 0, 0));
    assert_eq!(boot.answer(), refused(Reason::HotPlug));
    let dmar = catch_all(None);
    let machine = Machine::Units { dmar: &dmar, driven: &[true], remapping: true };
    let named = Config::parse(b"hot-plug-ports=00:1d.0");
    assert_eq!(boot.answer_of(machine, &named, State::Claimed(at(1, 0, 0))), refused(Reason::HotPlug));
    // The group is not known: a port with other functions, a switch, buses
    // reserved below, a port the walk did not follow or that is no root
    // port. Today's answers.
    let mut s = card(&[NET, XHCI]);
    s.endpoint(at(0, 0x1d, 3), (0x8086, 1), 0x08_8000, false);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), today(Reason::SharedPort));
    let mut s = card(&[NET, XHCI]);
    s.set(at(0, 0x1d, 0), 0x18, 0x0004_0100);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), today(Reason::BehindBridge));
    let mut s = card(&[NET, XHCI]);
    s.set(at(0, 0x1d, 0), 0x40, (PCIE_TO_PCI << 4 | 2) << 16 | 0x10);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), today(Reason::BehindBridge));
    let mut boot = Boot::new(&card(&[NET, XHCI]), at(1, 0, 0));
    boot.tree.functions[0].below = pci::Below::Refused;
    assert_eq!(boot.answer(), today(Reason::BehindBridge));
    // Something the walk listed on the bus that is no member.
    let mut boot = Boot::new(&card(&[NET, XHCI]), at(1, 0, 0));
    let mut stray = find(&boot.tree, at(1, 0, 1));
    stray.address = at(1, 3, 0);
    boot.tree.functions.push(stray);
    assert_eq!(boot.answer(), unsafe_(Unsafe::NotKept));
}

/// The one slot the owner may name: with one function it is handed out as
/// before, and whatever comes to be beside it is not shared.
#[test]
fn a_named_hot_plug_port_shares_nothing() {
    let named = Config::parse(b"hot-plug-ports=00:1d.0");
    let dmar = catch_all(None);
    let machine = Machine::Units { dmar: &dmar, driven: &[true], remapping: true };
    let mut s = card(&[NET]);
    s.slot(at(0, 0x1d, 0), true);
    let boot = Boot::new(&s, at(1, 0, 0));
    assert_eq!(boot.answer(), today(Reason::HotPlug));
    assert_eq!(boot.answer_of(machine, &named, State::Free), Answer::Alone(CONFINED));
    // A second function behind it at the next boot.
    s.endpoint(at(1, 0, 1), (0x10de, 0x201), XHCI, false);
    s.set(at(1, 0, 0), 0x0c, 0x80 << 16);
    let boot = Boot::new(&s, at(1, 0, 0));
    assert_eq!(boot.answer_of(machine, &named, State::Free), refused(Reason::HotPlug));
}

// ---- The machine ------------------------------------------------------------

#[test]
fn what_the_machine_must_give() {
    let boot = Boot::new(&device(&[NET, XHCI]), f(0));
    let named = Config::parse(b"trusted-dma=00:10.0,00:10.1");
    let dmar = catch_all(None);
    fn units<'a>(dmar: &'a Dmar, driven: &'a [bool], remapping: bool) -> Machine<'a> {
        Machine::Units { dmar, driven, remapping }
    }
    fn ask_of(boot: &Boot, named: &Config, machine: Machine) -> Answer {
        boot.answer_of(machine, named, State::Free)
    }
    let ask = |machine: Machine| ask_of(&boot, &named, machine);
    assert_eq!(ask(units(&dmar, &[true], true)), SHARED);
    // No option makes a member trusted.
    assert_eq!(ask(Machine::None), refused(Reason::NotTrusted));
    assert_eq!(ask(Machine::Unreadable), refused(Reason::NotDriven));
    assert_eq!(ask(units(&dmar, &[false], true)), refused(Reason::NotDriven));
    assert_eq!(ask(units(&dmar, &[], true)), refused(Reason::NotDriven));
    assert_eq!(ask(units(&dmar, &[true], false)), unsafe_(Unsafe::Interrupts));
    // No unit covers them.
    let none = table(&[unit(false, 0xfed9_0000, &[])]);
    assert_eq!(ask(units(&none, &[true], true)), refused(Reason::NotTrusted));
    // One member under a unit of its own, whether it is asked for or not.
    for other in [0, 1] {
        let split = table(&[
            unit(false, 0xfed9_0000, &[scope(ENDPOINT, 0, 0, &[(0x10, other)])]),
            unit(true, 0xfed9_1000, &[]),
        ]);
        assert_eq!(ask(units(&split, &[true, true], true)), refused(Reason::Conflict));
    }
    // Two units name one member.
    let twice = table(&[
        unit(false, 0xfed9_0000, &[scope(ENDPOINT, 0, 0, &[(0x10, 0)]), scope(ENDPOINT, 0, 0, &[(0x10, 1)])]),
        unit(false, 0xfed9_1000, &[scope(ENDPOINT, 0, 0, &[(0x10, 0)]), scope(ENDPOINT, 0, 0, &[(0x10, 1)])]),
    ]);
    assert_eq!(ask(units(&twice, &[true, true], true)), refused(Reason::Conflict));
}

#[test]
fn reserved_memory_of_any_member_or_the_port() {
    for member in [0, 1] {
        let boot = Boot::new(&device(&[NET, XHCI]), f(0));
        let dmar = catch_all(Some((ENDPOINT, f(member))));
        assert_eq!(boot.under(&dmar, State::Free), refused(Reason::Reserved), "function {member}");
        // Said before that the unit is not driven.
        assert_eq!(driven(&dmar, &boot.tree), [false]);
        let machine = Machine::Units { dmar: &dmar, driven: &[true], remapping: true };
        assert_eq!(boot.answer_of(machine, &Config::NONE, State::Free), refused(Reason::Reserved));
    }
    // The port named as an endpoint covers nothing behind it, and counts.
    for reserved in [(ENDPOINT, at(1, 0, 1)), (BRIDGE, at(0, 0x1d, 0)), (ENDPOINT, at(0, 0x1d, 0))] {
        let boot = Boot::new(&card(&[NET, XHCI]), at(1, 0, 0));
        let dmar = catch_all(Some(reserved));
        assert_eq!(boot.under(&dmar, State::Free), refused(Reason::Reserved), "{reserved:?}");
    }
}

#[test]
fn the_state_of_a_group() {
    let dmar = catch_all(None);
    let usb = Boot::new(&device(&[NET, XHCI, RAM]), f(1));
    let ram = Boot::new(&device(&[NET, XHCI, RAM]), f(2));
    assert_eq!(State::default(), State::Free);
    assert_eq!(usb.under(&dmar, State::Claimed(f(1))), SHARED);
    assert_eq!(usb.under(&dmar, State::Claimed(f(0))), Answer::Refused(Refusal::HeldOff));
    assert_eq!(usb.under(&dmar, State::Marked), Answer::Refused(Refusal::Changed));
    // Marked is said before what may only be held off.
    assert_eq!(ram.under(&dmar, State::Marked), Answer::Refused(Refusal::Changed));
    assert_eq!(ram.under(&dmar, State::Free), Answer::Refused(Refusal::HeldOff));
}

// ---- Holding off ------------------------------------------------------------

/// MSI at 0x50, MSI-X at 0x60, ATS at 0x100, a pin interrupt, all on.
fn switches(s: &mut Space, at: Address) {
    s.set(at, 4, 0x0010_0007);
    s.set(at, 0x34, 0x40);
    s.set(at, 0x3c, 0x0100);
    s.set(at, 0x40, 0x0002_5010);
    s.set(at, 0x50, 0x0081_6005);
    s.set(at, 0x60, 0x8003_0011);
    s.set(at, 0x100, 0x0001_000f);
    s.set(at, 0x104, 0x8000_0020);
    s.writable.insert((at, 0x50), 1 << 16);
    s.writable.insert((at, 0x60), 1 << 31);
    s.writable.insert((at, 0x104), 1 << 31);
}

#[test]
fn the_plan_and_its_order() {
    let mut s = device(&[NET, XHCI, RAM]);
    switches(&mut s, f(2));
    let boot = Boot::new(&s, f(1));
    let plan = share::plan(&boot.group.unwrap(), f(1));
    let steps: Vec<_> = plan.steps().map(|step| (step.at, step.offset, step.keep, step.set, step.check)).collect();
    assert_eq!(
        steps,
        [
            (f(0), 4, 0xfeb8, 0x400, 0x147),
            (f(2), 4, 0xfeb8, 0x400, 0x547),
            (f(2), 0x50, !(1 << 16), 0, 1 << 16),
            (f(2), 0x60, !(1 << 31), 0, 1 << 31),
            (f(2), 0x104, !(1 << 31), 0, 1 << 31),
        ]
    );
    s.writes.clear();
    assert!(!share::held(&s, &plan));
    share::hold_off(&mut s, &plan);
    assert!(share::held(&s, &plan));
    // Exactly these writes: the status half as zeros, nothing of the one
    // kept, no BAR.
    assert_eq!(
        s.writes,
        [
            (f(0), 4, 0x400),
            (f(2), 4, 0x400),
            (f(2), 0x50, 0x0080_6005),
            (f(2), 0x60, 0x0003_0011),
            (f(2), 0x104, 0x0000_0020),
        ]
    );
}

/// The most a group can need.
#[test]
fn a_full_group_fits_the_plan() {
    let classes = [NET; 8];
    let mut s = device(&classes);
    for n in 0..8 {
        switches(&mut s, f(n));
    }
    let boot = Boot::new(&s, f(0));
    assert_eq!(boot.answer(), SHARED);
    let plan = share::plan(&boot.group.unwrap(), f(0));
    assert_eq!(plan.steps().count(), share::STEPS);
    let mut state = State::Free;
    assert_eq!(boot.claim(&mut s, &mut state), Ok(()));
    for n in 1..8 {
        assert_eq!(command(&s, f(n)), 0x400);
        assert_eq!(s.read(f(n), 0x104) >> 31, 0);
    }
}

#[test]
fn every_switch_must_read_back_off() {
    let stuck: &[(&str, u16, u32)] = &[
        ("I/O decoding", 4, 1),
        ("memory decoding", 4, 2),
        ("bus mastering", 4, 4),
        ("Interrupt Disable", 4, 0x400),
        ("MSI", 0x50, 1 << 16),
        ("MSI-X", 0x60, 1 << 31),
        ("ATS", 0x104, 1 << 31),
    ];
    for &(what, offset, bit) in stuck {
        let mut s = device(&[XHCI, NET]);
        switches(&mut s, f(1));
        *s.writable.get_mut(&(f(1), offset)).unwrap() &= !bit;
        let boot = Boot::new(&s, f(0));
        let mut state = State::Free;
        assert_eq!(boot.claim(&mut s, &mut state), Err(Refusal::Changed), "{what}");
        assert_eq!(state, State::Marked, "{what}");
        // Nothing is switched on again.
        assert_eq!(command(&s, f(1)) & 7 & !bit, 0, "{what}");
    }
    // Without a pin interrupt, Interrupt Disable may be hard-wired.
    let mut s = device(&[XHCI, NET]);
    s.writable.insert((f(1), 4), 7);
    let boot = Boot::new(&s, f(0));
    assert_eq!(boot.claim(&mut s, &mut State::Free), Ok(()));
    // A sibling that stops answering as it is switched off.
    struct Goes(Space);
    impl ConfigRead for Goes {
        fn read(&self, at: Address, offset: u16) -> u32 {
            if at == f(1) && self.0.writes.iter().any(|&(a, ..)| a == f(1)) {
                return u32::MAX;
            }
            self.0.read(at, offset)
        }
    }
    impl ConfigWrite for Goes {
        fn write(&mut self, at: Address, offset: u16, value: u32) {
            self.0.write(at, offset, value);
        }
    }
    let boot = Boot::new(&device(&[XHCI, NET]), f(0));
    let mut goes = Goes(device(&[XHCI, NET]));
    let mut state = State::Free;
    let claim = Claim { function: &boot.function, port: None, group: boot.group.as_ref().unwrap() };
    assert_eq!(share::claim(&mut goes, claim, &mut state, unused), Err(Refusal::Changed));
    assert_eq!(state, State::Marked);
    // A register of all ones is not written back.
    let mut s = device(&[XHCI, NET]);
    let plan = share::plan(&boot.group.unwrap(), f(0));
    s.set(f(1), 4, u32::MAX);
    s.writes.clear();
    share::hold_off(&mut s, &plan);
    assert!(s.writes.is_empty() && !share::held(&s, &plan));
    // Nor does all ones read as off.
    assert!(!share::held(&Space::default(), &plan));
}

// ---- Claim and attach -------------------------------------------------------

/// What can happen to a group between boot, claim and attach.
type Change = fn(&mut Space);

fn changes() -> Vec<(&'static str, Change)> {
    vec![
        ("a function appears", |s| s.endpoint(f(5), (0x8086, 9), NET, false)),
        ("a function appears that is not ready", |s| s.set(f(5), 0, 0xffff_0001)),
        ("a sibling vanishes", |s| {
            s.registers.get_mut().retain(|&(a, _), _| a != f(2));
        }),
        ("the function itself vanishes", |s| {
            s.registers.get_mut().retain(|&(a, _), _| a != f(1));
        }),
        ("a sibling is another device", |s| s.set(f(2), 0, 0x0999_8086)),
        ("a sibling is another class", |s| s.set(f(2), 8, SATA << 8)),
        ("the function is another class", |s| s.set(f(1), 8, SATA << 8)),
        ("a header type", |s| s.set(f(2), 0x0c, 1 << 16)),
        ("function 0 stops saying it has others", |s| s.set(f(0), 0x0c, 0)),
        ("virtual functions come on", |s| s.set(f(2), 0x108, 1)),
        ("a capability moves", |s| s.set(f(0), 0x40, 0x0002_7010)),
    ]
}

/// A USB controller at function 1 beside two network functions with
/// capabilities.
fn three() -> Space {
    let mut s = device(&[NET, XHCI, NET]);
    switches(&mut s, f(0));
    s.set(f(2), 4, 0x0010_0000);
    s.set(f(2), 0x34, 0x40);
    s.set(f(2), 0x40, 0x0002_0010);
    s.set(f(2), 0x100, 0x0001_0010);
    s
}

#[test]
fn a_group_that_changes_is_marked_and_stays_so() {
    let boot = Boot::new(&three(), f(1));
    for (what, change) in changes() {
        // Between boot and claim: nothing is written.
        let mut s = three();
        change(&mut s);
        s.writes.clear();
        let mut state = State::Free;
        assert_eq!(boot.claim(&mut s, &mut state), Err(Refusal::Changed), "{what}");
        assert_eq!(state, State::Marked, "{what}");
        assert!(s.writes.is_empty(), "{what}");
        // Put back as it was, it stays refused.
        let mut s = three();
        assert_eq!(boot.claim(&mut s, &mut state), Err(Refusal::Changed), "{what}");
        assert_eq!(boot.run(&mut s, &mut boot.facts(), &mut state, true, unused), Err(Refusal::Changed));
        assert_eq!(boot.under(&catch_all(None), state), Answer::Refused(Refusal::Changed), "{what}");

        // Between claim and attach.
        let mut s = three();
        let mut state = State::Free;
        assert_eq!(boot.claim(&mut s, &mut state), Ok(()), "{what}");
        change(&mut s);
        assert_eq!(boot.run(&mut s, &mut boot.facts(), &mut state, true, unused), Err(Refusal::Changed), "{what}");
        assert_eq!(state, State::Marked, "{what}");
    }
}

#[test]
fn a_change_while_the_others_are_switched_off() {
    // The write that switches function 0 off brings a function 5 with it.
    struct Brings(Space);
    impl ConfigRead for Brings {
        fn read(&self, at: Address, offset: u16) -> u32 {
            if at == f(5) && offset == 0 && !self.0.writes.is_empty() {
                return 0x0009_8086;
            }
            self.0.read(at, offset)
        }
    }
    impl ConfigWrite for Brings {
        fn write(&mut self, at: Address, offset: u16, value: u32) {
            self.0.write(at, offset, value);
        }
    }
    let boot = Boot::new(&three(), f(1));
    let mut space = Brings(three());
    space.0.writes.clear();
    let mut state = State::Free;
    let claim = Claim { function: &boot.function, port: None, group: boot.group.as_ref().unwrap() };
    assert_eq!(share::claim(&mut space, claim, &mut state, unused), Err(Refusal::Changed));
    assert_eq!(state, State::Marked);
}

#[test]
fn a_sibling_found_on_again_is_cut_off() {
    let boot = Boot::new(&three(), f(1));
    for (offset, bit) in [(4, 1), (4, 2), (4, 4), (0x50, 1 << 16), (0x60, 1 << 31), (0x104, 1 << 31)] {
        let mut s = three();
        let mut state = State::Free;
        assert_eq!(boot.claim(&mut s, &mut state), Ok(()));
        let now = s.read(f(0), offset);
        s.set(f(0), offset, now | bit);
        s.writes.clear();
        assert_eq!(boot.run(&mut s, &mut boot.facts(), &mut state, true, unused), Err(Refusal::Changed), "{offset:#x}");
        assert_eq!(state, State::Marked);
        assert!(s.writes.is_empty());
    }
    // Seen by a claim of another member too, which is then not HELD_OFF.
    let other = Boot::new(&three(), f(2));
    for (on, expected) in [(false, Refusal::HeldOff), (true, Refusal::Changed)] {
        let mut s = three();
        let mut state = State::Free;
        assert_eq!(boot.claim(&mut s, &mut state), Ok(()));
        if on {
            s.set(f(0), 4, 2);
        }
        assert_eq!(other.claim(&mut s, &mut state), Err(expected));
        assert_eq!(state == State::Marked, on);
    }
    // The kernel begins to use a member.
    let mut s = three();
    let mut state = State::Free;
    assert_eq!(boot.claim(&mut s, &mut state), Ok(()));
    let used = |at| at == f(0);
    assert_eq!(boot.run(&mut s, &mut boot.facts(), &mut state, true, used), Err(Refusal::Changed));
}

#[test]
fn claims_that_write_nothing() {
    // One the table would not have allowed: a member that may not share, a
    // function that may only be held off, one that is no member.
    let mut s = device(&[NET, SATA]);
    let boot = Boot::new(&s, f(0));
    s.writes.clear();
    let mut state = State::Free;
    assert_eq!(boot.claim(&mut s, &mut state), Err(Refusal::Unsafe(Unsafe::NotListed(f(1)))));
    assert!(s.writes.is_empty() && state == State::Free);
    let mut s = device(&[NET, RAM]);
    let boot = Boot::new(&s, f(1));
    s.writes.clear();
    assert_eq!(boot.claim(&mut s, &mut state), Err(Refusal::HeldOff));
    assert!(s.writes.is_empty() && state == State::Free);
    let mut stranger = Boot::new(&s, f(0));
    stranger.function.address = at(0, 0x11, 0);
    assert_eq!(stranger.claim(&mut s, &mut state), Err(Refusal::HeldOff));
    assert!(s.writes.is_empty() && state == State::Free);
    // An attach before any claim.
    let boot = Boot::new(&s, f(0));
    assert_eq!(boot.run(&mut s, &mut boot.facts(), &mut state, true, unused), Err(Refusal::HeldOff));
    assert!(s.writes.is_empty() && state == State::Free);
    // A second claim of the owner only reads.
    assert_eq!(boot.claim(&mut s, &mut state), Ok(()));
    s.writes.clear();
    assert_eq!(boot.claim(&mut s, &mut state), Ok(()));
    assert!(s.writes.is_empty());
}

#[test]
fn the_context_tables_of_shared_cards() {
    let dmar = catch_all(None);
    let space = card(&[NET, XHCI]);
    let boot = Boot::new(&space, at(1, 0, 0));
    let mut buses = Vec::new();
    share::context_buses(&dmar, &Config::NONE, &boot.tree, |_| boot.group.as_ref(), 0, |bus| buses.push(bus));
    assert_eq!(buses, [1]);
    buses.clear();
    let off = Config::parse(b"shared-groups=off");
    share::context_buses(&dmar, &off, &boot.tree, |_| boot.group.as_ref(), 0, |bus| buses.push(bus));
    assert!(buses.is_empty());
    // A function alone behind its port, as before.
    let boot = Boot::new(&card(&[SATA]), at(1, 0, 0));
    share::context_buses(&dmar, &off, &boot.tree, |_| None, 0, |bus| buses.push(bus));
    assert_eq!(buses, [1]);
}

// ---- The option -------------------------------------------------------------

#[test]
fn the_option_only_ever_narrows() {
    let parse = |text: &str| {
        let c = Config::parse(text.as_bytes());
        (c.shared_groups(), c.ignored)
    };
    assert!(Config::NONE.shared_groups());
    assert_eq!(parse(""), (true, 0));
    assert_eq!(parse("shared-groups=off"), (false, 0));
    assert_eq!(parse("shared-groups=on"), (true, 0));
    // Off stays off.
    assert_eq!(parse("shared-groups=off\nshared-groups=on"), (false, 0));
    assert_eq!(parse("shared-groups=on shared-groups=off"), (false, 0));
    assert_eq!(parse("# shared-groups=off"), (true, 0));
    // Whatever could have been meant to say it.
    for wrong in [
        "shared-groups=of", "shared-groups", "shared-groups=", "shared-groups=OFF", "shared-group=off",
        "shared-groups=off,", "shared-groups=onn", "Shared-Groups=off", "SHARED-GROUPS=OFF", "shared_groups=off",
        "sharedgroups=off", "share-groups=off", "\"shared-groups=off\"", "-shared-groups=off", "no-shared-groups",
        "trusted-dma=00:03.0,shared-groups=off", "trusted-dma=00:03.0;shared-groups=off", "\x0bshared-groups=off",
        "shared-group=on", "iommu-groups=off", "share=off",
    ] {
        assert_eq!(parse(wrong), (false, 1), "{wrong}");
    }
    assert!(!Config::parse(b"shared-groups = off").shared_groups());
    // Also behind the root task's own word.
    assert_eq!(parse("usb-keyboard=5,shared-groups=off"), (false, 0));
    assert_eq!(parse("usb-keyboard=5"), (true, 0));
    // A byte order mark is skipped; any other byte that is not ASCII, and a
    // NUL inside the text, turn sharing off whatever the words are.
    assert_eq!(parse("\u{feff}shared-groups=off"), (false, 0));
    assert_eq!(parse("\u{feff}shared-groups=on"), (true, 0));
    assert_eq!(parse("# caf\u{e9}"), (false, 0));
    for bytes in [true, false] {
        let mut utf16: Vec<u8> = if bytes { vec![0xff, 0xfe] } else { vec![] };
        utf16.extend(b"shared-groups=off\r\n".iter().flat_map(|&b| [b, 0]));
        assert!(!Config::parse(&utf16).shared_groups());
    }
    // NULs that close a C string say nothing.
    assert_eq!(parse("trusted-dma=00:01.0\0\0"), (true, 0));
    let c = Config::parse(b"trusted-dma=00:01.0 shared-groups=off hot-plug-ports=00:1d.0");
    assert!(!c.shared_groups() && c.trusts(at(0, 1, 0)) && c.allows_hot_plug(at(0, 0x1d, 0)));
    assert_eq!(c.ignored, 0);
}

// ---- Any machine ------------------------------------------------------------

/// A made-up machine: a device at 00:10, a root port 00:1d.0 and what is
/// behind it.
fn machine_of(functions: &[(bool, u8, usize, bool)], port: (bool, bool, u32, bool)) -> Space {
    const CLASSES: [u32; 10] = [NET, XHCI, RAM, SATA, 0x06_0100, 0x06_0400, 0x0c_0500, 0x03_0000, 0x0c_0340, 0];
    let mut s = Space::default();
    s.endpoint(at(0, 0, 0), (0x8086, 1), 0x06_0000, false);
    let (acs, hot_plug, kind, ari) = port;
    s.bridge(at(0, 0x1d, 0), (0x8086, 2), (1, 1), kind, if acs { ACS_ALL } else { 0 }, false);
    if hot_plug && kind != 0 {
        s.slot(at(0, 0x1d, 0), true);
    }
    if ari && kind != 0 {
        s.set(at(0, 0x1d, 0), 0x40 + 0x28, 1 << 5);
    }
    for &(behind, function, class, multi) in functions {
        let at = if behind { at(1, 0, function) } else { f(function) };
        s.endpoint(at, (0x8086, 0x300 + u16::from(function)), CLASSES[class % CLASSES.len()], multi);
    }
    s
}

proptest! {
    /// With `shared-groups=off` the answer is today's, whatever else the
    /// options, the machine, the tree, the group or its state say. With it on,
    /// it differs only where today refuses a function for its neighbours.
    #[test]
    fn todays_rule_is_kept(
        functions in prop::collection::vec((any::<bool>(), 0u8..8, 0usize..10, any::<bool>()), 0..10),
        port in (any::<bool>(), any::<bool>(), prop::sample::select(vec![0, ROOT_PORT, DOWNSTREAM]), any::<bool>()),
        text in prop::collection::vec(any::<u8>(), 0..64),
        words in prop::collection::vec(prop::sample::select(vec![
            "trusted-dma=00:10.0", "trusted-dma=01:00.0", "hot-plug-ports=00:1d.0", "shared-groups=on", "#",
        ]), 0..4),
        which in 0u8..6,
        remapping in any::<bool>(),
        complete in any::<bool>(),
        state in 0u8..3,
    ) {
        let space = machine_of(&functions, port);
        let mut tree = walk(&space, 1);
        tree.complete = complete;
        let mut options = text.clone();
        options.push(b' ');
        options.extend(words.join(" ").bytes());
        let on = Config::parse(&options);
        options.extend(b"\nshared-groups=off");
        let off = Config::parse(&options);
        let dmar = match which {
            0 => catch_all(None),
            1 => catch_all(Some((ENDPOINT, f(1)))),
            2 => catch_all(Some((BRIDGE, at(0, 0x1d, 0)))),
            _ => table(&[unit(false, 0xfed9_0000, &[scope(ENDPOINT, 0, 0, &[(0x10, 0)])]), unit(true, 0xfed9_1000, &[])]),
        };
        let driven = driven(&dmar, &tree);
        let machine = match which {
            4 => Machine::None,
            5 => Machine::Unreadable,
            _ => Machine::Units { dmar: &dmar, driven: &driven, remapping },
        };
        for function in tree.functions.clone() {
            let port = function.parent.map(|p| find(&tree, p));
            let group = share::read(&space, &function, port.as_ref(), unused);
            let state = match state { 0 => State::Free, 1 => State::Marked, _ => State::Claimed(function.address) };
            let was = rule::verdict(&function, machine, &off, &tree);
            prop_assert_eq!(share::verdict(&function, machine, &off, &tree, group.as_ref(), state), Answer::Alone(was));
            let was = rule::verdict(&function, machine, &on, &tree);
            let now = share::verdict(&function, machine, &on, &tree, group.as_ref(), state);
            if matches!(was, Verdict::Confined { .. } | Verdict::Trusted) {
                prop_assert_eq!(now, Answer::Alone(was));
            }
            if matches!(now, Answer::Shared { .. }) {
                prop_assert!(matches!(was, Verdict::Refused(Reason::MultiFunction | Reason::SharedGroup)), "{:?}", was);
            }
            if !matches!(now, Answer::Shared { .. } | Answer::Alone(_)) {
                prop_assert!(matches!(was, Verdict::Refused(_)));
            }
        }
    }
}

/// Two network functions on a card whose port does not forward ARI, each with
/// an ARI capability naming `next` as the function after it.
fn announced(next: [u32; 2]) -> Space {
    let mut s = card(&[NET, NET]);
    for (n, next) in next.into_iter().enumerate() {
        let at = at(1, 0, n as u8);
        s.set(at, 4, 0x0010_0000);
        s.set(at, 0x34, 0x40);
        s.set(at, 0x40, 0x0002_0010);
        s.set(at, 0x100, 0x0001_000e);
        s.set(at, 0x104, next << 8);
    }
    s
}

#[test]
fn a_member_that_names_a_function_above_seven_is_ari() {
    assert_eq!(Boot::new(&announced([1, 0]), at(1, 0, 0)).answer(), SHARED);
    assert_eq!(Boot::new(&announced([1, 7]), at(1, 0, 0)).answer(), SHARED);
    for next in [[1, 8], [8, 0], [1, 255]] {
        assert_eq!(Boot::new(&announced(next), at(1, 0, 0)).answer(), unsafe_(Unsafe::Ari), "{next:?}");
    }
    // A capability that reads as ones cannot be read.
    let mut s = announced([1, 0]);
    s.set(at(1, 0, 1), 0x104, u32::MAX);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), unsafe_(Unsafe::Unreadable(at(1, 0, 1))));
}

#[test]
fn a_silent_owner_does_not_mark_the_group_at_anothers_claim() {
    let mut s = device(&[NET, XHCI]);
    let (owner, other) = (Boot::new(&s, f(0)), Boot::new(&s, f(1)));
    let mut state = State::Free;
    assert_eq!(owner.claim(&mut s, &mut state), Ok(()));
    let id = s.read(f(0), 0);
    s.set(f(0), 0, u32::MAX);
    assert_eq!(other.claim(&mut s, &mut state), Err(Refusal::HeldOff));
    assert_eq!(state, State::Claimed(f(0)));
    s.set(f(0), 0, id);
    assert_eq!(owner.claim(&mut s, &mut state), Ok(()));
    // A function held off that is on again marks, silent owner or not.
    s.set(f(0), 0, u32::MAX);
    s.set(f(1), 4, 0x0010_0407);
    assert_eq!(other.claim(&mut s, &mut state), Err(Refusal::Changed));
    assert_eq!(state, State::Marked);
}

#[test]
fn a_usb_controller_is_switched_off_only_if_the_firmware_has_let_it_go() {
    // HCCPARAMS1 points at 0x500; a protocol capability, then legacy support.
    let registers = |legacy: u32, control: u32| {
        move |at: usize| match at {
            0 => 0x0100_0080,
            0x10 => 0x0140_0000,
            0x500 => 0x0000_0402,
            0x510 => legacy,
            0x514 => control,
            _ => 0,
        }
    };
    let os = 1 << 24 | 1;
    // Ours, as after our own driver, and nobody's.
    assert!(share::usb_let_go(0x30, registers(os, 0)));
    assert!(share::usb_let_go(0x30, registers(1, 0xe000_0000 | 0x1fee)));
    assert!(!share::usb_let_go(0x30, registers(os | 1 << 16, 0)), "the firmware owns it");
    for enable in [0, 4, 13, 14, 15] {
        let read = share::usb_check(0x30, registers(os, 1 << enable));
        assert_eq!((read.let_go, read.legacy), (false, Some((os, 1 << enable))), "interrupt {enable}");
    }
    // A list with no legacy support in it, as QEMU's controller has.
    let without = |first: u32| {
        move |at: usize| match at {
            0 => 0x0100_0040,
            0x10 => 0x0140_0000,
            0x500 => first,
            _ => 0,
        }
    };
    let read = share::usb_check(0x30, without(2));
    assert_eq!((read.let_go, read.legacy, read.unread), (true, None, None));
    // Not xHCI; registers that read all zeros or all ones; no list; a list
    // that ends in nothing, does not end or leaves the registers.
    for interface in [0, 0x10, 0x20, 0x40, 0x80, 0xfe] {
        assert!(!share::usb_let_go(interface, without(2)));
    }
    assert!(!share::usb_let_go(0x30, |_| 0), "all zeros");
    assert!(!share::usb_let_go(0x30, |_| u32::MAX), "all ones");
    assert!(!share::usb_let_go(0x30, |at| if at == 0 { 0x0100_0040 } else { 0 }), "no list");
    assert!(!share::usb_let_go(0x30, |at| if at == 0x10 { 0x0140_0000 } else if at == 0x500 { 2 } else { 0 }), "no version");
    assert!(!share::usb_let_go(0x30, without(0)), "a capability of all zeros");
    assert!(!share::usb_let_go(0x30, without(u32::MAX)));
    assert!(!share::usb_let_go(0x30, |at| if at == 0 { 0x0100_0040 } else if at == 0x10 { 0x0140_0000 } else { 0x102 }), "no end");
    assert!(!share::usb_let_go(0x30, |at| if at == 0 { 0x0100_0040 } else if at == 0x10 { 0xffff_0000 } else { 0 }), "outside");
}

#[test]
fn the_switches_are_read_of_the_claimed_controller_and_of_those_to_be_held_off() {
    let ask = |functions: &[u32], claim: u8, state: fn(Address) -> State| {
        let s = card(functions);
        let boot = Boot::new(&s, at(1, 0, claim));
        let found = walk(&s, 0x49);
        let function = *found.functions.iter().find(|f| f.address == at(1, 0, claim)).unwrap();
        share::usb_to_ask(&function, boot.group.as_ref(), state(function.address))
            .map(|(a, interface)| (a.function(), interface))
            .collect::<Vec<_>>()
    };
    let free: fn(Address) -> State = |_| State::Free;
    let mine: fn(Address) -> State = State::Claimed;
    // Alone in its device: itself.
    assert_eq!(ask(&[XHCI], 0, free), [(0, 0x30)]);
    assert_eq!(ask(&[NET], 0, free), []);
    // In a group: itself and the others that are controllers.
    assert_eq!(ask(&[NET, XHCI, XHCI], 0, free), [(1, 0x30), (2, 0x30)]);
    assert_eq!(ask(&[NET, XHCI, XHCI], 1, free), [(1, 0x30), (2, 0x30)]);
    // Claimed by itself already, as at a second try: the others are off and
    // decode nothing.
    assert_eq!(ask(&[NET, XHCI], 0, mine), []);
    assert_eq!(ask(&[XHCI, XHCI], 0, mine), [(0, 0x30)]);
}

#[test]
fn of_usb_only_an_xhci_may_be_held_off() {
    assert!(share::may_hold_off(0x0c_0330));
    for class in [0x0c_0300, 0x0c_0310, 0x0c_0320, 0x0c_0340, 0x0c_0380, 0x0c_03fe] {
        assert!(!share::may_hold_off(class), "{class:#x}");
    }
    // The laptop's USB-C controller beside its Thunderbolt one is not shared.
    let s = laptop();
    let boot = Boot::new(&s, at(0, 0xd, 0));
    assert!(matches!(boot.under(&laptop_dmar(), State::Free), Answer::Refused(Refusal::Unsafe(Unsafe::NotListed(_)))));
}

#[test]
fn shared_cards_do_not_take_the_table_of_a_function_handed_out_alone() {
    let mut s = Space::default();
    // Seven two-function cards on buses 1 to 7, then a lone drive on bus 8.
    for n in 0..8u8 {
        s.root_port(at(0, 0x10 + n, 0), n + 1, ACS_ALL, false);
        if n < 7 {
            s.endpoint(at(n + 1, 0, 0), (0x10de, 1), NET, true);
            s.endpoint(at(n + 1, 0, 1), (0x10de, 2), NET, false);
        } else {
            s.endpoint(at(8, 0, 0), (0x144d, 1), 0x01_0802, false);
        }
    }
    let dmar = catch_all(None);
    let tree = walk(&s, 0x49);
    let old = buses(&tree, &dmar, 0);
    assert_eq!(old, [8]);
    let groups: Vec<_> = tree
        .functions
        .iter()
        .map(|f| {
            let port = f.parent.map(|p| find(&tree, p));
            (f.address, share::read(&s, f, port.as_ref(), unused))
        })
        .collect();
    let mut new = Vec::new();
    let group = |f: &Function| groups.iter().find(|g| g.0 == f.address).and_then(|g| g.1.as_ref());
    share::context_buses(&dmar, &Config::NONE, &tree, group, 0, |bus| new.push(bus));
    assert_eq!(new, [8, 1, 2, 3, 4, 5, 6, 7]);
    assert!(new.starts_with(&old));
}

#[test]
fn a_card_on_a_bus_two_bridges_claim_is_not_shared() {
    let mut s = card(&[NET, XHCI]);
    s.root_port(at(0, 0x1e, 0), 2, ACS_ALL, false);
    s.set(at(0, 0x1e, 0), 0x18, 0x0001_0100);
    assert_eq!(Boot::new(&s, at(1, 0, 0)).answer(), today(Reason::BehindBridge));
}


/// What the lines in the log say: what is set, or which cause left it unread.
#[test]
fn a_controllers_lines_say_what_is_set_or_why_nothing_was_read() {
    // CAPLENGTH 0x80, legacy support first in the list.
    let registers = |legacy: u32, control: u32, status: u32| {
        move |at: usize| match at {
            0 => 0x0110_0080,
            0x10 => 0x0140_0000,
            0x80 => 0x0000_0005,
            0x84 => status,
            0x500 => legacy,
            0x504 => control,
            _ => 0,
        }
    };
    let line = |read: &dyn Fn(usize) -> u32| share::usb_check(0x30, read).to_string();
    assert_eq!(
        line(&registers(0x0001_0001, 0x6000, 0)),
        "USBLEGSUP 0x00010001 USBLEGCTLSTS 0x00006000, firmware owns it; armed: OS ownership (13), \
         PCI command (14)"
    );
    assert_eq!(
        line(&registers(0x0100_0001, 0x8011, 1)),
        "USBLEGSUP 0x01000001 USBLEGCTLSTS 0x00008011, firmware does not own it; armed: USB event (0), \
         host system error (4), BAR (15)"
    );
    assert_eq!(
        line(&registers(0x0100_0001, 0, 1)),
        "USBLEGSUP 0x01000001 USBLEGCTLSTS 0x00000000, firmware does not own it; armed: none"
    );
    // The longest there is fits the NVMe report's lines (240 bytes) behind
    // the kernel's `[kernel] pci usb-switches REFUSED 0000:00:00.0: `.
    assert!(line(&registers(0x0101_0001, 0xe011, 0)).len() <= 240 - 48);
    assert_eq!(line(&registers(2, 0, 1)), "no legacy support capability");
    assert_eq!(line(&registers(0, 0, 1)), "its capability list is broken");
    // USBCMD and USBSTS, at CAPLENGTH, whatever the list says.
    for (status, said) in [(0, "0x00000000 (running)"), (1, "0x00000001 (halted)")] {
        for legacy in [0, 2, 0x0001_0001] {
            let read = share::usb_check(0x30, registers(legacy, 0, status));
            let operational = read.operational.expect("CAPLENGTH 0x80");
            assert_eq!(operational.to_string(), format!("USBCMD 0x00000005 USBSTS {said}"));
        }
    }
    assert_eq!(line(&|_| 0), "its registers read all zeros");
    assert_eq!(line(&|_| u32::MAX), "its registers read all ones");
    assert_eq!(line(&|at| if at == 0 { 0x0110_0000 } else { 0 }), "its capability list is empty");
    assert_eq!(share::usb_check(0x20, |_| 0).to_string(), "not an xHCI");
    for (why, words) in [
        (share::Unread::NotDecoding, "not decoding memory"),
        (share::Unread::NoBar, "no usable BAR"),
        (share::Unread::TooHigh, "its BAR is past the processor's addresses"),
        (share::Unread::OnMemory, "its BAR lies on memory or on another's registers"),
    ] {
        let read = share::Usb::unread(why);
        assert!(!read.let_go);
        assert_eq!(read.to_string(), words);
    }
}

/// What a claim's order does where the `n`-th reading of the switches says the
/// firmware has the controller: what was said, whether it was written, and
/// that nothing was said while the hold was taken.
fn after_readings(refusing: usize) -> (Vec<String>, bool) {
    use std::cell::RefCell;
    struct Hold<'a>(&'a Cell<bool>);
    impl Drop for Hold<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }
    let held = Cell::new(false);
    let readings = Cell::new(0);
    let said = RefCell::new(Vec::new());
    let wrote = Cell::new(false);
    let asked = [Some((pci::Address::new(0, 0, 20, 0).unwrap(), 0x30)), Some((pci::Address::new(0, 0, 13, 0).unwrap(), 0x30)), None];
    let done = share::after_reading(
        &asked,
        || {
            assert!(!held.replace(true), "taken twice");
            Hold(&held)
        },
        |_, _, _| {
            readings.set(readings.get() + 1);
            readings.get() != refusing
        },
        |&let_go| let_go,
        |step| {
            assert!(!held.get(), "said with the hold taken");
            said.borrow_mut().push(match step {
                Stage::Reading(_) => "reading".to_string(),
                Stage::Read(_, let_go) => format!("read {let_go}"),
                Stage::Writing => "writing".to_string(),
                Stage::Changed(..) => "changed".to_string(),
            });
        },
        |_| {
            assert!(held.get());
            said.borrow_mut().push("written".to_string());
            wrote.set(true);
        },
    );
    assert_eq!(done.is_some(), wrote.get());
    (said.into_inner(), wrote.get())
}

#[test]
fn a_claim_reads_again_after_its_last_word_and_writes_only_then() {
    let first = ["reading", "read true", "reading", "read true", "writing"];
    let (said, wrote) = after_readings(0);
    assert!(wrote);
    assert_eq!(said, [&first[..], &["written"]].concat());
    // The second readings, of either controller.
    for refusing in [3, 4] {
        let (said, wrote) = after_readings(refusing);
        assert!(!wrote);
        assert_eq!(said, [&first[..], &["changed"]].concat());
    }
    // A first reading: nothing after it is read, and nothing written.
    let (said, wrote) = after_readings(1);
    assert!(!wrote);
    assert_eq!(said, ["reading", "read false"]);
}

#[test]
fn a_claim_with_no_controller_to_read_still_says_that_it_writes() {
    let mut said = Vec::new();
    let done = share::after_reading(
        &[None, None],
        || (),
        |_, _, _| -> () { unreachable!("nothing to read") },
        |_| unreachable!("nothing to read"),
        |stage| said.push(matches!(stage, Stage::Writing)),
        |_| 7,
    );
    assert_eq!((done, said), (Some(7), vec![true]));
}

#[test]
fn nvme_off_is_a_word_of_the_root_tasks() {
    let config = Config::parse(b"nvme=off usb=off");
    assert_eq!((config.ignored, config.usb_words), (0, 2));
    assert!(config.shared_groups());
}

#[test]
fn the_root_tasks_text_keeps_the_images_nvme_off_and_says_what_became_of_the_file() {
    use iommu::config::{File, asks_nvme_off, root_text};
    for asks in [&b"nvme=off"[..], b"\xef\xbb\xbfnvme=off", b"usb=off NVMe=Off", b"nvme", b"nvme=of # x", b"no-nvme=off", b"x,nvme=on"] {
        assert!(asks_nvme_off(asks), "{asks:?}");
    }
    for not in [&b""[..], b"nvme=on", b"# nvme=off", b"usb=off"] {
        assert!(!asks_nvme_off(not), "{not:?}");
    }
    let mut out = [0; 128];
    let n = root_text(b"usb-keyboard=2 # ", b"nvme=off", File::default(), &mut out);
    assert_eq!(&out[..n], b"usb-keyboard=2 # \nnvme=off");
    let file = File { not_opened: true, cut: false, unread: false };
    let n = root_text(b"", b"", file, &mut out);
    assert_eq!(&out[..n], b"\nnacre-options=secure-boot");
    let file = File { not_opened: false, cut: true, unread: true };
    let n = root_text(b"a", b"", file, &mut out);
    assert_eq!(&out[..n], b"a\nnacre-options=unread");
    // A full buffer loses the text's end, never an addition.
    let mut small = [0; 12];
    let n = root_text(b"0123456789", b"nvme=off", File::default(), &mut small);
    assert_eq!(&small[..n], b"012\nnvme=off");
}

#[test]
fn a_byte_order_mark_hides_no_word() {
    let config = Config::parse(b"\xef\xbb\xbfnvme=off usb=off");
    assert_eq!((config.ignored, config.usb_words), (0, 2));
}
