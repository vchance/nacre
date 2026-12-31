//! The shell's side of a save (`docs/design-stick-write.md`), once `usbread`
//! has agreed to make way ([`crate::client::Client::save`]). `usbput` parses
//! the stick too, so its answers are checked as `usbread`'s are.

use alloc::vec::Vec;

use crate::client::{answered, Error, Failed, Link};
use crate::{op, save_name, Facts, Status, BUFFER, MAX_SAVE, VERSION};

/// Why a file is not said to be saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotSaved {
    /// Nothing on the stick was changed.
    No(Error),
    /// It may be on the stick, which may need a check on another computer.
    Unsure(Error),
}

/// A save that `usbput` has taken.
pub struct Saving<L> {
    link: L,
    number: u64,
    size: u32,
    sent: u32,
}

impl<L: Link> Saving<L> {
    /// Has `usbput` take a file of `size` bytes, to be called `name`, for the
    /// volume with these `facts`. While it is not there yet, `again` is asked
    /// before each further try, with what was answered: it waits a moment, and
    /// says no when it has been long enough for that or the person gave up.
    /// `NoStick` may be said of a save too: the root task answers while no
    /// `usbput` runs, and may not have heard yet that `usbread` makes way.
    pub fn begin(mut link: L, name: &str, size: u32, facts: &Facts, again: &mut dyn FnMut(Error) -> bool) -> Result<Self, Error> {
        let name = save_name(name).ok_or(Error::Status(Status::BadName))?;
        if size as usize > MAX_SAVE {
            return Err(Error::Status(Status::TooLong));
        }
        let facts = facts.encode().ok_or(Error::Answer)?;
        let words = [VERSION, u64::from(size), name.len() as u64, facts.len() as u64];
        let mut said = Vec::from(name.as_bytes());
        said.extend_from_slice(&facts);
        loop {
            link.put(&said);
            match answered(&mut link, op::BEGIN, words, true) {
                Ok([0, ..]) => return Err(Error::Answer),
                Ok([number, ..]) => return Ok(Saving { link, number, size, sent: 0 }),
                // The second: whoever had taken the call has just made way.
                Err(error @ (Error::Status(Status::Switching | Status::NoStick) | Error::Call(Failed::Gone))) if again(error) => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Sends the next `bytes` of the file. After an error the save is over,
    /// and the stick is as it was.
    pub fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        for piece in bytes.chunks(BUFFER) {
            let next = u64::from(self.sent) + piece.len() as u64;
            // More than was said is this side's own mistake.
            if next > u64::from(self.size) {
                return Err(Error::Status(Status::Invalid));
            }
            self.link.put(piece);
            let words = [self.number, u64::from(self.sent), piece.len() as u64, 0];
            let [at, ..] = answered(&mut self.link, op::PUT, words, false)?;
            if at != next {
                return Err(Error::Answer);
            }
            self.sent = next as u32;
        }
        Ok(())
    }

    /// Has the file written. `Ok` only once `usbput` says that it is on the
    /// stick, flushed and read back the same.
    pub fn commit(mut self) -> Result<(), NotSaved> {
        if self.sent != self.size {
            self.quit();
            return Err(NotSaved::No(Error::Status(Status::Invalid)));
        }
        let size = u64::from(self.size);
        match answered(&mut self.link, op::COMMIT, [self.number, size, 0, 0], false) {
            Ok([written, ..]) if written == size => Ok(()),
            // An answer that is none tells nothing of what was done.
            Ok(_) | Err(Error::Answer) => Err(NotSaved::Unsure(Error::Answer)),
            Err(error @ (Error::Call(_) | Error::Status(Status::Broken | Status::Mismatch))) => Err(NotSaved::Unsure(error)),
            Err(error) => Err(NotSaved::No(error)),
        }
    }

    /// Gives the save up, so that the stick is soon read again.
    pub fn quit(mut self) {
        let _ = answered(&mut self.link, op::QUIT, [0; 4], false);
    }
}
