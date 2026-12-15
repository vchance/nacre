//! The `pci-host-ecam-generic` node of a flattened device tree: the ECAM
//! window (`reg`), its buses (`bus-range`) and the address ranges the host
//! bridge forwards to PCI (`ranges`), which BARs are assigned from.
//!
//! The `fdt` crate does not expose these properties, so this walks the tree
//! itself.

use crate::Ecam;

/// How many of a host bridge's address windows are kept.
pub const WINDOWS: usize = 8;

/// The address space a window forwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    Io,
    Memory32,
    Memory64,
}

/// A range of CPU addresses the host bridge turns into PCI addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub space: Space,
    pub prefetchable: bool,
    pub pci: u64,
    pub cpu: u64,
    pub size: u64,
}

/// A host bridge the tree describes.
#[derive(Clone, Copy, Debug)]
pub struct Host {
    pub ecam: Ecam,
    pub windows: [Option<Window>; WINDOWS],
}

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const NOP: u32 = 4;
const DEPTH: usize = 12;

#[derive(Clone, Copy)]
struct Node<'a> {
    compatible: &'a [u8],
    status: &'a [u8],
    reg: &'a [u8],
    ranges: Option<&'a [u8]>,
    bus_range: &'a [u8],
    domain: &'a [u8],
    address_cells: usize,
    size_cells: usize,
}

const EMPTY: Node<'static> = Node {
    compatible: &[],
    status: &[],
    reg: &[],
    ranges: None,
    bus_range: &[],
    domain: &[],
    // The defaults the specification gives.
    address_cells: 2,
    size_cells: 1,
};

fn word(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(offset..)?.first_chunk()?))
}

/// `count` big-endian words from `offset` as one number; `None` if they are
/// not all there or the number does not fit.
fn cells(data: &[u8], offset: usize, count: usize) -> Option<u64> {
    (0..count).try_fold(0u64, |n, i| {
        (n >> 32 == 0).then_some(())?;
        Some(n << 32 | u64::from(word(data, offset + 4 * i)?))
    })
}

/// The most cells an address or size may take. PCI addresses take three.
const CELLS: usize = 4;

/// `address`, as seen by the children of the last of `path`, as the CPU sees
/// it: each enclosing bus's `ranges` moves it towards the root.
fn translate(path: &[Node], mut address: u64) -> Option<u64> {
    for level in (1..path.len()).rev() {
        let (bus, above) = (&path[level], &path[level - 1]);
        // As in the `fdt` crate, no `ranges` is taken as the identity.
        let Some(ranges) = bus.ranges.filter(|r| !r.is_empty()) else {
            continue;
        };
        let (child, outer, length) = (bus.address_cells, above.address_cells, bus.size_cells);
        let stride = 4 * (child + outer + length);
        if stride == 0 {
            return None;
        }
        address = ranges.chunks_exact(stride).find_map(|range| {
            let start = cells(range, 0, child)?;
            let span = cells(range, 4 * (child + outer), length)?;
            let into = address.checked_sub(start)?;
            (into < span).then(|| cells(range, 4 * child, outer)?.checked_add(into))?
        })?;
    }
    Some(address)
}

/// The host bridge at the end of `path`, if it is one.
fn host(path: &[Node], count: u16) -> Option<Host> {
    let (node, parents) = path.split_last()?;
    let parent = parents.last()?;
    let generic = node
        .compatible
        .split(|&b| b == 0)
        .any(|c| c == b"pci-host-ecam-generic");
    if !generic || !matches!(node.status, b"" | b"ok\0" | b"okay\0") {
        return None;
    }
    let base = cells(node.reg, 0, parent.address_cells)?;
    let size = cells(node.reg, 4 * parent.address_cells, parent.size_cells)?;
    let base = translate(parents, base)?;
    let (first, last) = if node.bus_range.is_empty() {
        (0, 255)
    } else {
        (word(node.bus_range, 0)?, word(node.bus_range, 4)?)
    };
    let first = u8::try_from(first).ok()?;
    // Only the buses `reg` has room for. Here, unlike `MCFG`, the window
    // starts at the first bus.
    let room = u64::from(first) + (size >> 20).checked_sub(1)?.min(255);
    let last = u64::from(last).min(room).min(255) as u8;
    let segment = match word(node.domain, 0) {
        Some(domain) => u16::try_from(domain).ok()?,
        None => count,
    };
    let ecam = Ecam::new(base, segment, first, last)?;

    let mut windows = [None; WINDOWS];
    let stride = 4 * (node.address_cells + parent.address_cells + node.size_cells);
    // A PCI address is three cells: flags, then 64 bits of address.
    if let Some(ranges) = node.ranges
        && node.address_cells == 3
    {
        let found = ranges.chunks_exact(stride).filter_map(|range| {
            let flags = word(range, 0)?;
            let space = match flags >> 24 & 3 {
                1 => Space::Io,
                2 => Space::Memory32,
                3 => Space::Memory64,
                _ => return None,
            };
            let pci = cells(range, 4, 2)?;
            let cpu = translate(parents, cells(range, 12, parent.address_cells)?)?;
            let size = cells(range, 12 + 4 * parent.address_cells, node.size_cells)?;
            pci.checked_add(size)?;
            cpu.checked_add(size)?;
            (size != 0).then_some(Window {
                space,
                prefetchable: flags & 1 << 30 != 0,
                pci,
                cpu,
                size,
            })
        });
        for (slot, window) in windows.iter_mut().zip(found) {
            *slot = Some(window);
        }
    }
    Some(Host { ecam, windows })
}

/// Calls `add` with each enabled `pci-host-ecam-generic` node of the tree in
/// `data`. A host without `linux,pci-domain` takes its place in the tree's
/// order as its segment. Stops at the first thing that is not a device tree.
pub fn device_tree_hosts(data: &[u8], mut add: impl FnMut(Host)) {
    let _ = walk(data, &mut add);
}

fn walk(data: &[u8], add: &mut impl FnMut(Host)) -> Option<()> {
    if data.len() < 40 || word(data, 0)? != MAGIC {
        return None;
    }
    let mut offset = word(data, 8)? as usize;
    let strings = word(data, 12)? as usize;
    let mut path = [EMPTY; DEPTH];
    let mut depth = 0;
    // A node's properties come before its children, so it is looked at at the
    // first child or its end.
    let mut pending = false;
    let mut count = 0u16;
    loop {
        let token = word(data, offset)?;
        offset += 4;
        if matches!(token, BEGIN_NODE | END_NODE) && pending {
            pending = false;
            if let Some(found) = host(&path[..depth], count) {
                add(found);
                count = count.saturating_add(1);
            }
        }
        match token {
            BEGIN_NODE => {
                let name = data.get(offset..)?;
                let length = name.iter().position(|&b| b == 0)?;
                *path.get_mut(depth)? = EMPTY;
                depth += 1;
                pending = true;
                offset = (offset + length + 1).next_multiple_of(4);
            }
            END_NODE => depth = depth.checked_sub(1)?,
            PROPERTY => {
                let length = word(data, offset)? as usize;
                let name = strings.checked_add(word(data, offset + 4)? as usize)?;
                let name = data.get(name..)?;
                offset += 8;
                let value = data.get(offset..offset.checked_add(length)?)?;
                if pending {
                    let node = &mut path[depth - 1];
                    let is = |wanted: &[u8]| {
                        name.strip_prefix(wanted)
                            .is_some_and(|rest| rest.first() == Some(&0))
                    };
                    let cell_count = || (word(value, 0).unwrap_or(0) as usize).min(CELLS);
                    if is(b"compatible") {
                        node.compatible = value;
                    } else if is(b"status") {
                        node.status = value;
                    } else if is(b"reg") {
                        node.reg = value;
                    } else if is(b"ranges") {
                        node.ranges = Some(value);
                    } else if is(b"bus-range") {
                        node.bus_range = value;
                    } else if is(b"linux,pci-domain") {
                        node.domain = value;
                    } else if is(b"#address-cells") {
                        node.address_cells = cell_count();
                    } else if is(b"#size-cells") {
                        node.size_cells = cell_count();
                    }
                }
                offset = (offset + length).next_multiple_of(4);
            }
            NOP => {}
            _ => return Some(()),
        }
    }
}
