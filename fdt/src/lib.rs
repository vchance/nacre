//! Just enough of the flattened device tree format to find what the kernel
//! and the root task need: RAM, what to keep out of it, the console, the interrupt controller
//! and how to start the other cores. It follows `#address-cells`,
//! `#size-cells` and `ranges`, so a device's address is the CPU's view of it
//! whether the tree is QEMU's or a Raspberry Pi's, whose devices sit behind a
//! bus that moves them.
#![no_std]
#![forbid(unsafe_code)]

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const NOP: u32 = 4;
/// How deep the tree may nest. Real trees are under eight.
const DEPTH: usize = 12;

fn word(data: &[u8], offset: usize) -> u32 {
    data.get(offset..offset + 4)
        .map_or(0, |w| u32::from_be_bytes([w[0], w[1], w[2], w[3]]))
}

/// `count` consecutive big-endian words from `offset`, as one number.
fn cells(data: &[u8], offset: usize, count: usize) -> u64 {
    (0..count.min(2)).fold(0, |n, i| n << 32 | u64::from(word(data, offset + 4 * i)))
}

/// A string property's value, without its terminator.
fn text(value: &[u8]) -> &[u8] {
    &value[..value.iter().position(|&b| b == 0).unwrap_or(value.len())]
}

fn string(data: &[u8], offset: usize) -> &[u8] {
    text(data.get(offset..).unwrap_or(&[]))
}

/// The properties of one node that the kernel reads.
#[derive(Clone, Copy)]
struct Node<'a> {
    name: &'a [u8],
    compatible: &'a [u8],
    device_type: &'a [u8],
    reg: &'a [u8],
    /// `None` if the node has no `ranges`; empty if it maps addresses to
    /// themselves.
    ranges: Option<&'a [u8]>,
    enable_method: &'a [u8],
    release: &'a [u8],
    method: &'a [u8],
    interrupts: &'a [u8],
    /// Empty if the node has no `status`.
    status: &'a [u8],
    /// The property the search asked for by name.
    keyed: &'a [u8],
    /// For this node's children.
    address_cells: usize,
    size_cells: usize,
}

impl Default for Node<'_> {
    fn default() -> Self {
        Node {
            name: &[],
            compatible: &[],
            device_type: &[],
            reg: &[],
            ranges: None,
            enable_method: &[],
            release: &[],
            method: &[],
            interrupts: &[],
            status: &[],
            keyed: &[],
            // The defaults the specification gives.
            address_cells: 2,
            size_cells: 1,
        }
    }
}

impl Node<'_> {
    fn is_compatible(&self, with: &[u8]) -> bool {
        self.compatible.split(|&b| b == 0).any(|c| c == with)
    }

    /// Whether the node's `status` lets it be used: absent, "okay" or "ok"
    /// (Devicetree Specification, section 2.3.4). "disabled", "reserved",
    /// "fail" and anything else do not.
    fn usable(&self) -> bool {
        matches!(self.status, b"" | b"okay" | b"ok")
    }
}

/// The `index`th (address, size) pair of `reg` in a node whose parent uses
/// these cell counts.
fn pair(reg: &[u8], index: usize, address: usize, size: usize) -> Option<(u64, u64)> {
    let stride = 4 * (address + size);
    let at = index * stride;
    (stride > 0 && reg.len() >= at + stride)
        .then(|| (cells(reg, at, address), cells(reg, at + 4 * address, size)))
}

/// The `index`th range of the node last in `path`, as the CPU addresses it:
/// each enclosing bus's `ranges` moves it towards the root.
fn mmio(path: &[Node], index: usize) -> Option<(usize, usize)> {
    let (node, parents) = path.split_last()?;
    let parent = parents.last()?;
    let (mut address, size) = pair(node.reg, index, parent.address_cells, parent.size_cells)?;
    for level in (1..parents.len()).rev() {
        let bus = &parents[level];
        let above = &parents[level - 1];
        let Some(ranges) = bus.ranges.filter(|r| !r.is_empty()) else {
            continue;
        };
        let (child, outer, length) = (bus.address_cells, above.address_cells, bus.size_cells);
        let stride = 4 * (child + outer + length);
        if stride == 0 {
            return None;
        }
        let moved = (0..ranges.len() / stride).find_map(|i| {
            let at = i * stride;
            let start = cells(ranges, at, child);
            let span = cells(ranges, at + 4 * (child + outer), length);
            (start <= address && address - start < span)
                .then(|| cells(ranges, at + 4 * child, outer).checked_add(address - start))
                .flatten()
        });
        address = moved?;
    }
    Some((address as usize, size as usize))
}

/// Calls `visit` with each node, as the path of nodes from the root, once its
/// properties are read, until it returns `Some`. `key` names one more
/// property to read into `keyed`. `None` if `data` is not a device tree or
/// nothing matched.
fn find<'a, T>(
    data: &'a [u8],
    key: &[u8],
    mut visit: impl FnMut(&[Node<'a>]) -> Option<T>,
) -> Option<T> {
    if data.len() < 40 || word(data, 0) != MAGIC {
        return None;
    }
    let mut offset = word(data, 8) as usize;
    let strings = word(data, 12) as usize;
    let mut path = [Node::default(); DEPTH];
    let mut depth = 0;
    // Whether the innermost node has not been visited: its properties come
    // before its children, so it is visited at the first child or the end.
    let mut pending = false;
    while offset + 4 <= data.len() {
        let token = word(data, offset);
        offset += 4;
        if matches!(token, BEGIN_NODE | END_NODE) && pending {
            pending = false;
            if let Some(found) = visit(&path[..depth]) {
                return Some(found);
            }
        }
        match token {
            BEGIN_NODE => {
                let name = string(data, offset);
                if depth == DEPTH {
                    return None;
                }
                path[depth] = Node {
                    name,
                    ..Node::default()
                };
                depth += 1;
                pending = true;
                offset = (offset + name.len() + 1).next_multiple_of(4);
            }
            END_NODE => depth = depth.checked_sub(1)?,
            PROPERTY => {
                let length = word(data, offset) as usize;
                let name = string(data, strings + word(data, offset + 4) as usize);
                offset += 8;
                let value = data.get(offset..offset.checked_add(length)?)?;
                if pending {
                    let node = &mut path[depth - 1];
                    match name {
                        b"compatible" => node.compatible = value,
                        b"device_type" => node.device_type = text(value),
                        b"reg" => node.reg = value,
                        b"ranges" => node.ranges = Some(value),
                        b"enable-method" => node.enable_method = text(value),
                        b"cpu-release-addr" => node.release = value,
                        b"method" => node.method = text(value),
                        b"interrupts" => node.interrupts = value,
                        b"status" => node.status = text(value),
                        b"#address-cells" => node.address_cells = word(value, 0) as usize,
                        b"#size-cells" => node.size_cells = word(value, 0) as usize,
                        _ => {}
                    }
                    if name == key {
                        node.keyed = value;
                    }
                }
                offset = (offset + length).next_multiple_of(4);
            }
            NOP => {}
            _ => break,
        }
    }
    None
}

/// Whether `path` names the last of `nodes`, as `/soc/serial@7e201000` does.
fn is_at(nodes: &[Node], path: &[u8]) -> bool {
    let mut wanted = path.split(|&b| b == b'/').filter(|part| !part.is_empty());
    for node in nodes.iter().skip(1) {
        if wanted.next() != Some(node.name) {
            return false;
        }
    }
    wanted.next().is_none()
}

/// How much of a tree `size` needs to see.
pub const HEADER: usize = 8;

/// The size of the device tree that starts with `header`, if it is one.
pub fn size(header: &[u8]) -> Option<usize> {
    (header.len() >= HEADER && word(header, 0) == MAGIC).then(|| word(header, 4) as usize)
}

/// The console's PL011 as `uart` finds it, and its interrupt: the GIC number
/// of the first shared interrupt it names. What a serial driver needs.
pub fn console_uart(data: &[u8]) -> Option<(usize, u32)> {
    let base = uart(data)?;
    let mut line = None;
    devices(data, &[b"arm,pl011"], |start, _, interrupts| {
        if start == base && line.is_none() {
            line = shared_interrupts(interrupts).next();
        }
    });
    Some((base, line?))
}

/// The GIC interrupt numbers of an `interrupts` property of three cells each:
/// type, number, flags. Only shared interrupts (type 0): the others belong to
/// one core.
pub fn shared_interrupts(interrupts: &[u8]) -> impl Iterator<Item = u32> + '_ {
    interrupts.chunks_exact(12).filter_map(|cells| {
        let kind = u32::from_be_bytes([cells[0], cells[1], cells[2], cells[3]]);
        let number = u32::from_be_bytes([cells[4], cells[5], cells[6], cells[7]]);
        (kind == 0).then_some(number.checked_add(32)?)
    })
}

/// Calls `add` with the start and size of each range of RAM.
pub fn memory(data: &[u8], mut add: impl FnMut(usize, usize)) {
    find(data, b"", |path| {
        if let [root, node] = path
            && node.device_type == b"memory"
        {
            let mut index = 0;
            while let Some((start, size)) =
                pair(node.reg, index, root.address_cells, root.size_cells)
            {
                add(start as usize, size as usize);
                index += 1;
            }
        }
        None::<()>
    });
}

/// Calls `add` with the start and size of each range the tree asks to keep
/// out of use: its reservation list, and the children of `/reserved-memory`.
pub fn reserved(data: &[u8], mut add: impl FnMut(usize, usize)) {
    if word(data, 0) != MAGIC {
        return;
    }
    let mut at = word(data, 16) as usize;
    while at + 16 <= data.len() {
        let (start, size) = (cells(data, at, 2), cells(data, at + 8, 2));
        if size == 0 {
            break;
        }
        add(start as usize, size as usize);
        at += 16;
    }
    find(data, b"", |path| {
        if let [_, region, node] = path
            && region.name == b"reserved-memory"
        {
            let mut index = 0;
            while let Some((start, size)) =
                pair(node.reg, index, region.address_cells, region.size_cells)
            {
                add(start as usize, size as usize);
                index += 1;
            }
        }
        None::<()>
    });
}

/// The PL011 the tree names as the console, by `/chosen/stdout-path`, which
/// may be a path or an alias; failing that, the first PL011 there is.
pub fn uart(data: &[u8]) -> Option<usize> {
    let pl011 = |path: &[Node]| {
        let node = path.last()?;
        node.is_compatible(b"arm,pl011").then(|| mmio(path, 0))?
    };
    let stdout = find(data, b"stdout-path", |path| {
        let node = path.last()?;
        (path.len() == 2 && node.name == b"chosen" && !node.keyed.is_empty())
            .then(|| text(node.keyed))
    });
    let named = stdout.and_then(|stdout| {
        let name = stdout.split(|&b| b == b':').next()?;
        let path = if name.first() == Some(&b'/') {
            name
        } else {
            find(data, name, |path| {
                let node = path.last()?;
                (path.len() == 2 && node.name == b"aliases" && !node.keyed.is_empty())
                    .then(|| text(node.keyed))
            })?
        };
        find(data, b"", |nodes| {
            is_at(nodes, path).then(|| pl011(nodes)).flatten()
        })
    });
    named
        .or_else(|| find(data, b"", pl011))
        .map(|(address, _)| address)
}

/// Calls `visit` with the address and size of the first register range of
/// each device compatible with one of `compatible`, and its `interrupts`
/// property. Whatever the nodes' `status`: see `usable_devices`.
pub fn devices(data: &[u8], compatible: &[&[u8]], visit: impl FnMut(usize, usize, &[u8])) {
    matching(data, compatible, false, visit);
}

/// As `devices`, leaving out a device whose node, or a node above it, has a
/// `status` that says it is not to be used ("disabled" and the rest): for a
/// device the kernel itself is about to touch.
pub fn usable_devices(data: &[u8], compatible: &[&[u8]], visit: impl FnMut(usize, usize, &[u8])) {
    matching(data, compatible, true, visit);
}

fn matching(data: &[u8], compatible: &[&[u8]], only_usable: bool, mut visit: impl FnMut(usize, usize, &[u8])) {
    find(data, b"", |path| {
        let node = path.last()?;
        if compatible.iter().any(|c| node.is_compatible(c))
            && (!only_usable || path.iter().all(Node::usable))
            && let Some((start, size)) = mmio(path, 0)
        {
            visit(start, size, node.interrupts);
        }
        None::<()>
    });
}

#[derive(Clone, Copy, Debug)]
pub enum Gic {
    /// Distributor and CPU interface.
    V2 {
        distributor: usize,
        cpu_interface: usize,
    },
    /// Distributor, and the region holding every core's redistributor.
    V3 {
        distributor: usize,
        redistributors: (usize, usize),
    },
}

pub fn gic(data: &[u8]) -> Option<Gic> {
    find(data, b"", |path| {
        let node = path.last()?;
        if node.is_compatible(b"arm,gic-v3") {
            Some(Gic::V3 {
                distributor: mmio(path, 0)?.0,
                redistributors: mmio(path, 1)?,
            })
        } else if [
            &b"arm,cortex-a15-gic"[..],
            b"arm,gic-400",
            b"arm,cortex-a9-gic",
        ]
        .iter()
        .any(|c| node.is_compatible(c))
        {
            Some(Gic::V2 {
                distributor: mmio(path, 0)?.0,
                cpu_interface: mmio(path, 1)?.0,
            })
        } else {
            None
        }
    })
}

/// Whether `start` for `size` bytes and `other` for `other_size` bytes share a
/// byte, a range that wraps the address space counting as sharing with all.
pub fn ranges_meet(start: usize, size: usize, other: usize, other_size: usize) -> bool {
    match (start.checked_add(size), other.checked_add(other_size)) {
        (Some(end), Some(other_end)) => start < other_end && other < end,
        _ => true,
    }
}

/// Calls `add` with each region of GICv3 redistributors: a machine with more
/// cores than one region holds has more than one.
pub fn redistributors(data: &[u8], mut add: impl FnMut(usize, usize)) {
    find(data, b"#redistributor-regions", |path| {
        let node = path.last()?;
        node.is_compatible(b"arm,gic-v3").then(|| {
            // The tree's word, bounded by what it can hold: each region is a
            // pair of `reg` of 8 bytes at least (one cell each), and the bound
            // allows twice that.
            let count = if node.keyed.len() >= 4 {
                (word(node.keyed, 0) as usize).min(data.len() / 16)
            } else {
                1
            };
            // The first pair of `reg` is the distributor.
            for index in 1..=count {
                if let Some((start, size)) = mmio(path, index) {
                    add(start, size);
                }
            }
        })
    });
}

/// How a core is started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// Firmware call `CPU_ON`.
    Psci,
    /// Write the entry address where the core waits, and send an event.
    SpinTable(usize),
}

/// Calls `add` with each core's affinity (its `reg`) and how to start it.
pub fn cpus(data: &[u8], mut add: impl FnMut(u64, Start)) {
    find(data, b"", |path| {
        if let [_, cpus, node] = path
            && cpus.name == b"cpus"
            && node.device_type == b"cpu"
        {
            let affinity = cells(node.reg, 0, cpus.address_cells);
            let start = if node.enable_method == b"spin-table" {
                Start::SpinTable(cells(node.release, 0, node.release.len() / 4) as usize)
            } else {
                Start::Psci
            };
            add(affinity, start);
        }
        None::<()>
    });
}

/// Whether PSCI calls use `smc` rather than `hvc`, if the tree has PSCI.
pub fn psci_smc(data: &[u8]) -> Option<bool> {
    find(data, b"", |path| {
        let node = path.last()?;
        (path.len() == 2 && node.name == b"psci").then_some(node.method == b"smc")
    })
}

/// The value of property `name` of `/chosen`, if it has one that is not
/// empty: where a boot loader leaves `rng-seed` and `kaslr-seed`. The slice
/// is part of `data`, so its place in the tree can be found from it.
pub fn chosen<'a>(data: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    find(data, name, |path| {
        let node = path.last()?;
        (path.len() == 2 && node.name == b"chosen" && !node.keyed.is_empty()).then_some(node.keyed)
    })
}

/// Removes every property `name` of `/chosen` that has a value, and says how
/// many there were: for a seed the kernel has taken, which nobody given the
/// tree after it may read, and which must not look like a seed if the tree is
/// ever presented again. The whole property (its token, length, name and
/// value) is overwritten with no-op tokens, as Linux does with
/// `fdt_nop_property`: the value is gone from the blob, the tree's size and
/// every other offset are as they were, and a parser skips the gap. (Zeroing
/// the value in place would leave a property that reads as a seed of
/// zeroes.) The name stays in the strings block, where it names nothing.
pub fn remove_chosen(data: &mut [u8], name: &[u8]) -> usize {
    let mut removed = 0;
    loop {
        let Some(value) = chosen(data, name) else {
            return removed;
        };
        // The value follows the token, the length and the name's offset, and
        // is padded to a word.
        let at = value.as_ptr() as usize - data.as_ptr() as usize;
        let end = (at + value.len()).next_multiple_of(4).min(data.len());
        let Some(property) = at.checked_sub(12).and_then(|start| data.get_mut(start..end)) else {
            return removed;
        };
        let mut words = property.chunks_exact_mut(4);
        for word in &mut words {
            word.copy_from_slice(&NOP.to_be_bytes());
        }
        // A tree cut short in the padding: no token fits, and no seed stays.
        words.into_remainder().fill(0);
        removed += 1;
    }
}
