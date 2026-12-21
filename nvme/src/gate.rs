//! The command gate (`docs/design-nvme.md` section 5.2): the one function that
//! says whether a submission entry may reach the drive.
//!
//! It is an allowlist of whole entries, not only of opcodes: a field this
//! driver does not set must be zero. What it lets through:
//!
//! * admin: Identify, Create I/O CQ and SQ (queue 1), Set Features *Number of
//!   Queues* without Save;
//! * I/O: Read and Flush of the served namespace. Flush stays in the write
//!   build too: the file service's commit protocol needs it, and the driver
//!   ends a run with one;
//! * in the write build only (feature `write`): Write, without FUA, if the
//!   drive's serial, NSID and block size are those of the compiled-in gate and
//!   every block written is inside its window.
//!
//! Everything else is refused, in every build: no Write Zeroes, Write
//! Uncorrectable, Dataset Management (trim), Verify, Copy or Compare; no
//! Format NVM, Sanitize, Security Send or Receive, Firmware Download or
//! Commit, Namespace Management or Attachment, Directive or Lockdown; no
//! vendor opcode. (Shutting the drive down at the end of a run is a write of
//! `CC.SHN`, a register, not a command; it is `Controller::shutdown`.) The design also lists Get Log
//! Page, Get Features, Abort and Delete I/O queue; nothing sends them, so they
//! are refused too.

use crate::cmd::{admin, cns, io, AdminEntry, IoEntry, CONTIGUOUS, INTERRUPTS, NUMBER_OF_QUEUES};
use crate::SERIAL_BYTES;

/// Where writes are admitted: what the owner names when the driver is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    /// The drive's serial number, padded with spaces as Identify has it.
    pub serial: [u8; SERIAL_BYTES],
    /// The namespace.
    pub nsid: u32,
    /// Bytes of its logical block, so that a reformatted drive does not match.
    pub block_bytes: u32,
    /// First logical block that may be written.
    pub first: u64,
    /// How many.
    pub count: u64,
}

/// What Identify said of the drive the driver is serving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drive {
    /// Serial number, as Identify has it.
    pub serial: [u8; SERIAL_BYTES],
    /// The namespace served.
    pub nsid: u32,
    /// Its logical block.
    pub block_bytes: u32,
    /// Its size in logical blocks.
    pub blocks: u64,
}

/// What the gate judges an entry against.
#[derive(Clone, Copy, Debug)]
pub struct Context<'a> {
    /// The window, if the driver was built with one.
    pub gate: Option<&'a Gate>,
    /// The namespace served, once Identify has named it.
    pub drive: Option<&'a Drive>,
}

/// An entry and the kind of queue it is for.
#[derive(Clone, Copy, Debug)]
pub enum Submission<'a> {
    /// For the admin queue.
    Admin(&'a AdminEntry),
    /// For an I/O queue.
    Io(&'a IoEntry),
}

impl Gate {
    /// Whether this gate is for `drive`.
    pub fn matches(&self, drive: &Drive) -> bool {
        self.serial == drive.serial && self.nsid == drive.nsid && self.block_bytes == drive.block_bytes
    }

    /// Whether `count` blocks at `lba` are all inside the window.
    pub fn covers(&self, lba: u64, count: u64) -> bool {
        let (Some(end), Some(limit)) = (lba.checked_add(count), self.first.checked_add(self.count)) else {
            return false;
        };
        count != 0 && lba >= self.first && end <= limit
    }
}

/// Whether the entry may be submitted.
pub fn permit(submission: Submission, context: &Context) -> bool {
    let words = match submission {
        Submission::Admin(entry) => &entry.words,
        Submission::Io(entry) => &entry.words,
    };
    // No fused operation, no SGLs, no reserved bits; nothing in the reserved
    // dwords or the metadata pointer. The command ID is the queue's.
    if words[0] & 0xff00 != 0 || words[2..6].iter().any(|&w| w != 0) {
        return false;
    }
    match submission {
        Submission::Admin(entry) => permit_admin(&entry.words),
        Submission::Io(entry) => permit_io(&entry.words, context),
    }
}

fn zero(words: &[u32]) -> bool {
    words.iter().all(|&w| w == 0)
}

fn permit_admin(words: &[u32; 16]) -> bool {
    let nsid = words[1];
    let prp1 = words[6] != 0 || words[7] != 0;
    let one_page = prp1 && words[6] % 4096 == 0 && zero(&words[8..10]);
    let (dw10, dw11) = (words[10], words[11]);
    if !zero(&words[12..16]) {
        return false;
    }
    match words[0] as u8 {
        admin::IDENTIFY => {
            let target = match dw10 {
                cns::NAMESPACE => nsid != 0 && nsid != u32::MAX,
                cns::CONTROLLER | cns::ACTIVE => nsid == 0,
                _ => false,
            };
            target && one_page && dw11 == 0
        }
        // The queue count in dword 11; bit 31 of dword 10 is Save.
        admin::SET_FEATURES => nsid == 0 && dw10 == NUMBER_OF_QUEUES && zero(&words[6..10]),
        admin::CREATE_CQ => {
            nsid == 0 && one_page && dw10 & 0xffff == 1 && dw11 == CONTIGUOUS | INTERRUPTS
        }
        admin::CREATE_SQ => {
            nsid == 0 && one_page && dw10 & 0xffff == 1 && dw11 == CONTIGUOUS | 1 << 16
        }
        _ => false,
    }
}

fn permit_io(words: &[u32; 16], context: &Context) -> bool {
    let Some(drive) = context.drive else {
        return false;
    };
    if drive.nsid == 0 || drive.nsid == u32::MAX || words[1] != drive.nsid {
        return false;
    }
    match words[0] as u8 {
        io::FLUSH => zero(&words[6..16]),
        io::READ => range_of(words, drive).is_some(),
        #[cfg(feature = "write")]
        io::WRITE => range_of(words, drive).is_some_and(|(lba, count)| {
            context.gate.is_some_and(|gate| gate.matches(drive) && gate.covers(lba, count))
        }),
        _ => false,
    }
}

/// The blocks a Read or Write names, if its other fields are zero and they are
/// inside the namespace.
fn range_of(words: &[u32; 16], drive: &Drive) -> Option<(u64, u64)> {
    // Dword 12 above the block count is protection, FUA and limited retry;
    // 13 to 15 are hints and protection tags. All zero.
    if words[12] & 0xffff_0000 != 0 || !zero(&words[13..16]) {
        return None;
    }
    let lba = u64::from(words[10]) | u64::from(words[11]) << 32;
    let count = u64::from(words[12]) + 1;
    let end = lba.checked_add(count)?;
    (end <= drive.blocks).then_some((lba, count))
}

/// The gate this binary was built with. `None` in the read-only build, and in
/// a write build given none of the five variables.
pub const fn compiled() -> Option<Gate> {
    #[cfg(feature = "write")]
    {
        const GATE: Option<Gate> = parse(
            option_env!("NACRE_NVME_SERIAL"),
            option_env!("NACRE_NVME_NSID"),
            option_env!("NACRE_NVME_BLOCK"),
            option_env!("NACRE_NVME_FIRST"),
            option_env!("NACRE_NVME_COUNT"),
        );
        GATE
    }
    #[cfg(not(feature = "write"))]
    None
}

/// What the gate this build holds says of itself, as text, in the binary
/// where `scripts/laptop-stick.py` finds and compares it with the window the
/// stick was meant for:
/// `nacre-gate: serial=<S> nsid=<N> block=<B> first=<F> count=<C>;` or
/// `nacre-gate: none;`.
pub struct GateText {
    bytes: [u8; 160],
    length: usize,
}

impl GateText {
    /// The text for `gate`.
    pub const fn of(gate: Option<Gate>) -> GateText {
        let mut text = GateText { bytes: [0; 160], length: 0 };
        text.put(b"nacre-gate: ");
        match gate {
            None => text.put(b"none"),
            Some(gate) => {
                text.put(b"serial=");
                let mut end = SERIAL_BYTES;
                while end > 0 && gate.serial[end - 1] == b' ' {
                    end -= 1;
                }
                let mut i = 0;
                while i < end {
                    text.put_byte(gate.serial[i]);
                    i += 1;
                }
                text.put(b" nsid=");
                text.number(gate.nsid as u64);
                text.put(b" block=");
                text.number(gate.block_bytes as u64);
                text.put(b" first=");
                text.number(gate.first);
                text.put(b" count=");
                text.number(gate.count);
            }
        }
        text.put(b";");
        text
    }

    const fn put_byte(&mut self, byte: u8) {
        assert!(self.length < self.bytes.len(), "the gate's text is too long");
        self.bytes[self.length] = byte;
        self.length += 1;
    }

    const fn put(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            self.put_byte(bytes[i]);
            i += 1;
        }
    }

    const fn number(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut n = 0;
        loop {
            digits[n] = b'0' + (value % 10) as u8;
            n += 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        while n > 0 {
            n -= 1;
            self.put_byte(digits[n]);
        }
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.length]).unwrap_or("the gate text is not text")
    }
}

/// The text of [`compiled`], once, in the binary.
pub static COMPILED_TEXT: GateText = GateText::of(compiled());

/// The serial the driver must find, if the build names one with
/// `NACRE_NVME_EXPECT_SERIAL`: a check of identity for the read-only build,
/// which has no gate. Off (`None`) when the variable is absent or empty.
pub const fn expected_serial() -> Option<[u8; SERIAL_BYTES]> {
    match option_env!("NACRE_NVME_EXPECT_SERIAL") {
        Some(text) if !text.is_empty() => {
            let text = text.as_bytes();
            assert!(text.len() <= SERIAL_BYTES, "NACRE_NVME_EXPECT_SERIAL is too long");
            let mut serial = [b' '; SERIAL_BYTES];
            let mut i = 0;
            while i < text.len() {
                serial[i] = text[i];
                i += 1;
            }
            Some(serial)
        }
        _ => None,
    }
}

/// Whether the binary was built to write at all.
pub const WRITE_BUILD: bool = cfg!(feature = "write");

/// The gate from its five strings. All absent or empty is no gate; a mistake
/// stops the build (this runs in a `const`).
#[cfg(any(test, feature = "write"))]
const fn parse(
    serial: Option<&str>,
    nsid: Option<&str>,
    block: Option<&str>,
    first: Option<&str>,
    count: Option<&str>,
) -> Option<Gate> {
    const fn given(value: Option<&str>) -> Option<&str> {
        match value {
            Some(v) if !v.is_empty() => Some(v),
            _ => None,
        }
    }
    const fn number(text: &str) -> u64 {
        let bytes = text.as_bytes();
        let mut value = 0u64;
        let mut i = 0;
        while i < bytes.len() {
            assert!(bytes[i] >= b'0' && bytes[i] <= b'9', "the NVMe gate: a number is not decimal");
            value = match value.checked_mul(10) {
                Some(v) => match v.checked_add((bytes[i] - b'0') as u64) {
                    Some(v) => v,
                    None => panic!("the NVMe gate: a number is too large"),
                },
                None => panic!("the NVMe gate: a number is too large"),
            };
            i += 1;
        }
        value
    }
    match (given(serial), given(nsid), given(block), given(first), given(count)) {
        (None, None, None, None, None) => None,
        (Some(serial), Some(nsid), Some(block), Some(first), Some(count)) => {
            let text = serial.as_bytes();
            assert!(text.len() <= SERIAL_BYTES, "the NVMe gate: the serial number is too long");
            let mut serial = [b' '; SERIAL_BYTES];
            let mut i = 0;
            while i < text.len() {
                serial[i] = text[i];
                i += 1;
            }
            let (nsid, block, first, count) = (number(nsid), number(block), number(first), number(count));
            assert!(nsid > 0 && nsid < u32::MAX as u64, "the NVMe gate: not a namespace");
            assert!(block == 512 || block == 4096, "the NVMe gate: the block is not 512 or 4096");
            assert!(count > 0 && first.checked_add(count).is_some(), "the NVMe gate: the window is empty or wraps");
            // The partition table's blocks are never in a window.
            assert!(first >= 34, "the NVMe gate: the window covers the start of the disk");
            Some(Gate { serial, nsid: nsid as u32, block_bytes: block as u32, first, count })
        }
        _ => panic!("the NVMe gate: give all of SERIAL, NSID, BLOCK, FIRST and COUNT, or none"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIAL: [u8; SERIAL_BYTES] = *b"S1                  ";
    const GATE: Gate = Gate { serial: SERIAL, nsid: 1, block_bytes: 512, first: 1000, count: 100 };
    const DRIVE: Drive = Drive { serial: SERIAL, nsid: 1, block_bytes: 512, blocks: 10_000 };

    fn context() -> Context<'static> {
        Context { gate: Some(&GATE), drive: Some(&DRIVE) }
    }

    fn io_entry(opcode: u8, nsid: u32, lba: u64, count: u32) -> IoEntry {
        let mut e = IoEntry::new(opcode, nsid).pointers(0x1000, 0);
        e.words[10] = lba as u32;
        e.words[11] = (lba >> 32) as u32;
        e.words[12] = count - 1;
        e
    }

    fn allows(e: &IoEntry, c: &Context) -> bool {
        permit(Submission::Io(e), c)
    }

    /// Every admin entry the driver sends.
    fn sent_admin() -> [AdminEntry; 6] {
        [
            AdminEntry::identify(cns::CONTROLLER, 0, 0x1000),
            AdminEntry::identify(cns::ACTIVE, 0, 0x1000),
            AdminEntry::identify(cns::NAMESPACE, 1, 0x1000),
            AdminEntry::one_queue_pair(),
            AdminEntry::create_cq(8, 0x1000),
            AdminEntry::create_sq(8, 0x1000),
        ]
    }

    /// The opcodes of commands that change media or the drive's state.
    const DESTRUCTIVE_ADMIN: [u8; 18] = [
        0x00, 0x04, 0x09, 0x0d, 0x10, 0x11, 0x14, 0x15, 0x19, 0x1c, 0x21, 0x24, 0x7c, 0x7f, 0x80, 0x81, 0x82, 0x84,
    ];
    const DESTRUCTIVE_IO: [u8; 10] = [0x01, 0x04, 0x08, 0x09, 0x0d, 0x11, 0x15, 0x19, 0x79, 0x7d];

    #[test]
    fn what_the_driver_sends_is_permitted() {
        for e in sent_admin() {
            assert!(permit(Submission::Admin(&e), &context()), "{e:?}");
        }
        assert!(allows(&IoEntry::read(1, 0, 8, 0x1000, 0x2000), &context()));
        assert!(allows(&IoEntry::flush(1), &context()));
    }

    /// Every opcode, with no field set, with the fields of a command the
    /// driver sends, and with every dword set.
    #[test]
    fn every_admin_opcode() {
        let allowed = [admin::CREATE_SQ, admin::CREATE_CQ, admin::IDENTIFY, admin::SET_FEATURES];
        for opcode in 0..=255u8 {
            let mut shapes = [AdminEntry::new(opcode, 0); 9];
            for (i, sent) in sent_admin().into_iter().enumerate() {
                shapes[i] = sent;
                shapes[i].words[0] = u32::from(opcode);
            }
            shapes[7] = AdminEntry::new(opcode, u32::MAX);
            shapes[7].words[1..].fill(u32::MAX);
            shapes[8] = AdminEntry::new(opcode, 1).pointers(0x1000, 0);
            for e in shapes {
                if permit(Submission::Admin(&e), &context()) {
                    assert!(allowed.contains(&opcode), "admin {opcode:#x} {e:?}");
                }
            }
        }
        for opcode in DESTRUCTIVE_ADMIN {
            // Set Features (09h) is permitted in one form alone, checked below.
            if opcode == admin::SET_FEATURES {
                continue;
            }
            for mut e in sent_admin() {
                e.words[0] = u32::from(opcode);
                assert!(!permit(Submission::Admin(&e), &context()), "admin {opcode:#x} {e:?}");
            }
        }
    }

    #[test]
    fn set_features_is_the_queue_count_alone_and_never_saved() {
        let good = AdminEntry::one_queue_pair();
        for fid in 0..=255u32 {
            let mut e = good;
            e.words[10] = fid;
            assert_eq!(permit(Submission::Admin(&e), &context()), fid == NUMBER_OF_QUEUES);
            e.words[10] = fid | 1 << 31;
            assert!(!permit(Submission::Admin(&e), &context()));
        }
    }

    #[test]
    fn identify_names_three_structures() {
        for n in 0..=0x1ffu32 {
            let e = AdminEntry::identify(n, u32::from(n == 0), 0x1000);
            assert_eq!(permit(Submission::Admin(&e), &context()), n <= 2, "{n}");
        }
    }

    #[test]
    fn every_io_opcode() {
        let writes = cfg!(feature = "write");
        for opcode in 0..=255u8 {
            // Inside the window, inside the namespace, and with no fields.
            let inside = io_entry(opcode, 1, 1000, 8);
            let outside = io_entry(opcode, 1, 0, 8);
            let empty = IoEntry::new(opcode, 1);
            let read = opcode == io::READ;
            assert_eq!(allows(&inside, &context()), read || writes && opcode == 0x01, "{opcode:#x}");
            assert_eq!(allows(&outside, &context()), read, "{opcode:#x}");
            assert_eq!(allows(&empty, &context()), opcode == io::FLUSH || read, "{opcode:#x}");
            let mut full = IoEntry::new(opcode, 1);
            full.words[1..].fill(u32::MAX);
            assert!(!allows(&full, &context()));
        }
        for opcode in DESTRUCTIVE_IO {
            if opcode == 0x01 && writes {
                continue;
            }
            for lba in [0, 34, 999, 1000, 1050, 9992] {
                assert!(!allows(&io_entry(opcode, 1, lba, 1), &context()), "{opcode:#x} {lba}");
            }
        }
    }

    /// Every single-bit change of a permitted entry: whatever is still
    /// permitted keeps its opcode and stays where it may be.
    #[test]
    fn one_flipped_bit() {
        for e in sent_admin() {
            for bit in 0..512 {
                let mut f = e;
                f.words[bit / 32] ^= 1 << (bit % 32);
                if permit(Submission::Admin(&f), &context()) {
                    assert!(
                        f.opcode() == e.opcode() || (16..32).contains(&bit),
                        "bit {bit} of {e:?}"
                    );
                    if f.opcode() == admin::SET_FEATURES {
                        assert_eq!(f.words[10], NUMBER_OF_QUEUES);
                    }
                }
            }
        }
        let mut entries = [
            io_entry(io::READ, 1, 1000, 8),
            IoEntry::flush(1),
            io_entry(io::READ, 1, 1000, 8),
        ];
        if cfg!(feature = "write") {
            entries[2].words[0] = 0x01;
        }
        for e in entries {
            assert!(allows(&e, &context()));
            for bit in 0..512 {
                let mut f = e;
                f.words[bit / 32] ^= 1 << (bit % 32);
                if allows(&f, &context()) {
                    assert!(matches!(f.opcode(), 0x00..=0x02));
                    assert!(cfg!(feature = "write") || f.opcode() != 0x01);
                    if f.opcode() == 0x01 {
                        let lba = u64::from(f.words[10]) | u64::from(f.words[11]) << 32;
                        assert!(GATE.covers(lba, u64::from(f.words[12]) + 1), "{f:?}");
                        assert_eq!(f.words[1], 1);
                    }
                }
            }
        }
    }

    #[test]
    fn reads_stay_inside_the_namespace() {
        let c = context();
        assert!(allows(&io_entry(io::READ, 1, 9999, 1), &c));
        assert!(!allows(&io_entry(io::READ, 1, 9999, 2), &c));
        assert!(!allows(&io_entry(io::READ, 1, u64::MAX, 2), &c));
        assert!(!allows(&io_entry(io::READ, 2, 0, 1), &c));
        assert!(!allows(&io_entry(io::READ, u32::MAX, 0, 1), &c));
        let none = Context { gate: Some(&GATE), drive: None };
        assert!(!allows(&io_entry(io::READ, 1, 0, 1), &none));
        assert!(!allows(&IoEntry::flush(1), &none));
    }

    #[cfg(feature = "write")]
    #[test]
    fn window_edges() {
        let write = |lba, count| IoEntry::write(1, lba, count, 0x1000, 0);
        let c = context();
        assert!(allows(&write(1000, 100), &c));
        assert!(allows(&write(1000, 1), &c));
        assert!(allows(&write(1099, 1), &c));
        for (lba, count) in [
            (999, 1), (999, 2), (1099, 2), (1100, 1), (1000, 101), (0, 1), (1, 1), (9999, 1),
            (900, 300), (1 << 32 | 1000, 1), (u64::MAX, 1), (u64::MAX - 10, 100), (1000, 65536),
        ] {
            assert!(!allows(&write(lba, count), &c), "{lba} {count}");
        }
        // Every start and length around the window.
        for lba in 990..1110u64 {
            for count in 1..=110u32 {
                let inside = lba >= 1000 && lba + u64::from(count) <= 1100;
                assert_eq!(allows(&write(lba, count), &c), inside, "{lba} {count}");
            }
        }
        let mut fua = write(1000, 1);
        fua.words[12] |= 1 << 30;
        assert!(!allows(&fua, &c));
    }

    #[cfg(feature = "write")]
    #[test]
    fn the_gate_is_for_one_drive() {
        let e = IoEntry::write(1, 1000, 1, 0x1000, 0);
        let mut other = DRIVE;
        other.serial[1] = b'2';
        let mut reformatted = DRIVE;
        reformatted.block_bytes = 4096;
        let mut short = DRIVE;
        short.blocks = 1000;
        let mut second = DRIVE;
        second.nsid = 2;
        for drive in [other, reformatted, short, second] {
            let c = Context { gate: Some(&GATE), drive: Some(&drive) };
            assert!(!allows(&e, &c), "{drive:?}");
        }
        assert!(!allows(&e, &Context { gate: None, drive: Some(&DRIVE) }));
        let empty = Gate { count: 0, ..GATE };
        assert!(!allows(&e, &Context { gate: Some(&empty), drive: Some(&DRIVE) }));
        let wraps = Gate { first: u64::MAX, count: 2, ..GATE };
        assert!(!allows(&e, &Context { gate: Some(&wraps), drive: Some(&DRIVE) }));
    }

    /// Random entries: nothing permitted writes outside the window.
    #[test]
    fn random_entries() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..2_000_000 {
            let mut e = IoEntry::new((next() % 4) as u8, (next() % 3) as u32);
            e.words[10] = 900 + (next() % 300) as u32;
            e.words[12] = (next() % 200) as u32;
            if next() % 4 == 0 {
                let at = (next() % 16) as usize;
                e.words[at] ^= 1 << (next() % 32);
            }
            if allows(&e, &context()) {
                assert!(matches!(e.opcode(), 0x00..=0x02), "{e:?}");
                if e.opcode() == 0x01 {
                    assert!(cfg!(feature = "write"));
                    let lba = u64::from(e.words[10]) | u64::from(e.words[11]) << 32;
                    assert!(lba >= 1000 && lba + u64::from(e.words[12]) < 1100);
                }
            }
        }
    }

    /// The property the gate exists for, over entries made of random words
    /// (small values, single bits and full words mixed, so that every field is
    /// reached), random drives and random gates: whatever is permitted is, on
    /// the admin queue, one of four opcodes, and on an I/O queue Read, Flush
    /// or, in the write build, a Write that the gate names the drive for and
    /// whose every block is inside the window and the drive.
    #[test]
    fn whatever_is_permitted_is_a_read_a_flush_or_a_gated_write() {
        let mut x = 0x1234_5678_9abc_def1u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let word = |n: &mut dyn FnMut() -> u64| -> u32 {
            match n() % 6 {
                0 => 0,
                1 => 1,
                2 => (n() % 16) as u32,
                3 => 1 << (n() % 32),
                4 => (n() % 3000) as u32,
                _ => n() as u32,
            }
        };
        let (mut writes, mut reads, mut flushes) = (0u32, 0u32, 0u32);
        for _ in 0..3_000_000 {
            let drive = Drive {
                serial: if next() % 8 == 0 { *b"S2                  " } else { SERIAL },
                nsid: [1, 1, 1, 2, 0, u32::MAX][(next() % 6) as usize],
                block_bytes: if next() % 8 == 0 { 4096 } else { 512 },
                blocks: [10_000, 1100, 1099, 5000][(next() % 4) as usize],
            };
            let gate = Gate {
                first: [1000, 34, 0, u64::MAX - 5][(next() % 4) as usize],
                count: [100, 1, 0, 50, u64::MAX][(next() % 5) as usize],
                ..GATE
            };
            let context = Context { gate: if next() % 6 == 0 { None } else { Some(&gate) }, drive: Some(&drive) };
            let mut e = IoEntry::new([0, 1, 2, (next() % 256) as u8][(next() % 4) as usize], [1, 1, 2, 0][(next() % 4) as usize]);
            for i in 2..16 {
                if next() % 3 == 0 {
                    e.words[i] = word(&mut next);
                }
            }
            e.words[10] = [1000, 1050, 999, 1099, 1100, 0, word(&mut next)][(next() % 7) as usize];
            e.words[12] = [0, 7, 99, 100, 0x8000_0000, 0x4000_0000, word(&mut next)][(next() % 7) as usize];
            if allows(&e, &context) {
                let lba = u64::from(e.words[10]) | u64::from(e.words[11]) << 32;
                let count = u64::from(e.words[12]) + 1;
                match e.opcode() {
                    io::FLUSH => flushes += 1,
                    io::READ => {
                        reads += 1;
                        assert!(lba + count <= drive.blocks, "{e:?}");
                    }
                    0x01 => {
                        writes += 1;
                        assert!(cfg!(feature = "write"), "{e:?}");
                        assert!(gate.matches(&drive) && gate.covers(lba, count), "{e:?} {gate:?} {drive:?}");
                        assert!(lba + count <= drive.blocks && e.words[1] == drive.nsid, "{e:?}");
                        assert!(e.words[12] >> 16 == 0 && zero(&e.words[13..16]), "{e:?}");
                    }
                    other => panic!("opcode {other:#x} permitted: {e:?}"),
                }
            }
            // The admin queue, the same entry as an admin command.
            let a = AdminEntry { words: e.words };
            if permit(Submission::Admin(&a), &context) {
                assert!(
                    [admin::IDENTIFY, admin::SET_FEATURES, admin::CREATE_CQ, admin::CREATE_SQ].contains(&a.opcode()),
                    "{a:?}"
                );
            }
        }
        assert!(reads > 100 && flushes > 100, "the generator reached too little: {reads} {flushes}");
        assert!(!cfg!(feature = "write") || writes > 100, "the generator wrote too little: {writes}");
    }

    #[test]
    fn the_gate_says_itself_in_a_line_the_stick_script_can_read() {
        assert_eq!(
            GateText::of(Some(GATE)).as_str(),
            "nacre-gate: serial=S1 nsid=1 block=512 first=1000 count=100;"
        );
        assert_eq!(GateText::of(None).as_str(), "nacre-gate: none;");
        let big = Gate { first: 1_955_739_648, count: 41_943_040, block_bytes: 4096, nsid: 4_000_000_000, ..GATE };
        assert_eq!(
            GateText::of(Some(big)).as_str(),
            "nacre-gate: serial=S1 nsid=4000000000 block=4096 first=1955739648 count=41943040;"
        );
        let zero = Gate { first: 0, ..GATE };
        assert!(GateText::of(Some(zero)).as_str().contains("first=0 count"));
        assert_eq!(COMPILED_TEXT.as_str().starts_with("nacre-gate: "), true);
    }

    #[test]
    fn the_gate_from_strings() {
        let s = |t| Some(t);
        assert_eq!(parse(None, None, None, None, None), None);
        assert_eq!(parse(s(""), s(""), s(""), s(""), s("")), None);
        let gate = parse(s("S1"), s("1"), s("512"), s("1000"), s("100")).unwrap();
        assert_eq!(gate, GATE);
    }

    #[test]
    #[should_panic(expected = "give all")]
    fn half_a_gate_is_an_error() {
        parse(Some("S1"), Some("1"), Some("512"), Some("1000"), None);
    }

    #[test]
    #[should_panic(expected = "start of the disk")]
    fn a_window_over_the_table_is_an_error() {
        parse(Some("S1"), Some("1"), Some("512"), Some("0"), Some("100"));
    }

    #[test]
    fn the_read_only_build_has_no_gate() {
        if !cfg!(feature = "write") {
            assert_eq!(compiled(), None);
            assert!(!WRITE_BUILD);
        }
    }

    /// The stick for the owner's laptop (`docs/laptop-measurements.md`) is the
    /// read-only build. Whatever else is true of an entry, in that build only
    /// Read and Flush are ever admitted: not Write, Write Uncorrectable, Write
    /// Zeroes, Dataset Management (trim), Verify, Copy, Compare, Reservation
    /// commands or any vendor opcode, in or out of a window that names the
    /// drive, with or without a gate, in the namespace or past its end, at any
    /// block count.
    #[test]
    #[cfg(not(feature = "write"))]
    fn the_read_only_build_admits_only_read_and_flush() {
        let none = Context { gate: None, drive: Some(&DRIVE) };
        for context in [context(), none] {
            for opcode in 0..=255u8 {
                for lba in [0, 1, 33, 34, 1000, 1099, 9_999, 10_000, u64::MAX] {
                    for count in [1u32, 2, 8, 1000, u32::MAX] {
                        for nsid in [0, 1, 2, u32::MAX] {
                            let mut e = io_entry(opcode, nsid, lba, count);
                            for dwords in [&e.words[..], &IoEntry::new(opcode, nsid).words[..]] {
                                let entry = IoEntry { words: dwords.try_into().unwrap() };
                                let admitted = allows(&entry, &context);
                                assert!(!admitted || opcode == io::READ || opcode == io::FLUSH, "{opcode:#x}");
                            }
                            // Fields a Write or a trim would use.
                            e.words[13] = 1;
                            assert!(!allows(&e, &context), "{opcode:#x}");
                        }
                    }
                }
            }
        }
        // And a context whose gate names this very drive does not help.
        for opcode in [0x01u8, 0x04, 0x08, 0x09, 0x0c] {
            assert!(!allows(&io_entry(opcode, 1, 1000, 8), &context()), "{opcode:#x}");
        }
        assert!(!WRITE_BUILD && compiled().is_none());
    }
}
