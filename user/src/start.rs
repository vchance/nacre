//! Both ends of the start block (`docs/design-posix.md` 4.2): where a parent
//! maps it and the status page in the program it starts, how it makes them,
//! and how the program reads the one and writes the other. The bytes are
//! `nacre_start`'s.

pub use nacre_start::{Handle, Libraries, Library, Start, kind};

use crate::mapping::{Addr, Spot};
use crate::spawn::{child_base, fill_address};
use abi::access;
use crate::{Error, allocate_from, delete, derive, map, map_into, rights};

/// The block in the program's windows, and the status page after it: an
/// address no library of ours maps at.
pub const BLOCK: Spot = crate::spot!(0x7_0000_0000, nacre_start::MOST);
pub const STATUS: Spot = BLOCK.after::<4096>();
/// For `mapping::apart`: what a parent maps into its child, and a child has.
pub const SPOTS: &[Spot] = &[BLOCK, STATUS];

/// Makes both for `child`, which does not run yet, out of `budget`, and maps
/// the status page here at `status` too: the block's address, which is the
/// program's argument, and the capability to the page, which the caller
/// deletes when it has read it.
///
/// Neither costs the program a place in its capability table.
pub fn prepare(
    child: u64,
    budget: u64,
    argv: &[&[u8]],
    handles: &[Handle<'_>],
    status: Addr,
) -> Result<(u64, u64), Error> {
    prepare_with(child, budget, argv, handles, &Libraries::default(), status)
}

/// [`prepare`], for a program that has `libraries` mapped.
pub fn prepare_with(
    child: u64,
    budget: u64,
    argv: &[&[u8]],
    handles: &[Handle<'_>],
    libraries: &Libraries<'_>,
    status: Addr,
) -> Result<(u64, u64), Error> {
    let base = child_base();
    let address = BLOCK.in_child(base, 4096).get();
    let bytes = nacre_start::size(argv, &[], handles, libraries).map_err(|_| Error::Invalid)?.next_multiple_of(4096);
    let block = allocate_from(budget, bytes / 4096)?;
    let written = fill(block, bytes, argv, handles, libraries, STATUS.in_child(base, 4096).get() as u64)
        .and_then(|()| map_into(child, block, BLOCK.in_child(base, bytes), access::READ_ONLY));
    // The program's mapping holds the memory.
    let removed = delete(block);
    written.and(removed)?;
    let page = allocate_from(budget, 1)?;
    let mapped = map_into(child, page, STATUS.in_child(base, 4096), access::READ_WRITE).and_then(|()| map(page, status));
    if let Err(error) = mapped {
        let _ = delete(page);
        return Err(error);
    }
    Ok((address as u64, page))
}

/// Writes the block into `memory`, of `bytes` bytes, through a mapping that is gone
/// again when this returns.
fn fill(
    memory: u64,
    bytes: usize,
    argv: &[&[u8]],
    handles: &[Handle<'_>],
    libraries: &Libraries<'_>,
    status: u64,
) -> Result<(), Error> {
    let through = derive(memory, rights::READ | rights::WRITE, 0)?;
    let window = fill_address();
    let written = map(through, crate::spawn::fill_at(bytes)).and_then(|()| {
        // SAFETY: the object, of `bytes` bytes, was just mapped writable at `window`,
        // where nothing else of this program's is, and the program it is for
        // does not run yet.
        let out = unsafe { core::slice::from_raw_parts_mut(window as *mut u8, bytes) };
        nacre_start::write_with(out, argv, &[], handles, status, libraries).map(drop).map_err(|_| Error::Invalid)
    });
    let removed = delete(through);
    written.and(removed)
}

/// What the parent that reads the status page at `status` finds: the exit
/// code, if the program said one.
///
/// # Safety
/// `status` must be a page that `prepare` mapped here and that has not been
/// deleted or destroyed since.
pub unsafe fn exit_code(status: usize) -> Option<u32> {
    // SAFETY: the caller's. The program may write the word at any time, so it
    // is read once.
    nacre_start::code(unsafe { core::ptr::read_volatile(status as *const u64) })
}

/// The exit code of a program whose version check failed (`rt::check_version`):
/// its parent can say it may be built for another kernel version.
pub const VERSION_MISMATCH: u32 = 0x7fff_fe00;

/// The block this program was started with: `argument` is what its `main` was
/// given. `None` if there is none, or what is there is not one.
///
/// # Safety
/// `argument` must be 0 or the argument a parent that uses [`prepare`] gave
/// this program: the address of the block's pages, mapped read-only for as
/// long as it runs.
pub unsafe fn adopt(argument: usize) -> Option<Start<'static>> {
    if argument == 0 || !argument.is_multiple_of(4096) {
        return None;
    }
    // SAFETY: the caller's: at least a page is mapped there.
    let first = unsafe { core::slice::from_raw_parts(argument as *const u8, 4096) };
    let length = nacre_start::length(first).ok()?;
    // SAFETY: the caller's: the pages the block's length says are mapped.
    let block = unsafe { core::slice::from_raw_parts(argument as *const u8, length) };
    nacre_start::parse(block).ok()
}

/// Writes `code` where the parent looks for it. The parent believes it only
/// of a program that then ends by itself.
///
/// # Safety
/// `start` must be what [`adopt`] gave this program.
pub unsafe fn report(start: &Start<'_>, code: u32) {
    // SAFETY: the parent mapped a writable page there, for this word.
    unsafe { core::ptr::write_volatile(start.status_address() as usize as *mut u64, nacre_start::said(code)) };
}

/// Says `code` to the parent and ends the program.
///
/// # Safety
/// `start` must be what [`adopt`] gave this program.
pub unsafe fn exit(start: &Start<'_>, code: u32) -> ! {
    // SAFETY: the caller's.
    unsafe { report(start, code) };
    crate::exit()
}
