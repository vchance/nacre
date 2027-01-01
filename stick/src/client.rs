//! The shell's side. Every answer is checked: `usbread` parses a hostile
//! stick and is not trusted.

use alloc::vec;
use alloc::vec::Vec;

use crate::{decode_entries, flag, op, Entry, Facts, Status, BUFFER, FACTS_MAX, LATER_MAX, MAX_ENTRIES, MAX_FILE, MAX_PATH, NO_NEXT, VERSION};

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

/// Takes a grant back, with no session and no buffer: the reader that knows
/// it gives it up, with the program's buffer.
pub fn ungrant(link: &mut impl Link, number: u64) -> Result<(), Error> {
    answered(link, op::UNGRANT, [number, 0, 0, 0], false).map(drop)
}

/// What one round of an eject said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ejecting {
    /// Not finished: ask again.
    Working,
    /// The stick may be taken out; `lost`: changes to it were lost.
    Safe { lost: bool },
    /// Changes were lost and the stick is still served: asking again ends it all the same.
    Lost,
    /// The stick could not be made safe, and is still served.
    Not,
}

/// One round of `EJECT`: no session and no buffer. `repeat`: this asks again for an eject that an earlier ask of the same command began; a first ask drops an answer that nobody fetched. A stick that is not a served Pearl volume answers with another status, which is an error.
pub fn eject(link: &mut impl Link, repeat: bool) -> Result<Ejecting, Error> {
    let (label, words) = link.call(op::EJECT, [u64::from(repeat), 0, 0, 0], false).map_err(Error::Call)?;
    match Status::of(label) {
        Some(Status::Working) => Ok(Ejecting::Working),
        Some(Status::Ejected) => Ok(Ejecting::Safe { lost: words[0] != 0 }),
        Some(Status::EjectLost) => Ok(Ejecting::Lost),
        Some(Status::NotEjected) => Ok(Ejecting::Not),
        Some(status) => Err(Error::Status(status)),
        None => Err(Error::Answer),
    }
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
    /// The volume has the mark for saves, as a kernel that saves says.
    marked: bool,
    /// What `OPEN` said of the volume.
    facts: Facts,
    /// The USB port, 0 where it was not said.
    port: u32,
    /// The open file's size.
    size: Option<u32>,
    /// The call that brought no answer.
    finished: Option<Failed>,
    /// Which folder of a grant the paths are below.
    root: u64,
}

pub(crate) fn answered<L: Link>(link: &mut L, label: u32, words: [u64; 4], give: bool) -> Result<[u64; 4], Error> {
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
    pub fn open(link: L) -> Result<Self, Error> {
        Self::look(link).map_err(|(error, _)| error)
    }

    /// The same, and with a refusal the USB port it was said of (0: none).
    pub fn look(mut link: L) -> Result<Self, (Error, u32)> {
        let mut answer = link.call(op::OPEN, [VERSION, 0, 0, 0], true);
        if answer == Err(Failed::Gone) {
            answer = link.call(op::OPEN, [VERSION, 0, 0, 0], true);
        }
        let (label, [number, flags, length, port]) = answer.map_err(|failed| (Error::Call(failed), 0))?;
        let port = u32::try_from(port).unwrap_or(0);
        match Status::of(label) {
            Some(Status::Ok) => {}
            Some(status) => return Err((Error::Status(status), port)),
            None => return Err((Error::Answer, 0)),
        }
        if number == 0 || length > FACTS_MAX as u64 {
            return Err((Error::Answer, port));
        }
        let mut held = [0; FACTS_MAX];
        let held = &mut held[..length as usize];
        link.take(held);
        let facts = Facts::decode(held).ok_or((Error::Answer, port))?;
        Ok(Client { link, number, clean: flags & flag::CLEAN != 0, marked: flags & flag::MARKED != 0, facts, port, size: None, finished: None, root: 0 })
    }

    /// A program's session, on the capability the shell made for it: it
    /// brings the buffer. Nothing is said of the volume.
    pub fn attach(mut link: L) -> Result<Self, Error> {
        let [number, ..] = answered(&mut link, op::ATTACH, [VERSION, 0, 0, 0], true)?;
        if number == 0 {
            return Err(Error::Answer);
        }
        Ok(Client { link, number, clean: true, marked: false, facts: Facts::default(), port: 0, size: None, finished: None, root: 0 })
    }

    /// Which folder of a program's grant the paths of the next requests are
    /// below. The shell's session has one, the volume's root.
    pub fn below(&mut self, root: u64) {
        self.root = root;
    }

    /// Hands the folders at `paths` to a program, under `number`, which is
    /// the badge to put on its capability: above every number used before,
    /// as the time is. What is not answered may still have been made: take
    /// `number` back.
    pub fn grant(&mut self, paths: &[&[u8]], number: u64) -> Result<(), Error> {
        self.going()?;
        let mut bytes = Vec::new();
        for path in paths {
            if path.len() > MAX_PATH {
                return Err(Error::Path);
            }
            bytes.extend_from_slice(&(path.len() as u16).to_le_bytes());
            bytes.extend_from_slice(path);
        }
        if bytes.len() > BUFFER {
            return Err(Error::Path);
        }
        self.link.put(&bytes);
        let [made, ..] = self.ask(op::GRANT, [bytes.len() as u64, paths.len() as u64, number])?;
        if made != number {
            return Err(Error::Answer);
        }
        Ok(())
    }

    /// What tells this volume from others, as it was found when it was opened.
    pub fn facts(&self) -> &Facts {
        &self.facts
    }

    /// The number every call carries: the same for as long as the reader is,
    /// and no other reader's. So the same for one attachment.
    pub fn number(&self) -> u64 {
        self.number
    }

    /// The USB port of the stick as `usb-net=` writes one, packed: the root
    /// port in the low byte, then 4 bits for each hub on the way. 0: not said.
    /// It is what `usbread` was started with, not anything the stick says.
    pub fn port(&self) -> u32 {
        self.port
    }

    /// Whether the volume was put away cleanly.
    pub fn clean(&self) -> bool {
        self.clean
    }

    /// Whether a file may be saved to the volume, as far as its mark goes.
    pub fn marked(&self) -> bool {
        self.marked
    }

    /// Asks `usbread` to make way for a save to this volume, and gives back
    /// what tells the volume from others, for [`crate::save::Saving::begin`].
    /// After `Ok` the session is over, and is to be dropped: the file goes to
    /// `usbput` over a link, and in a buffer, that `usbread` never had.
    /// With [`Status::TooOften`] comes in how many minutes to try again, else 0;
    /// the session goes on.
    pub fn save(&mut self) -> Result<Facts, (Error, u64)> {
        self.going().map_err(|error| (error, 0))?;
        let (label, words) = self.link.call(op::SAVE, [self.number, 0, 0, 0], false).map_err(|failed| (Error::Call(failed), 0))?;
        match Status::of(label) {
            Some(Status::Ok) => {
                self.finished = Some(Failed::Gone);
                Ok(self.facts.clone())
            }
            Some(Status::TooOften) => Err((Error::Status(Status::TooOften), words[0].clamp(1, LATER_MAX))),
            Some(status) => Err((Error::Status(status), 0)),
            None => Err((Error::Answer, 0)),
        }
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
        let [count, bytes, next, _] = self.ask(op::LIST, [length, u64::from(from), self.root])?;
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
        let [size, ..] = self.ask(op::FILE, [length, self.root, 0])?;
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
