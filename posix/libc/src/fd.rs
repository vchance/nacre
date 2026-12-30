//! Descriptors: the console as 0, 1 and 2, and the files that were handed
//! over, which are memory mapped read-only and are all there is to open.

// A `static mut` is reached through a raw pointer, never by a reference to
// itself; the lint would have the reference.
#![allow(clippy::deref_addrof)]

use core::ffi::{CStr, c_char, c_int};

use user::link::shell::LENT_CONSOLE;
use user::mapping::Spot;
use user::start::{self, Start};
use user::stream::{self, Out};
use user::terminal::{Client, Input};

use crate::{error, fail};

/// The most files that are handed over, and the largest.
const FILES: usize = 8;
const FILE_MOST: usize = 16 << 20;
/// The most descriptors open on files at once.
const OPEN: usize = 16;

/// Where the handed files are mapped, each in a place of its own.
const HANDED: Spot = user::spot!(0x7_4000_0000, FILES * FILE_MOST);
const _: () = assert!(user::mapping::apart(&[&[HANDED], start::SPOTS, stream::SPOTS]));

#[derive(Clone, Copy)]
struct File {
    path: &'static [u8],
    bytes: &'static [u8],
}

#[derive(Clone, Copy)]
struct Open {
    file: File,
    at: usize,
}

struct State {
    handed: [Option<File>; FILES],
    open: [Option<Open>; OPEN],
    /// What was read of the console and not yet taken.
    line: [u8; 256],
    line_from: usize,
    line_to: usize,
}

/// One thread: there are no threads in a C program yet.
static mut STATE: State = State {
    handed: [None; FILES],
    open: [None; OPEN],
    line: [0; 256],
    line_from: 0,
    line_to: 0,
};

/// Standard output and standard error, which are one console.
static mut OUT: Out = Out::new(Client { endpoint: LENT_CONSOLE });

fn out() -> &'static mut Out {
    // SAFETY: as `state`.
    unsafe { &mut *(&raw mut OUT) }
}

/// Before the program ends: the console has all it wrote.
pub fn flush() {
    let _ = out().flush();
}

fn state() -> &'static mut State {
    // SAFETY: one thread, and no call here hands out what outlives it while
    // another runs: none calls back into C.
    unsafe { &mut *(&raw mut STATE) }
}

/// Maps the files of the start block.
pub fn adopt(start: &Start<'static>) -> Result<(), user::Error> {
    let files = start.handles().filter(|h| h.kind == start::kind::FILE);
    for (i, handle) in files.take(FILES).enumerate() {
        let place = HANDED.part(i * FILE_MOST, FILE_MOST);
        user::map(handle.slot, place)?;
        let base = (HANDED.here() + i * FILE_MOST) as *const u8;
        // SAFETY: the object is mapped there and starts with its length; the
        // parent that made it is this program's authority, and nothing writes
        // it: the capability has no write right.
        let bytes = unsafe {
            let length = base.cast::<u64>().read() as usize;
            core::slice::from_raw_parts(base.add(8), length.min(FILE_MOST - 8))
        };
        state().handed[i] = Some(File { path: handle.name.as_bytes(), bytes });
    }
    Ok(())
}

const O_ACCMODE: c_int = 3;
const O_CREAT: c_int = 0x40;
const O_TRUNC: c_int = 0x200;

/// Opens a file that was handed over, to be read. C passes a mode after the
/// flags when it creates, which nothing here does.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int) -> c_int {
    // SAFETY: C's promise for a path.
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    if flags & O_ACCMODE != 0 || flags & (O_CREAT | O_TRUNC) != 0 {
        return fail(error::EROFS);
    }
    let state = state();
    let Some(file) = state.handed.iter().flatten().find(|f| nacre_posix::path::same(path, f.path)).copied() else {
        return fail(error::ENOENT);
    };
    let Some((i, slot)) = state.open.iter_mut().enumerate().find(|(_, s)| s.is_none()) else {
        return fail(error::EMFILE);
    };
    *slot = Some(Open { file, at: 0 });
    i as c_int + 3
}

fn opened(fd: c_int) -> Option<&'static mut Option<Open>> {
    let at = usize::try_from(fd).ok()?.checked_sub(3)?;
    state().open.get_mut(at).filter(|s| s.is_some())
}

#[unsafe(no_mangle)]
pub extern "C" fn close(fd: c_int) -> c_int {
    if (0..3).contains(&fd) {
        return 0;
    }
    match opened(fd) {
        Some(slot) => {
            *slot = None;
            0
        }
        None => fail(error::EBADF),
    }
}

/// A line of the console's, or what is left of one.
fn read_console(into: &mut [u8]) -> isize {
    let state = state();
    if state.line_from == state.line_to {
        match (Client { endpoint: LENT_CONSOLE }).read() {
            Ok(Input::Data(chunk)) => {
                let bytes = chunk.as_bytes();
                let n = bytes.len().min(state.line.len());
                state.line[..n].copy_from_slice(&bytes[..n]);
                (state.line_from, state.line_to) = (0, n);
            }
            Ok(Input::End) => return 0,
            Ok(Input::Interrupted) => return fail(error::EINTR),
            Err(_) => return fail(error::EIO),
        }
    }
    let n = into.len().min(state.line_to - state.line_from);
    into[..n].copy_from_slice(&state.line[state.line_from..state.line_from + n]);
    state.line_from += n;
    n as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn read(fd: c_int, into: *mut u8, bytes: usize) -> isize {
    if bytes == 0 {
        return 0;
    }
    // SAFETY: C's promise for a buffer of `bytes`.
    let into = unsafe { core::slice::from_raw_parts_mut(into, bytes.min(isize::MAX as usize)) };
    if fd == 0 {
        return read_console(into);
    }
    let Some(Some(open)) = opened(fd) else {
        return fail(error::EBADF);
    };
    let rest = open.file.bytes.get(open.at..).unwrap_or_default();
    let n = into.len().min(rest.len());
    into[..n].copy_from_slice(&rest[..n]);
    open.at += n;
    n as isize
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, from: *const u8, bytes: usize) -> isize {
    if fd != 1 && fd != 2 {
        return fail(error::EBADF);
    }
    if bytes == 0 {
        return 0;
    }
    // SAFETY: C's promise for a buffer of `bytes`.
    let from = unsafe { core::slice::from_raw_parts(from, bytes.min(isize::MAX as usize)) };
    match out().write(from) {
        Ok(()) => from.len() as isize,
        Err(_) => fail(error::EIO),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64 {
    if (0..3).contains(&fd) {
        return fail(error::ESPIPE);
    }
    let Some(Some(open)) = opened(fd) else {
        return fail(error::EBADF);
    };
    let from = match whence {
        0 => 0,
        1 => open.at as i64,
        2 => open.file.bytes.len() as i64,
        _ => return fail(error::EINVAL),
    };
    let Some(to) = from.checked_add(offset).and_then(|to| usize::try_from(to).ok()) else {
        return fail(error::EINVAL);
    };
    open.at = to;
    to as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn isatty(fd: c_int) -> c_int {
    (0..3).contains(&fd).into()
}

/// What would change a file: there is none that may be.
#[unsafe(no_mangle)]
pub extern "C" fn unlink(_path: *const c_char) -> c_int {
    fail(error::EROFS)
}

#[unsafe(no_mangle)]
pub extern "C" fn rename(_from: *const c_char, _to: *const c_char) -> c_int {
    fail(error::EROFS)
}

#[unsafe(no_mangle)]
pub extern "C" fn remove(_path: *const c_char) -> c_int {
    fail(error::EROFS)
}
