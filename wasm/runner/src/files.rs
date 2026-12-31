//! The folders a run was given (docs/design-posix.md 4.2), as a [`Volume`] of the engine: one session of the file service, opened
//! through the grant the shell handed over, and the calls of its protocol (`docs/filesystem-service.md`). The runner takes no right
//! that it was not given: the session's handles are the folders, and the service answers `DENIED` for the rest.
//!
//! This is the client side of `user::files::Session`, written out for what a component needs (and nothing of history, transactions
//! or restarts), because `user` is not a crate the outside-code workspaces may use. The numbers are in [`crate::fileproto`].

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use nacre_rt::mapping::Spot;
use nacre_rt::{BUDGET, Message, NEVER, call, clock, create_endpoint, create_notification, delete, derive, guarded, map, rights, wait_until};
use nacre_wasm_engine::{Entry, Errno, Fs, Root, STEP, Stat, Volume};

use crate::fileproto::{BUFFER, VERSION, kind, listed, op, status};

/// Where the session's buffer is mapped.
const AT: Spot = nacre_rt::spot!(0xc000_0000, 1 << 20);
pub const SPOTS: &[Spot] = &[AT];

/// How often a request is made again that was answered `LATER`, and how long to wait between (the service's checkpoint gap).
const LATER_TRIES: u32 = 50;
const LATER_GAP_NS: u64 = 20_000_000;

/// Why a request did not do what was asked.
#[derive(Clone, Copy, Debug)]
pub enum Fail {
    Status(u32),
    /// The call failed, or the buffer went: the session is over.
    Gone,
}

static ARMED: AtomicBool = AtomicBool::new(false);
/// The slot of this program's token, plus one: an endpoint nobody receives on, which each session gives the service the right to send
/// to. When this program ends the kernel closes it, and the service learns that the client has gone.
static TOKEN: AtomicU32 = AtomicU32::new(0);

fn token() -> Result<u64, Fail> {
    match TOKEN.load(Relaxed) {
        0 => {
            let made = create_endpoint(BUDGET).map_err(|_| Fail::Gone)?;
            TOKEN.store(made as u32 + 1, Relaxed);
            Ok(made)
        }
        slot => Ok(u64::from(slot) - 1),
    }
}

/// An open session and its buffer.
pub struct Session {
    endpoint: u64,
    memory: u64,
    open: bool,
}

impl Session {
    /// Opens a session through the grant in slot `grant`. Its handles 1, 2 and so on are the folders the grant holds.
    pub fn open(grant: u64) -> Result<Session, Fail> {
        if !ARMED.swap(true, Relaxed) {
            guarded::arm().map_err(|_| Fail::Gone)?;
        }
        let alive = derive(token()?, rights::SEND, 0).map_err(|_| Fail::Gone)?;
        let asked = Message::new(op::OPEN, [VERSION, 0, 0, 0]).with_capabilities(&[alive as u16], true);
        let answer = match call(grant, &asked, 2, NEVER) {
            Ok(answer) => answer,
            Err(_) => {
                // It was not sent, and is still here.
                let _ = delete(alive);
                return Err(Fail::Gone);
            }
        };
        let [endpoint, memory, ..] = answer.slots.map(u64::from);
        if answer.label != status::OK {
            return Err(Fail::Status(answer.label));
        }
        if map(memory, AT.part(0, BUFFER)).is_err() {
            let _ = delete(endpoint);
            let _ = delete(memory);
            return Err(Fail::Gone);
        }
        Ok(Session { endpoint, memory, open: true })
    }

    fn end(&mut self) {
        if self.open {
            self.open = false;
            // Deleting the capability removes the mapping, if it is there.
            let _ = delete(self.memory);
            let _ = delete(self.endpoint);
        }
    }

    fn once(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Fail> {
        if !self.open || input.len() > BUFFER {
            return Err(Fail::Gone);
        }
        // SAFETY: the buffer is `BUFFER` bytes mapped writable at `AT`, or gone, which the copy answers; `input` is ours.
        if unsafe { guarded::copy_out(input, AT.here() as *mut u8) }.is_err() {
            self.end();
            return Err(Fail::Gone);
        }
        match call(self.endpoint, &Message::new(label, words), 0, NEVER) {
            Ok(answer) if answer.label == status::OK => Ok(answer.words),
            Ok(answer) => {
                if answer.label == status::NO_SESSION {
                    self.end();
                }
                Err(Fail::Status(answer.label))
            }
            Err(_) => {
                self.end();
                Err(Fail::Gone)
            }
        }
    }

    /// One request; `LATER` is asked again after the next checkpoint, a second at the most.
    pub fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Fail> {
        for _ in 0..LATER_TRIES {
            match self.once(label, words, input) {
                Err(Fail::Status(status::LATER)) => pause(clock().saturating_add(LATER_GAP_NS)),
                answer => return answer,
            }
        }
        self.once(label, words, input)
    }

    /// The first bytes of what the last answer left in the buffer.
    pub fn fetch(&mut self, into: &mut [u8]) -> Result<(), Fail> {
        if !self.open || into.len() > BUFFER {
            return Err(Fail::Gone);
        }
        // SAFETY: as in `once`, read this time.
        if unsafe { guarded::copy_in(AT.here() as *const u8, into) }.is_err() {
            self.end();
            return Err(Fail::Gone);
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

/// Waits until `then`, on the processor if there is nothing to wait on.
fn pause(then: u64) {
    if let Ok(never) = create_notification(BUDGET) {
        let _ = wait_until(never, u64::MAX, then);
        let _ = delete(never);
    }
    while clock() < then {
        core::hint::spin_loop();
    }
}

/// The error of WASI for what the service says.
fn errno(fail: Fail) -> Errno {
    let Fail::Status(said) = fail else { return Errno::Io };
    match said {
        status::NOT_FOUND | status::REMOVED | status::BAD_NAME => Errno::NoEntry,
        status::NOT_DIR => Errno::NotDirectory,
        status::IS_DIR => Errno::IsDirectory,
        status::DENIED => Errno::Access,
        // A file that is kept: not removed, replaced or moved.
        status::NEVER_PURGE => Errno::NotPermitted,
        status::EXISTS => Errno::Exist,
        status::NOT_EMPTY => Errno::NotEmpty,
        status::NO_SPACE => Errno::InsufficientSpace,
        status::TOO_LARGE => Errno::FileTooLarge,
        status::READ_ONLY => Errno::ReadOnly,
        status::INVALID => Errno::Invalid,
        status::LATER | status::CONFLICT => Errno::Busy,
        status::FULL => Errno::InsufficientMemory,
        status::BAD_HANDLE => Errno::BadDescriptor,
        _ => Errno::Io,
    }
}

fn words(r: Result<[u64; 4], Fail>) -> Result<[u64; 4], Errno> {
    r.map_err(errno)
}

/// The volume of the engine: one session.
struct Served {
    session: Session,
    /// For the answer of a listing.
    room: Vec<u8>,
}

impl Volume for Served {
    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, Errno> {
        Ok(words(self.session.request(op::LOOKUP, [dir, 0, path.len() as u64, 0], path.as_bytes()))?[0])
    }

    fn stat(&mut self, handle: u64) -> Result<Stat, Errno> {
        let [size, what, _, _] = words(self.session.request(op::STAT, [handle, 0, 0, 0], &[]))?;
        Ok(Stat { folder: what & 0xff == kind::DIR, size, links: what >> 32 })
    }

    fn create(&mut self, dir: u64, name: &str, folder: bool) -> Result<u64, Errno> {
        let what = if folder { kind::DIR } else { kind::FILE };
        Ok(words(self.session.request(op::CREATE, [dir, 0, name.len() as u64, what], name.as_bytes()))?[0])
    }

    fn read(&mut self, file: u64, offset: u64, into: &mut [u8]) -> Result<usize, Errno> {
        let asked = into.len().min(STEP).min(BUFFER);
        let got = (words(self.session.request(op::READ, [file, 0, offset, asked as u64], &[]))?[0] as usize).min(asked);
        self.session.fetch(&mut into[..got]).map_err(errno)?;
        Ok(got)
    }

    fn write(&mut self, file: u64, offset: u64, data: &[u8]) -> Result<(), Errno> {
        words(self.session.request(op::WRITE, [file, 0, offset, data.len() as u64], data)).map(drop)
    }

    fn append(&mut self, file: u64, data: &[u8]) -> Result<(), Errno> {
        words(self.session.request(op::APPEND, [file, 0, 0, data.len() as u64], data)).map(drop)
    }

    fn truncate(&mut self, file: u64, size: u64) -> Result<(), Errno> {
        words(self.session.request(op::TRUNCATE, [file, 0, size, 0], &[])).map(drop)
    }

    fn remove(&mut self, dir: u64, name: &str) -> Result<(), Errno> {
        words(self.session.request(op::REMOVE, [dir, 0, name.len() as u64, 0], name.as_bytes())).map(drop)
    }

    fn rename(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno> {
        let mut names = Vec::with_capacity(name.len() + new_name.len());
        names.extend_from_slice(name.as_bytes());
        names.extend_from_slice(new_name.as_bytes());
        if names.len() > 510 {
            return Err(Errno::NameTooLong);
        }
        let lengths = name.len() as u64 | (new_name.len() as u64) << 32;
        words(self.session.request(op::RENAME, [from, 0, to, lengths], &names)).map(drop)
    }

    fn list(&mut self, dir: u64, after: &[u8]) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno> {
        let answer = words(self.session.request(op::LIST_STAT, [dir, 0, after.len() as u64, BUFFER as u64], after))?;
        let bytes = (answer[1] as usize).min(self.room.len());
        self.session.fetch(&mut self.room[..bytes]).map_err(errno)?;
        let mut entries = Vec::new();
        let mut last = None;
        let mut rest = &self.room[..bytes];
        while let Some((entry, after_it)) = listed(rest) {
            rest = after_it;
            last = Some(entry.name.to_vec());
            if entry.state != status::OK {
                continue;
            }
            if let Ok(name) = core::str::from_utf8(entry.name) {
                entries.push(Entry { name: name.to_string(), folder: u64::from(entry.kind) == kind::DIR });
            }
        }
        // More, and a name to go on after; with no entry read there is nothing to go on after, and that is the end.
        let next = if answer[2] != 0 { last } else { None };
        Ok((entries, next))
    }

    fn sync(&mut self) -> Result<(), Errno> {
        words(self.session.request(op::SYNC, [0; 4], &[])).map(drop)
    }

    fn release(&mut self, handle: u64) {
        let _ = self.session.request(op::RELEASE, [handle, 0, 0, 0], &[]);
    }
}

/// Nothing was given: no folder, no session, and nothing that could be asked of one.
struct Nothing;

impl Volume for Nothing {
    fn lookup(&mut self, _: u64, _: &str) -> Result<u64, Errno> {
        Err(Errno::NoEntry)
    }
    fn stat(&mut self, _: u64) -> Result<Stat, Errno> {
        Err(Errno::BadDescriptor)
    }
    fn create(&mut self, _: u64, _: &str, _: bool) -> Result<u64, Errno> {
        Err(Errno::ReadOnly)
    }
    fn read(&mut self, _: u64, _: u64, _: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::BadDescriptor)
    }
    fn write(&mut self, _: u64, _: u64, _: &[u8]) -> Result<(), Errno> {
        Err(Errno::ReadOnly)
    }
    fn append(&mut self, _: u64, _: &[u8]) -> Result<(), Errno> {
        Err(Errno::ReadOnly)
    }
    fn truncate(&mut self, _: u64, _: u64) -> Result<(), Errno> {
        Err(Errno::ReadOnly)
    }
    fn remove(&mut self, _: u64, _: &str) -> Result<(), Errno> {
        Err(Errno::ReadOnly)
    }
    fn rename(&mut self, _: u64, _: &str, _: u64, _: &str) -> Result<(), Errno> {
        Err(Errno::ReadOnly)
    }
    fn list(&mut self, _: u64, _: &[u8]) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno> {
        Err(Errno::BadDescriptor)
    }
    fn sync(&mut self) -> Result<(), Errno> {
        Ok(())
    }
    fn release(&mut self, _: u64) {}
}

/// The folders of the start block (the handles of kind `PATH` and `PATH_WRITE`, in its order, which is the order of the session's
/// handles 1, 2 and so on), as what `wasi:filesystem` is given. Without any, an `Fs` with none: the component finds no preopens.
/// An error says, for a person, why the folders could not be opened.
pub fn folders(start: Option<&nacre_start::Start<'_>>) -> Result<Arc<Fs>, String> {
    let given: Vec<(String, bool, u64)> = match start {
        Some(start) => start
            .handles()
            .filter(|h| h.kind == nacre_start::kind::PATH || h.kind == nacre_start::kind::PATH_WRITE)
            .map(|h| (h.name.to_string(), h.kind == nacre_start::kind::PATH_WRITE, h.slot))
            .collect(),
        None => Vec::new(),
    };
    let Some(&(_, _, grant)) = given.first() else {
        return Ok(Fs::new(Box::new(Nothing), Vec::new()));
    };
    let session = Session::open(grant).map_err(|e| alloc::format!("the folders could not be opened ({e:?})"))?;
    let roots = given.into_iter().enumerate().map(|(n, (name, write, _))| Root { name, handle: n as u64 + 1, write }).collect();
    Ok(Fs::new(Box::new(Served { session, room: vec![0; BUFFER] }), roots))
}
