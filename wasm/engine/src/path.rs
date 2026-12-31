//! The names a component may use below a folder it was given. Only `alloc`: `start/tests/wasm_text.rs` of the main workspace includes
//! this file and tests it on the host.
//!
//! A path is relative to the folder of the descriptor it is used with, and goes down, name by name. It never leaves: `..` is refused
//! wherever it is (not only where it would leave), an absolute path is refused, and `.nacre`, which holds what the shell goes by,
//! is not there (docs/design-posix.md 4.2). The file service resolves names only under the handle it was given, so this is the
//! second wall and not the only one.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The most bytes of a whole path, and of one name.
pub const PATH_MOST: usize = 1024;
pub const NAME_MOST: usize = 255;
/// The name that is never reached.
pub const HIDDEN: &str = ".nacre";

/// Why a path is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Nothing there to name: WASI's `no-entry`.
    Empty,
    /// Starts with `/`, or holds `..`: `not-permitted`.
    Leaves,
    /// `invalid`: a NUL byte.
    Odd,
    /// `name-too-long`.
    TooLong,
    /// `.nacre`: `no-entry`, as if it were not there.
    Hidden,
}

/// A path, as the names below the folder and whether it said that the last is a folder (a trailing `/`). No names: the folder itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    pub names: Vec<String>,
    pub folder: bool,
}

impl Parsed {
    /// The names as the file service takes a path: joined by `/`.
    pub fn joined(&self) -> String {
        self.names.join("/")
    }
}

/// Reads a path of a component.
pub fn parse(path: &str) -> Result<Parsed, Refused> {
    if path.is_empty() {
        return Err(Refused::Empty);
    }
    if path.len() > PATH_MOST {
        return Err(Refused::TooLong);
    }
    if path.starts_with('/') {
        return Err(Refused::Leaves);
    }
    let mut names = Vec::new();
    for name in path.split('/') {
        match name {
            "" | "." => {}
            ".." => return Err(Refused::Leaves),
            _ if name.contains('\0') => return Err(Refused::Odd),
            _ if name.len() > NAME_MOST => return Err(Refused::TooLong),
            HIDDEN => return Err(Refused::Hidden),
            _ => names.push(name.to_string()),
        }
    }
    Ok(Parsed { names, folder: path.ends_with('/') })
}
