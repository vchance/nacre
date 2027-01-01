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

use crate::fileproto::{BUFFER, ENTRY_ROOM, VERSION, kind, listed, op, status};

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

    /// Whether the session is still there (the service closes one that has been idle, and a failed call ends it).
    fn alive(&self) -> bool {
        self.open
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

/// The volume of the engine: one session, opened again when the service has closed it (it does so for one that has been idle). A
/// handle of an earlier session is given up by it: the number the engine holds is the service's with the session's count above it,
/// and one of another count is `io`, as the C library has it. The folders' own handles (1, 2, ...) are the grant's, and are the same
/// in every session.
struct Served {
    grant: u64,
    session: Session,
    /// Which session it is: 1 for the first.
    epoch: u64,
    /// For the answer of a listing.
    room: Vec<u8>,
    /// The commit and the generation of the last change, for `sync`.
    last: Option<(u64, u64)>,
    /// A change may have been lost (a session that went with a change in flight, or two changes of generations that differ).
    lost: bool,
}

/// The number the engine holds for a handle of session `epoch`.
fn tag(epoch: u64, raw: u64) -> u64 {
    raw | epoch << 32
}

impl Served {
    /// The service's number for a handle the engine holds, if it is of this session.
    fn raw(&mut self, held: u64) -> Result<u64, Errno> {
        match held >> 32 {
            0 => Ok(held),
            epoch if epoch == self.epoch && self.session.alive() => Ok(held & 0xffff_ffff),
            _ => Err(Errno::Io),
        }
    }

    /// Opens another session if the last one is gone.
    fn connected(&mut self) -> Result<(), Errno> {
        if !self.session.alive() {
            self.session.end();
            self.session = Session::open(self.grant).map_err(errno)?;
            self.epoch += 1;
        }
        Ok(())
    }

    /// One request, in a session there is. A change that was in flight when the session went may have been lost.
    fn ask(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Errno> {
        self.connected()?;
        let answer = self.session.request(label, words, input);
        if !self.session.alive() && matches!(label, op::CREATE | op::REMOVE | op::RENAME | op::WRITE | op::APPEND | op::TRUNCATE | op::COMMIT) {
            self.lost = true;
        }
        answer.map_err(errno)
    }

    /// A change that was made, at this commit of this generation. The pool opened again between two changes: the earlier one may not be
    /// on the drive, and asking about the later one would not say.
    fn landed(&mut self, words: [u64; 4]) {
        let landed = (words[2], words[3]);
        self.lost |= self.last.is_some_and(|before| before.1 != landed.1);
        self.last = Some(landed);
    }

    fn change(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Errno> {
        let answer = self.ask(label, words, input)?;
        self.landed(answer);
        Ok(answer)
    }
}

impl Volume for Served {
    fn lookup(&mut self, dir: u64, path: &str) -> Result<u64, Errno> {
        // A folder of the grant is the same in any session: a session found closed is replaced and the look is made again, once. A
        // handle of the session that is gone is not (`raw` says `io`).
        let of_grant = dir >> 32 == 0;
        let raw = self.raw(dir)?;
        let mut answer = self.ask(op::LOOKUP, [raw, 0, path.len() as u64, 0], path.as_bytes());
        if of_grant && answer.is_err() && !self.session.alive() {
            answer = self.ask(op::LOOKUP, [raw, 0, path.len() as u64, 0], path.as_bytes());
        }
        Ok(tag(self.epoch, answer?[0]))
    }

    fn stat(&mut self, handle: u64) -> Result<Stat, Errno> {
        let handle = self.raw(handle)?;
        let [size, what, _, created] = self.ask(op::STAT, [handle, 0, 0, 0], &[])?;
        Ok(Stat { folder: what & 0xff == kind::DIR, size, links: what >> 32, created })
    }

    fn create(&mut self, dir: u64, name: &str, folder: bool) -> Result<u64, Errno> {
        let dir = self.raw(dir)?;
        let what = if folder { kind::DIR } else { kind::FILE };
        let answer = self.change(op::CREATE, [dir, 0, name.len() as u64, what], name.as_bytes())?;
        Ok(tag(self.epoch, answer[0]))
    }

    fn read(&mut self, file: u64, offset: u64, into: &mut [u8]) -> Result<usize, Errno> {
        let file = self.raw(file)?;
        let asked = into.len().min(STEP).min(BUFFER);
        let got = (self.ask(op::READ, [file, 0, offset, asked as u64], &[])?[0] as usize).min(asked);
        self.session.fetch(&mut into[..got]).map_err(errno)?;
        Ok(got)
    }

    fn write(&mut self, file: u64, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let file = self.raw(file)?;
        self.change(op::WRITE, [file, 0, offset, data.len() as u64], data).map(drop)
    }

    fn append(&mut self, file: u64, data: &[u8]) -> Result<(), Errno> {
        let file = self.raw(file)?;
        self.change(op::APPEND, [file, 0, 0, data.len() as u64], data).map(drop)
    }

    fn truncate(&mut self, file: u64, size: u64) -> Result<(), Errno> {
        let file = self.raw(file)?;
        self.change(op::TRUNCATE, [file, 0, size, 0], &[]).map(drop)
    }

    fn remove(&mut self, dir: u64, name: &str) -> Result<(), Errno> {
        let dir = self.raw(dir)?;
        self.change(op::REMOVE, [dir, 0, name.len() as u64, 0], name.as_bytes()).map(drop)
    }

    fn rename(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno> {
        let (from, to) = (self.raw(from)?, self.raw(to)?);
        let (names, lengths) = rename_words(name, new_name)?;
        self.change(op::RENAME, [from, 0, to, lengths], &names).map(drop)
    }

    fn rename_over(&mut self, from: u64, name: &str, to: u64, new_name: &str) -> Result<(), Errno> {
        let (from, to) = (self.raw(from)?, self.raw(to)?);
        let (names, lengths) = rename_words(name, new_name)?;
        // The old file goes and the new name is taken in one transaction, as the C library does it: whole, or not made. Another's change
        // to the same folder is asked again, three times.
        let mut tries = 0;
        loop {
            let txn = self.ask(op::BEGIN, [0; 4], &[])?[0];
            let done = self
                .ask(op::REMOVE, [to, txn, new_name.len() as u64, 0], new_name.as_bytes())
                .and_then(|_| self.ask(op::RENAME, [from, txn, to, lengths], &names))
                .and_then(|_| self.ask(op::COMMIT, [txn, 0, 0, 0], &[]));
            match done {
                Ok(words) => {
                    self.landed(words);
                    return Ok(());
                }
                Err(e) => {
                    if self.session.alive() {
                        let _ = self.ask(op::ABORT, [txn, 0, 0, 0], &[]);
                    } else {
                        self.lost = true;
                    }
                    match e {
                        Errno::Busy if tries < 3 => tries += 1,
                        e => return Err(e),
                    }
                }
            }
        }
    }

    fn list(&mut self, dir: u64, after: &[u8], most: usize) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno> {
        let dir = self.raw(dir)?;
        // Room for as many entries as the caller can take, with the longest name each may have.
        let room = most.clamp(1, BUFFER / ENTRY_ROOM) * ENTRY_ROOM;
        let answer = self.ask(op::LIST_STAT, [dir, 0, after.len() as u64, room as u64], after)?;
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

    /// Everything changed so far is on the drive, or it is `io`: the service said `LOST` for the commit (the pool was opened again, or the
    /// commit is gone), or a change was lost with its session, or two changes were of different generations. It says it once; the next
    /// `sync` asks again.
    fn sync(&mut self) -> Result<(), Errno> {
        if core::mem::take(&mut self.lost) {
            self.last = None;
            return Err(Errno::Io);
        }
        let Some((commit, generation)) = self.last else { return Ok(()) };
        match self.ask(op::SYNC, [generation, commit, 0, 0], &[]) {
            Ok(_) => Ok(()),
            Err(Errno::Io) => {
                self.last = None;
                Err(Errno::Io)
            }
            Err(e) => Err(e),
        }
    }

    fn release(&mut self, handle: u64) {
        // A handle of a session that is gone is gone with it.
        if let Ok(raw) = self.raw(handle) {
            let _ = self.session.request(op::RELEASE, [raw, 0, 0, 0], &[]);
        }
    }
}

/// The names of a rename in one buffer, and their lengths in one word.
fn rename_words(name: &str, new_name: &str) -> Result<(Vec<u8>, u64), Errno> {
    let mut names = Vec::with_capacity(name.len() + new_name.len());
    names.extend_from_slice(name.as_bytes());
    names.extend_from_slice(new_name.as_bytes());
    if names.len() > 510 {
        return Err(Errno::NameTooLong);
    }
    Ok((names, name.len() as u64 | (new_name.len() as u64) << 32))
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
    fn rename_over(&mut self, _: u64, _: &str, _: u64, _: &str) -> Result<(), Errno> {
        Err(Errno::ReadOnly)
    }
    fn list(&mut self, _: u64, _: &[u8], _: usize) -> Result<(Vec<Entry>, Option<Vec<u8>>), Errno> {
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
    folders_but(start, &[])
}

/// As [`folders`], for a program that is also handed files by these names (the component of `wasm-run`).
pub fn folders_but(start: Option<&nacre_start::Start<'_>>, handed: &[&str]) -> Result<Arc<Fs>, String> {
    let (volume, roots) = folder_parts(start, handed)?;
    Fs::new(volume, roots)
}

/// The folders of the run as the engine takes them, for either host: the service's session, and each folder by its handle.
pub fn folder_parts(start: Option<&nacre_start::Start<'_>>, handed: &[&str]) -> Result<(Box<dyn Volume + Send>, Vec<Root>), String> {
    let mut given: Vec<(String, bool, u64)> = Vec::new();
    for h in start.iter().flat_map(|s| s.handles()) {
        match h.kind {
            nacre_start::kind::PATH | nacre_start::kind::PATH_WRITE => given.push((h.name.to_string(), h.kind == nacre_start::kind::PATH_WRITE, h.slot)),
            // Dropped in silence they would be a folder the component looks for and does not find: said instead.
            nacre_start::kind::STICK_PATH => {
                return Err(alloc::format!("{}: a folder of a stick cannot be given to a component yet: copy it to the pool", nacre_wasm_engine::escape(h.name)));
            }
            nacre_start::kind::FILE if !handed.contains(&h.name) => {
                return Err(alloc::format!("{}: a single file cannot be given to a component yet: give the folder it is in", nacre_wasm_engine::escape(h.name)));
            }
            _ => {}
        }
    }
    let Some(&(_, _, grant)) = given.first() else {
        return Ok((Box::new(Nothing), Vec::new()));
    };
    let session = Session::open(grant).map_err(|e| alloc::format!("the folders could not be opened ({e:?})"))?;
    let roots = given.into_iter().enumerate().map(|(n, (name, write, _))| Root { name, handle: n as u64 + 1, write }).collect();
    Ok((Box::new(Served { grant, session, epoch: 1, room: vec![0; BUFFER], last: None, lost: false }), roots))
}
