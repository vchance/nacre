//! Test only (`ramdisk-test`): a block service out of this program's own
//! memory, with no device and no DMA space, to run `serve_copying` on the real
//! kernel (`docs/design-usb.md` 4.1). The root task is its client
//! (`root/ramdisk.rs`); line `x86-ramdisk` of the matrix.

use nacre_blk::{Info, Mark, ID_BYTES, MAX_TRANSFER};
use user::blockserve::{
    serve_copying, Batch, ClientBuffer, CopyDevice, CopyError, Extent, Outcome, Root, Roots,
};
use user::{allocate, map, println, range_create, range_info, slots, BUDGET};

/// The argument's bit that asks for this program as a RAM disk, and the one
/// that makes it read-only. `root/ramdisk.rs` has the same two.
pub const RAM: usize = 1 << 62;
const READ_ONLY: usize = 1;

const LOGICAL: usize = 512;
const PAGES: usize = 16;
const BLOCKS: u64 = (PAGES * 4096 / LOGICAL) as u64;
/// Where the disk's memory and the clients' buffers are mapped.
const DISK_AT: usize = 0x4000_5800_0000;
const CLIENT_AT: usize = 0x4000_c000_0000;

struct Ram;

impl Ram {
    /// One transfer between the client's buffer at `offset` and the disk.
    fn copy(buffer: &mut ClientBuffer, write: bool, offset: u64, block: u64, bytes: u32) -> Outcome {
        let (from, length) = (block as usize * LOGICAL, bytes as usize);
        assert!(block < BLOCKS && from + length <= PAGES * 4096, "the loop admitted a block past the disk");
        let disk = (DISK_AT + from) as *mut u8;
        // SAFETY: `disk` is `length` bytes of the disk's own mapping (the
        // assertion), which lasts as long as the program.
        let copied = unsafe {
            if write {
                buffer.copy_in(offset, disk, length)
            } else {
                buffer.copy_out(offset, disk, length)
            }
        };
        match copied {
            Ok(()) => Outcome::Ok,
            // The loop answers `GONE` for a lost buffer, whatever is said here.
            Err(CopyError::Lost | CopyError::Range) => Outcome::Invalid,
        }
    }
}

impl CopyDevice for Ram {
    fn read(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome {
        Self::copy(buffer, false, 0, block, bytes)
    }

    fn write(&mut self, buffer: &mut ClientBuffer, block: u64, bytes: u32) -> Outcome {
        Self::copy(buffer, true, 0, block, bytes)
    }

    fn flush(&mut self) -> Outcome {
        Outcome::Ok
    }

    fn many(&mut self, buffer: &mut ClientBuffer, write: bool, extents: &[Extent]) -> Batch {
        for (index, e) in extents.iter().enumerate() {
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
}

pub fn run(argument: usize, clients: u64) {
    slots::reserve(clients);
    match serve(argument & READ_ONLY != 0, clients) {
        Ok(()) => println!("ramdisk: stopped"),
        Err(what) => println!("ramdisk: WRONG, {what}"),
    }
}

fn serve(read_only: bool, clients: u64) -> Result<(), &'static str> {
    let memory = allocate(PAGES).map_err(|_| "no memory for the disk")?;
    map(memory, DISK_AT).map_err(|_| "the disk could not be mapped")?;
    let root = range_create(BUDGET, 0, BLOCKS, u64::from(!read_only)).map_err(|_| "no range")?;
    let origin = range_info(root).map_err(|_| "the range could not be read")?.origin;
    let info = Info {
        logical: LOGICAL as u32,
        physical: LOGICAL as u32,
        blocks: BLOCKS,
        max_transfer: MAX_TRANSFER,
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
    serve_copying(&mut Ram, clients, CLIENT_AT, info, roots)
}
