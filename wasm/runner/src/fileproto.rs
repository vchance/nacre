//! The parts of the file service's protocol (`files/src/proto.rs`) that the runner speaks, written out because the `nacre-files` crate
//! is not one the outside-code workspaces take. `files/tests/wasm_mirror.rs` includes this file and checks every number and the
//! entry reader against the protocol's own, so a change there fails a test here.

pub const VERSION: u64 = 1;
/// Bytes of a session's buffer: the most of a request or an answer.
pub const BUFFER: usize = 64 * 1024;
pub const ENTRY_BYTES: usize = 32;
pub const ENTRY_ROOM: usize = ENTRY_BYTES + 255;

pub mod op {
    pub const OPEN: u32 = 1;
    pub const LOOKUP: u32 = 4;
    pub const CREATE: u32 = 5;
    pub const REMOVE: u32 = 6;
    pub const RENAME: u32 = 7;
    pub const STAT: u32 = 9;
    pub const READ: u32 = 10;
    pub const WRITE: u32 = 11;
    pub const APPEND: u32 = 12;
    pub const TRUNCATE: u32 = 13;
    pub const BEGIN: u32 = 15;
    pub const COMMIT: u32 = 16;
    pub const ABORT: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const SYNC: u32 = 23;
    pub const LIST_STAT: u32 = 35;
}

pub mod status {
    pub const OK: u32 = 0;
    pub const INVALID: u32 = 1;
    pub const DENIED: u32 = 3;
    pub const NOT_FOUND: u32 = 4;
    pub const EXISTS: u32 = 5;
    pub const NOT_DIR: u32 = 6;
    pub const IS_DIR: u32 = 7;
    pub const NOT_EMPTY: u32 = 8;
    pub const BAD_NAME: u32 = 9;
    pub const TOO_LARGE: u32 = 10;
    pub const NO_SPACE: u32 = 11;
    pub const CONFLICT: u32 = 12;
    pub const FULL: u32 = 13;
    pub const REMOVED: u32 = 14;
    pub const NEVER_PURGE: u32 = 18;
    pub const READ_ONLY: u32 = 19;
    pub const NO_SESSION: u32 = 22;
    pub const LOST: u32 = 24;
    pub const BAD_HANDLE: u32 = 25;
    pub const LATER: u32 = 27;
}

pub mod kind {
    pub const FILE: u64 = 1;
    pub const DIR: u64 = 2;
}

/// One entry of an answer to `LIST_STAT`: what the runner uses of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listed<'a> {
    pub name: &'a [u8],
    pub state: u32,
    pub kind: u8,
}

/// The first entry of an answer to `LIST_STAT` and what follows it; `None` at the end, and at anything that is not a whole entry.
pub fn listed(bytes: &[u8]) -> Option<(Listed<'_>, &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<ENTRY_BYTES>()?;
    let (name, rest) = rest.split_at_checked(usize::from(head[3]))?;
    Some((Listed { name, state: u32::from(head[0]), kind: head[1] }, rest))
}
