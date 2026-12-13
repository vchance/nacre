//! Just enough of the flattened device tree format to find the RAM and the
//! interrupt controller. Assumes two address and two size cells, as QEMU
//! `virt` uses, and ignores address translation by parent buses.

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const NOP: u32 = 4;

fn word(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn string(data: &[u8], offset: usize) -> &[u8] {
    let rest = &data[offset..];
    &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())]
}

#[derive(Clone, Copy, Default)]
struct Node<'a> {
    depth: usize,
    name: &'a [u8],
    compatible: &'a [u8],
    reg: &'a [u8],
}

impl Node<'_> {
    /// The `index`th (address, size) pair of `reg`.
    fn range(&self, index: usize) -> Option<(usize, usize)> {
        let at = index * 16;
        if self.reg.len() < at + 16 {
            return None;
        }
        let pair =
            |at| (u64::from(word(self.reg, at)) << 32 | u64::from(word(self.reg, at + 4))) as usize;
        Some((pair(at), pair(at + 8)))
    }

    fn is_compatible(&self, with: &[u8]) -> bool {
        self.compatible.split(|&b| b == 0).any(|c| c == with)
    }
}

/// Calls `visit` with each node once its properties are read, until it
/// returns `Some`. `None` if `data` is not a device tree or nothing matched.
fn find<'a, T>(data: &'a [u8], mut visit: impl FnMut(&Node<'a>) -> Option<T>) -> Option<T> {
    if data.len() < 40 || word(data, 0) != MAGIC {
        return None;
    }
    let mut offset = word(data, 8) as usize;
    let strings = word(data, 12) as usize;
    let mut depth = 0;
    // The node whose properties are being read; they come before its children.
    let mut current: Option<Node<'a>> = None;
    while offset + 4 <= data.len() {
        let token = word(data, offset);
        offset += 4;
        if matches!(token, BEGIN_NODE | END_NODE) {
            if let Some(node) = current.take() {
                if let Some(found) = visit(&node) {
                    return Some(found);
                }
            }
        }
        match token {
            BEGIN_NODE => {
                let name = string(data, offset);
                depth += 1;
                current = Some(Node {
                    depth,
                    name,
                    ..Node::default()
                });
                offset = (offset + name.len() + 1).next_multiple_of(4);
            }
            END_NODE => depth -= 1,
            PROPERTY => {
                let length = word(data, offset) as usize;
                let name = string(data, strings + word(data, offset + 4) as usize);
                offset += 8;
                let value = data.get(offset..offset + length)?;
                if let Some(node) = current.as_mut() {
                    match name {
                        b"compatible" => node.compatible = value,
                        b"reg" => node.reg = value,
                        _ => {}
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

/// The first range of the root's `memory` node.
pub fn memory(data: &[u8]) -> Option<(usize, usize)> {
    find(data, |node| {
        (node.depth == 2 && node.name.starts_with(b"memory@"))
            .then(|| node.range(0))
            .flatten()
    })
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
    find(data, |node| {
        if node.is_compatible(b"arm,gic-v3") {
            Some(Gic::V3 {
                distributor: node.range(0)?.0,
                redistributors: node.range(1)?,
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
                distributor: node.range(0)?.0,
                cpu_interface: node.range(1)?.0,
            })
        } else {
            None
        }
    })
}
