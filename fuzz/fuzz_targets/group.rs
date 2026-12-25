//! A made-up device or card, root port, options, machine and IOMMU table,
//! and what happens to them between claims, for one function of a shared
//! group (docs/design-shared-groups.md, `iommu::share`). The checks read the
//! configuration space themselves and do not ask the rule:
//!
//! * never a shared group with a member that may not be in one;
//! * never two members of a group;
//! * never without every other function of the group in the plan of holding
//!   off, and off;
//! * never without a driven unit and remapped interrupts;
//! * with `shared-groups=off`, today's answer.
#![no_main]

use std::collections::HashMap;

use iommu::config::Config;
use iommu::dmar::Dmar;
use iommu::rule::{self, Machine, Port, Tree, Verdict};
use iommu::share::{self, Answer, Claim, Group, Refusal, State};
use libfuzzer_sys::fuzz_target;
use pci::{Address, ConfigRead, ConfigWrite, Ecam, Function};

#[derive(Default)]
struct Space {
    registers: HashMap<(Address, u16), u32>,
    /// Bits of a register that do not take a write.
    stuck: HashMap<(Address, u16), u32>,
}

impl ConfigRead for Space {
    fn read(&self, at: Address, offset: u16) -> u32 {
        assert!(offset < 4096 && offset % 4 == 0);
        match self.registers.get(&(at, offset)) {
            Some(&value) => value,
            None if self.registers.contains_key(&(at, 0)) => 0,
            None => u32::MAX,
        }
    }
}

impl ConfigWrite for Space {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        let stuck = self.stuck.get(&(at, offset)).copied().unwrap_or(0);
        // The status register, which clears by ones, keeps its value.
        let stuck = stuck | if offset == 4 { 0xffff_0000 } else { 0 };
        let old = self.read(at, offset);
        if self.registers.contains_key(&(at, 0)) {
            self.registers.insert((at, offset), old & stuck | value & !stuck);
        }
    }
}

struct Found {
    functions: Vec<Function>,
    ports: HashMap<Address, Port>,
    complete: bool,
}

impl Tree for Found {
    fn functions(&self) -> impl Iterator<Item = Function> + '_ {
        self.functions.iter().copied()
    }
    fn complete(&self) -> bool {
        self.complete
    }
    fn port(&self, at: Address) -> Port {
        self.ports.get(&at).copied().unwrap_or_default()
    }
}

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        let Some((&first, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        first
    }
    fn word(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
}

const CLASSES: [u32; 16] = [
    0x02_0000, 0x02_8000, 0x0c_0330, 0x0c_0320, 0x0c_0340, 0x05_0000, 0x04_0300, 0x0d_1100,
    0x01_0802, 0x03_0000, 0x06_0100, 0x06_0400, 0x0c_0500, 0x0c_8000, 0x07_8000, 0x05_8000,
];

fn port_at() -> Address {
    Address::new(0, 0, 0x1d, 0).unwrap()
}

/// Function `number` of the device, on the root bus or behind the port.
fn member(behind: bool, number: u8) -> Address {
    if behind {
        Address::new(0, 1, 0, number & 7).unwrap()
    } else {
        Address::new(0, 0, 0x10, number & 7).unwrap()
    }
}

/// One function, its class and its switches as the input says.
fn function(space: &mut Space, at: Address, input: &mut Input, multi: bool) {
    let flags = input.byte();
    let choice = input.byte();
    let class = if choice >= 0xf0 {
        input.word() & 0x00ff_ffff
    } else {
        CLASSES[usize::from(choice) % CLASSES.len()]
    };
    let header = if multi { 0x80u32 } else { 0 };
    space.registers.insert((at, 0), 0x0100_8086 + (u32::from(at.function()) << 16));
    space.registers.insert((at, 8), class << 8);
    space.registers.insert((at, 0x0c), header << 16);
    space.registers.insert((at, 4), 0x0010_0007);
    if flags & 1 != 0 {
        space.registers.insert((at, 0x34), 0x40);
        space.registers.insert((at, 0x3c), u32::from(flags & 2) << 7);
        space.registers.insert((at, 0x40), 0x0002_5010);
        space.registers.insert((at, 0x50), 0x0001_6005);
        space.registers.insert((at, 0x60), 0x8000_0011);
        space.registers.insert((at, 0x100), 0x1401_000f);
        space.registers.insert((at, 0x104), 0x8000_0000);
        space.registers.insert((at, 0x140), 0x0001_0010);
        space.registers.insert((at, 0x148), u32::from(flags & 4 != 0 && flags & 8 != 0));
    }
    // A register replaced by anything at all.
    if flags & 0x80 != 0 {
        let offset = [0, 4, 8, 0x0c, 0x34, 0x3c, 0x40, 0x50, 0x100, 0x104, 0x140, 0x148];
        let offset = offset[usize::from(input.byte()) % offset.len()];
        let value = input.word();
        space.registers.insert((at, offset), value);
    }
    // A switch that does not take.
    if flags & 0x40 != 0 {
        let (offset, bits) = [(4, 7), (4, 0x400), (0x50, 1 << 16), (0x60, 1 << 31), (0x104, 1 << 31)]
            [usize::from(input.byte()) % 5];
        space.stuck.insert((at, offset), bits);
    }
}

/// Whether a class may be a member, and whether it may be handed out, as
/// section 5.3 of the design says it.
fn listed(class: u32) -> (bool, bool) {
    let out = matches!(class >> 16, 0x02) || [0x0c_0300, 0x0c_0310, 0x0c_0320, 0x0c_0330].contains(&class);
    let held = matches!(class >> 16, 0x02 | 0x04 | 0x0d) || class >> 8 == 0x0500 || class >> 8 == 0x0c03;
    (held, out)
}

/// The functions that answer beside `own`, as the hardware has them.
fn answering(space: &Space, own: Address) -> Vec<Address> {
    (0..8)
        .map(|n| Address::new(0, own.bus(), own.device(), n).unwrap())
        .filter(|&at| space.read(at, 0) != u32::MAX)
        .collect()
}

/// Every sibling of `own` answers no I/O, memory or messages.
fn siblings_off(space: &Space, own: Address) {
    for at in answering(space, own).into_iter().filter(|&at| at != own) {
        assert_eq!(space.read(at, 4) & 7, 0, "{at:?} decodes");
        if space.read(at, 4) >> 16 & 0x10 == 0 {
            continue;
        }
        let mut next = space.read(at, 0x34) as u8 & !3;
        // A list in a claimed group ends; this is only the bound.
        for _ in 0..48 {
            if next < 0x40 {
                break;
            }
            let word = space.read(at, u16::from(next));
            match word as u8 {
                0x05 => assert_eq!(word >> 16 & 1, 0, "{at:?} MSI"),
                0x11 => assert_eq!(word >> 31, 0, "{at:?} MSI-X"),
                _ => {}
            }
            next = (word >> 8) as u8 & !3;
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let (shape, count, which, options) = (input.byte(), input.byte(), input.byte(), input.byte());
    let behind = shape & 1 != 0;
    let mut space = Space::default();
    function_fixed(&mut space, Address::new(0, 0, 0, 0).unwrap(), 0x06_0000);
    if behind {
        let port = port_at();
        function_fixed(&mut space, port, 0x06_0400);
        let kind = if shape & 2 != 0 { 6 } else { 4 };
        for (offset, value) in [
            (0x0c, 1 << 16 | u32::from(shape & 4 != 0) << 23),
            (4, 0x0010_0003),
            (0x18, if shape & 8 != 0 { 0x0002_0100 } else { 0x0001_0100 }),
            (0x34, 0x40),
            (0x40, (kind << 4 | 2) << 16 | 0x10 | u32::from(shape & 16 != 0) << 24),
            (0x54, u32::from(shape & 32 != 0) << 6),
            (0x68, u32::from(shape & 64 != 0) << 5),
        ] {
            space.registers.insert((port, offset), value);
        }
        if shape & 128 != 0 {
            space.stuck.insert((port, 4), 4);
        }
    }
    for number in 0..(count % 8 + 1) {
        let multi = number == 0 && count & 0x80 == 0;
        function(&mut space, member(behind, number), &mut input, multi);
    }

    let mut functions = Vec::new();
    let ecam = Ecam::new(0, 0, 0, 2).unwrap();
    pci::enumerate(&space, &ecam, |f| functions.push(f));
    let ports = functions.iter().map(|f| (f.address, rule::port(&space, f))).collect();
    let tree = Found { functions, ports, complete: which & 0x80 == 0 };

    let used = (options & 1 != 0).then(|| member(behind, options >> 1));
    let used = move |at| Some(at) == used;
    let words: &[u8] = match options >> 4 {
        0 => b"shared-groups=off",
        1 => b"trusted-dma=00:10.0,00:10.1,01:00.0 hot-plug-ports=00:1d.0",
        2 => b"shared-groups=on",
        _ => b"",
    };
    let config = Config::parse(words);
    let dmar = table(which);
    let driven = [which & 4 == 0, which & 8 == 0];
    let remapping = which & 16 == 0;
    let machine = match which >> 5 & 3 {
        1 if which & 1 != 0 => Machine::None,
        2 if which & 1 != 0 => Machine::Unreadable,
        _ => Machine::Units { dmar: &dmar, driven: &driven[..dmar.units().len()], remapping },
    };

    let port_of = |f: &Function| f.parent.and_then(|p| tree.functions.iter().find(|f| f.address == p));
    let groups: Vec<Option<Group>> = tree.functions.iter().map(|f| share::read(&space, f, port_of(f), used)).collect();
    let mut shared = Vec::new();
    for (function, group) in tree.functions.iter().zip(&groups) {
        let answer = share::verdict(function, machine, &config, &tree, group.as_ref(), State::Free);
        let was = rule::verdict(function, machine, &config, &tree);
        if !config.shared_groups() {
            assert_eq!(answer, Answer::Alone(was));
        }
        if matches!(was, Verdict::Confined { .. } | Verdict::Trusted) {
            assert_eq!(answer, Answer::Alone(was));
        }
        let own = function.address;
        match answer {
            Answer::Alone(Verdict::Confined { .. } | Verdict::Trusted) => {
                // Nothing beside it, by the hardware's own account.
                assert_eq!(answering(&space, own), [own]);
            }
            Answer::Shared { unit } => {
                let Machine::Units { driven, remapping, .. } = machine else {
                    panic!("shared without a unit");
                };
                assert!(driven[unit] && remapping);
                assert!(tree.complete);
                let group = group.expect("a group");
                let plan = share::plan(&group, own);
                for at in answering(&space, own) {
                    let class = space.read(at, 8) >> 8;
                    let (held, out) = listed(class);
                    assert!(held, "{at:?} class {class:#x} in a shared group");
                    assert!(!used(at), "{at:?} is the kernel's");
                    assert_eq!(space.read(at, 0x0c) >> 16 & 0x7f, 0);
                    assert!(tree.functions.iter().any(|f| f.address == at), "{at:?} not kept");
                    if at == own {
                        assert!(out, "{at:?} class {class:#x} handed out");
                        assert!(plan.steps().all(|step| step.at != at));
                    } else {
                        assert!(plan.steps().any(|step| step.at == at && step.offset == 4 && step.set & 7 == 0 && step.keep & 7 == 0));
                    }
                }
                shared.push((*function, group));
            }
            _ => {}
        }
    }

    // Claims and attaches of the members, with the hardware changing between.
    let Some(&(_, first)) = shared.first() else {
        return;
    };
    let members: Vec<Function> = tree.functions.iter().filter(|f| first.member(f.address).is_some()).copied().collect();
    let mut facts = behind.then(|| tree.port(port_at()));
    let port = behind.then(|| *tree.functions.iter().find(|f| f.address == port_at()).unwrap());
    let first_at = members[0].address;
    let mut state = State::Free;
    let mut owner = None;
    let mut marked = false;
    for _ in 0..12 {
        let step = input.byte();
        if step & 0x80 != 0 {
            let at = member(behind, step);
            match step >> 3 & 7 {
                0 => space.registers.retain(|&(a, _), _| a != at),
                1 => function(&mut space, at, &mut input, false),
                2 => {
                    let old = space.read(at, 4);
                    if old != u32::MAX {
                        space.registers.insert((at, 4), old | u32::from(input.byte() & 7));
                    }
                }
                3 if behind => {
                    let value = input.word();
                    space.registers.insert((port_at(), [4, 0x18, 0x68][usize::from(step % 3)]), value);
                }
                _ => {
                    let value = input.word();
                    if space.read(at, 0) != u32::MAX {
                        space.registers.insert((at, [0, 8, 0x0c, 0x40, 0x50, 0x148][usize::from(step % 6)]), value);
                    }
                }
            }
            continue;
        }
        let function = &members[usize::from(step >> 1) % members.len()];
        let claim = Claim {
            function,
            port: port.as_ref().zip(facts.as_mut()),
            group: &first,
        };
        let done = if step & 1 != 0 {
            share::attach(&space, claim, &mut state, used)
        } else {
            share::claim(&mut space, claim, &mut state, used)
        };
        if done.is_ok() {
            assert!(!marked, "handed out after the group was marked");
            let own = function.address;
            assert!(*owner.get_or_insert(own) == own, "two members");
            assert_eq!(state, State::Claimed(own));
            let (_, out) = listed(space.read(own, 8) >> 8);
            assert!(out);
            siblings_off(&space, own);
            assert_eq!(answering(&space, own).len(), first.members().count());
        }
        if let State::Claimed(at) = state {
            assert!(*owner.get_or_insert(at) == at);
        } else {
            assert!(owner.is_none() || state == State::Marked, "a claim was forgotten");
        }
        // A group said to have changed is never handed out again.
        marked |= state == State::Marked || done == Err(Refusal::Changed);
        assert!(!marked || state == State::Marked);
        // The table agrees: no other member of a claimed group, none of a
        // marked one.
        for (function, group) in tree.functions.iter().zip(&groups) {
            if group.as_ref().and_then(|g| g.member(first_at)).is_none() {
                continue;
            }
            let answer = share::verdict(function, machine, &config, &tree, group.as_ref(), state);
            if matches!(answer, Answer::Shared { .. }) {
                assert!(!marked, "shared after the group was marked");
                assert!(owner.is_none_or(|owner| owner == function.address), "two members");
            }
        }
    }
});

/// The host bridge or the port: nothing of the input.
fn function_fixed(space: &mut Space, at: Address, class: u32) {
    space.registers.insert((at, 0), 0x0001_8086);
    space.registers.insert((at, 8), class << 8);
}

/// One unit for everything, or one of its own for a function too, with
/// reserved memory for one now and then.
fn table(which: u8) -> Dmar {
    fn structure(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_le_bytes().to_vec();
        bytes.extend((4 + body.len() as u16).to_le_bytes());
        bytes.extend(body);
        bytes
    }
    let scope = |bus: u8, device: u8, function: u8| [1, 8, 0, 0, 0, bus, device, function];
    let unit = |all: u8, base: u64, scopes: &[u8]| {
        let mut body = vec![all, 0, 0, 0];
        body.extend(base.to_le_bytes());
        body.extend(scopes);
        structure(0, &body)
    };
    let mut bytes = b"DMAR".to_vec();
    bytes.extend([0; 32]);
    bytes.extend([38, 5]);
    bytes.extend([0; 10]);
    if which & 2 != 0 {
        bytes.extend(unit(0, 0xfed9_0000, &scope(0, 0x10, 1)));
    }
    bytes.extend(unit(u8::from(which >> 5 & 3 != 3), 0xfed9_1000, &[]));
    if which & 0x60 == 0x20 {
        let mut body = vec![0, 0, 0, 0];
        body.extend(0x9c00_0000u64.to_le_bytes());
        body.extend(0x9c0f_ffffu64.to_le_bytes());
        body.extend(if which & 1 != 0 { scope(0, 0x10, 2) } else { scope(0, 0x1d, 0) });
        bytes.extend(structure(1, &body));
    }
    let length = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&length.to_le_bytes());
    bytes[9] = bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)).wrapping_neg();
    Dmar::parse(&bytes).expect("a table")
}
