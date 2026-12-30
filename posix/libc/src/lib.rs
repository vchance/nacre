//! The C boundary: what the C library needs of a system, over the console,
//! the budget and the handed files of the start block, and nothing else. All
//! the `unsafe` of a C program's Rust is here; what is decided is in
//! `nacre-posix`, which has none.
//!
//! The C it is linked with is built for the hardware's floating point, and the
//! Rust of this target for none: **no floating-point value crosses** here
//! (`scripts/posix-float.py`).

// A `static mut` is reached through a raw pointer, never by a reference to
// itself; the lint would have the reference.
#![allow(clippy::deref_addrof)]
#![no_std]
#![allow(clippy::missing_safety_doc)]

extern crate alloc;

mod dl;
mod fd;
mod memory;
mod time;

use alloc::vec::Vec;
use core::ffi::{c_char, c_int};

use user::start::{self, Start};

#[cfg(not(feature = "shared"))]
unsafe extern "C" {
    fn main(argc: c_int, argv: *mut *mut c_char) -> c_int;
    fn __nacre_constructors();
}

unsafe extern "C" {
    fn exit(status: c_int) -> !;
    /// Where the program's one `errno` is: there is no thread register.
    safe fn __errno_location() -> *mut c_int;
}

#[unsafe(no_mangle)]
static mut environ: *mut *mut c_char = core::ptr::null_mut();

/// The start block, for `_exit`. Written once, before C runs, by the one
/// thread there is.
static mut BLOCK: Option<Start<'static>> = None;

fn fail<T: From<i8>>(error: c_int) -> T {
    // SAFETY: C's `errno`, and one thread.
    unsafe { *__errno_location() = error };
    T::from(-1)
}

/// The values `sys/errno.h` of picolibc gives.
mod error {
    use core::ffi::c_int;
    pub const ENOENT: c_int = 2;
    pub const EINTR: c_int = 4;
    pub const EIO: c_int = 5;
    pub const EBADF: c_int = 9;
    pub const ENOMEM: c_int = 12;
    pub const EINVAL: c_int = 22;
    pub const EMFILE: c_int = 24;
    pub const ESPIPE: c_int = 29;
    pub const EROFS: c_int = 30;
    pub const ENOSYS: c_int = 88;
    pub const EOVERFLOW: c_int = 139;
}

/// Copies of `strings`, each with its NUL, and the array of pointers to them
/// with a null at its end, as C has them. Kept for as long as the program.
fn vector<'a>(strings: impl Iterator<Item = &'a [u8]>) -> (c_int, *mut *mut c_char) {
    let mut pointers: Vec<*mut c_char> = strings
        .map(|string| {
            let mut copy = Vec::with_capacity(string.len() + 1);
            copy.extend_from_slice(string);
            copy.push(0);
            copy.leak().as_mut_ptr().cast()
        })
        .collect();
    let count = pointers.len() as c_int;
    pointers.push(core::ptr::null_mut());
    (count, pointers.leak().as_mut_ptr())
}

/// The program: what `_start` of `user::program!` leads to.
#[cfg(not(feature = "shared"))]
pub fn run(argument: usize) {
    begin(argument, |argc, argv| {
        // SAFETY: C has not run; `main` is the program's.
        unsafe {
            __nacre_constructors();
            dl::start();
            // C starts with no error, whatever a start function left.
            *__errno_location() = 0;
            main(argc, argv)
        }
    });
}

/// What `crt1.o` of a program tells the shared library (`posix/c/crt1.c`).
#[cfg(feature = "shared")]
#[repr(C)]
pub struct Parts {
    main: unsafe extern "C" fn(c_int, *mut *mut c_char) -> c_int,
    init_start: *const unsafe extern "C" fn(),
    init_end: *const unsafe extern "C" fn(),
    fini_start: *const unsafe extern "C" fn(),
    fini_end: *const unsafe extern "C" fn(),
}

/// Where a program that uses the shared library begins: what `_start` of its
/// `crt1.o` jumps to.
///
/// # Safety
/// `stack` is the pointer the thread started with and `parts` the program's.
#[cfg(feature = "shared")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_program(argument: usize, stack: *mut u8, parts: &'static Parts) -> ! {
    // SAFETY: the caller's.
    unsafe { user::aslr::adopt(stack) };
    user::check_version();
    begin(argument, |argc, argv| {
        // SAFETY: C has not run, and the tables are the program's, as its
        // linker made them.
        unsafe {
            // The libraries' start functions, those needed first; then the
            // program's own, whose end functions `exit` runs.
            dl::start();
            let mut at = parts.fini_start;
            while at < parts.fini_end {
                atexit(*at);
                at = at.add(1);
            }
            let mut at = parts.init_start;
            while at < parts.init_end {
                (*at)();
                at = at.add(1);
            }
            *__errno_location() = 0;
            (parts.main)(argc, argv)
        }
    });
    user::exit()
}

#[cfg(feature = "shared")]
unsafe extern "C" {
    fn atexit(hook: unsafe extern "C" fn()) -> c_int;
}

/// Takes the start block and ends the program with what `main` answers.
fn begin(argument: usize, main: impl FnOnce(c_int, *mut *mut c_char) -> c_int) {
    // SAFETY: the shell starts this program with a start block or with 0.
    let Some(start) = (unsafe { start::adopt(argument) }) else {
        user::println!("this program is started with `run /path`, which gives it its arguments");
        return;
    };
    let (argc, argv) = vector(start.args());
    let (_, variables) = vector(start.env());
    if let Err(why) = fd::adopt(&start) {
        user::println!("could not map a file that was handed over: {why:?}");
        return;
    }
    time::start();
    // SAFETY: one thread, and C has not run.
    unsafe {
        *(&raw mut BLOCK) = Some(start);
        environ = variables;
        exit(main(argc, argv))
    }
}

/// The end of the program, after C's `exit` has flushed what it had.
#[unsafe(no_mangle)]
pub extern "C" fn _exit(status: c_int) -> ! {
    fd::flush();
    // SAFETY: written before C ran and not since; `adopt` gave it.
    match unsafe { &*(&raw const BLOCK) } {
        // SAFETY: `block` is this program's own.
        Some(block) => unsafe { start::exit(block, status as u32 & 0xff) },
        None => user::exit(),
    }
}
