//! A controller in memory, for the host tests: registers, the queue memory and
//! enough of the commands.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

use crate::controller::{Hw, PAGE, QUEUE_PAGES};

/// A small seeded generator (xorshift).
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Random {
        Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 16) % limit as u64) as usize
    }
}

/// What goes wrong with one I/O command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Its completion is written twice.
    Twice,
    /// Its completion has this command id instead.
    Id(u16),
    /// Its completion names this submission queue.
    Queue(u16),
    /// Its completion says the queue was read this far.
    Head(u16),
    /// It is never completed.
    Drop,
    /// It fails with this status.
    Status(u16),
}

/// An I/O command fetched and not completed.
struct Pending {
    /// Its place in `Fake::io`.
    number: usize,
    words: [u32; 16],
}

const IOVA: u64 = 0x1000_0000;

pub struct Fake {
    pub cc: u32,
    pub csts: u32,
    /// `CAP.MQES`: the largest queue, less one.
    pub mqes: u32,
    aqa: u32,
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
    /// How far the clock goes on each time it is read.
    pub tick: u64,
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
    /// With a generator, I/O commands complete while the driver idles, some at
    /// a time, in any order. Without, at the doorbell and in order.
    pub reorder: Option<Random>,
    pending: Vec<Pending>,
    /// What goes wrong with the I/O command of this number.
    pub fault: Option<(usize, Fault)>,
    /// The pages each I/O command moved, by its number, as its pointers and
    /// its list said when it completed.
    pub pages: Vec<Vec<u64>>,
    /// The numbers of the I/O commands in the order they completed.
    pub completed: Vec<usize>,
    /// Values written to the I/O submission doorbell.
    pub tails: Vec<u32>,
    /// The most I/O commands held at once.
    pub deepest: usize,
    /// How far the driver has read the I/O completion queue.
    io_seen: u32,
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
            mqes: 63,
            aqa: 0,
            memory: vec![0xaa; QUEUE_PAGES * PAGE],
            clock: 0,
            queues: [FakeQueue::default(); 2],
            asq: 0,
            acq: 0,
            never_ready: false,
            fatal_on_enable: false,
            silent: false,
            command_ns: 0,
            tick: 0,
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
            reorder: None,
            pending: Vec::new(),
            fault: None,
            pages: Vec::new(),
            completed: Vec::new(),
            tails: Vec::new(),
            deepest: 0,
            io_seen: 0,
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
            self.queues[number] = q;
            if number == 0 {
                self.admin(opcode, &words);
                self.complete(0, (words[0] >> 16) as u16, 0, q.head as u16, 0);
            } else {
                assert!(opcode != 0 || self.pending.is_empty(), "a Flush beside another command");
                assert!(self.pending.iter().all(|p| p.words[0] >> 16 != words[0] >> 16), "two commands with one id");
                let lba = u64::from(words[10]) | u64::from(words[11]) << 32;
                let count = (words[12] & 0xffff) + 1;
                self.clock += self.command_ns;
                self.pending.push(Pending { number: self.io.len(), words });
                self.io.push((opcode, lba, count));
                self.deepest = self.deepest.max(self.pending.len());
                if self.reorder.is_none() {
                    self.finish(self.pending.len() - 1);
                }
            }
            q = self.queues[number];
        }
        self.queues[number] = q;
    }

    /// Completes the I/O command at `at` of those held, or does what the fault
    /// chosen for it says.
    fn finish(&mut self, at: usize) {
        let fault = self.fault.filter(|f| f.0 == self.pending[at].number).map(|f| f.1);
        if fault == Some(Fault::Drop) {
            return;
        }
        let Pending { number, words } = self.pending.remove(at);
        // The list is read as late as a drive may read it.
        let pages = self.pages_of(&words);
        self.pages.resize(self.pages.len().max(number + 1), Vec::new());
        self.pages[number] = pages;
        self.completed.push(number);
        let (mut cid, mut queue, mut head, mut status) =
            ((words[0] >> 16) as u16, 1, self.queues[1].head as u16, self.status);
        match fault {
            Some(Fault::Id(other)) => cid = other,
            Some(Fault::Queue(other)) => queue = other,
            Some(Fault::Head(other)) => head = other,
            Some(Fault::Status(other)) => status = other,
            _ => {}
        }
        self.complete(1, cid, queue, head, status);
        if fault == Some(Fault::Twice) {
            self.complete(1, cid, queue, head, status);
        }
    }

    fn pages_of(&mut self, words: &[u32; 16]) -> Vec<u64> {
        let pointer = |i: usize| u64::from(words[i]) | u64::from(words[i + 1]) << 32;
        let bytes = ((words[12] & 0xffff) as usize + 1) << self.lbads;
        let (first, second) = (pointer(6), pointer(8));
        let mut pages = vec![first];
        if (IOVA..IOVA + (QUEUE_PAGES * PAGE) as u64).contains(&second) {
            let list = (second - IOVA) as usize;
            for i in 0..bytes.div_ceil(PAGE) - 1 {
                pages.push(u64::from(self.word(list + i * 8)) | u64::from(self.word(list + i * 8 + 4)) << 32);
            }
            self.list = core::array::from_fn(|i| pages.get(i + 1).copied().unwrap_or(0));
        } else if second != 0 {
            pages.push(second);
        }
        pages
    }

    fn complete(&mut self, number: usize, cid: u16, queue: u16, head: u16, status: u16) {
        let q = &mut self.queues[number];
        assert!(number == 0 || (q.tail + 1) % q.entries != self.io_seen, "the completion queue is full");
        let entry = q.cq + q.tail as usize * 16;
        let last = u32::from(cid) | q.phase << 16 | u32::from(status) << 17;
        q.tail = (q.tail + 1) % q.entries;
        if q.tail == 0 {
            q.phase ^= 1;
        }
        self.memory[entry..entry + 8].fill(0);
        self.memory[entry + 8..entry + 12].copy_from_slice(&(u32::from(head) | u32::from(queue) << 16).to_le_bytes());
        self.memory[entry + 12..entry + 16].copy_from_slice(&last.to_le_bytes());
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
            // TO 2 (1 s), the NVM command set.
            0x00 => self.mqes | 2 << 24,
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
                    let entries = (self.aqa & 0xfff) + 1;
                    self.queues[0] = FakeQueue {
                        sq: (self.asq - IOVA) as usize,
                        cq: (self.acq - IOVA) as usize,
                        entries,
                        phase: 1,
                        ..FakeQueue::default()
                    };
                    self.queues[1] = FakeQueue::default();
                    self.io_seen = 0;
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
            0x24 => self.aqa = value,
            0x28 => {
                self.disabled_before_queues = self.cc & 1 == 0 && self.csts & 1 == 0;
                self.asq = u64::from(value);
            }
            0x30 => self.acq = u64::from(value),
            0x1000 => self.run(0, value),
            0x1008 => {
                self.tails.push(value);
                self.run(1, value);
            }
            0x100c => self.io_seen = value,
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
        self.clock += self.tick;
        self.clock
    }

    fn idle(&mut self, _deadline: u64, turn: u32) {
        self.clock += 1_000_000 << turn.min(10);
        let Some(mut random) = self.reorder.take() else { return };
        if !self.silent {
            for _ in 0..random.below(4).min(self.pending.len()) {
                if !self.pending.is_empty() {
                    let at = random.below(self.pending.len());
                    self.finish(at);
                }
            }
        }
        self.reorder = Some(random);
    }
}
