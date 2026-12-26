//! Made-up root ports that are functions of one device, their endpoints,
//! IOMMU table and options, and what happens to them between claims
//! (docs/design-shared-ports.md, `iommu::ports`).
//!
//! The checks do not ask the rule. They read the registers where the made-up
//! hardware has them, which for a port of Intel's 100 and 200 series is not
//! where the standard puts them:
//!
//! * never two devices out behind ports of one device unless both ports have
//!   all five ACS bits on, and nothing past them;
//! * never one out while a port beside it that does not redirect can master
//!   the bus, nor out behind a port that does not redirect;
//! * never out behind a port with a BAR, without a driven unit, beside a
//!   function that is no bridge, or where the port beside it, closed, has at
//!   boot a device behind it with reserved memory;
//! * never written: the control at 8 of a port not of that series, and
//!   anything but the ports of the device;
//! * never out again once the device is said to have changed;
//! * with `shared-groups=off`, today's answer.
#![no_main]

use std::collections::HashMap;

use iommu::config::Config;
use iommu::dmar::Dmar;
use iommu::ports::{self, Answer, Device, Refusal};
use iommu::rule::{self, Machine, Port, Tree, Verdict};
use libfuzzer_sys::fuzz_target;
use pci::{Address, ConfigRead, ConfigWrite, Ecam, Function};

#[derive(Default)]
struct Space {
    registers: HashMap<(Address, u16), u32>,
    /// The bits of a register that take a write.
    writable: HashMap<(Address, u16), u32>,
    writes: Vec<(Address, u16)>,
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
        self.writes.push((at, offset));
        let mask = self.writable.get(&(at, offset)).copied().unwrap_or(0);
        if let Some(old) = self.registers.get_mut(&(at, offset)) {
            *old = *old & !mask | value & mask;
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

fn port_at(n: u8) -> Address {
    Address::new(0, 0, 0x1c, n & 7).unwrap()
}

/// The endpoint behind port `n`.
fn end_at(n: u8) -> Address {
    Address::new(0, (n & 7) + 1, 0, 0).unwrap()
}

/// The registers a change may touch.
const OFFSETS: [u16; 11] = [0, 4, 8, 0x0c, 0x10, 0x14, 0x18, 0x40, 0x100, 0x104, 0x108];

fn endpoint(space: &mut Space, at: Address, class: u32) {
    space.registers.insert((at, 0), 0x0100_1234);
    space.registers.insert((at, 8), class << 8);
    space.registers.insert((at, 0x0c), 0);
}

/// A root port, its flags saying how it differs from a good one. `pch` if it
/// lays ACS out as the 100 series does.
fn root_port(space: &mut Space, n: u8, input: &mut Input) -> bool {
    let at = port_at(n);
    let (flags, more, acs) = (input.byte(), input.byte(), input.byte());
    let pch = flags & 1 != 0;
    // An ID of the series with its layout, or another with the standard's; now
    // and then not, and then the register at 8 takes nothing.
    let listed = pch != (flags & 0x80 != 0 && more & 1 != 0);
    let device: u32 = if listed { 0xa110 + u32::from(n) } else { 0x43b8 };
    space.registers.insert((at, 0), device << 16 | 0x8086);
    space.registers.insert((at, 8), 0x06_0400 << 8);
    space.registers.insert((at, 0x0c), u32::from(n == 0 && more & 2 == 0 || more & 4 != 0) << 23 | 1 << 16);
    let bus = if more & 8 != 0 { 0 } else { u32::from(n) + 1 };
    let top = bus + u32::from(more & 0x10 != 0);
    space.registers.insert((at, 0x18), top << 16 | bus << 8);
    space.registers.insert((at, 4), 0x0010_0000 | if flags & 2 != 0 { 7 } else { 3 });
    space.writable.insert((at, 4), if flags & 4 != 0 && more & 0x20 != 0 { 0x403 } else { 0x407 });
    space.registers.insert((at, 0x34), 0x40);
    let kind = if more & 0xc0 == 0xc0 { 6 } else { 4 };
    space.registers.insert((at, 0x40), (kind << 4 | 2) << 16 | 0x10 | u32::from(flags & 8 != 0) << 24);
    space.registers.insert((at, 0x54), u32::from(flags & 0x10 != 0) << 6);
    if flags & 0x20 != 0 && more & 0x40 != 0 {
        space.registers.insert((at, [0x10, 0x14][usize::from(more & 1)]), 0xfeb0_0000);
    }
    // ACS: mostly all of it.
    if acs & 3 != 0 {
        let capability = if acs & 0x80 != 0 { u32::from(acs >> 2 & 0x1f) } else { 0x1f };
        let control = if flags & 0x40 != 0 { u32::from(acs >> 2) & 0x7f & capability } else { 0 };
        let stuck = if acs & 0x40 != 0 { u32::from(flags >> 3) } else { 0 };
        space.registers.insert((at, 0x100), 0x0001_000d);
        if pch {
            space.registers.insert((at, 0x104), capability);
            space.registers.insert((at, 0x108), control);
            space.writable.insert((at, 0x108), capability & !stuck);
        } else {
            space.registers.insert((at, 0x104), control << 16 | capability);
            space.writable.insert((at, 0x104), (capability & !stuck) << 16);
        }
    }
    pch
}

/// All five bits, and nothing that undoes them, where the hardware has them.
fn redirects(space: &Space, n: u8, pch: bool) -> bool {
    let at = port_at(n);
    if space.read(at, 0x100) & 0xffff != 0x000d {
        return false;
    }
    let control = if pch { space.read(at, 0x108) } else { space.read(at, 0x104) >> 16 };
    control & 0x7f == 0x1f
}

/// The check, at the moment `function` is handed out, of it and of all out
/// before it.
fn isolated(space: &Space, out: &[Address], pch: &[bool; 8]) {
    for &function in out {
        let own = function.bus() - 1;
        let port = port_at(own);
        assert!(redirects(space, own, pch[usize::from(own)]), "{function:?} out behind a port that does not redirect");
        assert_eq!(space.read(port, 0x10) | space.read(port, 0x14), 0, "{function:?} out behind a port with a BAR");
        for n in (0..8).filter(|&n| n != own) {
            let other = port_at(n);
            if space.read(other, 0) == u32::MAX {
                continue;
            }
            assert_eq!(space.read(other, 0x0c) >> 16 & 0x7f, 1, "{function:?} out beside no bridge");
            assert!(
                redirects(space, n, pch[usize::from(n)]) || space.read(other, 4) & 4 == 0,
                "{function:?} out while port {n} is open"
            );
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let (count, which, options) = (input.byte(), input.byte(), input.byte());
    let count = count % 4 + 1;
    let mut space = Space::default();
    endpoint(&mut space, Address::new(0, 0, 0, 0).unwrap(), 0x06_0000);
    let mut pch = [false; 8];
    for n in 0..count {
        pch[usize::from(n)] = root_port(&mut space, n, &mut input);
        let what = input.byte();
        if what % 5 != 0 {
            let class = [0x01_0802, 0x02_0000, 0x0c_0330, 0x03_0000][usize::from(what) % 4];
            endpoint(&mut space, end_at(n), class);
            if what & 0x80 != 0 && what & 0x40 != 0 {
                endpoint(&mut space, Address::new(0, n + 1, 0, 3).unwrap(), class);
            }
        }
    }

    let mut functions = Vec::new();
    let ecam = Ecam::new(0, 0, 0, 12).unwrap();
    pci::enumerate(&space, &ecam, |f| functions.push(f));
    let ports = functions.iter().map(|f| (f.address, rule::port(&space, f))).collect();
    let tree = Found { functions, ports, complete: which & 0x80 == 0 };

    let words: &[u8] = match options % 8 {
        0 => b"shared-groups=off",
        1 => b"hot-plug-ports=00:1c.0,00:1c.1",
        2 => b"trusted-dma=01:00.0,02:00.0",
        _ => b"",
    };
    let config = Config::parse(words);
    // A unit of its own for the second endpoint, and reserved memory for one,
    // now and then.
    let apart = (which & 1 != 0).then(|| end_at(1));
    let reserved = (which & 6 == 6).then(|| end_at((which >> 3) % count));
    let dmar = table(apart, reserved);
    let driven = [which & 0x20 == 0, which & 0x40 == 0];
    let machine = if which & 0x10 != 0 && which & 8 != 0 {
        Machine::None
    } else {
        Machine::Units { dmar: &dmar, driven: &driven[..dmar.units().len()], remapping: which & 4 == 0 }
    };

    let mut device = tree
        .functions
        .iter()
        .find(|f| f.address.device() == 0x1c)
        .and_then(|f| Device::read(&space, &tree, f.address));
    let endpoints: Vec<Function> = tree.functions.iter().filter(|f| f.parent.is_some()).copied().collect();
    for function in &tree.functions {
        let answer = ports::verdict(function, machine, &config, &tree, device.as_ref());
        let was = rule::verdict(function, machine, &config, &tree);
        if !config.shared_groups() || matches!(was, Verdict::Confined { .. } | Verdict::Trusted) {
            assert_eq!(answer, Answer::Alone(was));
        }
    }
    let Some(device) = device.as_mut() else {
        return;
    };
    if endpoints.is_empty() {
        return;
    }
    // Which ports were found, at boot, without the means to redirect: they
    // are closed, so nothing behind them may be in use by firmware.
    let closed: Vec<u8> = (0..count)
        .filter(|&n| {
            let at = port_at(n);
            let capability = space.read(at, 0x104) & 0x1f;
            space.read(at, 0x100) & 0xffff != 0x000d || capability != 0x1f
        })
        .collect();

    let mut out: Vec<Address> = Vec::new();
    let mut changed = false;
    for _ in 0..16 {
        let step = input.byte();
        if step & 0x80 != 0 {
            let at = if step & 0x40 != 0 { end_at(step & 3) } else { port_at(step & 7) };
            match step >> 2 & 3 {
                0 => space.registers.retain(|&(a, _), _| a != at),
                1 if at.bus() != 0 => endpoint(&mut space, at, 0x02_0000),
                1 => {
                    root_port(&mut space, at.function(), &mut input);
                }
                // One switch: bus mastering, or an ACS bit where this port
                // has its control.
                2 => {
                    let (offset, bit) = if step & 0x20 == 0 {
                        (4, 4)
                    } else if pch[usize::from(at.function())] {
                        (0x108, 1 << 2)
                    } else {
                        (0x104, 1 << 18)
                    };
                    let old = space.read(at, offset);
                    if space.read(at, 0) != u32::MAX {
                        space.registers.insert((at, offset), old ^ bit);
                    }
                }
                _ => {
                    let offset = OFFSETS[usize::from(input.byte()) % OFFSETS.len()];
                    let value = if step & 0x20 != 0 { input.word() } else { u32::from(input.byte()) };
                    if space.read(at, 0) != u32::MAX {
                        space.registers.insert((at, offset), value);
                    }
                }
            }
            continue;
        }
        let function = endpoints[usize::from(step >> 1) % endpoints.len()];
        space.writes.clear();
        let done = if step & 1 != 0 {
            ports::attach(&space, &function, &tree, device)
        } else {
            ports::claim(&mut space, &function, machine, &config, &tree, device)
        };
        for &(at, offset) in &space.writes {
            assert!((at.bus(), at.device()) == (0, 0x1c), "written at {at:?}");
            let listed = space.read(at, 0) >> 16 >= 0xa110 && space.read(at, 0) >> 16 < 0xa118;
            assert!(offset == 4 || offset == 0x104 || offset == 0x108 && listed, "{at:?} {offset:#x}");
        }
        if done == Err(Refusal::Changed) {
            changed = true;
        }
        if done.is_ok() {
            assert!(!changed, "handed out after the device changed");
            assert!(config.shared_groups());
            assert!(tree.complete);
            let Machine::Units { driven, .. } = machine else {
                panic!("out without a unit");
            };
            let unit = usize::from(apart == Some(function.address));
            assert!(driven[if apart.is_some() { 1 - unit } else { 0 }], "out under a unit not driven");
            assert_eq!(space.read(function.parent.unwrap(), 4) & 6, 6, "the port does not forward");
            if let Some(at) = reserved.filter(|&at| endpoints.iter().any(|f| f.address == at)) {
                assert!(!closed.contains(&(at.bus() - 1)), "a closed port with firmware's device behind it");
                assert_ne!(at, function.address);
            }
            if !out.contains(&function.address) {
                out.push(function.address);
            }
            // An attach vouches for its own function and the ports of all.
            isolated(&space, &out, &pch);
        }
    }
});

/// One unit for everything but `apart`, which has its own, with reserved
/// memory for `reserved`.
fn table(apart: Option<Address>, reserved: Option<Address>) -> Dmar {
    fn structure(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_le_bytes().to_vec();
        bytes.extend((4 + body.len() as u16).to_le_bytes());
        bytes.extend(body);
        bytes
    }
    let scope = |a: Address| [1, 8, 0, 0, 0, a.bus(), a.device(), a.function()];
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
    if let Some(a) = apart {
        bytes.extend(unit(0, 0xfed9_0000, &scope(a)));
    }
    bytes.extend(unit(1, 0xfed9_1000, &[]));
    if let Some(a) = reserved {
        let mut body = vec![0, 0, 0, 0];
        body.extend(0x9c00_0000u64.to_le_bytes());
        body.extend(0x9c0f_ffffu64.to_le_bytes());
        body.extend(scope(a));
        bytes.extend(structure(1, &body));
    }
    let length = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&length.to_le_bytes());
    bytes[9] = bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)).wrapping_neg();
    Dmar::parse(&bytes).expect("a table")
}
