//! The shell's side. Every answer is checked: `usbread` parses a hostile
//! stick and is not trusted.

use alloc::vec;
use alloc::vec::Vec;

use crate::{decode_entries, flag, op, Entry, Status, BUFFER, MAX_ENTRIES, MAX_FILE, MAX_PATH, NO_NEXT, VERSION};

/// Why a call brought no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failed {
    /// The endpoint or whoever had taken the call is no longer there.
    Gone,
    /// No answer in [`crate::ANSWER_WAIT_NS`].
    TimedOut,
    /// Anything else.
    Other,
}

/// What carries the calls, with the buffer of [`BUFFER`] bytes, which is this
/// side's own memory and is given back when the link is dropped.
pub trait Link {
    /// One call: the answer's label and words. `give`: with the buffer's
    /// capability.
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed>;
    /// `from` to the start of the buffer.
    fn put(&mut self, from: &[u8]);
    /// The first `into.len()` bytes of the buffer, copied once.
    fn take(&mut self, into: &mut [u8]);
}

/// Gives a buffer that was shared back: `revoke` takes it from whoever it was
/// given to, and only then does `delete` give up this side's own. `delete`
/// alone would leave the other side's copy, and its mapping, to be written
/// through.
pub fn give_back(revoke: impl FnOnce(), delete: impl FnOnce()) {
    revoke();
    delete();
}

/// Why something was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `usbread`'s answer.
    Status(Status),
    /// The call brought no answer.
    Call(Failed),
    /// The answer does not hold together: `usbread` is wrong.
    Answer,
    /// The path is over [`MAX_PATH`].
    Path,
}

impl Error {
    /// What to tell a person.
    pub fn say(self) -> &'static str {
        match self {
            Error::Status(status) => status.say(),
            Error::Call(Failed::Gone) => "the stick is gone",
            Error::Call(Failed::TimedOut) => "no answer about the stick",
            Error::Call(Failed::Other) => "the stick could not be asked",
            Error::Answer => "the stick's reader answered nonsense",
            Error::Path => "the path is too long",
        }
    }
}

/// An open session. A call that brought no answer finishes it: the call may
/// still be running, and would write the buffer under a later one. Every later
/// call, and [`Client::close`], then returns that error and asks nothing.
pub struct Client<L> {
    link: L,
    number: u64,
    /// The volume was put away cleanly.
    clean: bool,
    /// The open file's size.
    size: Option<u32>,
    /// The call that brought no answer.
    finished: Option<Failed>,
}

fn answered<L: Link>(link: &mut L, label: u32, words: [u64; 4], give: bool) -> Result<[u64; 4], Error> {
    let (label, words) = link.call(label, words, give).map_err(Error::Call)?;
    match Status::of(label) {
        Some(Status::Ok) => Ok(words),
        Some(status) => Err(Error::Status(status)),
        None => Err(Error::Answer),
    }
}

impl<L: Link> Client<L> {
    /// Opens the stick's volume. A call that finds `usbread` gone is made once
    /// more: the next is answered by a new one or by whoever stands for it,
    /// and `Gone` twice means that there is no USB.
    pub fn open(mut link: L) -> Result<Self, Error> {
        let mut answer = answered(&mut link, op::OPEN, [VERSION, 0, 0, 0], true);
        if answer == Err(Error::Call(Failed::Gone)) {
            answer = answered(&mut link, op::OPEN, [VERSION, 0, 0, 0], true);
        }
        let [number, flags, ..] = answer?;
        if number == 0 {
            return Err(Error::Answer);
        }
        Ok(Client { link, number, clean: flags & flag::CLEAN != 0, size: None, finished: None })
    }

    /// Whether the volume was put away cleanly.
    pub fn clean(&self) -> bool {
        self.clean
    }

    /// Before the buffer is touched or anything asked.
    fn going(&self) -> Result<(), Error> {
        match self.finished {
            Some(failed) => Err(Error::Call(failed)),
            None => Ok(()),
        }
    }

    fn ask(&mut self, label: u32, words: [u64; 3]) -> Result<[u64; 4], Error> {
        self.going()?;
        let answer = answered(&mut self.link, label, [self.number, words[0], words[1], words[2]], false);
        if let Err(Error::Call(failed)) = answer {
            self.finished = Some(failed);
        }
        answer
    }

    fn put_path(&mut self, path: &[u8]) -> Result<u64, Error> {
        self.going()?;
        if path.len() > MAX_PATH {
            return Err(Error::Path);
        }
        self.link.put(path);
        Ok(path.len() as u64)
    }

    /// A piece of the folder at `path` from the place `from` on (0, or what
    /// the piece before said), and where to go on. The piece may be empty.
    /// Where to go on is past `from` and no more than [`MAX_ENTRIES`], and
    /// the entries are no more than the places passed: so a loop over the
    /// pieces ends, and gathers no more than a folder holds.
    pub fn list(&mut self, path: &[u8], from: u32) -> Result<(Vec<Entry>, Option<u32>), Error> {
        let length = self.put_path(path)?;
        let [count, bytes, next, _] = self.ask(op::LIST, [length, u64::from(from), 0])?;
        if bytes > BUFFER as u64 {
            return Err(Error::Answer);
        }
        let next = match next {
            NO_NEXT => None,
            next => Some(u32::try_from(next).ok().filter(|&next| next > from && next <= MAX_ENTRIES).ok_or(Error::Answer)?),
        };
        // Each entry has a place of its own.
        if count > u64::from(next.unwrap_or(MAX_ENTRIES).saturating_sub(from)) {
            return Err(Error::Answer);
        }
        let mut held = vec![0; bytes as usize];
        self.link.take(&mut held);
        let entries = decode_entries(&held, count).ok_or(Error::Answer)?;
        Ok((entries, next))
    }

    /// Finds the file at `path` and makes it the open one: its size.
    pub fn file(&mut self, path: &[u8]) -> Result<u32, Error> {
        self.size = None;
        let length = self.put_path(path)?;
        let [size, ..] = self.ask(op::FILE, [length, 0, 0])?;
        let size = u32::try_from(size).ok().filter(|&size| size <= MAX_FILE).ok_or(Error::Answer)?;
        self.size = Some(size);
        Ok(size)
    }

    /// Reads the open file from `offset` on into `into`: how many bytes, none
    /// only at or past its end or for an empty `into`. It may be fewer than
    /// asked: go on from there.
    pub fn read(&mut self, offset: u32, into: &mut [u8]) -> Result<usize, Error> {
        self.going()?;
        let size = self.size.ok_or(Error::Status(Status::NoFile))?;
        let wanted = into.len().min(BUFFER).min(size.saturating_sub(offset) as usize);
        if wanted == 0 {
            return Ok(0);
        }
        let [got, ..] = self.ask(op::READ, [u64::from(offset), wanted as u64, 0])?;
        // None before the end would have the caller ask for ever.
        if got == 0 || got > wanted as u64 {
            return Err(Error::Answer);
        }
        self.link.take(&mut into[..got as usize]);
        Ok(got as usize)
    }

    /// Ends the session and gives the buffer back. A `usbread` that is gone
    /// has nothing to be told.
    pub fn close(mut self) -> Result<(), Error> {
        self.ask(op::CLOSE, [0; 3]).map(drop)
    }
}
