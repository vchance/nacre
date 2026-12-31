//! The shell's side of a save (`docs/design-stick-write.md`), once `usbread`
//! has agreed to make way ([`crate::client::Client::save`]). `usbput` parses
//! the stick too, so its answers are checked as `usbread`'s are.

use alloc::string::String;
use alloc::vec::Vec;

use crate::client::{answered, Error, Failed, Link};
use crate::{encode_files, op, save_name, Facts, Status, BUFFER, MAX_SAVE, VERSION};

/// Why a file is not said to be saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotSaved {
    /// Nothing on the stick was changed for it.
    No(Error),
    /// It may be on the stick, which may need a check on another computer.
    Unsure(Error),
}

/// A save that `usbput` has taken: its files are sent and committed one after
/// another, in the order they were named. After an error it is over, and those
/// that were committed stay.
pub struct Saving<L> {
    link: L,
    number: u64,
    sizes: Vec<u32>,
    /// The file whose turn it is.
    at: usize,
    /// Its bytes that were sent.
    sent: u32,
}

/// `files` as the stick will have them. An error says of which, if of one.
fn named(files: &[(&str, u32)]) -> Result<Vec<(String, u32)>, (Error, Option<usize>)> {
    let mut named: Vec<(String, u32)> = Vec::new();
    for (at, &(name, size)) in files.iter().enumerate() {
        let no = |status| (Error::Status(status), Some(at));
        let name = save_name(name).ok_or(no(Status::BadName))?;
        if size as usize > MAX_SAVE {
            return Err(no(Status::TooLong));
        }
        if named.iter().any(|(other, _)| *other == name) {
            return Err(no(Status::Twice));
        }
        named.push((name, size));
    }
    Ok(named)
}

impl<L: Link> Saving<L> {
    /// Has `usbput` take these `files`, each a name and its bytes, for the
    /// volume with these `facts`. It looks at all of them, whether a name is
    /// taken and whether there is room, before the first is sent. An error says
    /// which file it is of, if of one. While `usbput` is not there yet, `again`
    /// is asked before each further try, with what was answered: it waits a
    /// moment, and says no when it has been long enough for that or the person
    /// gave up. `NoStick` may be said of a save too: the root task answers while
    /// no `usbput` runs, and may not have heard yet that `usbread` makes way.
    pub fn begin(
        mut link: L,
        files: &[(&str, u32)],
        facts: &Facts,
        again: &mut dyn FnMut(Error) -> bool,
    ) -> Result<Self, (Error, Option<usize>)> {
        let named = named(files)?;
        let mut said = encode_files(&named).ok_or((Error::Status(Status::Invalid), None))?;
        let facts = facts.encode().ok_or((Error::Answer, None))?;
        let words = [VERSION, named.len() as u64, said.len() as u64, facts.len() as u64];
        said.extend_from_slice(&facts);
        loop {
            link.put(&said);
            let (error, which) = match link.call(op::BEGIN, words, true) {
                Err(failed) => (Error::Call(failed), 0),
                Ok((label, [first, ..])) => match Status::of(label) {
                    Some(Status::Ok) if first != 0 => {
                        let sizes = named.iter().map(|&(_, size)| size).collect();
                        return Ok(Saving { link, number: first, sizes, at: 0, sent: 0 });
                    }
                    Some(Status::Ok) | None => (Error::Answer, 0),
                    Some(status) => (Error::Status(status), first),
                },
            };
            // `Gone`: whoever had taken the call has just made way.
            let early = matches!(error, Error::Status(Status::Switching | Status::NoStick) | Error::Call(Failed::Gone));
            if !(early && again(error)) {
                let which = usize::try_from(which).ok().and_then(|which| which.checked_sub(1));
                return Err((error, which.filter(|&which| which < files.len())));
            }
        }
    }

    /// Sends the next `bytes` of the file whose turn it is. After an error the
    /// save is over, and the stick is as it was before this file.
    pub fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let size = self.sizes.get(self.at).copied().ok_or(Error::Status(Status::Invalid))?;
        for piece in bytes.chunks(BUFFER) {
            let next = u64::from(self.sent) + piece.len() as u64;
            // More than was said is this side's own mistake.
            if next > u64::from(size) {
                return Err(Error::Status(Status::Invalid));
            }
            self.link.put(piece);
            let words = [self.number, u64::from(self.sent), piece.len() as u64, self.at as u64];
            let [at, ..] = answered(&mut self.link, op::PUT, words, false)?;
            if at != next {
                return Err(Error::Answer);
            }
            self.sent = next as u32;
        }
        Ok(())
    }

    /// Has the file written, and goes on to the next. `Ok` only once `usbput`
    /// says that it is on the stick, flushed and read back the same.
    pub fn commit(&mut self) -> Result<(), NotSaved> {
        let done = self.write();
        // After an error no file has its turn.
        self.at = if done.is_ok() { self.at + 1 } else { self.sizes.len() };
        self.sent = 0;
        done
    }

    fn write(&mut self) -> Result<(), NotSaved> {
        const INVALID: NotSaved = NotSaved::No(Error::Status(Status::Invalid));
        // Over already: there is nobody to tell.
        let &size = self.sizes.get(self.at).ok_or(INVALID)?;
        if size != self.sent {
            self.end();
            return Err(INVALID);
        }
        let size = u64::from(size);
        match answered(&mut self.link, op::COMMIT, [self.number, size, self.at as u64, 0], false) {
            Ok([written, ..]) if written == size => Ok(()),
            // An answer that is none tells nothing of what was done.
            Ok(_) | Err(Error::Answer) => Err(NotSaved::Unsure(Error::Answer)),
            Err(error @ (Error::Call(_) | Error::Status(Status::Broken | Status::Mismatch))) => Err(NotSaved::Unsure(error)),
            Err(error) => Err(NotSaved::No(error)),
        }
    }

    fn end(&mut self) {
        let _ = answered(&mut self.link, op::QUIT, [0; 4], false);
    }

    /// Gives up what was not committed, so that the stick is soon read again.
    pub fn quit(mut self) {
        self.end();
    }
}
