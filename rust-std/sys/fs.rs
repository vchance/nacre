//! `std::fs` over the C library's own file logic (docs/plan-rust-std.md, S2;
//! `pal/nacre/session.rs`). What a path names, and what is refused, is
//! `posix-logic`'s `Files`: the same answers a C program gets. Only what the run
//! was given is reachable (`--read`, `--write`, a policy); nothing is ambient.
//!
//! What Nacre cannot do answers `Unsupported`, never a pretended success: links,
//! permission bits (`set_permissions`), times (the file service's times carry a
//! mark of how far they can be trusted, and `SystemTime` has none here yet),
//! locks, and `try_clone`. `readonly()` says that the file was not handed over
//! to be written. At most 16 files and folders are open at once (`EMFILE`).

use core::ffi::c_int;

use crate::ffi::OsString;
use crate::fmt;
use crate::fs::TryLockError;
use crate::hash::Hash;
use crate::io::{self, BorrowedCursor, IoSlice, IoSliceMut, SeekFrom};
use crate::path::{Path, PathBuf};
use crate::sys::pal::posix::errno::{EINVAL, ENOENT};
use crate::sys::pal::posix::files::{Info, O_APPEND, O_CREAT, O_DIRECTORY, O_EXCL, O_RDWR, O_TRUNC, O_WRONLY};
use crate::sys::pal::posix::path::Full;
use crate::sys::pal::session::with;
use crate::sys::time::SystemTime;
use crate::sync::atomic::AtomicI32;
use crate::sync::atomic::Ordering::Relaxed;
use crate::sys::{unsupported, unsupported_err};

#[expect(dead_code)]
#[path = "unsupported.rs"]
mod unsupported_fs;
pub use unsupported_fs::{
    Dir, ExtraHomeDirs, ExtraMediaDirs, FileTimes, link, readlink, rename_noreplace, set_times, set_times_nofollow, symlink,
};

pub use super::common::{exists, remove_dir_all};

/// The number of the last error `os` made: what `io::Error::last_os_error()` says (`sys/io/error/nacre.rs`), as C's variable
/// is. A program has one thread, so one number is enough.
static LAST: AtomicI32 = AtomicI32::new(0);

pub fn last_errno() -> i32 {
    LAST.load(Relaxed)
}

/// An `io::Error` for C's `errno` (`sys/io/error/nacre.rs`).
fn os(code: c_int) -> io::Error {
    LAST.store(code, Relaxed);
    io::Error::from_raw_os_error(code)
}

/// A path as the bytes the file layer takes.
fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

pub struct File {
    /// A descriptor of the program's `Files`.
    fd: usize,
}

#[derive(Clone)]
pub struct FileAttr {
    folder: bool,
    size: u64,
    /// What it was reached through may be written.
    write: bool,
}

impl FileAttr {
    fn of(info: Info) -> FileAttr {
        FileAttr { folder: info.folder, size: info.bytes, write: info.write }
    }
}

pub struct ReadDir {
    /// The path as it was asked, which each entry's path is below.
    root: PathBuf,
    fd: usize,
    /// The end was reached or an error was: nothing follows either (as Unix's `std`), so a loop that skips errors ends.
    ended: bool,
}

pub struct DirEntry {
    root: PathBuf,
    name: OsString,
    folder: bool,
}

#[derive(Clone, Debug)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FilePermissions {
    readonly: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FileType {
    folder: bool,
}

#[derive(Debug)]
pub struct DirBuilder {}

impl FileAttr {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn perm(&self) -> FilePermissions {
        FilePermissions { readonly: !self.write }
    }

    pub fn file_type(&self) -> FileType {
        FileType { folder: self.folder }
    }

    // The service keeps times, each with a mark of how far it can be trusted; `SystemTime`
    // has no such mark and this system no time of day for it to be read against.
    pub fn modified(&self) -> io::Result<SystemTime> {
        unsupported()
    }

    pub fn accessed(&self) -> io::Result<SystemTime> {
        unsupported()
    }

    pub fn created(&self) -> io::Result<SystemTime> {
        unsupported()
    }
}

impl FilePermissions {
    pub fn readonly(&self) -> bool {
        self.readonly
    }

    /// Only a value: `set_permissions` with it refuses (`Unsupported`).
    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }
}

impl FileType {
    pub fn is_dir(&self) -> bool {
        self.folder
    }

    pub fn is_file(&self) -> bool {
        !self.folder
    }

    pub fn is_symlink(&self) -> bool {
        false
    }
}

impl ReadDir {
    pub fn dir(&self) -> io::Result<Dir> {
        unsupported()
    }
}

impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ReadDir").field(&self.root).finish()
    }
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<io::Result<DirEntry>> {
        if self.ended {
            return None;
        }
        let mut name = [0u8; 255];
        match with(|files| files.read_folder(self.fd, &mut name)) {
            Ok(Some((length, folder))) => {
                // SAFETY: an `OsString` here is bytes, and any bytes are one.
                let name = unsafe { OsString::from_encoded_bytes_unchecked(name[..length].to_vec()) };
                Some(Ok(DirEntry { root: self.root.clone(), name, folder }))
            }
            Ok(None) => {
                self.ended = true;
                None
            }
            Err(code) => {
                self.ended = true;
                Some(Err(os(code)))
            }
        }
    }
}

impl Drop for ReadDir {
    fn drop(&mut self) {
        let _ = with(|files| files.close(self.fd));
    }
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.root.join(&self.name)
    }

    pub fn file_name(&self) -> OsString {
        self.name.clone()
    }

    pub fn metadata(&self) -> io::Result<FileAttr> {
        stat(&self.path())
    }

    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(FileType { folder: self.folder })
    }
}

impl OpenOptions {
    pub fn new() -> OpenOptions {
        OpenOptions { read: false, write: false, append: false, truncate: false, create: false, create_new: false }
    }

    pub fn read(&mut self, read: bool) {
        self.read = read;
    }
    pub fn write(&mut self, write: bool) {
        self.write = write;
    }
    pub fn append(&mut self, append: bool) {
        self.append = append;
    }
    pub fn truncate(&mut self, truncate: bool) {
        self.truncate = truncate;
    }
    pub fn create(&mut self, create: bool) {
        self.create = create;
    }
    pub fn create_new(&mut self, create_new: bool) {
        self.create_new = create_new;
    }

    /// The flags of `open`, by the rules of Unix's `OpenOptions`.
    fn flags(&self) -> io::Result<c_int> {
        let access = match (self.read, self.write, self.append) {
            (true, false, false) => 0,
            (false, true, false) => O_WRONLY,
            (true, true, false) => O_RDWR,
            (false, _, true) => O_WRONLY | O_APPEND,
            (true, _, true) => O_RDWR | O_APPEND,
            (false, false, false) => return Err(os(EINVAL)),
        };
        match (self.write, self.append) {
            (true, false) => {}
            (false, false) => {
                if self.truncate || self.create || self.create_new {
                    return Err(os(EINVAL));
                }
            }
            (_, true) => {
                if self.truncate && !self.create_new {
                    return Err(os(EINVAL));
                }
            }
        }
        let creating = match (self.create, self.truncate, self.create_new) {
            (false, false, false) => 0,
            (true, false, false) => O_CREAT,
            (false, true, false) => O_TRUNC,
            (true, true, false) => O_CREAT | O_TRUNC,
            (_, _, true) => O_CREAT | O_EXCL,
        };
        Ok(access | creating)
    }
}

impl File {
    pub fn open(path: &Path, opts: &OpenOptions) -> io::Result<File> {
        let flags = opts.flags()?;
        with(|files| files.open(bytes(path), flags)).map(|fd| File { fd }).map_err(os)
    }

    pub fn file_attr(&self) -> io::Result<FileAttr> {
        with(|files| files.fstat(self.fd)).map(FileAttr::of).map_err(os)
    }

    /// Returns once the service has made what this program changed durable, or
    /// says that a change may have been lost (`EIO`, once): `Files::sync`.
    pub fn fsync(&self) -> io::Result<()> {
        with(|files| files.sync(self.fd)).map_err(os)
    }

    pub fn datasync(&self) -> io::Result<()> {
        self.fsync()
    }

    pub fn lock(&self) -> io::Result<()> {
        unsupported()
    }

    pub fn lock_shared(&self) -> io::Result<()> {
        unsupported()
    }

    pub fn try_lock(&self) -> Result<(), TryLockError> {
        Err(TryLockError::Error(unsupported_err()))
    }

    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        Err(TryLockError::Error(unsupported_err()))
    }

    pub fn unlock(&self) -> io::Result<()> {
        unsupported()
    }

    pub fn truncate(&self, size: u64) -> io::Result<()> {
        let size = i64::try_from(size).map_err(|_| os(EINVAL))?;
        with(|files| files.truncate(self.fd, size)).map_err(os)
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        with(|files| files.read(self.fd, buf)).map_err(os)
    }

    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        crate::io::default_read_vectored(|b| self.read(b), bufs)
    }

    #[inline]
    pub fn is_read_vectored(&self) -> bool {
        false
    }

    pub fn read_buf(&self, cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        crate::io::default_read_buf(|b| self.read(b), cursor)
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        with(|files| files.write(self.fd, buf)).map_err(os)
    }

    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        crate::io::default_write_vectored(|b| self.write(b), bufs)
    }

    #[inline]
    pub fn is_write_vectored(&self) -> bool {
        false
    }

    /// A write goes to the service when it is made: nothing is held back here.
    /// That it is durable is `fsync`'s to say.
    pub fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn seek(&self, pos: SeekFrom) -> io::Result<u64> {
        let (offset, whence) = match pos {
            SeekFrom::Start(offset) => (i64::try_from(offset).map_err(|_| os(EINVAL))?, 0),
            SeekFrom::Current(offset) => (offset, 1),
            SeekFrom::End(offset) => (offset, 2),
        };
        with(|files| files.seek(self.fd, offset, whence)).map_err(os)
    }

    pub fn size(&self) -> Option<io::Result<u64>> {
        Some(self.file_attr().map(|attr| attr.size()))
    }

    pub fn tell(&self) -> io::Result<u64> {
        self.seek(SeekFrom::Current(0))
    }

    pub fn duplicate(&self) -> io::Result<File> {
        unsupported()
    }

    pub fn set_permissions(&self, _perm: FilePermissions) -> io::Result<()> {
        unsupported()
    }

    pub fn set_times(&self, _times: FileTimes) -> io::Result<()> {
        unsupported()
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("File").field("fd", &self.fd).finish()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        // What a loss of a write says is said by `fsync`, on this file or on one
        // opened at the same path later (`Files::sync`); a close says nothing.
        let _ = with(|files| files.close(self.fd));
    }
}

impl DirBuilder {
    pub fn new() -> DirBuilder {
        DirBuilder {}
    }

    pub fn mkdir(&self, p: &Path) -> io::Result<()> {
        with(|files| files.make_folder(bytes(p))).map_err(os)
    }
}

pub fn readdir(p: &Path) -> io::Result<ReadDir> {
    let fd = with(|files| files.open(bytes(p), O_DIRECTORY)).map_err(os)?;
    Ok(ReadDir { root: p.to_path_buf(), fd, ended: false })
}

pub fn set_perm(_p: &Path, _perm: FilePermissions) -> io::Result<()> {
    unsupported()
}

pub fn set_perm_nofollow(_p: &Path, _perm: FilePermissions) -> io::Result<()> {
    unsupported()
}

pub fn unlink(p: &Path) -> io::Result<()> {
    with(|files| files.remove(bytes(p), Some(false))).map_err(os)
}

pub fn rename(old: &Path, new: &Path) -> io::Result<()> {
    with(|files| files.rename(bytes(old), bytes(new))).map_err(os)
}

pub fn rmdir(p: &Path) -> io::Result<()> {
    with(|files| files.remove(bytes(p), Some(true))).map_err(os)
}

pub fn stat(p: &Path) -> io::Result<FileAttr> {
    with(|files| files.stat(bytes(p))).map(FileAttr::of).map_err(os)
}

/// There are no links: the two are one.
pub fn lstat(p: &Path) -> io::Result<FileAttr> {
    stat(p)
}

/// The path from the top, `.` and `..` resolved as text, of what exists: there
/// is no working folder and no link to follow (`posix-logic/src/path.rs`).
pub fn canonicalize(p: &Path) -> io::Result<PathBuf> {
    with(|files| files.stat(bytes(p)).map(drop)).map_err(os)?;
    let full = Full::of(bytes(p)).map_err(|_| os(ENOENT))?;
    let mut text = crate::vec::Vec::with_capacity(full.bytes().len() + 1);
    text.push(b'/');
    text.extend_from_slice(full.bytes());
    // SAFETY: an `OsString` here is bytes, and any bytes are one.
    Ok(PathBuf::from(unsafe { OsString::from_encoded_bytes_unchecked(text) }))
}

pub fn copy(from: &Path, to: &Path) -> io::Result<u64> {
    let mut reader = crate::fs::File::open(from)?;
    if !reader.metadata()?.is_file() {
        return Err(super::common::NOT_FILE_ERROR);
    }
    let mut writer = crate::fs::File::create(to)?;
    io::copy(&mut reader, &mut writer)
}
