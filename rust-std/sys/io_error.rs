//! What an operating system error number is: the numbers of C's `errno` that
//! the file layer gives (`posix-logic/src/errno.rs`, picolibc's values), so that
//! `std::fs` says what C says (docs/plan-rust-std.md, S2). Every error comes with its
//! number; `errno()` (what `io::Error::last_os_error()` reads) is the number of the last one the file layer made, as C's
//! variable is, and 0 before there was one (an error with no number, such as `Unsupported`, leaves the old number standing, as in C). A program has one thread, so one number is enough.

use crate::fmt;
use crate::io::ErrorKind;
use crate::sys::pal::posix::errno::*;

pub fn errno() -> i32 {
    crate::sys::pal::session::last_errno()
}

pub fn is_interrupted(code: i32) -> bool {
    code == EINTR
}

pub fn decode_error_kind(code: i32) -> ErrorKind {
    use ErrorKind::*;
    match code {
        ENOENT => NotFound,
        EPERM | EACCES => PermissionDenied,
        EEXIST => AlreadyExists,
        ENOTDIR => NotADirectory,
        EISDIR => IsADirectory,
        EINVAL => InvalidInput,
        ENOSPC => StorageFull,
        EROFS => ReadOnlyFilesystem,
        EFBIG => FileTooLarge,
        ENOTEMPTY => DirectoryNotEmpty,
        ENAMETOOLONG => InvalidFilename,
        EMFILE | ENFILE => TooManyOpenFiles,
        EAGAIN => WouldBlock,
        EINTR => Interrupted,
        EIO => InputOutputError,
        ENOMEM => OutOfMemory,
        ESPIPE => NotSeekable,
        ENOSYS => Unsupported,
        _ => Uncategorized,
    }
}

/// The words of glibc's `strerror`, which `std` on Linux says: an error of a program reads the same here (docs/plan-rust-std.md, 10.2).
pub fn format_error(code: i32, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match code {
        EPERM => "Operation not permitted",
        ENOENT => "No such file or directory",
        EINTR => "Interrupted system call",
        EIO => "Input/output error",
        EBADF => "Bad file descriptor",
        EAGAIN => "Resource temporarily unavailable",
        ENOMEM => "Cannot allocate memory",
        EACCES => "Permission denied",
        EEXIST => "File exists",
        ENOTDIR => "Not a directory",
        EISDIR => "Is a directory",
        EINVAL => "Invalid argument",
        ENFILE => "Too many open files in system",
        EMFILE => "Too many open files",
        EFBIG => "File too large",
        ENOSPC => "No space left on device",
        ESPIPE => "Illegal seek",
        EROFS => "Read-only file system",
        ENOSYS => "Function not implemented",
        ENOTEMPTY => "Directory not empty",
        ENAMETOOLONG => "File name too long",
        EOVERFLOW => "Value too large for defined data type",
        _ => return write!(f, "Unknown error {code}"),
    })
}
