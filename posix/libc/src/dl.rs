//! `dlopen` and its like (`docs/design-shared-libraries.md` 7). Whoever started
//! the program mapped the libraries it was handed, and the start block says
//! what each has: these look there. Nothing is loaded here, and no table of a
//! library's file is read.

// A `static mut` is reached through a raw pointer, never by a reference to
// itself; the lint would have the reference.
#![allow(clippy::deref_addrof)]

use core::ffi::{CStr, c_char, c_int, c_void};

use user::start::Start;

use crate::BLOCK;

/// The line `dlerror` answers, with its NUL, and whether it has one to give.
static mut WHY: [u8; 256] = [0; 256];
static mut SAID: bool = true;

/// Runs the libraries' start functions, in the order the block has them.
///
/// # Safety
/// The block must be written, and this called once, before `main`.
pub(crate) unsafe fn start() {
    let Some(block) = block() else { return };
    for at in block.starts() {
        // SAFETY: the parent mapped the library, and checked that this is in
        // its code. What it does there it does with this program's rights,
        // which is all a library has.
        unsafe { core::mem::transmute::<usize, extern "C" fn()>(at as usize)() };
    }
}

fn block() -> Option<Start<'static>> {
    // SAFETY: written before C ran and not since.
    unsafe { *(&raw const BLOCK) }
}

/// Keeps `name` and `rest` for `dlerror`.
fn failed(name: &[u8], rest: &str) {
    // SAFETY: one thread, and nothing holds the line while it is written.
    let why = unsafe { &mut *(&raw mut WHY) };
    let name = &name[..name.len().min(why.len() - 1 - rest.len().min(why.len() - 1))];
    let mut at = 0;
    for &byte in name.iter().chain(rest.as_bytes()).take(why.len() - 1) {
        why[at] = byte;
        at += 1;
    }
    why[at] = 0;
    // SAFETY: as above.
    unsafe { SAID = false };
}

/// The handle of the library that `file` names, by the last part of the path:
/// its place in the block, and one more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlopen(file: *const c_char, _mode: c_int) -> *mut c_void {
    if file.is_null() {
        failed(b"", "the program's own names are not looked up");
        return core::ptr::null_mut();
    }
    // SAFETY: C's string.
    let path = unsafe { CStr::from_ptr(file) }.to_bytes();
    let name = nacre_posix::path::last(path);
    match block().and_then(|block| block.libraries().position(|l| l == name)) {
        Some(place) => (place + 1) as *mut c_void,
        None => {
            failed(name, " was not handed to this program; run --lib FILE");
            core::ptr::null_mut()
        }
    }
}

/// The address of `name` in the library of `handle`, or, for `RTLD_DEFAULT`,
/// in the first of the libraries that has it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: C's string.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let found = block().and_then(|block| {
        let libraries = block.libraries().len();
        let looked = match handle as usize {
            0 => 0..libraries,
            place if place <= libraries => place - 1..place,
            _ => 0..0,
        };
        looked.flat_map(|library| block.exports(library)).find(|&(export, _)| export == name)
    });
    match found {
        Some((_, address)) => address as usize as *mut c_void,
        None => {
            failed(name, " is not in that library");
            core::ptr::null_mut()
        }
    }
}

/// Why the last of these failed, once.
#[unsafe(no_mangle)]
pub extern "C" fn dlerror() -> *mut c_char {
    // SAFETY: one thread.
    unsafe {
        if SAID {
            return core::ptr::null_mut();
        }
        SAID = true;
        (&raw mut WHY).cast()
    }
}

/// The library stays until the program ends.
#[unsafe(no_mangle)]
pub extern "C" fn dlclose(_handle: *mut c_void) -> c_int {
    0
}
