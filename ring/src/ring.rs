//! The two rings over a header page, and the two ends of them.
//!
//! The client submits descriptors and takes completions; the server takes
//! descriptors and posts completions. Each end keeps its own index in a local
//! variable and never rereads it from shared memory, and reads the peer's index
//! once per operation, so a peer that rewrites an index can make an operation
//! fail but cannot make it read a slot it has no claim to.
//!
//! Header page, in 64-byte lines: 0 is written once by the creator (magic,
//! version, the two ring sizes); lines 1 to 6 are the words of `Word`; the
//! submission ring follows, then the completion ring.

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use crate::descriptor::SIZE;
use crate::doorbell::{Bell, Stats, publish, wait_until};
use crate::{Descriptor, Error, ProtocolError, Region, Word};

const MAGIC: u32 = 0x4e52_4e47; // "NRNG"
const VERSION: u32 = 2;
const META_MAGIC: usize = 0;
const META_VERSION: usize = 4;
const META_SUBMIT: usize = 8;
const META_COMPLETE: usize = 12;
/// The first descriptor line, after the metadata line and the six words.
const RINGS: usize = 7 * 64;
/// The most entries in a ring. Indices wrap at 2^32, which a power of two
/// this size divides, so wrapping subtraction counts entries correctly.
pub const MAX_ENTRIES: u32 = 1 << 16;

/// The sizes of the two rings, and so where everything is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    submit: u32,
    complete: u32,
}

impl Geometry {
    /// Powers of two, at most `MAX_ENTRIES`, that fit in `memory_len` bytes.
    pub fn new(submit: u32, complete: u32, memory_len: usize) -> Result<Geometry, ProtocolError> {
        let valid = |n: u32| n.is_power_of_two() && n <= MAX_ENTRIES;
        if !valid(submit) || !valid(complete) {
            return Err(ProtocolError::Header);
        }
        let geometry = Geometry { submit, complete };
        if geometry.size() > memory_len {
            return Err(ProtocolError::Header);
        }
        Ok(geometry)
    }

    /// Bytes of header and rings.
    pub fn size(&self) -> usize {
        RINGS + (self.submit as usize + self.complete as usize) * SIZE
    }

    pub fn submit_entries(&self) -> u32 {
        self.submit
    }

    pub fn complete_entries(&self) -> u32 {
        self.complete
    }

    fn submit_slot(&self, index: u32) -> usize {
        RINGS + (index & (self.submit - 1)) as usize * SIZE
    }

    fn complete_slot(&self, index: u32) -> usize {
        RINGS + (self.submit as usize + (index & (self.complete - 1)) as usize) * SIZE
    }
}

/// Writes the header of a new ring into zeroed memory. The creator calls this
/// before handing the memory to anyone; the magic goes last, with release
/// order, so a peer that sees it sees the sizes too.
pub fn init(region: Region, submit: u32, complete: u32) -> Result<Geometry, ProtocolError> {
    let geometry = Geometry::new(submit, complete, region.len())?;
    region.store_at(META_VERSION, VERSION, Relaxed)?;
    region.store_at(META_SUBMIT, submit, Relaxed)?;
    region.store_at(META_COMPLETE, complete, Relaxed)?;
    for word in [
        Word::SubmitHead,
        Word::SubmitTail,
        Word::CompleteHead,
        Word::CompleteTail,
        Word::ServerWake,
        Word::ClientWake,
    ] {
        region.store_at(word.offset(), 0, Relaxed)?;
    }
    region.store_at(META_MAGIC, MAGIC, Release)?;
    Ok(geometry)
}

/// Reads the header once and checks it. After this the sizes are ours: the
/// peer rewriting them changes nothing.
fn attach(region: Region) -> Result<Geometry, ProtocolError> {
    if region.load_at(META_MAGIC, Acquire)? != MAGIC
        || region.load_at(META_VERSION, Relaxed)? != VERSION
    {
        return Err(ProtocolError::Header);
    }
    let submit = region.load_at(META_SUBMIT, Relaxed)?;
    let complete = region.load_at(META_COMPLETE, Relaxed)?;
    Geometry::new(submit, complete, region.len())
}

/// How many entries are in flight, if the peer's index makes sense.
fn in_flight(head: u32, tail: u32, entries: u32) -> Result<u32, ProtocolError> {
    let n = head.wrapping_sub(tail);
    if n > entries {
        Err(ProtocolError::Index)
    } else {
        Ok(n)
    }
}

/// What both ends hold.
struct End<B> {
    region: Region,
    geometry: Geometry,
    bell: B,
    /// Polls before sleeping.
    poll: u32,
    stats: Stats,
}

/// The submitting end: usually the one that creates the ring.
pub struct Client<B> {
    end: End<B>,
    /// How many descriptors we have submitted, and completions taken. Ours.
    head: u32,
    tail: u32,
}

/// The serving end.
pub struct Server<B> {
    end: End<B>,
    /// How many descriptors we have taken, and completions posted. Ours.
    tail: u32,
    head: u32,
}

impl<B: Bell> Client<B> {
    #[cfg(test)]
    pub(crate) fn start_at(&mut self, n: u32) {
        self.head = n;
        self.tail = n;
    }

    /// Joins a ring whose header was written with `init`. `poll` is how many
    /// times to look before sleeping.
    pub fn attach(region: Region, bell: B, poll: u32) -> Result<Self, ProtocolError> {
        let geometry = attach(region)?;
        Ok(Client {
            end: End {
                region,
                geometry,
                bell,
                poll,
                stats: Stats::default(),
            },
            head: 0,
            tail: 0,
        })
    }

    pub fn stats(&self) -> Stats {
        self.end.stats
    }

    pub fn geometry(&self) -> Geometry {
        self.end.geometry
    }

    /// Submits `d` if there is room, and reports whether there was.
    pub fn try_submit(&mut self, d: &Descriptor) -> Result<bool, Error<B::Error>> {
        let end = &mut self.end;
        let tail = end.region.load_at(Word::SubmitTail.offset(), Acquire)?;
        let used = in_flight(self.head, tail, end.geometry.submit)?;
        if used == end.geometry.submit {
            return Ok(false);
        }
        end.region
            .write_line(end.geometry.submit_slot(self.head), &d.to_words())?;
        self.head = self.head.wrapping_add(1);
        publish(
            &end.region,
            &mut end.bell,
            &mut end.stats,
            Word::SubmitHead,
            self.head,
            Word::ServerWake,
        )
        .map_err(Error::Bell)?;
        Ok(true)
    }

    /// Submits `d`, waiting for room if the ring is full: the ring's size is
    /// the back-pressure.
    pub fn submit(&mut self, d: &Descriptor) -> Result<(), Error<B::Error>> {
        while !self.try_submit(d)? {
            let end = &mut self.end;
            let (region, head, entries) = (end.region, self.head, end.geometry.submit);
            wait_until(
                &region,
                &mut end.bell,
                &mut end.stats,
                Word::ClientWake,
                end.poll,
                || {
                    // True for a nonsense index too; `try_submit` then reports it.
                    head.wrapping_sub(
                        region
                            .load_at(Word::SubmitTail.offset(), Acquire)
                            .unwrap_or(0),
                    ) != entries
                },
            )
            .map_err(Error::Bell)?;
        }
        Ok(())
    }

    /// Takes a completion if one is there.
    pub fn try_complete(&mut self) -> Result<Option<Descriptor>, Error<B::Error>> {
        let end = &mut self.end;
        let head = end.region.load_at(Word::CompleteHead.offset(), Acquire)?;
        if in_flight(head, self.tail, end.geometry.complete)? == 0 {
            return Ok(None);
        }
        let line = end
            .region
            .read_line(end.geometry.complete_slot(self.tail))?;
        self.tail = self.tail.wrapping_add(1);
        publish(
            &end.region,
            &mut end.bell,
            &mut end.stats,
            Word::CompleteTail,
            self.tail,
            Word::ServerWake,
        )
        .map_err(Error::Bell)?;
        Ok(Some(Descriptor::from_words(line)))
    }

    /// Takes a completion, waiting for one.
    pub fn complete(&mut self) -> Result<Descriptor, Error<B::Error>> {
        loop {
            if let Some(d) = self.try_complete()? {
                return Ok(d);
            }
            let end = &mut self.end;
            let (region, tail) = (end.region, self.tail);
            wait_until(
                &region,
                &mut end.bell,
                &mut end.stats,
                Word::ClientWake,
                end.poll,
                || {
                    region
                        .load_at(Word::CompleteHead.offset(), Acquire)
                        .unwrap_or(0)
                        != tail
                },
            )
            .map_err(Error::Bell)?;
        }
    }

    /// Waits until the server has taken every descriptor submitted.
    pub fn drain(&mut self) -> Result<(), Error<B::Error>> {
        loop {
            let end = &mut self.end;
            let tail = end.region.load_at(Word::SubmitTail.offset(), Acquire)?;
            if in_flight(self.head, tail, end.geometry.submit)? == 0 {
                return Ok(());
            }
            let (region, head, entries) = (end.region, self.head, end.geometry.submit);
            wait_until(
                &region,
                &mut end.bell,
                &mut end.stats,
                Word::ClientWake,
                end.poll,
                || {
                    let tail = region
                        .load_at(Word::SubmitTail.offset(), Acquire)
                        .unwrap_or(0);
                    in_flight(head, tail, entries).map_or(true, |n| n == 0)
                },
            )
            .map_err(Error::Bell)?;
        }
    }
}

impl<B: Bell> Server<B> {
    /// As `Client::attach`.
    pub fn attach(region: Region, bell: B, poll: u32) -> Result<Self, ProtocolError> {
        let geometry = attach(region)?;
        Ok(Server {
            end: End {
                region,
                geometry,
                bell,
                poll,
                stats: Stats::default(),
            },
            tail: 0,
            head: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn start_at(&mut self, n: u32) {
        self.head = n;
        self.tail = n;
    }

    pub fn stats(&self) -> Stats {
        self.end.stats
    }

    pub fn geometry(&self) -> Geometry {
        self.end.geometry
    }

    /// Takes a descriptor if one is there. The descriptor is a copy; the slot
    /// is free for the client once this returns. The buffer it names is not
    /// ours to reuse until we complete it.
    pub fn try_receive(&mut self) -> Result<Option<Descriptor>, Error<B::Error>> {
        let end = &mut self.end;
        let head = end.region.load_at(Word::SubmitHead.offset(), Acquire)?;
        if in_flight(head, self.tail, end.geometry.submit)? == 0 {
            return Ok(None);
        }
        let line = end.region.read_line(end.geometry.submit_slot(self.tail))?;
        self.tail = self.tail.wrapping_add(1);
        publish(
            &end.region,
            &mut end.bell,
            &mut end.stats,
            Word::SubmitTail,
            self.tail,
            Word::ClientWake,
        )
        .map_err(Error::Bell)?;
        Ok(Some(Descriptor::from_words(line)))
    }

    /// Takes a descriptor, waiting for one.
    pub fn receive(&mut self) -> Result<Descriptor, Error<B::Error>> {
        loop {
            if let Some(d) = self.try_receive()? {
                return Ok(d);
            }
            let end = &mut self.end;
            let (region, tail) = (end.region, self.tail);
            wait_until(
                &region,
                &mut end.bell,
                &mut end.stats,
                Word::ServerWake,
                end.poll,
                || {
                    region
                        .load_at(Word::SubmitHead.offset(), Acquire)
                        .unwrap_or(0)
                        != tail
                },
            )
            .map_err(Error::Bell)?;
        }
    }

    /// Posts a completion if there is room.
    pub fn try_post(&mut self, d: &Descriptor) -> Result<bool, Error<B::Error>> {
        let end = &mut self.end;
        let tail = end.region.load_at(Word::CompleteTail.offset(), Acquire)?;
        let used = in_flight(self.head, tail, end.geometry.complete)?;
        if used == end.geometry.complete {
            return Ok(false);
        }
        end.region
            .write_line(end.geometry.complete_slot(self.head), &d.to_words())?;
        self.head = self.head.wrapping_add(1);
        publish(
            &end.region,
            &mut end.bell,
            &mut end.stats,
            Word::CompleteHead,
            self.head,
            Word::ClientWake,
        )
        .map_err(Error::Bell)?;
        Ok(true)
    }

    /// Posts a completion, waiting for room.
    pub fn post(&mut self, d: &Descriptor) -> Result<(), Error<B::Error>> {
        while !self.try_post(d)? {
            let end = &mut self.end;
            let (region, head, entries) = (end.region, self.head, end.geometry.complete);
            wait_until(
                &region,
                &mut end.bell,
                &mut end.stats,
                Word::ServerWake,
                end.poll,
                || {
                    head.wrapping_sub(
                        region
                            .load_at(Word::CompleteTail.offset(), Acquire)
                            .unwrap_or(0),
                    ) != entries
                },
            )
            .map_err(Error::Bell)?;
        }
        Ok(())
    }
}
