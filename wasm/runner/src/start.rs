//! What a program is started with (docs/design-posix.md 4.2): the block its parent maps (arguments, the folders it was given) and the
//! page it writes its exit code on. The bytes are `nacre_start`'s; the two functions here are those of `user::start`, written out
//! because `user` is not a crate the outside-code workspaces may use.

use nacre_rt::mapping::Spot;
use nacre_start::Start;

/// The block in the program's windows, and the status page after it: where the parent maps them (as `user::start` says).
pub const BLOCK: Spot = nacre_rt::spot!(0x7_0000_0000, nacre_start::MOST);
pub const STATUS: Spot = BLOCK.after::<4096>();
pub const SPOTS: &[Spot] = &[BLOCK, STATUS];

/// The block this program was started with: `argument` is what its `main` was given. `None` if there is none, or what is there
/// is not one.
///
/// # Safety
/// `argument` must be 0 or the argument a parent that makes the block as `user::start::prepare` does gave this program: the
/// address of its pages, mapped read-only for as long as it runs.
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

/// Says `code` to the parent and ends the program. The parent believes it only of a program that then ends by itself.
///
/// # Safety
/// `start` must be what [`adopt`] gave this program.
pub unsafe fn exit(start: &Start<'_>, code: u32) -> ! {
    // SAFETY: the parent mapped a writable page there, for this word.
    unsafe { core::ptr::write_volatile(start.status_address() as usize as *mut u64, nacre_start::said(code)) };
    nacre_rt::exit()
}
