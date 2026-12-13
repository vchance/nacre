//! The 64-byte descriptor that fills both rings.

/// One request or completion. A request is one descriptor, and small payloads
/// travel in `inline`, so most calls need no buffer at all.
///
/// Layout, little-endian: opcode (4 bytes), flags (4), tag (8), pool (4),
/// length (4), offset (8), then four inline words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Descriptor {
    pub opcode: u32,
    pub flags: u32,
    /// The submitter's, echoed in the completion.
    pub tag: u64,
    /// Which buffer pool `offset` and `length` are in.
    pub pool: u32,
    pub length: u32,
    pub offset: u64,
    pub inline: [u64; 4],
}

pub const SIZE: usize = 64;

impl Descriptor {
    pub(crate) fn from_words(w: [u64; 8]) -> Descriptor {
        Descriptor {
            opcode: w[0] as u32,
            flags: (w[0] >> 32) as u32,
            tag: w[1],
            pool: w[2] as u32,
            length: (w[2] >> 32) as u32,
            offset: w[3],
            inline: [w[4], w[5], w[6], w[7]],
        }
    }

    pub(crate) fn to_words(self) -> [u64; 8] {
        [
            self.opcode as u64 | (self.flags as u64) << 32,
            self.tag,
            self.pool as u64 | (self.length as u64) << 32,
            self.offset,
            self.inline[0],
            self.inline[1],
            self.inline[2],
            self.inline[3],
        ]
    }
}
