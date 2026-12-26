//! Behind root ports that are functions of one device
//! (docs/design-shared-ports.md section 4, `iommu::ports`), on configuration
//! spaces made up here: a case that passes for each row of the table, and one
//! that fails without the row.

mod space;

use iommu::config::Config;
use iommu::dmar::Dmar;
use iommu::ports::{self, Answer, Decision, Device, Refusal, State};
use iommu::rule::{self, ACS_ISOLATE, Machine, Reason, Verdict};
use iommu::share;
use pci::{Address, ConfigRead, ConfigWrite, Function};
use proptest::prelude::*;
use space::*;

const NVME: u32 = 0x01_0802;
const NET: u32 = 0x02_0000;
const EC: u16 = 1 << 5;

/// Root port `n` of the port device 00:1c, and what is on its bus `n + 1`.
fn p(n: u8) -> Address {
    at(0, 0x1c, n)
}
fn e(n: u8) -> Address {
    at(n + 1, 0, 0)
}

/// The port device: a port for each entry, with those ACS bits, and behind
/// port `n` an endpoint of that class, if it is not 0.
fn ports_of(entries: &[(u16, u32)]) -> Space {
    let mut s = Space::default();
    s.endpoint(at(0, 0, 0), (0x8086, 1), 0x06_0000, false);
    for (n, &(acs, class)) in entries.iter().enumerate() {
        let n = n as u8;
        s.root_port(p(n), n + 1, acs, n == 0);
        if class != 0 {
            s.endpoint(e(n), (0x1234, 0x100 + u16::from(n)), class, false);
        }
    }
    s
}

/// A disk and a network card.
fn pair(disk: u16, card: u16) -> Space {
    ports_of(&[(disk, NVME), (card, NET)])
}

/// What the kernel keeps from the boot.
struct Boot {
    tree: Found,
    device: Device,
    dmar: Dmar,
    driven: Vec<bool>,
    options: Config,
}

impl Boot {
    fn new(s: &Space) -> Boot {
        Boot::with(s, catch_all(None), walk(s, 0x49))
    }

    fn with(s: &Space, dmar: Dmar, tree: Found) -> Boot {
        let port = tree.functions.iter().find(|f| f.address.device() == 0x1c).expect("a port").address;
        let device = Device::read(s, &tree, port).expect("the port answers");
        let driven = driven(&dmar, &tree);
        Boot { tree, device, dmar, driven, options: Config::NONE }
    }

    fn function(&self, at: Address) -> Function {
        *self.tree.functions.iter().find(|f| f.address == at).expect("found")
    }

    fn machine(&self) -> Machine<'_> {
        Machine::Units { dmar: &self.dmar, driven: &self.driven, remapping: true }
    }

    fn answer(&self, at: Address) -> Answer {
        ports::verdict(&self.function(at), self.machine(), &self.options, &self.tree, Some(&self.device))
    }

    fn claim(&mut self, s: &mut Space, at: Address) -> Result<(), Refusal> {
        let f = self.function(at);
        let machine = Machine::Units { dmar: &self.dmar, driven: &self.driven, remapping: true };
        ports::claim(s, &f, machine, &self.options, &self.tree, &mut self.device)
    }

    fn attach(&mut self, s: &Space, at: Address) -> Result<(), Refusal> {
        let f = self.function(at);
        ports::attach(s, &f, &self.tree, &mut self.device)
    }
}

const OUT: Answer = Answer::Out { unit: 0, weaker: false };

fn refused(reason: Reason) -> Answer {
    Answer::Refused(Refusal::Rule(reason))
}

const SHARED_PORT: Answer = Answer::Refused(Refusal::Rule(Reason::SharedPort));
const PORT_REFUSED: Result<(), Refusal> = Err(Refusal::Rule(Reason::PortRefused));
const CHANGED: Result<(), Refusal> = Err(Refusal::Changed);

fn control(s: &Space, at: Address) -> u16 {
    (s.read(at, 0x104) >> 16) as u16
}

fn mastering(s: &Space, at: Address) -> bool {
    s.read(at, 4) & 4 != 0
}

// ---- The rows of 4.1 --------------------------------------------------------

#[test]
fn row_1_with_sharing_off_it_is_todays_answer() {
    let mut s = pair(ACS_ALL, ACS_ALL);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.answer(e(0)), OUT);
    boot.options = Config::parse(b"shared-groups=off");
    assert_eq!(boot.answer(e(0)), Answer::Alone(Verdict::Refused(Reason::SharedPort)));
    assert_eq!(boot.claim(&mut s, e(0)), Err(Refusal::Rule(Reason::SharedPort)));
    assert!(s.writes.is_empty());
}

#[test]
fn row_2_all_that_is_asked_of_a_lone_port_is_asked() {
    // A second function beside the endpoint.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.endpoint(at(1, 0, 3), (0x1234, 2), 0x00_ff00, false);
    assert_eq!(Boot::new(&s).answer(e(0)), refused(Reason::SharedGroup));
    // The function's own port has a hot-plug slot, a sibling's may.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.slot(p(0), true);
    let boot = Boot::new(&s);
    assert_eq!(boot.answer(e(0)), refused(Reason::HotPlug));
    assert_eq!(boot.answer(e(1)), OUT);
    // More than one bus below its port.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.set(p(1), 0x18, 0x0003_0200);
    assert_eq!(Boot::new(&s).answer(e(1)), refused(Reason::BehindBridge));
}

#[test]
fn row_3_the_functions_that_answer_are_those_the_walk_kept() {
    // Function 0 does not say there are others, so the walk asks none: they
    // answer all the same.
    let mut s = ports_of(&[(ACS_ALL, NVME)]);
    s.set(p(0), 0x0c, 1 << 16);
    s.root_port(p(3), 4, ACS_ALL, false);
    let boot = Boot::new(&s);
    assert_eq!(boot.tree.functions.len(), 3);
    assert_eq!(boot.answer(e(0)), SHARED_PORT);
    // More functions on the machine than the kernel keeps.
    let s = pair(ACS_ALL, ACS_ALL);
    let mut boot = Boot::new(&s);
    boot.tree.complete = false;
    assert_eq!(boot.answer(e(0)), SHARED_PORT);
    // A function that the walk kept and that no longer answered when the
    // device was read.
    let mut s = pair(ACS_ALL, ACS_ALL);
    let tree = walk(&s, 0x49);
    s.registers.get_mut().retain(|&(a, _), _| a != p(1));
    assert_eq!(Boot::with(&s, catch_all(None), tree).answer(e(0)), SHARED_PORT);
}

#[test]
fn row_4_every_other_function_is_a_root_port() {
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.endpoint(p(2), (0x8086, 9), 0x08_8000, false);
    assert_eq!(Boot::new(&s).answer(e(0)), SHARED_PORT);
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.bridge(p(2), (0x8086, 9), (3, 3), DOWNSTREAM, ACS_ALL, false);
    assert_eq!(Boot::new(&s).answer(e(0)), SHARED_PORT);
    // AMD's dummy host bridge is stage P4.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.endpoint(p(2), (0x1022, 0x14da), 0x06_0000, false);
    assert_eq!(Boot::new(&s).answer(e(0)), SHARED_PORT);
}

#[test]
fn row_5_the_own_port_has_all_five_bits_and_no_port_a_bar_or_rom() {
    for bit in [SV, TB, RR, CR] {
        let mut s = pair(ACS_ALL & !bit, ACS_ALL);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.answer(e(0)), SHARED_PORT, "without {bit:#x}");
        assert_eq!(boot.claim(&mut s, e(0)), Err(Refusal::Rule(Reason::SharedPort)));
        assert!(s.writes.is_empty());
    }
    // Upstream Forwarding is not asked for.
    assert_eq!(Boot::new(&pair(ACS_ALL & !UF, ACS_ALL)).answer(e(0)), OUT);
    let mapped = [(0x10, 0xfeb0_0000), (0x10, 4), (0x14, 0xfeb0_0000), (0x10, u32::MAX), (0x38, 0xfea0_0001), (0x38, u32::MAX)];
    for (offset, value) in mapped {
        for port in [0, 1] {
            let mut s = pair(ACS_ALL, ACS_ALL);
            s.set(p(port), offset, value);
            let boot = Boot::new(&s);
            assert_eq!(boot.answer(e(0)), SHARED_PORT, "{offset:#x} {value:#x} port {port}");
        }
    }
    // A ROM that is not enabled decodes nothing.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.set(p(1), 0x38, 0xfea0_0000);
    assert_eq!(Boot::new(&s).answer(e(0)), OUT);
}

/// One unit for everything but function `apart` (a segment 0 address), which
/// is under a unit of its own; reserved memory for `reserved`.
fn two_units(apart: Option<Address>, reserved: Option<Address>) -> Dmar {
    let named = |a: Address| scope(ENDPOINT, 0, a.bus(), &[(a.device(), a.function())]);
    let mut structures = Vec::new();
    if let Some(a) = apart {
        structures.push(unit(false, 0xfed9_0000, &[named(a)]));
    }
    structures.push(unit(true, 0xfed9_1000, &[]));
    if let Some(a) = reserved {
        structures.push(region(0x9c00_0000, 0x9c0f_ffff, &[named(a)]));
    }
    table(&structures)
}

#[test]
fn row_6_a_sibling_without_acs_is_closed_if_nothing_there_is_in_use() {
    // Whatever is behind it, unclaimed, under a driven unit: storage too.
    for class in [0, NVME, NET, 0x03_0000] {
        let s = ports_of(&[(ACS_ALL, NET), (0, class)]);
        assert_eq!(Boot::new(&s).answer(e(0)), OUT, "{class:#x}");
    }
    // Part of ACS is no better than none.
    let s = ports_of(&[(ACS_ALL, NET), (ACS_ALL & !CR, NVME)]);
    assert_eq!(Boot::new(&s).answer(e(0)), OUT);
    // Reserved memory: firmware may be using it.
    let s = ports_of(&[(ACS_ALL, NET), (0, NVME)]);
    let apart = two_units(Some(e(1)), Some(e(1)));
    let boot = Boot::with(&s, apart, walk(&s, 0x49));
    assert_eq!(boot.driven, [false, true]);
    assert_eq!(boot.answer(e(0)), SHARED_PORT);
    // Reserved memory refuses for itself, also were its unit driven: for the
    // function behind, and for the port.
    for named in [e(1), p(1)] {
        let mut boot = Boot::with(&s, two_units(None, Some(named)), walk(&s, 0x49));
        boot.driven = vec![true];
        assert_eq!(boot.answer(e(0)), SHARED_PORT, "{named:?}");
    }
    // With both ports' ACS it does not matter.
    let s = pair(ACS_ALL, ACS_ALL);
    let boot = Boot::with(&s, two_units(Some(e(1)), Some(e(1))), walk(&s, 0x49));
    assert_eq!(boot.answer(e(0)), Answer::Out { unit: 1, weaker: false });
    // Under a unit the kernel does not drive, or under none: the same.
    let s = ports_of(&[(ACS_ALL, NET), (0, NVME)]);
    let mut boot = Boot::with(&s, two_units(Some(e(1)), None), walk(&s, 0x49));
    assert_eq!(boot.answer(e(0)), Answer::Out { unit: 1, weaker: false });
    boot.driven = vec![false, true];
    assert_eq!(boot.answer(e(0)), SHARED_PORT);
    let under_none = table(&[unit(false, 0xfed9_1000, &[
        scope(BRIDGE, 0, 0, &[(0x1c, 0)]),
    ])]);
    let mut s2 = ports_of(&[(ACS_ALL, NET), (0, 0)]);
    s2.endpoint(e(1), (0x1234, 1), NVME, false);
    let boot = Boot::with(&s2, under_none, walk(&s2, 0x49));
    assert_eq!(boot.answer(e(0)), SHARED_PORT);
    // Behind a deeper tree below the closed sibling, too.
    let mut s = ports_of(&[(ACS_ALL, NET), (0, 0)]);
    s.set(p(1), 0x18, 0x0003_0200);
    s.bridge(at(2, 0, 0), (0x10b5, 1), (3, 3), UPSTREAM, 0, false);
    s.endpoint(at(3, 0, 0), (0x1234, 1), NVME, false);
    assert_eq!(Boot::new(&s).answer(e(0)), OUT);
    let boot = Boot::with(&s, two_units(Some(at(3, 0, 0)), Some(at(3, 0, 0))), walk(&s, 0x49));
    assert_eq!(boot.answer(e(0)), SHARED_PORT);
    // A function the walk does not list behind it.
    let mut s = ports_of(&[(ACS_ALL, NET), (0, NVME)]);
    s.endpoint(at(2, 0, 5), (0x1234, 1), NVME, false);
    assert_eq!(Boot::new(&s).answer(e(0)), SHARED_PORT);
    // Listed, several functions are no hindrance.
    let mut s = ports_of(&[(ACS_ALL, NET), (0, 0)]);
    s.endpoint(at(2, 0, 0), (0x1234, 1), NVME, true);
    s.endpoint(at(2, 0, 1), (0x1234, 1), NVME, false);
    assert_eq!(Boot::new(&s).answer(e(0)), OUT);
    // Bus numbers that contradict the tree: the walk did not follow it.
    let mut s = ports_of(&[(ACS_ALL, NET), (0, 0)]);
    s.set(p(1), 0x18, 0x0002_0300);
    assert_eq!(Boot::new(&s).answer(e(0)), SHARED_PORT);
    // The function's own bus among them: the port above it is not believed.
    s.set(p(1), 0x18, 0x0001_0100);
    assert_eq!(Boot::new(&s).answer(e(0)), refused(Reason::BehindBridge));
    // No bus number: nobody can use what is behind it, and it is closed,
    // whatever ACS it has.
    for acs in [0, ACS_ALL] {
        let mut s = ports_of(&[(ACS_ALL, NET), (acs, 0)]);
        s.set(p(1), 0x18, 0);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(0)), Ok(()), "{acs:#x}");
        assert!(!mastering(&s, p(1)));
        assert_eq!(control(&s, p(1)), 0, "not redirected");
    }
}

#[test]
fn no_other_bridge_claims_the_functions_bus() {
    // 00:1c.1 says buses 2 to 5, 00:1c.2 bus 4: the walk follows both.
    let mut s = ports_of(&[(ACS_ALL, NVME), (ACS_ALL, 0)]);
    s.set(p(1), 0x18, 0x0005_0200);
    s.root_port(p(2), 4, ACS_ALL, false);
    s.endpoint(at(4, 0, 0), (0x1234, 1), NET, false);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.tree.functions.iter().filter(|f| f.below == pci::Below::Scanned).count(), 3);
    assert_eq!(boot.answer(at(4, 0, 0)), refused(Reason::BehindBridge));
    assert_eq!(boot.claim(&mut s, at(4, 0, 0)), Err(Refusal::Rule(Reason::BehindBridge)));
    assert!(s.writes.is_empty());
    // The one whose bus no other bridge has.
    assert_eq!(boot.answer(e(0)), OUT);
    // A bridge of another device, too.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.bridge(at(0, 0x1d, 0), (0x8086, 1), (2, 9), ROOT_PORT, ACS_ALL, false);
    let boot = Boot::new(&s);
    assert_eq!(boot.answer(e(1)), refused(Reason::BehindBridge));
    assert_eq!(boot.answer(e(0)), OUT);
}

#[test]
fn row_7_never_trusted() {
    let s = pair(ACS_ALL, ACS_ALL);
    let mut boot = Boot::new(&s);
    boot.options = Config::parse(b"trusted-dma=01:00.0,02:00.0");
    let function = boot.function(e(0));
    let machine = Machine::None;
    let answer = ports::verdict(&function, machine, &boot.options, &boot.tree, Some(&boot.device));
    assert_eq!(answer, SHARED_PORT);
    // Without a unit and not named: today's reason.
    let answer = ports::verdict(&function, machine, &Config::NONE, &boot.tree, Some(&boot.device));
    assert_eq!(answer, refused(Reason::NotTrusted));
    // Named, and the table puts no unit over it or its port.
    let only_02 = table(&[unit(false, 0xfed9_1000, &[scope(BRIDGE, 0, 0, &[(0x1c, 1)])])]);
    let mut named = Boot::with(&s, only_02, walk(&s, 0x49));
    named.options = Config::parse(b"trusted-dma=01:00.0");
    assert_eq!(named.answer(e(0)), SHARED_PORT);
    // A unit not driven; interrupts not remapped are a weaker mark.
    boot.driven = vec![false];
    assert_eq!(boot.answer(e(0)), refused(Reason::NotDriven));
    let machine = Machine::Units { dmar: &boot.dmar, driven: &[true], remapping: false };
    let answer = ports::verdict(&function, machine, &Config::NONE, &boot.tree, Some(&boot.device));
    assert_eq!(answer, Answer::Out { unit: 0, weaker: true });
}

#[test]
fn row_8_a_marked_device_answers_that_it_changed() {
    let mut s = pair(ACS_ALL, ACS_ALL);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    assert_eq!(boot.answer(e(1)), OUT);
    s.set(p(1), 0x104, u32::from(ACS_ALL));
    assert_eq!(boot.attach(&s, e(0)), CHANGED);
    assert_eq!(boot.device.state(), State::Marked);
    assert_eq!(boot.answer(e(1)), Answer::Refused(Refusal::Changed));
    assert_eq!(boot.claim(&mut s, e(1)), CHANGED);
    // And stays so when the register is put back.
    s.set(p(1), 0x104, u32::from(ACS_ALL) << 16 | u32::from(ACS_ALL));
    assert_eq!(boot.attach(&s, e(0)), CHANGED);
}

// ---- The rows of 4.3 and 4.4 ------------------------------------------------

#[test]
fn a_disk_and_a_network_card() {
    // (disk's port, card's port, disk, card)
    let rows = [
        (ACS_ALL, ACS_ALL, true, true),
        (ACS_ALL, 0, true, false),
        (0, ACS_ALL, false, true),
        (0, 0, false, false),
    ];
    for (disk, card, disk_out, card_out) in rows {
        for order in [[0, 1], [1, 0]] {
            let mut s = pair(disk, card);
            let mut boot = Boot::new(&s);
            for n in order {
                let out = [disk_out, card_out][usize::from(n)];
                assert_eq!(boot.answer(e(n)), if out { OUT } else { SHARED_PORT });
                assert_eq!(boot.claim(&mut s, e(n)).is_ok(), out, "{disk:#x} {card:#x} {n}");
            }
            for n in [0, 1] {
                let out = [disk_out, card_out][usize::from(n)];
                assert_eq!(boot.attach(&s, e(n)).is_ok(), out);
            }
        }
    }
}

#[test]
fn siblings_are_set_first_and_a_port_in_use_is_not_written_again() {
    for (first, second) in [(0, 1), (1, 0)] {
        let mut s = ports_of(&[(ACS_ALL, NVME), (ACS_ALL, NET), (0, NET)]);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(first)), Ok(()));
        // Siblings in function order, then the own port's ACS and command.
        let written: Vec<(Address, u16)> = s.writes.iter().map(|w| (w.0, w.1)).collect();
        assert_eq!(written, [(p(second), 0x104), (p(2), 0x04), (p(first), 0x104), (p(first), 0x04)]);
        // A redirecting sibling's command is left alone; a closed one loses
        // bus mastering only.
        assert_eq!(s.read(p(second), 4) & 0xffff, 3);
        assert_eq!(s.read(p(2), 4) & 0xffff, 3 & !4);
        assert_eq!(control(&s, p(second)), ACS_ISOLATE);
        assert_eq!(s.read(p(first), 4) & 0xffff, 7);

        // The other, while the first is in use: only its own port is written.
        s.writes.clear();
        assert_eq!(boot.claim(&mut s, e(second)), Ok(()));
        assert!(s.writes.iter().all(|w| w.0 == p(second)), "{:?}", s.writes);
        assert!(mastering(&s, p(second)) && mastering(&s, p(first)));
        // Again, after its driver ended: nothing at all.
        s.writes.clear();
        assert_eq!(boot.claim(&mut s, e(first)), Ok(()));
        assert!(s.writes.is_empty());
        // And an attach writes nothing.
        assert_eq!(boot.attach(&s, e(first)), Ok(()));
        assert_eq!(boot.attach(&s, e(second)), Ok(()));
        assert!(s.writes.is_empty());
    }
}

#[test]
fn an_attach_before_a_claim_is_refused() {
    let mut s = pair(ACS_ALL, ACS_ALL);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.attach(&s, e(0)), Err(Refusal::Rule(Reason::SharedPort)));
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    assert_eq!(boot.attach(&s, e(1)), PORT_REFUSED);
}

#[test]
fn the_laptop_only_the_card_reader_changes() {
    let mut s = laptop();
    let tree = walk(&s, 0x49);
    let dmar = laptop_dmar();
    let driven = driven(&dmar, &tree);
    let machine = Machine::Units { dmar: &dmar, driven: &driven, remapping: true };
    let reader = at(0x0a, 0, 0);
    let device = Device::read(&s, &tree, at(0, 0x1c, 7)).unwrap();
    for function in &tree.functions {
        let today = rule::verdict(function, machine, &Config::NONE, &tree);
        let answer = ports::verdict(function, machine, &Config::NONE, &tree, Some(&device));
        if function.address == reader {
            assert_eq!(today, Verdict::Refused(Reason::SharedPort));
            assert_eq!(answer, Answer::Out { unit: 2, weaker: false });
        } else {
            assert_eq!(answer, Answer::Alone(today), "{:?}", function.address);
        }
    }
    let function = *tree.functions.iter().find(|f| f.address == reader).unwrap();
    let mut device = device;
    assert_eq!(ports::claim(&mut s, &function, machine, &Config::NONE, &tree, &mut device), Ok(()));
    assert_eq!(ports::attach(&s, &function, &tree, &mut device), Ok(()));
    assert!(!mastering(&s, at(0, 0x1c, 0)) && mastering(&s, at(0, 0x1c, 7)));
    assert!(s.writes.iter().all(|w| w.0.device() == 0x1c));
}

#[test]
fn a_sibling_that_is_an_empty_hot_plug_slot_is_closed_or_redirected() {
    for acs in [0, ACS_ALL] {
        let mut s = ports_of(&[(ACS_ALL, NVME), (acs, 0)]);
        s.slot(p(1), true);
        s.set(p(1), 4, 0x0010_0007);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
        assert_eq!((mastering(&s, p(1)), control(&s, p(1))), (acs != 0, acs));
        // Something is plugged in: the port isolates whatever it is.
        s.endpoint(e(1), (0x1234, 7), NET, false);
        assert_eq!(boot.attach(&s, e(0)), Ok(()));
    }
}

#[test]
fn ports_of_the_100_series_share_a_device_too() {
    let mut s = Space::default();
    s.endpoint(at(0, 0, 0), (0x8086, 1), 0x06_0000, false);
    s.pch_port(p(0), 0xa110, 1, ACS_ALL, 0, true);
    s.pch_port(p(1), 0xa111, 2, ACS_ALL, 0, false);
    s.endpoint(e(0), (0x1234, 1), NVME, false);
    s.endpoint(e(1), (0x1234, 2), NET, false);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    assert_eq!(boot.claim(&mut s, e(1)), Ok(()));
    assert_eq!(s.read(p(1), 0x108), u32::from(ACS_ALL));
    assert!(s.writes.iter().all(|w| w.1 == 0x108 || w.1 == 0x04));
    s.set(p(1), 0x108, u32::from(SV));
    assert_eq!(boot.attach(&s, e(0)), CHANGED);
}

#[test]
fn ports_and_functions_on_different_units() {
    let s0 = pair(ACS_ALL, ACS_ALL);
    let second = table(&[
        unit(false, 0xfed9_0000, &[scope(BRIDGE, 0, 0, &[(0x1c, 1)])]),
        unit(true, 0xfed9_1000, &[]),
    ]);
    let mut s = s0;
    let mut boot = Boot::with(&s, second, walk(&pair(ACS_ALL, ACS_ALL), 0x49));
    assert_eq!(boot.answer(e(0)), Answer::Out { unit: 1, weaker: false });
    assert_eq!(boot.answer(e(1)), OUT);
    assert_eq!(boot.claim(&mut s, e(1)), Ok(()));
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    // The table putting a port and its endpoint under two units is a
    // contradiction, as today.
    let split = two_units(Some(e(0)), None);
    let boot = Boot::with(&s, split, walk(&pair(ACS_ALL, ACS_ALL), 0x49));
    assert_eq!(boot.answer(e(0)), refused(Reason::Conflict));
}

// ---- Ports that lie, change, appear or vanish -------------------------------

#[test]
fn a_port_that_does_not_take_its_setting_refuses_the_device() {
    // The sibling's ACS, its bus mastering, and the own port's ACS.
    let cases: [(u16, Address, u16, u32); 3] = [
        (ACS_ALL, p(1), 0x104, 0),
        (0, p(1), 0x04, 0x403),
        (ACS_ALL, p(0), 0x104, u32::from(SV) << 16),
    ];
    for (acs, port, offset, writable) in cases {
        let mut s = pair(ACS_ALL, acs);
        s.set(p(1), 4, 0x0010_0007);
        s.writable.insert((port, offset), writable);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(0)), PORT_REFUSED, "{port:?} {offset:#x}");
        assert_eq!(boot.device.state(), State::Refused);
        assert_eq!(boot.answer(e(0)), refused(Reason::PortRefused));
        assert_eq!(boot.answer(e(1)), if acs == 0 { SHARED_PORT } else { refused(Reason::PortRefused) });
        assert_eq!(boot.attach(&s, e(0)), PORT_REFUSED);
        // The own port is not let forward beside a sibling that stayed open.
        if port == p(1) {
            assert!(s.writes.iter().all(|w| w.0 != p(0)), "{:?}", s.writes);
        }
    }
}

/// What can happen to the ports, and whether the sibling must be closed for
/// it to matter.
type Change = (&'static str, u16, fn(&mut Space));

const CHANGES: &[Change] = &[
    ("the sibling's redirect off", ACS_ALL, |s| s.set(p(1), 0x104, u32::from(ACS_ALL & !RR) << 16 | 31)),
    ("upstream forwarding off where offered", ACS_ALL, |s| s.set(p(1), 0x104, u32::from(ACS_ALL & !UF) << 16 | 31)),
    ("egress control on", ACS_ALL, |s| s.set(p(1), 0x104, u32::from(ACS_ALL | EC) << 16 | 31)),
    ("the sibling's capability unreadable", ACS_ALL, |s| s.set(p(1), 0x104, u32::MAX)),
    ("the sibling's capability gone", ACS_ALL, |s| s.set(p(1), 0x100, 0)),
    ("the sibling's bus numbers", ACS_ALL, |s| s.set(p(1), 0x18, 0x0009_0200)),
    ("the closed sibling's bus numbers", 0, |s| s.set(p(1), 0x18, 0x0009_0200)),
    ("the closed sibling forwards again", 0, |s| {
        let command = s.read(p(1), 4);
        s.set(p(1), 4, command | 4);
    }),
    ("the closed sibling's command unreadable", 0, |s| s.set(p(1), 4, u32::MAX)),
    ("the sibling's ID", 0, |s| s.set(p(1), 0, 0x9999_8086)),
    ("the sibling's class", 0, |s| s.set(p(1), 8, 0x0604_0100)),
    ("the sibling's header", 0, |s| s.set(p(1), 0x0c, 0)),
    ("a BAR in the sibling", 0, |s| s.set(p(1), 0x10, 0xfeb0_0000)),
    ("a second BAR in the own port", ACS_ALL, |s| s.set(p(0), 0x14, 0xfeb0_0000)),
    ("a ROM enabled in the sibling", ACS_ALL, |s| s.set(p(1), 0x38, 0xfea0_0001)),
    ("the sibling gone", ACS_ALL, |s| s.registers.get_mut().retain(|&(a, _), _| a != p(1))),
    ("a function appears", ACS_ALL, |s| s.root_port(p(5), 9, ACS_ALL, false)),
    ("a function that only half answers appears", ACS_ALL, |s| s.set(p(6), 0, 0x1234_ffff)),
];

#[test]
fn a_change_of_the_ports_is_seen_at_the_claim_and_at_the_attach() {
    for &(what, sibling, change) in CHANGES {
        // Between boot and claim: nothing is written.
        let mut s = pair(ACS_ALL, sibling);
        let mut boot = Boot::new(&s);
        change(&mut s);
        // A port not yet closed may forward, and a command read as all ones
        // fails when it is closed.
        if what == "the closed sibling forwards again" {
            assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
        } else {
            assert_eq!(boot.claim(&mut s, e(0)), PORT_REFUSED, "{what}");
            assert_eq!(boot.device.state(), State::Refused, "{what}");
            if what != "the closed sibling's command unreadable" {
                assert!(s.writes.is_empty(), "{what}: {:?}", s.writes);
            }
        }
        // Between claim and attach, and between one claim and the next.
        for by_claim in [false, true] {
            let mut s = pair(ACS_ALL, sibling);
            let mut boot = Boot::new(&s);
            assert_eq!(boot.claim(&mut s, e(0)), Ok(()), "{what}");
            assert_eq!(boot.attach(&s, e(0)), Ok(()), "{what}");
            change(&mut s);
            s.writes.clear();
            let done = if by_claim { boot.claim(&mut s, e(0)) } else { boot.attach(&s, e(0)) };
            assert_eq!(done, CHANGED, "{what}");
            assert_eq!(boot.device.state(), State::Marked, "{what}");
            assert!(s.writes.is_empty(), "{what}");
        }
    }
}

#[test]
fn a_claim_beside_a_change_writes_nothing() {
    let mut s = ports_of(&[(ACS_ALL, NVME), (ACS_ALL, NET), (0, NET)]);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    s.set(p(2), 4, 0x0010_0007);
    s.writes.clear();
    assert_eq!(boot.claim(&mut s, e(1)), CHANGED);
    assert!(s.writes.is_empty(), "{:?}", s.writes);
}

/// A port that loses bits of its ACS control when that is written.
struct Forgets(Space, Address, u16);

impl ConfigRead for Forgets {
    fn read(&self, at: Address, offset: u16) -> u32 {
        self.0.read(at, offset)
    }
}

impl ConfigWrite for Forgets {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        let lost = u32::from(self.2) << 16;
        let value = if at == self.1 && offset == 0x104 { value & !lost } else { value };
        self.0.write(at, offset, value);
    }
}

#[test]
fn a_redirect_lost_at_a_later_claim_marks_the_device() {
    // All of them, and Upstream Forwarding alone, which the port offers.
    for lost in [ACS_ALL, UF] {
        let mut s = pair(ACS_ALL, ACS_ALL);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
        let mut s = Forgets(s, p(1), lost);
        let f = boot.function(e(1));
        let machine = Machine::Units { dmar: &boot.dmar, driven: &boot.driven, remapping: true };
        let done = ports::claim(&mut s, &f, machine, &boot.options, &boot.tree, &mut boot.device);
        assert_eq!(done, CHANGED, "{lost:#x}");
        assert_eq!(boot.attach(&s.0, e(0)), CHANGED);
    }
}

/// A sibling stops answering as the port `.1` is written.
struct Loses(Space, Address, Address);

impl ConfigRead for Loses {
    fn read(&self, at: Address, offset: u16) -> u32 {
        self.0.read(at, offset)
    }
}

impl ConfigWrite for Loses {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        self.0.write(at, offset, value);
        if at == self.1 {
            let lost = self.2;
            self.0.registers.get_mut().retain(|&(a, _), _| a != lost);
        }
    }
}

#[test]
fn a_sibling_lost_at_either_write_of_the_first_claim_refuses_the_device() {
    // Lost as it is itself set (redirected, or closed), as a sibling after it
    // is, and as the function's own port is.
    for sibling in [ACS_ALL, 0] {
        for when in [p(1), p(2), p(0)] {
            let s = ports_of(&[(ACS_ALL, NVME), (sibling, NET), (ACS_ALL, NET)]);
            let mut boot = Boot::new(&s);
            let mut s = Loses(s, when, p(1));
            let f = boot.function(e(0));
            let machine = Machine::Units { dmar: &boot.dmar, driven: &boot.driven, remapping: true };
            let done = ports::claim(&mut s, &f, machine, &boot.options, &boot.tree, &mut boot.device);
            assert_eq!(done, PORT_REFUSED, "{sibling:#x} {when:?}");
            assert_eq!(boot.device.state(), State::Refused);
            // Lost before the own port's turn: that port is not touched.
            let own = s.0.writes.iter().any(|w| w.0 == p(0));
            assert_eq!(own, when == p(0), "{sibling:#x} {when:?}");
        }
    }
}

/// Intel before the 500 series offers no Upstream Forwarding (capability
/// 0x0f), in either layout.
#[test]
fn ports_without_upstream_forwarding_hand_out() {
    let no_uf = ACS_ALL & !UF;
    let mut s = pair(no_uf, no_uf);
    let mut pch = Space::default();
    pch.endpoint(at(0, 0, 0), (0x8086, 1), 0x06_0000, false);
    pch.pch_port(p(0), 0xa110, 1, no_uf, 0, true);
    pch.pch_port(p(1), 0xa111, 2, no_uf, 0, false);
    pch.endpoint(e(0), (0x1234, 1), NVME, false);
    pch.endpoint(e(1), (0x1234, 2), NET, false);
    for s in [&mut s, &mut pch] {
        let mut boot = Boot::new(s);
        for n in [0, 1] {
            assert_eq!(boot.claim(s, e(n)), Ok(()));
        }
        for n in [0, 1] {
            assert_eq!(boot.attach(s, e(n)), Ok(()));
        }
    }
    assert_eq!(control(&s, p(0)), 0x0f);
    assert_eq!(pch.read(p(0), 0x108), 0x0f);
}

/// Without Upstream Forwarding nothing shows that two things behind one port
/// cannot reach each other: there must be one.
#[test]
fn without_upstream_forwarding_one_function_and_no_switch_is_behind_the_port() {
    let no_uf = ACS_ALL & !UF;
    let one = || pair(no_uf, no_uf);
    // A second function, admitted to or not.
    for (number, multi) in [(1, true), (3, false)] {
        let mut s = one();
        s.endpoint(e(0), (0x1234, 1), NVME, multi);
        s.endpoint(at(1, 0, number), (0x1234, 9), NET, false);
        assert_eq!(Boot::new(&s).answer(e(0)), refused(Reason::SharedGroup), "{number}");
    }
    // Beyond function 7, with ARI forwarded.
    let mut s = one();
    s.set(p(0), 0x40 + 0x28, 1 << 5);
    s.endpoint(at(1, 4, 2), (0x1234, 9), NET, false);
    assert_eq!(Boot::new(&s).answer(e(0)), refused(Reason::SharedGroup));
    // A switch: its upstream port is no endpoint, and what is below it is
    // behind a bridge.
    let mut s = ports_of(&[(no_uf, 0), (no_uf, NET)]);
    s.set(p(0), 0x18, 0x0004_0100);
    s.bridge(at(1, 0, 0), (0x10b5, 1), (3, 4), UPSTREAM, 0, false);
    s.endpoint(at(3, 0, 0), (0x1234, 1), NVME, false);
    let boot = Boot::new(&s);
    assert_eq!(boot.answer(at(1, 0, 0)), Answer::Alone(Verdict::Refused(Reason::NotEndpoint)));
    assert!(matches!(boot.answer(at(3, 0, 0)), Answer::Alone(Verdict::Refused(Reason::BehindBridge))));
    // One that appears after the claim.
    let mut s = one();
    let mut boot = Boot::new(&s);
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    s.endpoint(at(1, 0, 3), (0x1234, 9), NET, false);
    assert_eq!(boot.attach(&s, e(0)), PORT_REFUSED);
}

type Behind = (&'static str, fn(&mut Space));

#[test]
fn a_change_behind_a_port_refuses_that_port_alone() {
    let changes: &[Behind] = &[
        ("another device", |s| s.set(e(1), 0, 0x0999_1234)),
        ("silent", |s| s.set(e(1), 0, u32::MAX)),
        ("gone", |s| s.registers.get_mut().retain(|&(a, _), _| a != e(1))),
        ("a second function", |s| s.endpoint(at(2, 0, 1), (0x1234, 1), NET, false)),
    ];
    for &(what, change) in changes {
        // Before its claim, while the disk is in use.
        let mut s = pair(ACS_ALL, ACS_ALL);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
        change(&mut s);
        assert_eq!(boot.claim(&mut s, e(1)), PORT_REFUSED, "{what}");
        assert_eq!(boot.attach(&s, e(0)), Ok(()), "{what}");
        assert_eq!(boot.answer(e(1)), refused(Reason::PortRefused), "{what}");
        // Between its claim and its attach.
        let mut s = pair(ACS_ALL, ACS_ALL);
        let mut boot = Boot::new(&s);
        assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
        assert_eq!(boot.claim(&mut s, e(1)), Ok(()));
        change(&mut s);
        assert_eq!(boot.attach(&s, e(1)), PORT_REFUSED, "{what}");
        assert_eq!(boot.attach(&s, e(0)), Ok(()), "{what}");
    }
    // Before the first claim of all, seen before anything is written: the
    // same, and another function's claim is the first.
    let mut s = pair(ACS_ALL, ACS_ALL);
    let mut boot = Boot::new(&s);
    s.set(e(1), 0, u32::MAX);
    assert_eq!(boot.claim(&mut s, e(1)), PORT_REFUSED);
    assert!(s.writes.is_empty());
    assert_eq!(boot.device.state(), State::Free);
    assert_eq!(boot.answer(e(1)), refused(Reason::PortRefused));
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    assert_eq!(boot.attach(&s, e(0)), Ok(()));
    assert_eq!(boot.claim(&mut s, e(1)), PORT_REFUSED);
}

#[test]
fn a_second_port_that_will_not_forward_refuses_itself_alone() {
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.set(p(1), 4, 0x0010_0001);
    s.writable.insert((p(1), 4), 0);
    let mut boot = Boot::new(&s);
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    assert_eq!(boot.claim(&mut s, e(1)), PORT_REFUSED);
    assert_eq!(boot.attach(&s, e(0)), Ok(()));
}

// ---- The buses that need a context table ------------------------------------

#[test]
fn the_buses_allowed_today_take_their_tables_first() {
    // Four ports share a device and come first by address; eight ports are
    // alone. A unit has eight context tables.
    let mut s = Space::default();
    s.endpoint(at(0, 0, 0), (0x8086, 1), 0x06_0000, false);
    for n in 0..4 {
        s.root_port(p(n), n + 1, ACS_ALL, n == 0);
        s.endpoint(e(n), (0x1234, 1), NET, false);
    }
    for n in 0..8u8 {
        s.root_port(at(0, 0x10 + n, 0), 10 + n, ACS_ALL, false);
        s.endpoint(at(10 + n, 0, 0), (0x1234, 1), NVME, false);
    }
    let boot = Boot::new(&s);
    let mut order = Vec::new();
    let dmar = catch_all(None);
    ports::context_buses(&dmar, &Config::NONE, &boot.tree, |_| None::<&share::Group>, |_| Some(&boot.device), 0, |bus| order.push(bus));
    let mut today = Vec::new();
    rule::context_buses(&dmar, &Config::NONE, &boot.tree, 0, |bus| today.push(bus));
    assert_eq!(today.len(), 8);
    assert_eq!(order[..8], today[..]);
    assert_eq!(order[8..], [1, 2, 3, 4]);
    // With sharing off, today's and no more.
    let mut off = Vec::new();
    let options = Config::parse(b"shared-groups=off");
    ports::context_buses(&dmar, &options, &boot.tree, |_| None::<&share::Group>, |_| Some(&boot.device), 0, |bus| off.push(bus));
    assert_eq!(off, today);
}

// ---- Sharing off, on any input ----------------------------------------------

proptest! {
    /// Whatever the registers hold, `shared-groups=off` gives today's answer
    /// for every function, and a claim writes nothing.
    #[test]
    fn off_is_todays_rule(
        registers in proptest::collection::vec((0..6usize, prop_oneof![
            Just(0x00u16), Just(0x04), Just(0x08), Just(0x0c), Just(0x10), Just(0x18),
            Just(0x34), Just(0x40), Just(0x54), Just(0x100), Just(0x104), Just(0x108)
        ], any::<u32>()), 0..6),
        entries in proptest::collection::vec((prop_oneof![Just(0u16), Just(ACS_ALL), 0..128u16], prop_oneof![Just(0u32), Just(NVME), Just(NET)]), 1..4),
    ) {
        let mut s = ports_of(&entries);
        let places = [p(0), p(1), p(2), e(0), e(1), p(3)];
        for (place, offset, value) in registers {
            s.set(places[place], offset, value);
        }
        let tree = walk(&s, 0x49);
        let dmar = catch_all(None);
        let driven = driven(&dmar, &tree);
        let machine = Machine::Units { dmar: &dmar, driven: &driven, remapping: true };
        let off = Config::parse(b"shared-groups=off");
        for function in tree.functions.clone() {
            let device = function.parent.and_then(|port| Device::read(&s, &tree, port));
            let today = rule::verdict(&function, machine, &off, &tree);
            let answer = ports::verdict(&function, machine, &off, &tree, device.as_ref());
            prop_assert_eq!(answer, Answer::Alone(today));
            if let Some(mut device) = device {
                prop_assert!(ports::claim(&mut s, &function, machine, &off, &tree, &mut device).is_err());
            }
            // With it on, where today's rule hands out, the same.
            let device = function.parent.and_then(|port| Device::read(&s, &tree, port));
            let answer = ports::verdict(&function, machine, &Config::NONE, &tree, device.as_ref());
            if matches!(today, Verdict::Confined { .. }) {
                prop_assert_eq!(answer, Answer::Alone(today));
            }
        }
        prop_assert!(s.writes.is_empty());
    }
}

// ---- The one place that decides, and what is printed ------------------------

impl Boot {
    fn decide(&self, at: Address) -> Decision {
        let function = self.function(at);
        let (machine, free) = (self.machine(), share::State::Free);
        ports::decide(&function, machine, &self.options, &self.tree, None, free, Some(&self.device))
    }
}

#[test]
fn ports_are_asked_only_where_todays_rule_refuses_the_shared_port() {
    let today = |why| Decision::Group(share::Answer::Alone(Verdict::Refused(why)));
    let mut boot = Boot::new(&pair(ACS_ALL, ACS_ALL));
    assert_eq!(boot.decide(e(0)), Decision::Port(OUT));
    boot.options = Config::parse(b"shared-groups=off");
    assert_eq!(boot.decide(e(0)), today(Reason::SharedPort));
    // A lone port is today's.
    let boot = Boot::new(&ports_of(&[(ACS_ALL, NET)]));
    assert!(matches!(boot.decide(e(0)), Decision::Group(share::Answer::Alone(Verdict::Confined { .. }))));
    // Another refusal of the ports' rule is said as the ports' rule says it.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.slot(p(0), true);
    assert_eq!(Boot::new(&s).decide(e(0)), Decision::Port(refused(Reason::HotPlug)));
    // A second function behind the port: a card of several functions behind
    // such a port keeps today's answer.
    let mut s = pair(ACS_ALL, ACS_ALL);
    s.endpoint(at(1, 0, 3), (0x1234, 2), NET, true);
    s.set(e(0), 0x0c, 0x0080_0000);
    let boot = Boot::new(&s);
    assert_eq!(boot.decide(e(0)), today(Reason::SharedPort));
    assert_eq!(boot.decide(at(1, 0, 3)), today(Reason::SharedPort));
}

#[test]
fn a_port_device_is_wanted_above_an_endpoint_whose_port_shares_its_device() {
    let boot = Boot::new(&pair(ACS_ALL, ACS_ALL));
    assert_eq!(ports::shared_port(&boot.function(e(0)), &boot.tree), Some(p(0)));
    assert_eq!(ports::shared_port(&boot.function(p(0)), &boot.tree), None);
    let lone = Boot::new(&ports_of(&[(ACS_ALL, NET)]));
    assert_eq!(ports::shared_port(&lone.function(e(0)), &lone.tree), None);
    assert_eq!(boot.device.address(), Some(p(0)));
}

#[test]
fn the_line_says_which_ports_isolate_and_which_are_closed_and_why() {
    let boot = Boot::new(&pair(ACS_ALL, ACS_ALL));
    assert_eq!(boot.device.to_string(), "root ports of one device: isolate 00:1c.0, 00:1c.1");
    assert_eq!(boot.device.closed().to_string(), "none");
    let mut s = ports_of(&[(ACS_ALL, NET), (0, NVME), (ACS_ALL & !CR, 0), (ACS_ALL, 0), (0, 0)]);
    // Port 3 has no bus number.
    s.set(p(3), 0x18, 0);
    let mut boot = Boot::new(&s);
    assert_eq!(
        boot.device.to_string(),
        "root ports of one device: isolate 00:1c.0; closed upwards once a device behind another is claimed: \
         00:1c.1 (no ACS), 00:1c.2 (not all of ACS), 00:1c.3 (no bus number), 00:1c.4 (no ACS)"
    );
    assert_eq!(boot.device.closed().to_string(), "none");
    assert_eq!(boot.claim(&mut s, e(0)), Ok(()));
    assert_eq!(boot.device.closed().to_string(), "00:1c.1, 00:1c.2, 00:1c.3, 00:1c.4");
}

#[test]
fn a_claim_whose_second_reading_refuses_writes_no_port() {
    // As the kernel claims a USB controller behind such a port: the writes of
    // `ports::claim` under the hold of `share::after_reading`'s second reading.
    for (second, wrote) in [(true, true), (false, false)] {
        let mut s = pair(ACS_ALL, ACS_ALL);
        let mut boot = Boot::new(&s);
        let state = std::cell::RefCell::new((&mut s, &mut boot));
        let mut readings = 0;
        let done = share::after_reading(
            &[Some((e(0), 0x30))],
            || state.borrow_mut(),
            |_, _, _| {
                readings += 1;
                readings == 1 || second
            },
            |&let_go| let_go,
            |_| {},
            |state| {
                let (s, boot) = &mut **state;
                boot.claim(s, e(0))
            },
        );
        assert_eq!(done, wrote.then_some(Ok(())));
        assert_eq!(!s.writes.is_empty(), wrote);
    }
}
