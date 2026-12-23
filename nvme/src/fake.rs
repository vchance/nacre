//! A controller in memory, for the host tests: registers, the queue memory and
//! enough of the commands.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

use crate::controller::{Hw, PAGE, QUEUE_PAGES};

const IOVA: u64 = 0x1000_0000;

pub struct Fake {
    pub cc: u32,
    pub csts: u32,
    memory: Vec<u8>,
    clock: u64,
    queues: [FakeQueue; 2],
    asq: u64,
    acq: u64,
    pub never_ready: bool,
    pub fatal_on_enable: bool,
    pub silent: bool,
    /// Time each I/O command takes, on the fake's clock.
    pub command_ns: u64,
    /// The drive answers no I/O command once this many have been sent.
    pub silent_after: Option<usize>,
    /// The drive never reports a shutdown done.
    pub shutdown_stuck: bool,
    /// After `CC.EN` is cleared, `CSTS.RDY` stays 1 for this many reads of `CSTS`.
    pub slow_disable: u32,
    /// `CSTS.RDY` never drops after `CC.EN` is cleared.
    pub never_disables: bool,
    pending_disable: Option<u32>,
    /// `CC` as last written, shutdown notification and all.
    pub shutdowns: u32,
    pub status: u16,
    pub admin_opcodes: Vec<u8>,
    /// Opcode, LBA and block count of each I/O command.
    pub io: Vec<(u8, u64, u32)>,
    /// The first entries of the PRP list at the last command that used it.
    pub list: [u64; 4],
    pub disabled_before_queues: bool,
    /// What Identify says: serial, namespace, log2 of the block, size in blocks.
    pub serial: [u8; 20],
    pub nsid: u8,
    pub lbads: u8,
    pub blocks: u64,
}

#[derive(Clone, Copy, Default)]
struct FakeQueue {
    sq: usize,
    cq: usize,
    entries: u32,
    head: u32,
    tail: u32,
    phase: u32,
}

impl Fake {
    pub fn new() -> Fake {
        Fake {
            cc: 0,
            csts: 0,
            memory: vec![0xaa; QUEUE_PAGES * PAGE],
            clock: 0,
            queues: [FakeQueue::default(); 2],
            asq: 0,
            acq: 0,
            never_ready: false,
            fatal_on_enable: false,
            silent: false,
            command_ns: 0,
            silent_after: None,
            shutdown_stuck: false,
            slow_disable: 0,
            never_disables: false,
            pending_disable: None,
            shutdowns: 0,
            status: 0,
            admin_opcodes: Vec::new(),
            io: Vec::new(),
            list: [0; 4],
            disabled_before_queues: false,
            serial: *b"FAKE                ",
            nsid: 1,
            lbads: 9,
            blocks: 4096,
        }
    }

    fn word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.memory[at..at + 4].try_into().unwrap())
    }

    fn run(&mut self, number: usize, tail: u32) {
        let mut q = self.queues[number];
        while q.head != tail && !self.silent && !(number == 1 && self.silent_after.is_some_and(|n| self.io.len() >= n)) {
            let at = q.sq + q.head as usize * 64;
            let words: [u32; 16] = core::array::from_fn(|i| self.word(at + i * 4));
            q.head = (q.head + 1) % q.entries;
            let opcode = words[0] as u8;
            if number == 0 {
                self.admin(opcode, &words);
            } else {
                let lba = u64::from(words[10]) | u64::from(words[11]) << 32;
                let count = (words[12] & 0xffff) + 1;
                self.clock += self.command_ns;
                self.io.push((opcode, lba, count));
                if words[8] as usize == IOVA as usize + 4 * PAGE {
                    self.list = core::array::from_fn(|i| {
                        u64::from(self.word(4 * PAGE + i * 8)) | u64::from(self.word(4 * PAGE + i * 8 + 4)) << 32
                    });
                }
            }
            let status = if number == 1 { self.status } else { 0 };
            let entry = q.cq + q.tail as usize * 16;
            self.memory[entry..entry + 12].fill(0);
            let last = words[0] >> 16 | q.phase << 16 | u32::from(status) << 17;
            self.memory[entry + 12..entry + 16].copy_from_slice(&last.to_le_bytes());
            q.tail = (q.tail + 1) % q.entries;
            if q.tail == 0 {
                q.phase ^= 1;
            }
        }
        self.queues[number] = q;
    }

    fn admin(&mut self, opcode: u8, words: &[u32; 16]) {
        self.admin_opcodes.push(opcode);
        let data = (u64::from(words[6]).wrapping_sub(IOVA)) as usize;
        match (opcode, words[10] & 0xffff) {
            (0x06, cns) => {
                let page = &mut self.memory[data..data + PAGE];
                page.fill(0);
                match cns {
                    0 => {
                        page[..8].copy_from_slice(&self.blocks.to_le_bytes());
                        page[130] = self.lbads;
                    }
                    1 => {
                        page[4..24].copy_from_slice(&self.serial);
                        page[77] = 3;
                        page[525] = 1;
                    }
                    _ => page[0] = self.nsid,
                }
            }
            (0x05, _) => self.queues[1] = FakeQueue {
                cq: data,
                entries: (words[10] >> 16) + 1,
                phase: 1,
                ..self.queues[1]
            },
            (0x01, _) => self.queues[1].sq = data,
            _ => {}
        }
    }
}

impl Hw for Fake {
    fn read32(&mut self, offset: usize) -> u32 {
        match offset {
            // MQES 63, TO 2 (1 s), the NVM command set.
            0x00 => 63 | 2 << 24,
            0x04 => 1 << 5,
            0x14 => self.cc,
            0x1c => {
                if let Some(left) = self.pending_disable {
                    if left == 0 {
                        self.pending_disable = None;
                        self.csts &= !1;
                    } else {
                        self.pending_disable = Some(left - 1);
                    }
                }
                self.csts
            }
            _ => 0,
        }
    }

    fn write32(&mut self, offset: usize, value: u32) {
        match offset {
            0x14 => {
                let was = self.cc & 1;
                self.cc = value;
                if value >> 14 & 3 == 1 {
                    self.shutdowns += 1;
                    if !self.shutdown_stuck {
                        self.csts = self.csts & !(3 << 2) | 2 << 2;
                    }
                }
                if was == 0 && value & 1 == 1 {
                    if self.fatal_on_enable {
                        self.csts = 2;
                    } else if !self.never_ready {
                        self.csts = 1;
                    }
                    let entries = 16;
                    self.queues[0] = FakeQueue {
                        sq: (self.asq - IOVA) as usize,
                        cq: (self.acq - IOVA) as usize,
                        entries,
                        phase: 1,
                        ..FakeQueue::default()
                    };
                    self.queues[1] = FakeQueue::default();
                } else if value & 1 == 0 {
                    if self.never_disables && self.csts & 1 != 0 {
                        // RDY stays.
                    } else if self.slow_disable > 0 && self.csts & 1 != 0 {
                        self.pending_disable = Some(self.slow_disable);
                    } else {
                        self.csts = 0;
                    }
                }
            }
            0x28 => {
                self.disabled_before_queues = self.cc & 1 == 0 && self.csts & 1 == 0;
                self.asq = u64::from(value);
            }
            0x30 => self.acq = u64::from(value),
            0x1000 => self.run(0, value),
            0x1008 => self.run(1, value),
            _ => {}
        }
    }

    fn load(&mut self, at: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.memory[at..at + out.len()]);
    }

    fn store(&mut self, at: usize, bytes: &[u8]) {
        self.memory[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn now(&mut self) -> u64 {
        self.clock
    }

    fn idle(&mut self, _deadline: u64, turn: u32) {
        self.clock += 1_000_000 << turn.min(10);
    }
}
