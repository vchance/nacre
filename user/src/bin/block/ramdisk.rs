//! Test only (`ramdisk-test`): a block service out of this program's own
//! memory, with no device and no DMA space, to run `serve_copying` on the real
//! kernel (`docs/design-usb.md` 4.1). The root task is its client
//! (`root/ramdisk.rs`); line `x86-ramdisk` of the matrix.

use user::mapping::Spot;
use core::cell::Cell;

use nacre_blk::{Info, Mark, ID_BYTES};
use user::blockserve::{
    serve_copying, Batch, ClientBuffer, CopyDevice, CopyError, Ended, Extent, Outcome, Root, Roots,
};
use user::{allocate, clock, map, println, range_create, range_info, signal, slots, wait, BUDGET};

/// The argument's bit that asks for this program as a RAM disk, and those of
/// its kinds. `root/ramdisk.rs` has the same.
pub const RAM: usize = 1 << 62;
const READ_ONLY: usize = 1;
/// A disk that can leave: after a `FLUSH` while nobody calls, and at a read of
/// its last block.
const MORTAL: usize = 2;

/// Root lends both: a write at `PAUSE_BLOCK` signals the first half way through
/// its copy and waits on the second.
const PAUSED: u64 = 2;
const GO: u64 = 3;
const PAUSE_BLOCK: u64 = 96;
const LAST_WAIT_NS: u64 = 200_000_000;
const POLL_NS: u64 = 20_000_000;
/// The most one request moves, less than a window so that the loop is seen to
/// refuse more.
const MOST: usize = 16 * 1024;

const LOGICAL: usize = 512;
const PAGES: usize = 16;
const BLOCKS: u64 = (PAGES * 4096 / LOGICAL) as u64;
/// Where the disk's memory, the bounce buffer and the clients' buffers are
/// mapped.
const DISK_AT: Spot = user::spot!(0x5a00_0000, 16 << 20);
const BOUNCE_AT: Spot = user::spot!(0x5b00_0000, 16 << 20);
const CLIENT_AT: Spot = user::spot!(0xc100_0000, nacre_blk::MAX_SESSIONS * 2 * nacre_blk::STRIDE);
pub(super) const SPOTS: &[Spot] = &[DISK_AT, BOUNCE_AT, CLIENT_AT];

struct Ram {
    mortal: bool,
    /// When to say it has left, once a `FLUSH` has been asked.
    leaves: Cell<Option<u64>>,
}

impl Ram {
    /// One transfer between the client's buffer at `offset` and the disk. A
    /// write goes to the bounce buffer first and reaches the disk only whole:
    /// what a failed copy left behind is never on it.
    fn copy(buffer: &mut ClientBuffer, write: bool, offset: u64, block: u64, bytes: u32) -> Outcome {
        let (from, length) = (block as usize * LOGICAL, bytes as usize);
        assert!(block < BLOCKS && from + length <= PAGES * 4096, "the loop admitted a block past the disk");
        assert!(length <= MOST, "the loop admitted more than one request may move");
        let disk = (DISK_AT.here() + from) as *mut u8;
        if !write {
            // SAFETY: `disk` is `length` bytes of the disk's own mapping (the
            // first assertion), which lasts as long as the program.
            return outcome(unsafe { buffer.copy_out(offset, disk, length) });
        }
        let bounce = BOUNCE_AT.here() as *mut u8;
        let half = if block == PAUSE_BLOCK { length / 2 } else { length };
        // SAFETY: `bounce` is `MOST` bytes of this program's own mapping, and
        // `length` is at most that (the second assertion).
        let mut copied = unsafe { buffer.copy_in(offset, bounce, half) };
        if copied.is_ok() && half < length {
            let _ = signal(PAUSED);
            let _ = wait(GO);
            // SAFETY: as above, the rest of the same `length` bytes.
            copied = unsafe { buffer.copy_in(offset + half as u64, bounce.add(half), length - half) };
        }
        if copied.is_ok() {
            // SAFETY: the two mappings above, `length` bytes of each.
            unsafe { core::ptr::copy_nonoverlapping(bounce, disk, length) };
        }
        outcome(copied)
    }
}

/// The loop answers `GONE` for a lost buffer, whatever is said here.
fn outcome(copied: Result<(), CopyError>) -> Outcome {
    match copied {
        Ok(()) => Outcome::Ok,
        Err(CopyError::Lost | CopyError::Range) => Outcome::Invalid,
    }
}

impl CopyDevice for Ram {
    fn read(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome {
        if self.mortal && block == BLOCKS - 1 {
            return Outcome::Gone;
        }
        Self::copy(buffer, false, 0, block, bytes)
    }

    fn write(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome {
        Self::copy(buffer, true, 0, block, bytes)
    }

    fn flush(&mut self) -> Outcome {
        if self.mortal {
            self.leaves.set(Some(clock().saturating_add(LAST_WAIT_NS)));
        }
        Outcome::Ok
    }

    fn many(&mut self, buffer: &mut ClientBuffer, write: bool, extents: &[Extent]) -> Batch {
        for (index, e) in extents.iter().enumerate() {
            if self.mortal && !write && e.block == BLOCKS - 1 {
                return Batch::Failed(index, Outcome::Gone);
            }
            let outcome = Self::copy(buffer, write, e.offset, e.block, e.bytes);
            if outcome != Outcome::Ok {
                return Batch::Failed(index, outcome);
            }
        }
        Batch::Done
    }

    fn shutdown(&mut self) -> Outcome {
        Outcome::Ok
    }

    /// A write is a copy in memory, which does not fail once the client's bytes are here.
    fn doubts(&self) -> u64 {
        0
    }

    fn poll_ns(&self) -> Option<u64> {
        self.mortal.then_some(POLL_NS)
    }

    fn departed(&mut self) -> bool {
        self.leaves.get().is_some_and(|at| clock() >= at)
    }
}

pub fn run(argument: usize, clients: u64) {
    for slot in [clients, PAUSED, GO] {
        slots::reserve(slot);
    }
    match serve(argument & READ_ONLY != 0, argument & MORTAL != 0, clients) {
        Ok(Ended::ShutDown) => println!("ramdisk: stopped"),
        Ok(Ended::Gone) => println!("ramdisk: gone"),
        Err(what) => println!("ramdisk: WRONG, {what}"),
    }
}

fn serve(read_only: bool, mortal: bool, clients: u64) -> Result<Ended, &'static str> {
    let memory = allocate(PAGES).map_err(|_| "no memory for the disk")?;
    map(memory, DISK_AT.at(PAGES * 4096)).map_err(|_| "the disk could not be mapped")?;
    let bounce = allocate(MOST / 4096).map_err(|_| "no bounce buffer")?;
    map(bounce, BOUNCE_AT.at(MOST)).map_err(|_| "the bounce buffer could not be mapped")?;
    let root = range_create(BUDGET, 0, BLOCKS, u64::from(!read_only)).map_err(|_| "no range")?;
    let origin = range_info(root).map_err(|_| "the range could not be read")?.origin;
    let info = Info {
        logical: LOGICAL as u32,
        physical: LOGICAL as u32,
        blocks: BLOCKS,
        max_transfer: MOST as u64,
        depth: 1,
        volatile_cache: false,
        flush: true,
        fua: false,
        read_only,
        writes_refused: read_only,
        mark: Mark::Confined,
        identity: [0; ID_BYTES],
    };
    let roots = Roots { read: Root { slot: root, origin, start: 0, blocks: BLOCKS }, write: None };
    serve_copying(&mut Ram { mortal, leaves: Cell::new(None) }, clients, CLIENT_AT, info, roots)
}
