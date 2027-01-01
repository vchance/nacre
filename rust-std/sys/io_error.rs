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

pub fn format_error(code: i32, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match code {
        EPERM => "operation not permitted",
        ENOENT => "no such file or directory",
        EINTR => "interrupted",
        EIO => "input/output error",
        EBADF => "bad file descriptor",
        EAGAIN => "try again",
        ENOMEM => "out of memory",
        EACCES => "permission denied",
        EEXIST => "file exists",
        ENOTDIR => "not a directory",
        EISDIR => "is a directory",
        EINVAL => "invalid argument",
        ENFILE | EMFILE => "too many open files",
        EFBIG => "file too large",
        ENOSPC => "no space left on device",
        ESPIPE => "illegal seek",
        EROFS => "read-only file system",
        ENOSYS => "function not implemented",
        ENOTEMPTY => "directory not empty",
        ENAMETOOLONG => "file name too long",
        EOVERFLOW => "value too large for its type",
        _ => return write!(f, "error {code}"),
    })
}
