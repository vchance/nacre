//! The write build's test of the stick (`docs/design-usb.md` 7.6; matrix lines
//! `x86-usb-write*`), after the read test, on the driver that test leaves. The
//! root task holds the badge that may write, as the report saver will, and
//! the read test's first client is the one that may not.
//!
//! What it writes is the script's pattern under a mask that says which write
//! it was (`usb_written` in `scripts/test-matrix.py`, which has the same list
//! and compares the image with it from outside). The script decides what is
//! tried by what it gives QEMU: a write-protected stick says so in `INFO`, a
//! stick whose flush fails shows at the first flush, and a disk of
//! [`PULL_BLOCKS`] blocks is written without pause until it is pulled.

use user::mapping::Spot;
use nacre_blk::{answer, info_flag, op, WRITER_BADGE};
use user::{allocate, call, clock, map, println, revoke, Error, Message};

use super::{expect, holds, open, pattern, Running, CALL_NS, CLIENT_PAGES, FIRST_AT, LARGE_AT, LARGE_PAGES, TOLD};

/// The disk of the line that pulls the stick.
const PULL_BLOCKS: u64 = 16393;
/// The blocks it writes over and over, 2 MiB.
const PULL_FIRST: u64 = 8192;
const PULL_COUNT: u64 = 4096;
const ROUNDS: u64 = 200;
/// The sector where the script says that a stick may be overwritten, and what
/// it says there. Nothing else reads or writes the sector.
const SIGNATURE_SECTOR: u64 = 12600;
const SIGNATURE: &[u8] = b"NACRE usbwrite: this test stick may be overwritten";
/// A buffer that is taken away under a write.
const LOST_AT: Spot = Spot::new(0xe800_0000, 16 << 20);

/// What write `tag` puts over the pattern.
fn mask(tag: u32) -> u32 {
    0x5a00_0000 | tag.wrapping_mul(0x0001_0101)
}

/// Fills `count` blocks of the buffer at `at` with what write `tag` puts at
/// block `block`.
fn fill(at: usize, block: u64, count: u64, size: u64, tag: u32) {
    for i in 0..(count * size / 4) as usize {
        let sector = block * (size / 512) + (i / 128) as u64;
        // SAFETY: the caller's own mapping of at least `count` blocks at `at`.
        unsafe { ((at + 4 * i) as *mut u32).write_volatile(pattern(sector, (i % 128) as u64) ^ mask(tag)) };
    }
}

/// Whether the buffer at `at` holds what write `tag` put at `block`.
fn wrote(at: usize, block: u64, count: u64, size: u64, tag: u32) -> bool {
    (0..(count * size / 4) as usize).all(|i| {
        let sector = block * (size / 512) + (i / 128) as u64;
        // SAFETY: as in `fill`.
        let word = unsafe { ((at + 4 * i) as *const u32).read_volatile() };
        word == pattern(sector, (i % 128) as u64) ^ mask(tag)
    })
}

/// Writes the list of extents at the start of the buffer at `at`.
fn list(at: usize, extents: &[(u64, u64, u64)]) {
    for (i, &(offset, block, count)) in extents.iter().enumerate() {
        for (k, byte) in nacre_blk::entry(offset, block, count).into_iter().enumerate() {
            // SAFETY: the list page of the caller's own buffer.
            unsafe { ((at + i * nacre_blk::EXTENT_BYTES + k) as *mut u8).write_volatile(byte) };
        }
    }
}

/// A call's label; [`TOLD`] added when the kernel says that the driver is gone.
fn ask(to: u64, label: u32, words: [u64; 4]) -> u32 {
    match call(to, &Message::new(label, words), 0, clock().saturating_add(CALL_NS)) {
        Ok(answered) => answered.label,
        Err(Error::Gone) => TOLD | answer::GONE,
        Err(_) => u32::MAX,
    }
}

/// The flags of `INFO` that say whether writes are taken.
fn flags(to: u64) -> Result<u64, &'static str> {
    let info = call(to, &Message::new(op::INFO, [0; 4]), 0, clock().saturating_add(CALL_NS));
    let words = info.map_err(|_| "no answer to INFO")?.words;
    Ok(words[3] & (info_flag::READ_ONLY | info_flag::WRITES_REFUSED | info_flag::FLUSH))
}

const REFUSED: u64 = info_flag::READ_ONLY | info_flag::WRITES_REFUSED;

/// `WRITE`, `WRITEV` and `FLUSH` of `to`, whose buffer is at `at`, are all
/// answered as a read-only disk answers them.
fn refused(to: u64, at: usize, block: u64, size: u64) -> Result<(), &'static str> {
    fill(at, block, 1, size, 99);
    expect(ask(to, op::WRITE, [block, 1, 0, 0]) == answer::READ_ONLY, "a WRITE was not refused")?;
    fill(at + 4096, block, 1, size, 99);
    list(at, &[(4096, block, 1)]);
    expect(ask(to, op::WRITEV, [1, 0, 0, 0]) == answer::READ_ONLY, "a WRITEV was not refused")?;
    expect(ask(to, op::FLUSH, [0; 4]) == answer::READ_ONLY, "a FLUSH was not refused")?;
    expect(ask(to, op::DERIVE, [block, 1, 1, 0]) == answer::READ_ONLY, "a range that may write was given")
}

/// The writer, whose session has the buffer at [`LARGE_AT`], and the client
/// without the right, whose session has the one at [`FIRST_AT`].
struct Both<'a> {
    running: &'a Running,
    writer: u64,
    other: u64,
    size: u64,
}

impl Both<'_> {
    /// One `WRITE` of `count` blocks from `block`, as write `tag`.
    fn write(&self, block: u64, count: u64, tag: u32) -> Result<(), &'static str> {
        fill(LARGE_AT.here(), block, count, self.size, tag);
        let label = ask(self.writer, op::WRITE, [block, count, 0, 0]);
        if label != answer::OK {
            println!("root: usbwrite: a write at block {block} was answered {label}");
        }
        expect(label == answer::OK, "a WRITE of the client that may write")
    }

    /// The writer reads them back.
    fn holds_write(&self, block: u64, count: u64, tag: u32) -> bool {
        ask(self.writer, op::READ, [block, count, 0, 0]) == answer::OK && wrote(LARGE_AT.here(), block, count, self.size, tag)
    }

    /// The other client reads `count` blocks the writes left alone.
    fn untouched(&self, block: u64, count: u64) -> bool {
        ask(self.other, op::READ, [block, count, 0, 0]) == answer::OK
            && holds(FIRST_AT.here(), block, (count * self.size) as usize, self.size)
    }

    fn all(&self) -> Result<(), &'static str> {
        let &Both { running, writer, other, size } = self;
        let blocks = running.blocks;
        let per = (LARGE_PAGES * 4096) as u64 / size;

        let single = [(0, 1, 2), (blocks / 2, 1, 3), (blocks - 1, 1, 4), (1001, 7, 5)];
        for (block, count, tag) in single {
            self.write(block, count, tag)?;
        }
        self.write(2000, per, 6)?;
        println!("root: usbwrite: single blocks, the last block and 2 MiB in one request are written");

        // The last is at the end of the disk; the middle one is more than one
        // command.
        let extents = [(4096, 7000, 3, 7), (16384, 9000, 200, 8), (16384 + 200 * size, blocks - 5, 3, 9)];
        for (offset, block, count, tag) in extents {
            fill(LARGE_AT.here() + offset as usize, block, count, size, tag);
        }
        list(LARGE_AT.here(), &extents.map(|(offset, block, count, _)| (offset, block, count)));
        expect(ask(writer, op::WRITEV, [3, 0, 0, 0]) == answer::OK, "a vectored write")?;
        expect(ask(writer, op::FLUSH, [0; 4]) == answer::OK, "a FLUSH after the writes")?;
        println!("root: usbwrite: a vectored write and a flush are done");

        for (block, count, tag) in single {
            expect(self.holds_write(block, count, tag), "a written block read back")?;
        }
        expect(self.holds_write(2000, per, 6), "2 MiB read back")?;
        for (_, block, count, tag) in extents {
            expect(self.holds_write(block, count, tag), "a vectored write read back")?;
        }
        expect(
            ask(other, op::READ, [9000, 100, 0, 0]) == answer::OK && wrote(FIRST_AT.here(), 9000, 100, size, 8),
            "the other client does not read what was written",
        )?;
        expect(self.untouched(299, 1) && self.untouched(308, 4) && self.untouched(6096, 8), "a neighbour changed")?;
        println!("root: usbwrite: what was written is read back, its neighbours are what they were");

        fill(LARGE_AT.here(), blocks - 1, 2, size, 90);
        expect(ask(writer, op::WRITE, [blocks - 1, 2, 0, 0]) == answer::INVALID, "a write past the end")?;
        expect(ask(writer, op::WRITE, [blocks, 1, 0, 0]) == answer::INVALID, "a write after the end")?;
        fill(LARGE_AT.here() + 4096, 12000, 1, size, 90);
        list(LARGE_AT.here(), &[(4096, 12000, 1), (8192, blocks - 1, 2)]);
        expect(ask(writer, op::WRITEV, [2, 0, 0, 0]) == answer::BAD_LIST, "a vectored write past the end")?;
        println!("root: usbwrite: writes past the end are refused whole");

        let seen = flags(writer)?;
        expect(seen == info_flag::FLUSH, "INFO of the client that may write")?;
        expect(flags(other)? == REFUSED, "INFO of the client that may not")?;
        refused(other, FIRST_AT.here(), 12000, size)?;
        expect(self.untouched(12000, 8), "a refused write is on the disk")?;
        println!("root: usbwrite: a second client is refused for WRITE, WRITEV, FLUSH and DERIVE, and INFO says so");

        // As the report saver narrows its session to its partition.
        expect(ask(writer, op::DERIVE, [13000, 16, 1, 0]) == answer::OK, "DERIVE with write")?;
        fill(LARGE_AT.here(), 13016, 1, size, 90);
        expect(ask(writer, op::WRITE, [13016, 1, 0, 0]) != answer::OK, "a write outside the narrowed range")?;
        self.write(13000, 2, 10)?;
        expect(ask(writer, op::DERIVE, [13000, 16, 0, 0]) == answer::OK, "DERIVE without write")?;
        fill(LARGE_AT.here(), 13004, 1, size, 90);
        expect(ask(writer, op::WRITE, [13004, 1, 0, 0]) == answer::READ_ONLY, "a write in a read range")?;
        println!("root: usbwrite: a narrowed session writes only inside its range");

        // The buffer goes before the driver copies from it.
        let lost = allocate(CLIENT_PAGES).map_err(|_| "no buffer")?;
        map(lost, LOST_AT.at()).map_err(|_| "the buffer could not be mapped")?;
        expect(open(writer, CLIENT_PAGES as u64, lost) == answer::OK, "OPEN with another buffer")?;
        let count = (CLIENT_PAGES * 4096) as u64 / size;
        fill(LOST_AT.here(), 14000, count, size, 90);
        revoke(lost).map_err(|_| "could not take the buffer back")?;
        expect(ask(writer, op::WRITE, [14000, count, 0, 0]) == answer::GONE, "a write from a buffer that is gone")?;
        user::delete(lost).map_err(|_| "could not delete")?;
        println!("root: usbwrite: a write whose buffer is gone is answered GONE");
        Ok(())
    }

    /// Writes 2 MiB and flushes, round after round, until the stick is pulled.
    fn until_pulled(&self) -> Result<(), &'static str> {
        for round in 1..=ROUNDS {
            fill(LARGE_AT.here(), PULL_FIRST, PULL_COUNT, self.size, 100 + round as u32);
            let wrote = ask(self.writer, op::WRITE, [PULL_FIRST, PULL_COUNT, 0, 0]);
            let (what, label) = match wrote {
                answer::OK => ("a flush", ask(self.writer, op::FLUSH, [0; 4])),
                label => ("a write", label),
            };
            if label != answer::OK {
                expect(label & !TOLD == answer::GONE, "a pulled stick was not GONE")?;
                expect(ask(self.writer, op::FLUSH, [0; 4]) != answer::OK, "a disk that is gone flushed")?;
                expect(ask(self.other, op::READ, [0, 1, 0, 0]) != answer::OK, "a disk that is gone answered")?;
                println!("root: usbwrite: the stick left in round {round}, {what} was answered GONE");
                return Ok(());
            }
            println!("root: usbwrite: round {round} flushed");
        }
        Err("the stick was not pulled")
    }
}

/// `first` and `big`: the read test's buffers, at [`FIRST_AT`] (the session of
/// the first client has it) and at [`LARGE_AT`].
pub(super) fn run(running: &Running, big: u64) -> Result<(), &'static str> {
    let &Running { writer, client: other, block_size: size, blocks, .. } = running;
    // The badge is the one the driver knows; no other test client has it.
    expect(WRITER_BADGE != nacre_blk::CLIENT_BADGE, "the writer's badge")?;
    let both = Both { running, writer, other, size };
    expect(open(writer, LARGE_PAGES as u64, big) == answer::OK, "OPEN of the client that may write")?;
    // Before anything is sent that could write: this overwrites the stick.
    expect(
        ask(writer, op::READ, [SIGNATURE_SECTOR / (size / 512), 1, 0, 0]) == answer::OK,
        "the test signature could not be read",
    )?;
    let signed = SIGNATURE.iter().enumerate().all(|(i, &byte)| {
        // SAFETY: the block just read into this program's own buffer.
        unsafe { ((LARGE_AT.here() + i) as *const u8).read_volatile() == byte }
    });
    if !signed {
        println!("root: usbwrite: the stick has no test signature: nothing is written");
        return Ok(());
    }
    if flags(writer)? & REFUSED == REFUSED {
        refused(writer, LARGE_AT.here(), 300, size)?;
        refused(other, FIRST_AT.here(), 300, size)?;
        expect(both.untouched(300, 8), "a refused write is on the disk")?;
        println!("root: usbwrite: the stick is write protected: every write and flush is refused");
        return Ok(());
    }

    both.write(300, 8, 1)?;
    let flushed = ask(writer, op::FLUSH, [0; 4]);
    if flushed != answer::OK {
        // The stick failed its flush: writes may be lost, and the driver
        // serves it no further.
        expect(ask(writer, op::FLUSH, [0; 4]) != answer::OK, "a FLUSH after a failed one was done")?;
        expect(ask(other, op::READ, [0, 1, 0, 0]) != answer::OK, "a disk that lost writes is still served")?;
        println!("root: usbwrite: a flush the stick failed was answered {flushed}, never OK; the disk is gone");
        return Ok(());
    }
    if blocks == PULL_BLOCKS {
        return both.until_pulled();
    }
    both.all()?;
    // The session of the lost buffer ended; a new one goes on.
    expect(open(writer, LARGE_PAGES as u64, big) == answer::OK, "OPEN after the lost buffer")?;
    expect(ask(writer, op::FLUSH, [0; 4]) == answer::OK, "a FLUSH at the end")?;
    expect(both.holds_write(13000, 2, 10) && both.untouched(14000, 128), "what the end holds")?;
    println!("root: usbwrite: done");
    Ok(())
}
