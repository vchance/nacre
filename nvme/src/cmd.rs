//! Submission and completion entries (NVMe Base 2.0 section 3.3.3, NVM
//! Command Set 1.0 section 3.2).
//!
//! Admin and I/O entries are different types: opcode `01h` is Create I/O SQ in
//! one and Write in the other.

/// Admin opcodes this driver sends.
pub(crate) mod admin {
    pub const CREATE_SQ: u8 = 0x01;
    pub const CREATE_CQ: u8 = 0x05;
    pub const IDENTIFY: u8 = 0x06;
    pub const SET_FEATURES: u8 = 0x09;
}

/// I/O opcodes this driver sends.
pub(crate) mod io {
    pub const FLUSH: u8 = 0x00;
    #[cfg(feature = "write")]
    pub const WRITE: u8 = 0x01;
    pub const READ: u8 = 0x02;
}

/// Identify's CNS values.
pub(crate) mod cns {
    pub const NAMESPACE: u32 = 0;
    pub const CONTROLLER: u32 = 1;
    pub const ACTIVE: u32 = 2;
}

/// Set Features identifier of Number of Queues.
pub(crate) const NUMBER_OF_QUEUES: u32 = 7;
/// Physically contiguous, and for a completion queue, interrupts enabled.
pub(crate) const CONTIGUOUS: u32 = 1;
pub(crate) const INTERRUPTS: u32 = 2;

macro_rules! entry {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct $name {
            pub(crate) words: [u32; 16],
        }

        impl $name {
            pub(crate) fn new(opcode: u8, nsid: u32) -> Self {
                let mut words = [0; 16];
                words[0] = u32::from(opcode);
                words[1] = nsid;
                Self { words }
            }

            /// The opcode.
            pub fn opcode(&self) -> u8 {
                self.words[0] as u8
            }

            /// The entry as the controller reads it, with command ID `cid`.
            pub(crate) fn bytes(&self, cid: u16) -> [u8; 64] {
                let mut out = [0; 64];
                for (i, word) in self.words.iter().enumerate() {
                    let word = if i == 0 { word & 0xffff | u32::from(cid) << 16 } else { *word };
                    out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
                }
                out
            }

            pub(crate) fn pointers(mut self, prp1: u64, prp2: u64) -> Self {
                self.words[6] = prp1 as u32;
                self.words[7] = (prp1 >> 32) as u32;
                self.words[8] = prp2 as u32;
                self.words[9] = (prp2 >> 32) as u32;
                self
            }
        }
    };
}

entry!(
    /// An entry of the admin submission queue.
    AdminEntry
);
entry!(
    /// An entry of an I/O submission queue.
    IoEntry
);

impl AdminEntry {
    pub(crate) fn identify(cns: u32, nsid: u32, buffer: u64) -> Self {
        let mut entry = Self::new(admin::IDENTIFY, nsid).pointers(buffer, 0);
        entry.words[10] = cns;
        entry
    }

    /// One submission and one completion queue.
    pub(crate) fn one_queue_pair() -> Self {
        let mut entry = Self::new(admin::SET_FEATURES, 0);
        entry.words[10] = NUMBER_OF_QUEUES;
        entry
    }

    /// Completion queue 1, on vector 0.
    pub(crate) fn create_cq(entries: u16, at: u64) -> Self {
        let mut entry = Self::new(admin::CREATE_CQ, 0).pointers(at, 0);
        entry.words[10] = 1 | u32::from(entries - 1) << 16;
        entry.words[11] = CONTIGUOUS | INTERRUPTS;
        entry
    }

    /// Submission queue 1, completing on queue 1.
    pub(crate) fn create_sq(entries: u16, at: u64) -> Self {
        let mut entry = Self::new(admin::CREATE_SQ, 0).pointers(at, 0);
        entry.words[10] = 1 | u32::from(entries - 1) << 16;
        entry.words[11] = CONTIGUOUS | 1 << 16;
        entry
    }
}

impl IoEntry {
    /// `count` blocks from `lba`; `count` is 1 to 65536.
    fn transfer(opcode: u8, nsid: u32, lba: u64, count: u32, prp1: u64, prp2: u64) -> Self {
        let mut entry = Self::new(opcode, nsid).pointers(prp1, prp2);
        entry.words[10] = lba as u32;
        entry.words[11] = (lba >> 32) as u32;
        entry.words[12] = count.wrapping_sub(1) & 0xffff;
        entry
    }

    pub(crate) fn read(nsid: u32, lba: u64, count: u32, prp1: u64, prp2: u64) -> Self {
        Self::transfer(io::READ, nsid, lba, count, prp1, prp2)
    }

    /// Only the write build has this.
    #[cfg(feature = "write")]
    pub(crate) fn write(nsid: u32, lba: u64, count: u32, prp1: u64, prp2: u64) -> Self {
        Self::transfer(io::WRITE, nsid, lba, count, prp1, prp2)
    }

    pub(crate) fn flush(nsid: u32) -> Self {
        Self::new(io::FLUSH, nsid)
    }
}

/// A completion queue entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    /// Dword 0, specific to the command.
    pub result: u32,
    /// How far the controller has read the submission queue.
    pub sq_head: u16,
    /// The submission queue the command came from.
    pub sq_id: u16,
    /// The command it completes.
    pub cid: u16,
    /// The phase tag.
    pub phase: bool,
    /// Status code and status code type; 0 is success.
    pub status: u16,
}

impl Completion {
    /// Reads the 16 bytes of an entry.
    pub fn parse(bytes: &[u8; 16]) -> Completion {
        let word = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
        let last = word(12);
        Completion {
            result: word(0),
            sq_head: word(8) as u16,
            sq_id: (word(8) >> 16) as u16,
            cid: last as u16,
            phase: last & 1 << 16 != 0,
            status: (last >> 17 & 0x7ff) as u16,
        }
    }

    /// The status code type: 2 is a media or data integrity error.
    pub fn status_type(status: u16) -> u16 {
        status >> 8 & 7
    }
}
