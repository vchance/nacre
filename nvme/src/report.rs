//! What the read-only report stick says of a drive (`docs/design-nvme.md` N5,
//! `docs/laptop-measurements.md`): a SHA-256 of the first blocks, the
//! protective MBR, the GPT header and its entries, as lines of text, and the
//! cap on how much is read. All of it is arithmetic on bytes the drive gave,
//! so it runs under `cargo test`; nothing here sends a command.
//!
//! Nothing in the drive's bytes is trusted: every length is checked against
//! what was read before it is used, and a field that does not fit is reported
//! as it is, never followed.

use core::fmt::{self, Write};

/// Logical blocks the stick reads in all: LBA 0 to 33, which hold the
/// protective MBR, the GPT header and, for the usual 128 entries of 128 bytes
/// on 512-byte blocks, the whole entry array.
pub const BLOCK_CAP: u64 = 34;

/// The most entries listed.
const MOST_ENTRIES: u32 = 256;

/// Counts the blocks read against a cap: [`BLOCK_CAP`], and with
/// [`Budget::allowing`] what a [`Plan`] adds to it. Every read asks it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    used: u64,
    cap: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Budget::new()
    }
}

impl Budget {
    /// Nothing read yet, and no more than [`BLOCK_CAP`] to read.
    pub const fn new() -> Budget {
        Budget { used: 0, cap: BLOCK_CAP }
    }

    /// The cap raised by `extra` blocks: what the ranges of a [`Plan`] hold.
    pub const fn allowing(self, extra: u64) -> Budget {
        Budget { used: self.used, cap: self.cap.saturating_add(extra) }
    }

    /// The most that may be taken.
    pub const fn cap(&self) -> u64 {
        self.cap
    }

    /// Takes `blocks` more; `false`, taking nothing, if that is past the cap.
    pub fn take(&mut self, blocks: u64) -> bool {
        match self.used.checked_add(blocks) {
            Some(total) if total <= self.cap => {
                self.used = total;
                true
            }
            _ => false,
        }
    }

    /// Blocks taken so far.
    pub const fn used(&self) -> u64 {
        self.used
    }
}

/// How many blocks the next read takes, starting at `lba`: as many as fit the
/// buffer and the controller's largest transfer, never past [`BLOCK_CAP`]. 0
/// when the cap is reached, or nothing fits.
pub fn chunk_blocks(lba: u64, block_bytes: u32, buffer_bytes: u64, max_transfer: u64) -> u64 {
    let block = u64::from(block_bytes.max(1));
    let left = BLOCK_CAP.saturating_sub(lba);
    left.min(buffer_bytes / block).min(max_transfer / block)
}

/// How many blocks the next read of a range ending before `end` takes,
/// starting at `at`: as many as fit the buffer and the controller's largest
/// transfer. 0 at the end, or when nothing fits.
pub fn chunk_range(at: u64, end: u64, block_bytes: u32, buffer_bytes: u64, max_transfer: u64) -> u64 {
    let block = u64::from(block_bytes.max(1));
    end.saturating_sub(at).min(buffer_bytes / block).min(max_transfer / block)
}

/// Blocks hashed on each side of a Nacre partition.
pub const NEIGHBOUR: u64 = 64;
/// Blocks of the backup GPT hashed: its entry array and its header.
pub const BACKUP_BLOCKS: u64 = 33;
/// The largest partition read whole, in bytes: a recovery partition, the EFI
/// system partition or the reserved partition.
pub const WHOLE_MOST: u64 = 8 << 30;
/// The most ranges a plan holds.
pub const MOST_RANGES: usize = 16;

/// What a range of the drive is, for the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The backup GPT: the last [`BACKUP_BLOCKS`] blocks.
    Backup,
    /// The blocks just before a Nacre-type partition.
    Before,
    /// The blocks just after it.
    After,
    /// A Windows recovery partition, whole.
    Recovery,
    /// An EFI system partition, whole.
    System,
    /// A Microsoft reserved partition, whole.
    Reserved,
}

impl Kind {
    /// The words the report uses.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Backup => "backup GPT",
            Kind::Before => "blocks before the Nacre partition",
            Kind::After => "blocks after the Nacre partition",
            Kind::Recovery => "recovery partition",
            Kind::System => "EFI system partition",
            Kind::Reserved => "reserved partition",
        }
    }
}

/// One range to hash after the first blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    /// What it is.
    pub kind: Kind,
    /// The partition entry it belongs to, 1-based; 0 for none.
    pub partition: u32,
    /// First block.
    pub first: u64,
    /// How many blocks.
    pub count: u64,
    /// Whether it is read: a partition over [`WHOLE_MOST`] is named and not
    /// read.
    pub read: bool,
}

/// The ranges read after LBA 0 to 33, found in what those blocks say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The ranges, in the order they are read.
    pub ranges: [Range; MOST_RANGES],
    /// How many there are.
    pub len: usize,
    /// The first Nacre-type partition, the Pearl window, if the table checks.
    pub pool: Option<Pool>,
    /// How many Nacre-type partitions the table holds.
    pub pools: u32,
}

/// The Pearl window: a partition of the Nacre type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pool {
    /// Its entry, 1-based.
    pub partition: u32,
    /// First block.
    pub first: u64,
    /// How many blocks.
    pub count: u64,
}

/// Bytes of a Pearl block, the unit of its labels (`fs::format::BLOCK`).
pub const POOL_BLOCK: u64 = 4096;
/// Bytes read at each end of the window: the label's block and what follows
/// (or precedes) it.
pub const SAMPLE_BYTES: u64 = 64 << 10;

impl Pool {
    /// Bytes of each end that are read, or `None` when the window is smaller
    /// than one Pearl block or the drive's blocks do not divide one.
    pub fn sample(&self, block_bytes: u32) -> Option<u64> {
        let bb = u64::from(block_bytes);
        (bb != 0 && POOL_BLOCK % bb == 0).then_some(())?;
        let bytes = u128::from(self.count) * u128::from(bb) / u128::from(POOL_BLOCK) * u128::from(POOL_BLOCK);
        let bytes = u64::try_from(bytes).ok().filter(|&b| b >= POOL_BLOCK)?;
        Some(bytes.min(SAMPLE_BYTES))
    }

    /// Drive blocks the probe of both ends reads, at most.
    pub fn blocks(&self, block_bytes: u32) -> u64 {
        self.sample(block_bytes).map_or(0, |s| 2 * s / u64::from(block_bytes))
    }
}

/// Depths the probe reads at (`docs/design-s4-queue-depth.md` section 11).
pub const PROBE_DEPTHS: [usize; 5] = [1, 2, 4, 8, 16];
/// Passes over the blocks of a shape: one that is not timed, so that no depth
/// is the first to touch them, one at each depth, and depth 1 again, which says
/// how much of a difference was the drive warming up.
pub const PROBE_PASSES: usize = PROBE_DEPTHS.len() + 2;
/// Reads given to the driver at once by the probe, at most.
pub const PROBE_BATCH: usize = 64;

/// One kind of read the probe times, over the start of the Pearl window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// Bytes of one read.
    pub bytes: u64,
    /// Bytes of a pass, at most: a smaller window gives a shorter one.
    pub most: u64,
    /// The reads of a pass in a fixed scattered order, not one after another.
    pub scattered: bool,
}

/// What the probe times, each at every depth.
pub const PROBE_SHAPES: [Shape; 4] = [
    Shape { bytes: 64 << 10, most: 128 << 20, scattered: false },
    Shape { bytes: 64 << 10, most: 128 << 20, scattered: true },
    Shape { bytes: 4 << 10, most: 16 << 20, scattered: false },
    Shape { bytes: 4 << 10, most: 16 << 20, scattered: true },
];

impl Shape {
    /// Reads of one pass over a window: a power of two, or 0 if none fits.
    pub fn reads(&self, pool: &Pool, block_bytes: u32) -> u64 {
        let room = u128::from(pool.count) * u128::from(block_bytes);
        let reads = room.min(u128::from(self.most)) as u64 / self.bytes;
        if reads == 0 { 0 } else { 1 << reads.ilog2() }
    }

    /// Where the `n`th of `reads` reads is, counted in reads from the start of
    /// the window. Each place comes once in a pass.
    pub fn place(&self, n: u64, reads: u64) -> u64 {
        if !self.scattered || reads < 4 {
            return n;
        }
        // Every step can be undone modulo a power of two.
        let (mask, half) = (reads - 1, reads.ilog2().div_ceil(2));
        let mut x = n & mask;
        for odd in [0x9e37_79b1u64, 0x85eb_ca6b] {
            x = x.wrapping_mul(odd).wrapping_add(odd >> 7) & mask;
            x ^= x >> half;
        }
        x
    }
}

/// Drive blocks the whole probe reads.
pub fn probe_blocks(pool: &Pool, block_bytes: u32) -> u64 {
    let pass = |s: &Shape| s.reads(pool, block_bytes) * (s.bytes / u64::from(block_bytes));
    PROBE_SHAPES.iter().map(pass).sum::<u64>() * PROBE_PASSES as u64
}

impl Plan {
    /// The ranges.
    pub fn ranges(&self) -> &[Range] {
        &self.ranges[..self.len]
    }

    /// Blocks the plan reads.
    pub fn blocks(&self) -> u64 {
        self.ranges().iter().filter(|r| r.read).map(|r| r.count).sum()
    }

    fn push(&mut self, range: Range) {
        if let Some(slot) = self.ranges.get_mut(self.len) {
            *slot = range;
            self.len += 1;
        }
    }
}

const NACRE_POOL: [u8; 16] = guid_of(0x48b6bc8e, 0x8ee2, 0x4916, [0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca]);
const WINDOWS_RECOVERY: [u8; 16] = guid_of(0xde94bba4, 0x06d1, 0x4d40, [0xa1, 0x6a, 0xbf, 0xd5, 0x01, 0x79, 0xd6, 0xac]);
const EFI_SYSTEM: [u8; 16] = guid_of(0xc12a7328, 0xf81f, 0x11d2, [0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b]);
const MS_RESERVED: [u8; 16] = guid_of(0xe3c9e316, 0x0b5c, 0x4db8, [0x81, 0x7d, 0xf9, 0x2d, 0xf0, 0x02, 0x15, 0xae]);

/// What to read besides LBA 0 to 33, from those blocks (`head`): the backup
/// GPT (the last [`BACKUP_BLOCKS`] blocks), [`NEIGHBOUR`] blocks on each side of
/// every Nacre-type partition, and whole every Windows recovery partition, EFI
/// system partition and Microsoft reserved partition: what Windows needs to
/// start. The partitions are taken from the primary table only if its header and entry
/// array CRCs are right; otherwise only the backup GPT is planned. Reads
/// only, and only what this names.
pub fn plan(head: &[u8], block_bytes: u32, disk_blocks: u64) -> Plan {
    let empty = Range { kind: Kind::Backup, partition: 0, first: 0, count: 0, read: false };
    let mut plan = Plan { ranges: [empty; MOST_RANGES], len: 0, pool: None, pools: 0 };
    let backup = BACKUP_BLOCKS.min(disk_blocks);
    plan.push(Range { kind: Kind::Backup, partition: 0, first: disk_blocks - backup, count: backup, read: true });
    let block = block_bytes as usize;
    let Some(header) = head.get(block..block + 92).filter(|h| &h[..8] == b"EFI PART") else {
        return plan;
    };
    let size = le32(header, 12).unwrap_or(0) as usize;
    let mut copy = [0u8; 512];
    if !(92..=copy.len().min(block)).contains(&size) || head.get(block..block + size).is_none() {
        return plan;
    }
    copy[..size].copy_from_slice(&head[block..block + size]);
    copy[16..20].fill(0);
    if crc32(&copy[..size]) != le32(header, 16).unwrap_or(0) {
        return plan;
    }
    let (at, count, each) = (le64(header, 72), le32(header, 80), le32(header, 84));
    let (Some(at), Some(count), Some(each)) = (at, count, each) else {
        return plan;
    };
    let each = each as usize;
    let area = (each >= 128 && each % 8 == 0 && each <= 4096)
        .then(|| at.checked_mul(u64::from(block_bytes)).and_then(|s| usize::try_from(s).ok()))
        .flatten()
        .and_then(|start| head.get(start..start.checked_add(each.checked_mul(count as usize)?)?));
    let Some(area) = area.filter(|a| crc32(a) == le32(header, 88).unwrap_or(0)) else {
        return plan;
    };
    for (number, entry) in area.chunks_exact(each).enumerate().take(MOST_ENTRIES as usize) {
        let (Some(first), Some(last)) = (le64(entry, 32), le64(entry, 40)) else {
            continue;
        };
        if last < first || last >= disk_blocks {
            continue;
        }
        let partition = number as u32 + 1;
        if entry[..16] == NACRE_POOL {
            plan.pools += 1;
            if plan.pool.is_none() {
                plan.pool = Some(Pool { partition, first, count: last - first + 1 });
            }
            let before = first.min(NEIGHBOUR);
            plan.push(Range { kind: Kind::Before, partition, first: first - before, count: before, read: before != 0 });
            let after = (disk_blocks - 1 - last).min(NEIGHBOUR);
            plan.push(Range { kind: Kind::After, partition, first: last + 1, count: after, read: after != 0 });
        } else if let Some(kind) = [(WINDOWS_RECOVERY, Kind::Recovery), (EFI_SYSTEM, Kind::System), (MS_RESERVED, Kind::Reserved)]
            .into_iter()
            .find_map(|(guid, kind)| (entry[..16] == guid).then_some(kind))
        {
            let blocks = last - first + 1;
            let read = u128::from(blocks) * u128::from(block_bytes) <= u128::from(WHOLE_MOST);
            plan.push(Range { kind, partition, first, count: blocks, read });
        }
    }
    plan
}

/// What one end of the window holds, as a Pearl label block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelState {
    /// Not read.
    Absent,
    /// A label with the right magic and hash.
    Present,
    /// A block of zeros.
    Zero,
    /// Anything else, which includes the magic with a hash that is wrong.
    Other,
}

impl LabelState {
    /// The word the report uses.
    pub fn name(self) -> &'static str {
        match self {
            LabelState::Absent => "absent",
            LabelState::Present => "present",
            LabelState::Zero => "zero",
            LabelState::Other => "other",
        }
    }
}

/// The state of a block of the window; `is_label` says whether it is a label
/// whose hash holds (`fs::format::Label::decode`, which this crate does not
/// link), `magic` is the label's first eight bytes.
pub fn label_state(block: &[u8], magic: &[u8; 8], is_label: &dyn Fn(&[u8]) -> bool) -> LabelState {
    if block.len() < POOL_BLOCK as usize {
        LabelState::Absent
    } else if block.iter().all(|&b| b == 0) {
        LabelState::Zero
    } else if crate::zero::holds_label(block, magic) && is_label(block) {
        LabelState::Present
    } else {
        LabelState::Other
    }
}

/// What reading both ends of the window found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The window's first Pearl block.
    pub start: LabelState,
    /// Its last Pearl block.
    pub end: LabelState,
    /// Bytes read at each end.
    pub sample: u64,
    /// The first `sample` bytes are all zero.
    pub head_zero: bool,
    /// The last `sample` bytes (of the whole Pearl blocks) are all zero.
    pub tail_zero: bool,
    /// Either end starts with the label's magic, whatever follows.
    pub magic: bool,
}

/// The reads of the window's two ends: the first and the last [`SAMPLE_BYTES`]
/// of it, in reads of at most `room` and `max_transfer` bytes, each counted in
/// `budget`. `read(lba, blocks)` gives what the drive returned. Reads only.
/// `Ok(None)` when the window has no sample.
pub fn probe_window<'a>(
    pool: &Pool,
    block_bytes: u32,
    room: u64,
    max_transfer: u64,
    budget: &mut Budget,
    magic: &[u8; 8],
    is_label: &dyn Fn(&[u8]) -> bool,
    read: &mut impl FnMut(u64, u64) -> Result<&'a [u8], &'static str>,
) -> Result<Option<Probe>, &'static str> {
    let Some(sample) = pool.sample(block_bytes) else {
        return Ok(None);
    };
    let bb = u64::from(block_bytes);
    let total = sample / bb;
    let per = room.min(max_transfer) / POOL_BLOCK * POOL_BLOCK / bb;
    if per == 0 {
        return Err("a read is smaller than one Pearl block");
    }
    let whole = (u128::from(pool.count) * u128::from(bb) / u128::from(POOL_BLOCK) * u128::from(POOL_BLOCK) / u128::from(bb)) as u64;
    let mut probe = Probe {
        start: LabelState::Absent,
        end: LabelState::Absent,
        sample,
        head_zero: true,
        tail_zero: true,
        magic: false,
    };
    for tail in [false, true] {
        let base = pool.first + if tail { whole - total } else { 0 };
        let mut done = 0;
        while done < total {
            let n = per.min(total - done);
            if !budget.take(n) {
                return Err("the read cap was reached before the blocks were");
            }
            let bytes = read(base + done, n)?;
            let length = (n * bb) as usize;
            let Some(bytes) = bytes.get(..length) else {
                return Err("the drive returned less than was asked");
            };
            let zero = bytes.iter().all(|&b| b == 0);
            if tail {
                probe.tail_zero &= zero;
                if done + n == total {
                    probe.end = label_state(&bytes[length - POOL_BLOCK as usize..], magic, is_label);
                    probe.magic |= crate::zero::holds_label(&bytes[length - POOL_BLOCK as usize..], magic);
                }
            } else {
                probe.head_zero &= zero;
                if done == 0 {
                    probe.start = label_state(&bytes[..POOL_BLOCK as usize], magic, is_label);
                    probe.magic |= crate::zero::holds_label(bytes, magic);
                }
            }
            done += n;
        }
    }
    Ok(Some(probe))
}

/// The lines about the Pearl window, from the plan and what the probe found
/// (`None` when it did not run).
pub fn pearl_lines(plan: &Plan, block_bytes: u32, probe: Option<&Probe>, line: &mut impl FnMut(fmt::Arguments)) {
    let Some(pool) = plan.pool else {
        line(format_args!("pearl: no partition of the Nacre type in a partition table that checks: no window to look at"));
        line(format_args!("pearl: window not checked"));
        return;
    };
    if plan.pools > 1 {
        line(format_args!("pearl: {} partitions of the Nacre type; looking at the first only", plan.pools));
    }
    line(format_args!(
        "pearl: window is partition {}, LBA {} to {} ({} blocks, {})",
        pool.partition,
        pool.first,
        pool.first + pool.count - 1,
        pool.count,
        Size(pool.count, block_bytes)
    ));
    let Some(probe) = probe else {
        line(format_args!("pearl: window not read"));
        line(format_args!("pearl: window not checked"));
        return;
    };
    let blocks = probe.sample / u64::from(block_bytes);
    line(format_args!("pearl: label at start: {}", probe.start.name()));
    line(format_args!("pearl: label at end: {}", probe.end.name()));
    let yes = |b: bool| if b { "yes" } else { "no" };
    line(format_args!("pearl: window all-zero in first {blocks} blocks: {}", yes(probe.head_zero)));
    line(format_args!("pearl: window all-zero in last {blocks} blocks: {}", yes(probe.tail_zero)));
    line(format_args!("pearl: {}", verdict(probe)));
}

/// The one-line verdict, without its `pearl: `.
pub fn verdict(probe: &Probe) -> &'static str {
    use LabelState::{Absent, Present, Zero};
    match (probe.start, probe.end) {
        (Present, Present) => "formatted pool",
        (Present, _) | (_, Present) => "formatted pool, but the label at one end is not valid",
        (Absent, _) | (_, Absent) => "window not checked",
        (Zero, Zero) if probe.head_zero && probe.tail_zero => "window is zero",
        _ if probe.magic => "window holds unknown data (a label magic without a valid label)",
        _ => "window holds unknown data",
    }
}

/// SHA-256, one block at a time.
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    used: usize,
    length: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// An empty hash.
    pub const fn new() -> Sha256 {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            used: 0,
            length: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8]) {
        let mut w = [0u32; 64];
        for (word, bytes) in w.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(choose).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    /// Adds `bytes`.
    pub fn update(&mut self, mut bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len() as u64);
        while !bytes.is_empty() {
            let take = (64 - self.used).min(bytes.len());
            self.buffer[self.used..self.used + take].copy_from_slice(&bytes[..take]);
            self.used += take;
            bytes = &bytes[take..];
            if self.used == 64 {
                Self::compress(&mut self.state, &self.buffer);
                self.used = 0;
            }
        }
    }

    /// The hash of everything added.
    pub fn finish(mut self) -> [u8; 32] {
        let bits = self.length.wrapping_mul(8);
        self.update(&[0x80]);
        while self.used != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 32];
        for (to, word) in out.chunks_exact_mut(4).zip(self.state) {
            to.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// `bytes` as lower-case hexadecimal.
pub struct Hex<'a>(pub &'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// CRC-32 as GPT uses it.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// A GUID as text, in the mixed-endian way GPT stores one.
struct Guid<'a>(&'a [u8]);

impl fmt::Display for Guid<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        if b.len() < 16 {
            return f.write_str("?");
        }
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{}",
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            b[8],
            b[9],
            Hex(&b[10..16])
        )
    }
}

/// What a partition type GUID is known as.
fn kind(guid: &[u8]) -> &'static str {
    const KNOWN: [(&str, [u8; 16]); 9] = [
        ("EFI system partition", EFI_SYSTEM),
        ("Microsoft reserved", MS_RESERVED),
        ("Windows basic data", guid_of(0xebd0a0a2, 0xb9e5, 0x4433, [0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7])),
        ("Windows recovery", guid_of(0xde94bba4, 0x06d1, 0x4d40, [0xa1, 0x6a, 0xbf, 0xd5, 0x01, 0x79, 0xd6, 0xac])),
        ("Windows storage spaces", guid_of(0xe75caf8f, 0xf680, 0x4cee, [0xaf, 0xa3, 0xb0, 0x01, 0xe5, 0x6e, 0xfc, 0x2d])),
        ("Windows LDM data", guid_of(0xaf9b60a0, 0x1431, 0x4f62, [0xbc, 0x68, 0x33, 0x11, 0x71, 0x4a, 0x69, 0xad])),
        ("Linux filesystem", guid_of(0x0fc63daf, 0x8483, 0x4772, [0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4])),
        ("Linux swap", guid_of(0x0657fd6d, 0xa4ab, 0x43c4, [0x84, 0xe5, 0x09, 0x33, 0xc8, 0x4b, 0x4f, 0x0f])),
        ("Nacre pool", guid_of(0x48b6bc8e, 0x8ee2, 0x4916, [0x8b, 0x74, 0xdc, 0xfd, 0x94, 0x4a, 0xab, 0xca])),
    ];
    KNOWN.iter().find(|(_, g)| g == guid).map_or("unknown type", |(name, _)| name)
}

const fn guid_of(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let (a, b, c) = (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
    [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]
}

/// A UTF-16 name as ASCII, anything else as `?`, up to its first NUL.
struct Name<'a>(&'a [u8]);

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for pair in self.0.chunks_exact(2) {
            let unit = u16::from_le_bytes([pair[0], pair[1]]);
            match unit {
                0 => break,
                0x20..0x7f => f.write_char(char::from(unit as u8))?,
                _ => f.write_char('?')?,
            }
        }
        Ok(())
    }
}

/// A size in blocks as MiB, with one decimal.
struct Size(u64, u32);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = u128::from(self.0) * u128::from(self.1);
        let tenths = bytes * 10 / (1 << 20);
        write!(f, "{}.{} MiB", tenths / 10, tenths % 10)
    }
}

/// What reading the first blocks found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// The protective MBR's signature is there.
    pub mbr: bool,
    /// A GPT header that passed its own checks.
    pub gpt: bool,
    /// Partition entries in use.
    pub partitions: u32,
}

/// Says what `head` holds, which is the drive's first bytes: the protective
/// MBR in the first `block_bytes`, the GPT header in the next, the entries
/// where it says if they were read. `line` takes each line of text.
pub fn describe(head: &[u8], block_bytes: u32, disk_blocks: u64, line: &mut impl FnMut(fmt::Arguments)) -> Found {
    let block = block_bytes as usize;
    let mut found = Found::default();
    match head.get(..512) {
        Some(mbr) if mbr[510] == 0x55 && mbr[511] == 0xaa => {
            found.mbr = true;
            line(format_args!("mbr: boot signature 55 aa"));
            for n in 0..4 {
                let entry = &mbr[446 + 16 * n..462 + 16 * n];
                let (kind, start, size) = (entry[4], le32(entry, 8).unwrap_or(0), le32(entry, 12).unwrap_or(0));
                if kind != 0 {
                    line(format_args!(
                        "mbr: entry {} type {kind:#04x}{} start {start} blocks {size}",
                        n + 1,
                        if kind == 0xee { " (GPT protective)" } else { "" }
                    ));
                }
            }
        }
        _ => line(format_args!("mbr: no boot signature in LBA 0")),
    }
    let Some(header) = head.get(block..block + 92) else {
        line(format_args!("gpt: LBA 1 was not read"));
        return found;
    };
    if &header[..8] != b"EFI PART" {
        line(format_args!("gpt: no header in LBA 1 (signature {})", Hex(&header[..8])));
        return found;
    }
    let size = le32(header, 12).unwrap_or(0) as usize;
    let stored = le32(header, 16).unwrap_or(0);
    let checked = size >= 92 && size <= block && head.get(block..block + size).is_some();
    let header_ok = checked && {
        let mut copy = [0u8; 512];
        let n = size.min(copy.len());
        copy[..n].copy_from_slice(&head[block..block + n]);
        copy[16..20].fill(0);
        n == size && crc32(&copy[..n]) == stored
    };
    let (entries_at, count, each) = (le64(header, 72), le32(header, 80), le32(header, 84));
    let (first_usable, last_usable) = (le64(header, 40).unwrap_or(0), le64(header, 48).unwrap_or(0));
    line(format_args!(
        "gpt: header at LBA {}, backup at LBA {}, revision {:#010x}, header size {size}, header CRC {}",
        le64(header, 24).unwrap_or(0),
        le64(header, 32).unwrap_or(0),
        le32(header, 8).unwrap_or(0),
        if header_ok { "ok" } else { "WRONG or not checkable" }
    ));
    line(format_args!(
        "gpt: usable LBA {first_usable} to {last_usable}, disk GUID {}, disk has {disk_blocks} blocks",
        Guid(&header[56..72])
    ));
    let (Some(entries_at), Some(count), Some(each)) = (entries_at, count, each) else {
        return found;
    };
    line(format_args!("gpt: {count} entries of {each} bytes at LBA {entries_at}"));
    found.gpt = header_ok;
    let (each, start) = (each as usize, entries_at.checked_mul(u64::from(block_bytes)));
    let area = (each >= 128 && each % 8 == 0 && each <= 4096)
        .then(|| start.and_then(|s| usize::try_from(s).ok()))
        .flatten()
        .and_then(|start| head.get(start..start.checked_add(each.checked_mul(count as usize)?)?));
    let Some(area) = area else {
        line(format_args!("gpt: the entries are not in the blocks read, so none are listed"));
        return found;
    };
    let stored = le32(header, 88).unwrap_or(0);
    line(format_args!("gpt: entries CRC {}", if crc32(area) == stored { "ok" } else { "WRONG" }));
    for (number, entry) in area.chunks_exact(each).enumerate().take(MOST_ENTRIES as usize) {
        if entry[..16].iter().all(|&b| b == 0) {
            continue;
        }
        found.partitions += 1;
        let (first, last) = (le64(entry, 32).unwrap_or(0), le64(entry, 40).unwrap_or(0));
        let blocks = last.checked_sub(first).map(|n| n + 1);
        line(format_args!(
            "gpt: partition {} type {} ({}), id {}, LBA {first} to {last}, attributes {:#018x}, name \"{}\"",
            number + 1,
            Guid(&entry[..16]),
            kind(&entry[..16]),
            Guid(&entry[16..32]),
            le64(entry, 48).unwrap_or(0),
            Name(&entry[56..each.min(128)]),
        ));
        match blocks {
            Some(blocks) => line(format_args!("gpt:   {} blocks, {}", blocks, Size(blocks, block_bytes))),
            None => line(format_args!("gpt:   last LBA is before first LBA: size WRONG")),
        }
    }
    found
}

/// Identify's padded ASCII field as text, or `?` where it is not printable.
pub fn field(bytes: &[u8], out: &mut impl Write) -> fmt::Result {
    let printable = bytes.iter().all(|b| (0x20..0x7f).contains(b));
    if !printable {
        return out.write_str("?");
    }
    out.write_str(core::str::from_utf8(bytes).unwrap_or("?").trim())
}

/// A value of `VS`: major, minor, tertiary.
pub struct Version(pub u32);

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0 >> 16, self.0 >> 8 & 0xff, self.0 & 0xff)
    }
}

/// What `CAP` says, as the report gives it.
pub struct Capabilities(pub u64);

impl fmt::Display for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cap = self.0;
        write!(
            f,
            "CAP {cap:#018x}: queue entries at most {}, ready timeout {} ms, doorbell stride {}, NVM command set {}, \
             memory page size {} to {} KiB",
            (cap & 0xffff) + 1,
            (cap >> 24 & 0xff) * 500,
            4 << (cap >> 32 & 0xf),
            if cap >> 37 & 1 != 0 { "yes" } else { "no" },
            4u64 << (cap >> 48 & 0xf),
            4u64 << (cap >> 52 & 0xf),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_probe_pass_reads_each_place_once_and_inside_the_window() {
        extern crate std;
        for (blocks, block) in [(0u64, 512u32), (7, 512), (8, 512), (100, 512), (1000, 4096), (65536, 512), (1 << 30, 512)] {
            let pool = super::Pool { partition: 4, first: 2048, count: blocks };
            let mut total = 0;
            for shape in super::PROBE_SHAPES {
                let reads = shape.reads(&pool, block);
                assert!(reads * shape.bytes <= shape.most.min(blocks * u64::from(block)));
                let mut seen = std::vec![false; reads as usize];
                let mut steps = 0;
                for n in 0..reads {
                    let at = shape.place(n, reads);
                    assert!(!core::mem::replace(&mut seen[at as usize], true));
                    steps += u64::from(n > 0 && at == shape.place(n - 1, reads) + 1);
                }
                if shape.scattered && reads > 64 {
                    assert!(steps < reads / 16, "{steps} of {reads} follow on");
                }
                total += reads * shape.bytes / u64::from(block) * 7;
            }
            assert_eq!(total, super::probe_blocks(&pool, block));
        }
    }

    use super::*;
    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    fn sha(bytes: &[u8]) -> String {
        let mut hash = Sha256::new();
        // In odd pieces, which must not matter.
        for piece in bytes.chunks(37) {
            hash.update(piece);
        }
        std::format!("{}", Hex(&hash.finish()))
    }

    #[test]
    fn sha256_known_answers() {
        assert_eq!(sha(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            sha(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million = std::vec![b'a'; 1_000_000];
        assert_eq!(sha(&million), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn crc32_known_answer() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn the_cap_holds() {
        let mut budget = Budget::new();
        assert!(budget.take(30));
        assert!(!budget.take(5));
        assert_eq!(budget.used(), 30);
        assert!(budget.take(4));
        assert!(!budget.take(1));
        assert!(!budget.take(u64::MAX));
        assert_eq!(budget.used(), BLOCK_CAP);
    }

    #[test]
    fn chunks_never_pass_the_cap() {
        for block in [512u32, 4096] {
            for buffer in [4096u64, 16384, 65536, 1 << 20] {
                for transfer in [4096u64, 65536, 1 << 20] {
                    let mut budget = Budget::new();
                    let mut lba = 0;
                    while lba < BLOCK_CAP {
                        let n = chunk_blocks(lba, block, buffer, transfer);
                        if n == 0 {
                            break;
                        }
                        assert!(n * u64::from(block) <= buffer.min(transfer));
                        assert!(budget.take(n));
                        lba += n;
                    }
                    assert!(budget.used() <= BLOCK_CAP);
                    assert_eq!(chunk_blocks(BLOCK_CAP, block, buffer, transfer), 0);
                    assert_eq!(chunk_blocks(0, block, 0, transfer), 0);
                }
            }
        }
    }

    fn put(disk: &mut [u8], at: usize, bytes: &[u8]) {
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    }

    #[test]
    fn a_plan_adds_to_the_cap_and_no_more() {
        let mut budget = Budget::new().allowing(100);
        assert_eq!(budget.cap(), BLOCK_CAP + 100);
        assert!(budget.take(BLOCK_CAP + 100));
        assert!(!budget.take(1));
        assert_eq!(Budget::new().cap(), BLOCK_CAP);
        for block in [512u32, 4096] {
            let mut at = 1000;
            let mut taken = 0;
            loop {
                let n = chunk_range(at, 1500, block, 16384, 65536);
                if n == 0 {
                    break;
                }
                assert!(n * u64::from(block) <= 16384);
                at += n;
                taken += n;
            }
            assert_eq!((at, taken), (1500, 500));
            assert_eq!(chunk_range(1500, 1500, block, 16384, 65536), 0);
            assert_eq!(chunk_range(2000, 1500, block, 16384, 65536), 0);
        }
    }

    /// `disk()` with these entries (type, first, last).
    fn disk_with(parts: &[([u8; 16], u64, u64)]) -> Vec<u8> {
        let mut d = disk();
        let mut entries = std::vec![0u8; 128 * 128];
        for (n, (kind, first, last)) in parts.iter().enumerate() {
            let e = &mut entries[n * 128..(n + 1) * 128];
            e[..16].copy_from_slice(kind);
            e[16..32].fill(n as u8 + 1);
            e[32..40].copy_from_slice(&first.to_le_bytes());
            e[40..48].copy_from_slice(&last.to_le_bytes());
        }
        d[1024..1024 + 16384].copy_from_slice(&entries);
        d[512 + 88..512 + 92].copy_from_slice(&crc32(&entries).to_le_bytes());
        d[512 + 16..512 + 20].fill(0);
        let crc = crc32(&d[512..512 + 92]);
        d[512 + 16..512 + 20].copy_from_slice(&crc.to_le_bytes());
        d
    }

    #[test]
    fn the_plan_names_the_backup_the_neighbours_and_the_recovery_partition() {
        let d = disk_with(&[
            ([7; 16], 2048, 9999),
            (NACRE_POOL, 10_000, 19_999),
            (WINDOWS_RECOVERY, 20_000, 24_999),
        ]);
        let p = plan(&d, 512, 100_000);
        let found: Vec<_> = p.ranges().iter().map(|r| (r.kind, r.partition, r.first, r.count, r.read)).collect();
        assert_eq!(
            found,
            [
                (Kind::Backup, 0, 100_000 - 33, 33, true),
                (Kind::Before, 2, 10_000 - 64, 64, true),
                (Kind::After, 2, 20_000, 64, true),
                (Kind::Recovery, 3, 20_000, 5000, true),
            ]
        );
        assert_eq!(p.blocks(), 33 + 64 + 64 + 5000);
        // Whole-disk bounds: a partition at the very start and end.
        let d = disk_with(&[(NACRE_POOL, 0, 99_999)]);
        let p = plan(&d, 512, 100_000);
        assert_eq!(p.ranges().iter().filter(|r| r.read).count(), 1);
        let d = disk_with(&[(NACRE_POOL, 10, 99_990)]);
        let p = plan(&d, 512, 100_000);
        assert_eq!((p.ranges()[1].first, p.ranges()[1].count), (0, 10));
        assert_eq!((p.ranges()[2].first, p.ranges()[2].count), (99_991, 9));
    }

    #[test]
    fn a_recovery_partition_over_the_limit_is_named_and_not_read() {
        let blocks = WHOLE_MOST / 512;
        let d = disk_with(&[(WINDOWS_RECOVERY, 4096, 4096 + blocks)]);
        let p = plan(&d, 512, 1 << 40);
        let recovery = p.ranges().iter().find(|r| r.kind == Kind::Recovery).unwrap();
        assert!(!recovery.read);
        assert_eq!(p.blocks(), 33);
        let d = disk_with(&[(WINDOWS_RECOVERY, 4096, 4095 + blocks)]);
        assert!(plan(&d, 512, 1 << 40).ranges().iter().any(|r| r.kind == Kind::Recovery && r.read));
    }

    #[test]
    fn the_efi_system_and_reserved_partitions_are_hashed_whole() {
        let blocks = WHOLE_MOST / 512;
        let d = disk_with(&[(EFI_SYSTEM, 2048, 4095), (MS_RESERVED, 4096, 4127)]);
        let p = plan(&d, 512, 100_000);
        let found: Vec<_> = p.ranges().iter().map(|r| (r.kind.name(), r.partition, r.first, r.count, r.read)).collect();
        assert_eq!(
            found[1..],
            [("EFI system partition", 1, 2048, 2048, true), ("reserved partition", 2, 4096, 32, true)]
        );
        assert_eq!(p.blocks(), 33 + 2048 + 32);
        // Over the limit: named, not read.
        let d = disk_with(&[(EFI_SYSTEM, 4096, 4096 + blocks), (MS_RESERVED, 4096, 4096 + blocks)]);
        let p = plan(&d, 512, 1 << 40);
        assert_eq!((p.blocks(), p.ranges().iter().filter(|r| !r.read).count()), (33, 2));
    }

    #[test]
    fn a_table_that_does_not_check_plans_the_backup_alone() {
        let mut d = disk_with(&[(NACRE_POOL, 10_000, 19_999)]);
        d[1024 + 3] ^= 1;
        assert_eq!(plan(&d, 512, 100_000).len, 1);
        let mut d = disk_with(&[(NACRE_POOL, 10_000, 19_999)]);
        d[512 + 40] ^= 1;
        assert_eq!(plan(&d, 512, 100_000).len, 1);
        assert_eq!(plan(&[], 512, 100_000).len, 1);
        assert_eq!(plan(&[], 512, 10).ranges()[0].first, 0);
        // An entry past the end of the disk is not followed.
        let d = disk_with(&[(NACRE_POOL, 10_000, 200_000)]);
        assert_eq!(plan(&d, 512, 100_000).len, 1);
        // Hostile bytes.
        let mut x = 9u64;
        let mut d = disk_with(&[(NACRE_POOL, 10_000, 19_999), (WINDOWS_RECOVERY, 20_000, 24_999)]);
        for _ in 0..3000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let at = (x >> 33) as usize % 2048;
            d[at] = (x >> 56) as u8;
            let block = if x & 1 == 0 { 512 } else { 4096 };
            let p = plan(&d, block, (x >> 20) % 200_000 + 40);
            assert!(p.len <= MOST_RANGES);
        }
    }

    /// A 512-byte-block disk of 100000 blocks with an ESP and a data partition.
    fn disk() -> Vec<u8> {
        let mut disk = std::vec![0u8; 34 * 512];
        disk[510] = 0x55;
        disk[511] = 0xaa;
        put(&mut disk, 446 + 4, &[0xee]);
        put(&mut disk, 446 + 8, &1u32.to_le_bytes());
        put(&mut disk, 446 + 12, &99_999u32.to_le_bytes());
        let mut entries = std::vec![0u8; 128 * 128];
        let esp = guid_of(0xc12a7328, 0xf81f, 0x11d2, [0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b]);
        for (n, (kind, first, last, name)) in
            [(esp, 2048u64, 4095u64, "EFI system partition"), ([7; 16], 4096, 99_000, "Basic data")].iter().enumerate()
        {
            let e = &mut entries[n * 128..(n + 1) * 128];
            e[..16].copy_from_slice(kind);
            e[16..32].fill(n as u8 + 1);
            e[32..40].copy_from_slice(&first.to_le_bytes());
            e[40..48].copy_from_slice(&last.to_le_bytes());
            for (i, c) in name.encode_utf16().enumerate() {
                e[56 + 2 * i..58 + 2 * i].copy_from_slice(&c.to_le_bytes());
            }
        }
        let mut header = [0u8; 92];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes());
        header[32..40].copy_from_slice(&99_999u64.to_le_bytes());
        header[40..48].copy_from_slice(&34u64.to_le_bytes());
        header[48..56].copy_from_slice(&99_966u64.to_le_bytes());
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        let crc = crc32(&header);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        put(&mut disk, 512, &header);
        // Entries over LBA 2 to 33.
        disk[1024..1024 + 16384].copy_from_slice(&entries);
        disk
    }

    fn lines(disk: &[u8], block: u32) -> (Found, String) {
        let mut text = String::new();
        let found = describe(disk, block, 100_000, &mut |a| {
            text.write_fmt(a).unwrap();
            text.push('\n');
        });
        (found, text)
    }

    #[test]
    fn a_windows_like_disk_is_described() {
        let (found, text) = lines(&disk(), 512);
        assert_eq!(found, Found { mbr: true, gpt: true, partitions: 2 });
        assert!(text.contains("mbr: entry 1 type 0xee (GPT protective) start 1 blocks 99999"), "{text}");
        assert!(text.contains("header CRC ok"), "{text}");
        assert!(text.contains("entries CRC ok"), "{text}");
        assert!(text.contains("partition 1 type c12a7328-f81f-11d2-ba4b-00a0c93ec93b (EFI system partition)"), "{text}");
        assert!(text.contains("LBA 2048 to 4095"), "{text}");
        assert!(text.contains("name \"EFI system partition\""), "{text}");
        assert!(text.contains("(unknown type)"), "{text}");
        assert!(text.contains("name \"Basic data\""), "{text}");
        assert!(text.contains("1.0 MiB"), "{text}");
    }

    #[test]
    fn damage_is_said_not_followed() {
        let mut d = disk();
        d[1024 + 5] ^= 1;
        let (found, text) = lines(&d, 512);
        assert!(text.contains("entries CRC WRONG"), "{text}");
        assert_eq!(found.partitions, 2);
        let mut d = disk();
        d[512 + 20] ^= 1;
        let (found, text) = lines(&d, 512);
        assert!(!found.gpt && text.contains("header CRC WRONG"), "{text}");
        // Entries somewhere else, or absurd: none listed, nothing read past
        // the end.
        for (at, value) in [(72usize, u64::MAX), (72, 5000), (80, u64::from(u32::MAX)), (84, 3)] {
            let mut d = disk();
            let bytes = if at == 72 { 8 } else { 4 };
            d[512 + at..512 + at + bytes].copy_from_slice(&value.to_le_bytes()[..bytes]);
            let (found, text) = lines(&d, 512);
            assert_eq!(found.partitions, 0, "{at} {value}: {text}");
        }
        // Too short, or not a GPT at all.
        assert!(!lines(&d[..512], 512).0.gpt);
        assert!(!lines(&[], 512).0.mbr);
        assert!(!lines(&std::vec![0u8; 4096], 512).0.gpt);
    }

    #[test]
    fn hostile_bytes_do_not_panic() {
        let mut x = 7u64;
        let mut d = disk();
        for round in 0..3000 {
            for _ in 0..8 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let at = (x >> 33) as usize % 2048;
                d[at] = (x >> 56) as u8;
            }
            let block = if round % 3 == 0 { 4096 } else { 512 };
            let _ = lines(&d, block);
            let _ = lines(&d[..(x >> 40) as usize % d.len()], block);
        }
    }

    #[test]
    fn a_4096_byte_disk_with_entries_in_lba_2() {
        let mut big = std::vec![0u8; 8 * 4096];
        let small = disk();
        big[510..512].copy_from_slice(&[0x55, 0xaa]);
        big[4096..4096 + 92].copy_from_slice(&small[512..512 + 92]);
        big[8192..8192 + 16384].copy_from_slice(&small[1024..1024 + 16384]);
        let (found, text) = lines(&big, 4096);
        assert_eq!(found.partitions, 2, "{text}");
        assert!(text.contains("entries CRC ok"), "{text}");
    }

    #[test]
    fn the_text_of_controller_fields() {
        let mut s = String::new();
        field(b"QEMU NVMe Ctrl                          ", &mut s).unwrap();
        assert_eq!(s, "QEMU NVMe Ctrl");
        s.clear();
        field(&[0x01, 0x41], &mut s).unwrap();
        assert_eq!(s, "?");
        assert_eq!(std::format!("{}", Version(0x0001_0400)), "1.4.0");
        let text = std::format!("{}", Capabilities(0x0000_0020_0f00_03ff));
        assert!(text.contains("queue entries at most 1024"), "{text}");
        assert!(text.contains("NVM command set yes"), "{text}");
    }

    // --- the Pearl window ---

    const MAGIC: [u8; 8] = *b"NacreFS\0";

    /// Stands in for `Label::decode`, which this crate does not link: a label
    /// is the magic and a 1 after it.
    fn is_label(block: &[u8]) -> bool {
        block.get(8) == Some(&1)
    }

    fn label() -> [u8; 4096] {
        let mut b = [0u8; 4096];
        b[..8].copy_from_slice(&MAGIC);
        b[8] = 1;
        b
    }

    /// A 2 MiB drive of 4096 blocks whose Nacre partition is LBA 100 to 3999,
    /// with `fill` run over its bytes (offset of the partition's first byte
    /// is `100 * 512` in the vector).
    fn drive_with(fill: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let mut d = std::vec![0u8; 4096 * 512];
        fill(&mut d[100 * 512..4000 * 512]);
        d
    }

    /// Runs the probe through a fake controller, which is sent reads and
    /// nothing else; the bytes come from `d`. Returns the lines, the verdict
    /// and the reads sent.
    fn pearl(d: &[u8]) -> (Vec<String>, Vec<(u8, u64, u32)>) {
        use crate::controller::{disable, Controller};
        let table = disk_with(&[(NACRE_POOL, 100, 3999)]);
        let plan = plan(&table, 512, 4096);
        let pool = plan.pool.unwrap();
        assert_eq!(pool, Pool { partition: 1, first: 100, count: 3900 });
        let mut fake = crate::fake::Fake::new();
        let cold = disable(&mut fake).unwrap();
        let (mut c, space) = Controller::start(fake, cold, 0x1000_0000, None).unwrap();
        c.hw().io.clear();
        let mut budget = Budget::new().allowing(plan.blocks() + pool.blocks(512));
        let before = budget.cap();
        let mut read = |lba: u64, n: u64| -> Result<&[u8], &'static str> {
            c.read(lba, n * 512, 0x2000_0000).map_err(|_| "read failed")?;
            Ok(&d[(lba * 512) as usize..((lba + n) * 512) as usize])
        };
        let probe = probe_window(&pool, 512, 1 << 18, space.max_transfer, &mut budget, &MAGIC, &is_label, &mut read).unwrap();
        assert_eq!(budget.cap(), before);
        assert_eq!(budget.used(), pool.blocks(512));
        let mut out = Vec::new();
        pearl_lines(&plan, 512, probe.as_ref(), &mut |a| out.push(std::format!("{a}")));
        (out, c.hw().io.clone())
    }

    #[test]
    fn a_formatted_pool_is_said_to_be() {
        let d = drive_with(|w| {
            w[..4096].copy_from_slice(&label());
            let at = w.len() / 4096 * 4096 - 4096;
            w[at..at + 4096].copy_from_slice(&label());
            w[8192..8200].fill(0x5a);
        });
        let (lines, io) = pearl(&d);
        assert!(lines.contains(&"pearl: label at start: present".into()), "{lines:?}");
        assert!(lines.contains(&"pearl: label at end: present".into()));
        assert!(lines.contains(&"pearl: window all-zero in first 128 blocks: no".into()));
        assert_eq!(lines.last().unwrap(), "pearl: formatted pool");
        // Reads and nothing else, only the two ends: 128 blocks each, in
        // the transfer the fake allows (64 blocks).
        assert!(io.iter().all(|&(op, _, _)| op == 2), "{io:?}");
        assert_eq!(io.iter().map(|&(_, _, n)| u64::from(n)).sum::<u64>(), 256);
        assert_eq!(io[0].1, 100);
        assert_eq!(io.last().unwrap().1 + u64::from(io.last().unwrap().2), 100 + 3896);
    }

    #[test]
    fn a_zero_window_is_said_to_be_zero() {
        let (lines, _) = pearl(&drive_with(|_| {}));
        for want in [
            "pearl: window is partition 1, LBA 100 to 3999 (3900 blocks, 1.9 MiB)",
            "pearl: label at start: zero",
            "pearl: label at end: zero",
            "pearl: window all-zero in first 128 blocks: yes",
            "pearl: window all-zero in last 128 blocks: yes",
            "pearl: window is zero",
        ] {
            assert!(lines.iter().any(|l| l == want), "{want}: {lines:?}");
        }
    }

    #[test]
    fn other_data_is_unknown() {
        // Data in the middle of the window is not looked at: zero ends.
        let (lines, _) = pearl(&drive_with(|w| w[1 << 20] = 7));
        assert_eq!(lines.last().unwrap(), "pearl: window is zero");
        // Data past the label block, in the sample.
        let (lines, _) = pearl(&drive_with(|w| w[5000] = 7));
        assert!(lines.contains(&"pearl: label at start: zero".into()));
        assert!(lines.contains(&"pearl: window all-zero in first 128 blocks: no".into()));
        assert_eq!(lines.last().unwrap(), "pearl: window holds unknown data");
        // Data where the label would be.
        let (lines, _) = pearl(&drive_with(|w| w[..4096].fill(0xe5)));
        assert!(lines.contains(&"pearl: label at start: other".into()));
        assert_eq!(lines.last().unwrap(), "pearl: window holds unknown data");
        // The magic with a hash that is wrong is said, and is not a pool.
        let (lines, _) = pearl(&drive_with(|w| w[..8].copy_from_slice(&MAGIC)));
        assert!(lines.contains(&"pearl: label at start: other".into()));
        assert!(lines.last().unwrap().contains("magic"));
        // One good label: a pool that is damaged.
        let (lines, _) = pearl(&drive_with(|w| w[..4096].copy_from_slice(&label())));
        assert!(lines.contains(&"pearl: label at end: zero".into()));
        assert!(lines.last().unwrap().starts_with("pearl: formatted pool, but"));
    }

    #[test]
    fn no_window_and_odd_blocks() {
        let mut out = Vec::new();
        pearl_lines(&plan(&[], 512, 4096), 512, None, &mut |a| out.push(std::format!("{a}")));
        assert_eq!(out.last().unwrap(), "pearl: window not checked");
        // A window smaller than a Pearl block, or on blocks that do not divide one.
        let tiny = Pool { partition: 1, first: 0, count: 7 };
        assert_eq!(tiny.sample(512), None);
        assert_eq!(Pool { count: 8, ..tiny }.sample(512), Some(4096));
        assert_eq!(Pool { count: 100_000, ..tiny }.sample(512), Some(SAMPLE_BYTES));
        assert_eq!(Pool { count: 100, ..tiny }.sample(520), None);
        assert_eq!(Pool { count: 100, ..tiny }.sample(8192), None);
        assert_eq!(Pool { count: 100_000, ..tiny }.blocks(4096), 32);
        let mut budget = Budget::new();
        let mut read = |_: u64, _: u64| -> Result<&[u8], &'static str> { Err("no") };
        assert_eq!(probe_window(&tiny, 512, 1 << 18, 1 << 18, &mut budget, &MAGIC, &is_label, &mut read), Ok(None));
        // The cap is held: a window's reads are not allowed for by the first 34.
        let big = Pool { count: 100_000, ..tiny };
        assert!(probe_window(&big, 512, 1 << 18, 1 << 18, &mut Budget::new(), &MAGIC, &is_label, &mut read).is_err());
        // A drive that answers short is not believed.
        let mut read = |_: u64, _: u64| -> Result<&[u8], &'static str> { Ok(&[0u8; 512]) };
        let mut budget = Budget::new().allowing(256);
        assert!(probe_window(&big, 512, 1 << 18, 1 << 18, &mut budget, &MAGIC, &is_label, &mut read).is_err());
    }
}
