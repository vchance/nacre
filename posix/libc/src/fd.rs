//! C's descriptors and calls on files: 0, 1 and 2 are the console, and the
//! rest is `nacre_posix::files`, which is told here what was handed over and
//! asks the file service through this program's session.

// A `static mut` is reached through a raw pointer, never by a reference to
// itself; the lint would have the reference.
#![allow(clippy::deref_addrof)]

use core::ffi::{CStr, c_char, c_int};

use nacre_posix::notes;
use nacre_posix::files::{Files, Refused, Wire};
use user::files::proto::status;
use user::files::{Error, Session};
use user::link::shell::LENT_CONSOLE;
use user::stick;
use user::mapping::Spot;
use user::start::{self, Start};
use user::stream::{self, Out};
use user::terminal::{Client, Input};

use crate::{error, fail};

/// The most files that are handed over, and the largest.
const FILES: usize = 8;
const FILE_MOST: usize = 16 << 20;

/// Where the handed files are mapped, each in a place of its own.
const HANDED: Spot = user::spot!(0x7_4000_0000, FILES * FILE_MOST);
/// Where the page for hidden files is mapped.
const NOTES: Spot = user::spot!(0x7_5000_0000, notes::BYTES);
const _: () = assert!(user::mapping::apart(&[&[HANDED, NOTES], start::SPOTS, stream::SPOTS, user::files::SPOTS, stick::SPOTS]));

/// The session of the grant of folders.
struct Link {
    /// The capability a session is opened through.
    grant: u64,
    session: Option<Session>,
    /// The capability for folders of a stick; 0: none.
    stick: u64,
}

fn refused(error: Error) -> Refused {
    match error {
        _ if error.session_lost() => Refused::Lost,
        Error::Status(said) => Refused::Status(said),
        _ => Refused::Status(status::FAILED),
    }
}

impl Wire for Link {
    type Stick = stick::Shared;

    fn stick(&mut self) -> Result<stick::Shared, Refused> {
        stick::link(self.stick).map_err(|_| Refused::Status(status::FAILED))
    }

    fn clock(&mut self) -> u64 {
        user::clock()
    }

    fn wait(&mut self, ns: u64) {
        let then = user::clock().saturating_add(ns);
        // Asleep on a notification nobody signals.
        if let Ok(never) = user::create_notification(abi::BUDGET_SLOT as u64) {
            let _ = user::wait_until(never, u64::MAX, then);
            let _ = user::delete(never);
        }
        while user::clock() < then {
            core::hint::spin_loop();
        }
    }

    fn connect(&mut self) -> Result<(), Refused> {
        self.session = None;
        self.session = Some(Session::open(self.grant).map_err(refused)?);
        Ok(())
    }

    fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Refused> {
        self.session.as_mut().ok_or(Refused::Lost)?.request(label, words, input).map_err(refused)
    }

    fn fetch(&mut self, into: &mut [u8]) -> Result<(), Refused> {
        self.session.as_mut().ok_or(Refused::Lost)?.fetch(into).map_err(refused)
    }
}

struct State {
    files: Files<'static, Link>,
    /// What was read of the console and not yet taken.
    line: [u8; 256],
    line_from: usize,
    line_to: usize,
}

/// One thread: there are no threads in a C program yet.
static mut STATE: State = State {
    files: Files::new(Link { grant: 0, session: None, stick: 0 }),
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

/// Before the program ends: the console has all it wrote, and what was removed
/// while open is gone.
pub fn flush() {
    state().files.close_all();
    let _ = out().flush();
}

fn state() -> &'static mut State {
    // SAFETY: one thread, and no call here hands out what outlives it while
    // another runs: none calls back into C.
    unsafe { &mut *(&raw mut STATE) }
}

/// Maps the files of the start block and notes its paths.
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
        state().files.add_file(handle.name.as_bytes(), bytes);
    }
    for handle in start.handles() {
        let write = handle.kind == start::kind::PATH_WRITE;
        if write || handle.kind == start::kind::PATH {
            state().files.wire().grant = handle.slot;
            state().files.add_root(handle.name.as_bytes(), write);
        }
        if handle.kind == start::kind::NOTES {
            user::map(handle.slot, NOTES.part(0, notes::BYTES))?;
            // SAFETY: a page is mapped there, to be written, for as long as
            // the program runs, and nothing else here refers to it.
            let page = unsafe { core::slice::from_raw_parts_mut(NOTES.here() as *mut u8, notes::BYTES) };
            state().files.set_notes(page);
        }
        if handle.kind == start::kind::STICK_PATH {
            state().files.wire().stick = handle.slot;
            state().files.add_stick_root(handle.name.as_bytes());
        }
    }
    Ok(())
}

/// C's string.
///
/// # Safety
///
/// C's promise for a path.
unsafe fn text<'a>(path: *const c_char) -> &'a [u8] {
    // SAFETY: the caller's.
    unsafe { CStr::from_ptr(path) }.to_bytes()
}

/// The descriptor of `nacre_posix::files` that C's `fd` is; none for the
/// console's and for what is no number of one.
fn own(fd: c_int) -> usize {
    usize::try_from(fd).ok().and_then(|fd| fd.checked_sub(3)).unwrap_or(usize::MAX)
}

/// C's answer: 0, or -1 with `errno`.
fn done(result: Result<(), c_int>) -> c_int {
    match result {
        Ok(()) => 0,
        Err(error) => fail(error),
    }
}

/// Opens what was handed over. C passes a mode after the flags when it
/// creates, which the service has no use for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int) -> c_int {
    // SAFETY: C's promise for a path.
    match state().files.open(unsafe { text(path) }, flags) {
        Ok(fd) => fd as c_int + 3,
        Err(error) => fail(error),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn close(fd: c_int) -> c_int {
    if (0..3).contains(&fd) {
        return 0;
    }
    done(state().files.close(own(fd)))
}

/// What `stat` answers, as `posix/c/files.c` has it.
#[repr(C)]
pub struct Info {
    folder: u64,
    bytes: u64,
    links: u64,
    number: u64,
    write: u64,
}

/// # Safety
///
/// `out` is a structure of the caller's.
unsafe fn give(found: Result<nacre_posix::files::Info, c_int>, out: *mut Info) -> c_int {
    match found {
        Ok(found) => {
            let found = Info { folder: found.folder.into(), bytes: found.bytes, links: found.links, number: found.number, write: found.write.into() };
            // SAFETY: the caller's.
            unsafe { out.write(found) };
            0
        }
        Err(error) => fail(error),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_stat(path: *const c_char, out: *mut Info) -> c_int {
    // SAFETY: C's promise for a path, and `files.c` gives a structure of its
    // own.
    unsafe { give(state().files.stat(text(path)), out) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_fstat(fd: c_int, out: *mut Info) -> c_int {
    // SAFETY: `files.c` gives a structure of its own.
    unsafe { give(state().files.fstat(own(fd)), out) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_readdir(fd: c_int, into: *mut [u8; 256], folder: *mut u64) -> c_int {
    let mut name = [0; 255];
    match state().files.read_folder(own(fd), &mut name) {
        Ok(None) => 0,
        Ok(Some((length, is_folder))) => {
            let mut entry = [0; 256];
            entry[..length].copy_from_slice(&name[..length]);
            // SAFETY: `files.c` gives 256 bytes and a word.
            unsafe {
                into.write(entry);
                folder.write(is_folder.into());
            }
            1
        }
        Err(error) => fail(error),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn __nacre_rewinddir(fd: c_int) -> c_int {
    done(state().files.rewind(own(fd)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, mode: c_int) -> c_int {
    // SAFETY: C's promise for a path.
    done(state().files.access(unsafe { text(path) }, mode))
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
    match state().files.read(own(fd), into) {
        Ok(n) => n as isize,
        Err(error) => fail(error),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, from: *const u8, bytes: usize) -> isize {
    if fd == 0 {
        return fail(error::EBADF);
    }
    let from = match bytes {
        0 => &[],
        // SAFETY: C's promise for a buffer of `bytes`.
        _ => unsafe { core::slice::from_raw_parts(from, bytes.min(isize::MAX as usize)) },
    };
    if fd == 1 || fd == 2 {
        return match out().write(from) {
            Ok(()) => from.len() as isize,
            Err(_) => fail(error::EIO),
        };
    }
    match state().files.write(own(fd), from) {
        Ok(n) => n as isize,
        Err(error) => fail(error),
    }
}

/// Returns once what the program changed is on the drive.
#[unsafe(no_mangle)]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    if (0..3).contains(&fd) {
        return fail(error::EINVAL);
    }
    done(state().files.sync(own(fd)))
}

#[unsafe(no_mangle)]
pub extern "C" fn fdatasync(fd: c_int) -> c_int {
    fsync(fd)
}

#[unsafe(no_mangle)]
pub extern "C" fn ftruncate(fd: c_int, size: i64) -> c_int {
    done(state().files.truncate(own(fd), size))
}

#[unsafe(no_mangle)]
pub extern "C" fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64 {
    if (0..3).contains(&fd) {
        return fail(error::ESPIPE);
    }
    match state().files.seek(own(fd), offset, whence) {
        Ok(to) => to as i64,
        Err(error) => fail(error),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn isatty(fd: c_int) -> c_int {
    (0..3).contains(&fd).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    // SAFETY: C's promise for a path.
    done(state().files.remove(unsafe { text(path) }, Some(false)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    // SAFETY: C's promise for a path.
    done(state().files.remove(unsafe { text(path) }, Some(true)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn remove(path: *const c_char) -> c_int {
    // SAFETY: C's promise for a path.
    done(state().files.remove(unsafe { text(path) }, None))
}

/// The mode is not kept: the service has no permissions of a file's own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdir(path: *const c_char, _mode: u32) -> c_int {
    // SAFETY: C's promise for a path.
    done(state().files.make_folder(unsafe { text(path) }))
}

/// Whole or not at all, also over what has the new name already.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    // SAFETY: C's promise for both paths.
    done(state().files.rename(unsafe { text(from) }, unsafe { text(to) }))
}
