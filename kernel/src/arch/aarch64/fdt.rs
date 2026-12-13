//! Just enough of the flattened device tree format to find the RAM.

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

/// The first range of the root's `memory` node, assuming two address and two
/// size cells as QEMU `virt` uses. `None` if `data` is not such a tree.
pub fn memory(data: &[u8]) -> Option<(usize, usize)> {
    if data.len() < 40 || word(data, 0) != MAGIC {
        return None;
    }
    let mut offset = word(data, 8) as usize;
    let strings = word(data, 12) as usize;
    let (mut depth, mut in_memory) = (0, false);
    while offset + 4 <= data.len() {
        let token = word(data, offset);
        offset += 4;
        match token {
            BEGIN_NODE => {
                let name = string(data, offset);
                depth += 1;
                in_memory = depth == 2 && name.starts_with(b"memory@");
                offset = (offset + name.len() + 1).next_multiple_of(4);
            }
            END_NODE => {
                depth -= 1;
                in_memory = false;
            }
            PROPERTY => {
                let length = word(data, offset) as usize;
                let name = string(data, strings + word(data, offset + 4) as usize);
                offset += 8;
                if in_memory && name == b"reg" && length >= 16 {
                    let pair = |at| {
                        (u64::from(word(data, at)) << 32 | u64::from(word(data, at + 4))) as usize
                    };
                    return Some((pair(offset), pair(offset + 8)));
                }
                offset = (offset + length).next_multiple_of(4);
            }
            NOP => {}
            _ => break,
        }
    }
    None
}
