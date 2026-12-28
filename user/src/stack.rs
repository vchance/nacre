//! How deep this program's first stack has been.

use loader::{Limits, Stack};

/// The bytes of a first stack of `pages` pages that have been written since
/// the program started, counted from its top: at most, and never more than
/// the whole. For a program's first thread, on its first stack, which the
/// kernel and `spawn` give zeroed and ending at one place.
pub fn used(pages: u64) -> u64 {
    let top = crate::aslr::stack_top().unwrap_or(Stack::at_default(&Limits::NACRE, pages).top);
    let size = pages * 4096;
    let bottom = top - size;
    let untouched = (0..size / 8).take_while(|i| {
        let at = (bottom + i * 8) as usize as *const u64;
        // SAFETY: the whole stack is mapped, readable and aligned for as long
        // as the program runs, and what is read is below the deepest frame or
        // not looked at: a volatile read of memory this thread alone writes.
        unsafe { at.read_volatile() == 0 }
    });
    size - 8 * untouched.count() as u64
}
