//! Descriptors: the console as 0, 1 and 2; the single files that were handed
//! over, memory mapped read-only; and the files and folders of the grant
//! (`folders`). Nothing else can be opened, and nothing can be changed.

// A `static mut` is reached through a raw pointer, never by a reference to
// itself; the lint would have the reference.
#![allow(clippy::deref_addrof)]

use alloc::vec::Vec;
use core::ffi::{CStr, c_char, c_int};

use nacre_posix::path::{Bad, Full};
use user::files::proto::kind;
use user::link::shell::LENT_CONSOLE;
use user::mapping::Spot;
use user::start::{self, Start};
use user::stream::{self, Out};
use user::terminal::{Client, Input};

use crate::folders::{Folders, Listing, Target};
use crate::{error, fail};

/// The most files that are handed over, and the largest.
const FILES: usize = 8;
const FILE_MOST: usize = 16 << 20;
/// The most descriptors open on files and folders at once.
const OPEN: usize = 16;

/// Where the handed files are mapped, each in a place of its own.
const HANDED: Spot = user::spot!(0x7_4000_0000, FILES * FILE_MOST);
const _: () = assert!(user::mapping::apart(&[&[HANDED], start::SPOTS, stream::SPOTS, user::files::SPOTS]));

#[derive(Clone, Copy)]
struct File {
    path: &'static [u8],
    bytes: &'static [u8],
}

/// What a descriptor is open on, and its resolved path.
struct Open {
    path: Vec<u8>,
    what: What,
}

enum What {
    /// A handed file, which is memory.
    Memory { bytes: &'static [u8], at: usize },
    /// A file of the grant: the session that gave the handle, and whether the
    /// handle is released at the end.
    File { epoch: u32, handle: u64, release: bool, at: u64 },
    Folder(Listing),
}

struct State {
    handed: [Option<File>; FILES],
    folders: Folders,
    open: [Option<Open>; OPEN],
    /// What was read of the console and not yet taken.
    line: [u8; 256],
    line_from: usize,
    line_to: usize,
}

/// One thread: there are no threads in a C program yet.
static mut STATE: State = State {
    handed: [None; FILES],
    folders: Folders::new(),
    open: [const { None }; OPEN],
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
        let state = state();
        state.handed[i] = Some(File { path: handle.name.as_bytes(), bytes });
        if let Ok(full) = Full::of(handle.name.as_bytes()) {
            state.folders.files.push(full.bytes().to_vec());
        }
    }
    for handle in start.handles().filter(|h| h.kind == start::kind::PATH) {
        state().folders.add(handle.slot, handle.name.as_bytes());
    }
    Ok(())
}

const O_ACCMODE: c_int = 3;
const O_CREAT: c_int = 0x40;
const O_TRUNC: c_int = 0x200;
const O_EXCL: c_int = 0x800;
const O_DIRECTORY: c_int = 0x20_0000;

/// C's string, and what it names from the top.
///
/// # Safety
///
/// C's promise for a path.
unsafe fn resolved<'a>(path: *const c_char) -> Result<(&'a [u8], Full), c_int> {
    // SAFETY: the caller's.
    let path = unsafe { CStr::from_ptr(path) }.to_bytes();
    match Full::of(path) {
        Ok(full) => Ok((path, full)),
        Err(Bad::Long) => Err(error::ENAMETOOLONG),
        Err(Bad::Empty | Bad::Above) => Err(error::ENOENT),
    }
}

/// The handed file `path` names, if it names one.
fn single(path: &[u8]) -> Option<File> {
    state().handed.iter().flatten().find(|f| nacre_posix::path::same(path, f.path)).copied()
}

/// What is at `path`, to be opened with `flags`. Nothing can be changed: what
/// would is told `EROFS` where something was handed over, and `ENOENT` where
/// nothing was.
fn look(path: &[u8], full: &Full, flags: c_int) -> Result<What, c_int> {
    let writes = flags & O_ACCMODE != 0 || flags & O_TRUNC != 0;
    if let Some(file) = single(path) {
        return match () {
            _ if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL => Err(error::EEXIST),
            _ if writes => Err(error::EROFS),
            _ if flags & O_DIRECTORY != 0 => Err(error::ENOTDIR),
            _ => Ok(What::Memory { bytes: file.bytes, at: 0 }),
        };
    }
    let folders = &mut state().folders;
    let target = match folders.find(full.bytes()) {
        Ok(target) => target,
        // It would be made in a folder that was handed over.
        Err(error::ENOENT) if flags & O_CREAT != 0 && within_a_folder(full) => return Err(error::EROFS),
        Err(error) => return Err(error),
    };
    let (folder, found) = match target {
        Target::Above => (true, None),
        Target::Real(found) => (found.stat.kind == kind::DIR, Some(found)),
    };
    let refused = if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
        Some(error::EEXIST)
    } else if folder && writes {
        Some(error::EISDIR)
    } else if !folder && (full.folder || flags & O_DIRECTORY != 0) {
        Some(error::ENOTDIR)
    } else if writes {
        Some(error::EROFS)
    } else {
        None
    };
    let epoch = folders.epoch;
    if let Some(error) = refused {
        if let Some(found) = found.filter(|f| f.release) {
            folders.release(epoch, found.handle);
        }
        return Err(error);
    }
    Ok(match found {
        Some(found) if !folder => What::File { epoch, handle: found.handle, release: found.release, at: 0 },
        found => What::Folder(Listing::new(found.map(|f| (epoch, f.handle, f.release)))),
    })
}

/// Whether the folder that would hold `full` was handed over.
fn within_a_folder(full: &Full) -> bool {
    let bytes = full.bytes();
    let parent = &bytes[..bytes.iter().rposition(|&b| b == b'/').unwrap_or(0)];
    matches!(state().folders.find(parent), Ok(Target::Real(_)))
}

fn close_what(what: What) {
    let (What::File { epoch, handle, release: true, .. }
    | What::Folder(Listing { real: Some((epoch, handle, true)), .. })) = what
    else {
        return;
    };
    state().folders.release(epoch, handle);
}

/// Opens what was handed over, to be read. C passes a mode after the flags
/// when it creates, which nothing here does.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int) -> c_int {
    // SAFETY: C's promise for a path.
    let (path, full) = match unsafe { resolved(path) } {
        Ok(found) => found,
        Err(error) => return fail(error),
    };
    let Some(i) = state().open.iter().position(Option::is_none) else {
        return fail(error::EMFILE);
    };
    match look(path, &full, flags) {
        Ok(what) => {
            state().open[i] = Some(Open { path: full.bytes().to_vec(), what });
            i as c_int + 3
        }
        Err(error) => fail(error),
    }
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
    match opened(fd).and_then(Option::take) {
        Some(open) => {
            close_what(open.what);
            0
        }
        None => fail(error::EBADF),
    }
}

/// What `stat` answers, as `posix/c/files.c` has it.
#[repr(C)]
pub struct Info {
    folder: u64,
    bytes: u64,
    links: u64,
    number: u64,
}

/// A number for what is at `path`, never 0: two paths of one file have two.
fn number(path: &[u8]) -> u64 {
    path.iter().fold(0xcbf2_9ce4_8422_2325u64, |sum, &b| (sum ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)) | 1
}

fn info(path: &[u8], folder: bool, bytes: u64, links: u64) -> Info {
    Info { folder: folder.into(), bytes, links, number: number(path) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_stat(path: *const c_char, out: *mut Info) -> c_int {
    // SAFETY: C's promise for a path.
    let (path, full) = match unsafe { resolved(path) } {
        Ok(found) => found,
        Err(error) => return fail(error),
    };
    let found = if let Some(file) = single(path) {
        info(full.bytes(), false, file.bytes.len() as u64, 1)
    } else {
        let folders = &mut state().folders;
        match folders.find(full.bytes()) {
            Ok(Target::Above) => info(full.bytes(), true, 0, 1),
            Ok(Target::Real(found)) => {
                if found.release {
                    folders.release(folders.epoch, found.handle);
                }
                let folder = found.stat.kind == kind::DIR;
                if full.folder && !folder {
                    return fail(error::ENOTDIR);
                }
                info(full.bytes(), folder, found.stat.size, found.stat.links)
            }
            Err(error) => return fail(error),
        }
    };
    // SAFETY: `files.c` gives a structure of its own.
    unsafe { out.write(found) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_fstat(fd: c_int, out: *mut Info) -> c_int {
    let Some(Some(open)) = opened(fd) else {
        return fail(error::EBADF);
    };
    let found = match &open.what {
        What::Memory { bytes, .. } => info(&open.path, false, bytes.len() as u64, 1),
        What::Folder(_) => info(&open.path, true, 0, 1),
        &What::File { epoch, handle, .. } => match state().folders.of(epoch, |session| session.stat(handle, 0)) {
            Ok(stat) => info(&open.path, false, stat.size, stat.links),
            Err(error) => return fail(error),
        },
    };
    // SAFETY: `files.c` gives a structure of its own.
    unsafe { out.write(found) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __nacre_readdir(fd: c_int, into: *mut [u8; 256], folder: *mut u64) -> c_int {
    let Some(Some(Open { path, what: What::Folder(listing) })) = opened(fd) else {
        return fail(error::EBADF);
    };
    let mut name = [0; 255];
    match listing.next(path, &mut state().folders, &mut name) {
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
    let Some(Some(Open { what: What::Folder(listing), .. })) = opened(fd) else {
        return fail(error::EBADF);
    };
    listing.rewind();
    0
}

/// Whether what is at `path` may be used as `mode` says: read, and searched if
/// it is a folder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, mode: c_int) -> c_int {
    let mut found = Info { folder: 0, bytes: 0, links: 0, number: 0 };
    // SAFETY: C's promise for a path, and a structure of this function's.
    if unsafe { __nacre_stat(path, &mut found) } != 0 {
        return -1;
    }
    match mode {
        _ if mode & 2 != 0 => fail(error::EROFS),
        _ if mode & 1 != 0 && found.folder == 0 => fail(error::EACCES),
        _ => 0,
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
    match &mut open.what {
        What::Memory { bytes, at } => {
            let rest = bytes.get(*at..).unwrap_or_default();
            let n = into.len().min(rest.len());
            into[..n].copy_from_slice(&rest[..n]);
            *at += n;
            n as isize
        }
        What::File { epoch, handle, at, .. } => {
            let (epoch, handle) = (*epoch, *handle);
            match state().folders.of(epoch, |session| session.read(handle, 0, *at, into)) {
                Ok(n) => {
                    *at += n as u64;
                    n as isize
                }
                Err(error) => fail(error),
            }
        }
        What::Folder(_) => fail(error::EISDIR),
    }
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
    let (position, size) = match &open.what {
        What::Memory { bytes, at } => (*at as u64, Ok(bytes.len() as u64)),
        &What::File { epoch, handle, at, .. } => {
            let size = if whence == 2 { state().folders.of(epoch, |session| session.stat(handle, 0)).map(|s| s.size) } else { Ok(0) };
            (at, size)
        }
        What::Folder(_) => return fail(error::EISDIR),
    };
    let from = match (whence, size) {
        (0, _) => 0,
        (1, _) => position,
        (2, Ok(size)) => size,
        (2, Err(error)) => return fail(error),
        _ => return fail(error::EINVAL),
    };
    // No further than C's `off_t` counts.
    let Some(to) = from.checked_add_signed(offset).filter(|&to| to <= i64::MAX as u64) else {
        return fail(error::EINVAL);
    };
    match &mut open.what {
        What::Memory { at, .. } => *at = to as usize,
        What::File { at, .. } => *at = to,
        What::Folder(_) => {}
    }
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
