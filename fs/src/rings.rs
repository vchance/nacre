//! The root rings of a pool's parts: which root counts, and how an instance
//! takes a pool over (`docs/filesystem-format.md`, 7.1 to 7.5).
//!
//! It knows nothing of trees, labels or what a record holds beyond its number
//! and the parts it names, so the tests of 7.5 (`fs/tests/rings.rs`) can run it
//! over thousands of cut and failed openings.

use alloc::vec;
use alloc::vec::Vec;

use crate::device::{BATCH_EXTENTS, BLOCK, BlockDevice, DeviceError};
use crate::format::{Geometry, SLOTS};

/// A part's identifier, as in its label.
pub type PartId = [u8; 16];

/// How far from its own slot a spare copy of a record may lie: these many
/// slots on, and not one on, which is the next root's.
pub(crate) const SPARES: core::ops::RangeInclusive<u64> = 2..=8;
/// The slots after a record's own that a take-over clears, but for its spare:
/// where the next record can be, in its own slot or as a spare.
const CLEARED: core::ops::RangeInclusive<u64> = 1..=9;

static ZEROS: [u8; BLOCK] = [0; BLOCK];

/// A root record, as far as the rings go. Two records are equal exactly if
/// their bytes are.
pub trait Record: PartialEq {
    /// Its sequence number, 1 or more.
    fn sequence(&self) -> u64;
    /// The parts it names: that must have it, and that are needed.
    fn named(&self) -> Vec<PartId>;
    /// Whether it names `part`.
    fn names(&self, part: &PartId) -> bool {
        self.named().contains(part)
    }
}

/// What a slot's block is, if not zeros.
pub enum Slot<R> {
    /// A whole record of this pool.
    Record(R),
    /// A record of a version this code does not know.
    Version(u32),
    /// A whole record of this pool that says what this code does not allow: a
    /// later Nacre's, as far as anybody can tell.
    Refused,
    /// Neither: torn, or something else's.
    Other,
}

/// One part that is here.
pub struct Part<'a, D> {
    /// Its identifier.
    pub id: PartId,
    /// The partition.
    pub dev: &'a mut D,
    /// Where its rings are.
    pub geometry: Geometry,
}

/// What one slot of one ring was read as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Unread,
    Zero,
    Other,
    /// The record with this index.
    Holds(usize),
}

/// All rings of all parts that are here, as an opening read them.
pub struct Look<R> {
    records: Vec<R>,
    parts: Vec<PartId>,
    /// For each part its two rings.
    rings: Vec<[Vec<Mark>; 2]>,
    version: Option<u32>,
    refused: bool,
    unread: Option<DeviceError>,
}

/// Why a pool whose parts are here is only read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// What a slot held cannot be told: a copy of it does not read, and the
    /// other is neither a record nor zeros.
    Unknown,
    /// No record is on all the parts that it names.
    NoneComplete,
    /// Two different records with the highest number are complete.
    TwoNewest,
    /// A record is newer than one being written when the power went could be.
    Newer,
}

/// What an opening finds: the lines of the table in the format note, 7.2, but
/// for the one about trees, which is its caller's to see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A record of a version this code does not know.
    Version(u32),
    /// A whole record that this code does not allow. An older one does not say
    /// what the pool is now.
    Refused,
    /// Two of the parts have one identifier.
    Copies,
    /// Every slot is zero: a format that was cut.
    Blank,
    /// No record at all, and not blank.
    NoRecord,
    /// A part is missing, and this record from just before it joined is
    /// complete: for reading only.
    BeforeJoining(usize),
    /// A part is missing.
    Missing,
    /// For reading only, at the newest of [`Look::candidates`] that reads.
    ReadOnly(Why),
    /// The root that counts.
    Opens(usize),
}

/// Reads both rings of every part. A ring that does not read as a whole for a
/// bad block is read slot by slot; one that fails otherwise is not asked again.
pub fn look<D: BlockDevice, R: Record>(parts: &mut [Part<'_, D>], decode: &mut dyn FnMut(&[u8]) -> Slot<R>) -> Look<R> {
    let mut found = Look {
        records: Vec::new(),
        parts: parts.iter().map(|part| part.id).collect(),
        rings: Vec::new(),
        version: None,
        refused: false,
        unread: None,
    };
    let mut slots = vec![0u8; SLOTS as usize * BLOCK];
    for part in parts.iter_mut() {
        let mut rings = [Vec::new(), Vec::new()];
        for (ring, marks) in rings.iter_mut().enumerate() {
            let whole = part.dev.read(part.geometry.slot(ring, 0), &mut slots);
            for slot in 0..SLOTS {
                let block = &mut slots[slot as usize * BLOCK..][..BLOCK];
                let read = match whole {
                    Err(DeviceError::Medium(_)) => part.dev.read(part.geometry.slot(ring, slot), block),
                    other => other,
                };
                let mark = match read {
                    Ok(()) => found.mark(slot, block, decode),
                    Err(error) => {
                        found.unread.get_or_insert(error);
                        Mark::Unread
                    }
                };
                marks.push(mark);
            }
        }
        found.rings.push(rings);
    }
    found
}

impl<R: Record> Look<R> {
    fn mark(&mut self, slot: u64, block: &[u8], decode: &mut dyn FnMut(&[u8]) -> Slot<R>) -> Mark {
        if block == ZEROS {
            return Mark::Zero;
        }
        let record = match decode(block) {
            Slot::Record(record) => record,
            Slot::Version(version) => {
                self.version.get_or_insert(version);
                return Mark::Other;
            }
            Slot::Refused => {
                self.refused = true;
                return Mark::Other;
            }
            Slot::Other => return Mark::Other,
        };
        let on = (slot + SLOTS - record.sequence() % SLOTS) % SLOTS;
        // No pool gets near the last numbers: one that says so is made up, and
        // the sums here would pass the end.
        let number = 1..u64::MAX - SLOTS;
        if !number.contains(&record.sequence()) || on != 0 && !SPARES.contains(&on) {
            return Mark::Other;
        }
        let at = self.records.iter().position(|known| *known == record).unwrap_or_else(|| {
            self.records.push(record);
            self.records.len() - 1
        });
        Mark::Holds(at)
    }

    /// The different records found, in no order.
    pub fn records(&self) -> &[R] {
        &self.records
    }

    /// The first error of a slot that did not read.
    pub fn unread(&self) -> Option<DeviceError> {
        self.unread
    }

    /// The records that name no part that is not here, the newest first.
    pub fn candidates(&self) -> Vec<usize> {
        let mut out: Vec<usize> = (0..self.records.len()).filter(|&at| !self.misses(at)).collect();
        out.sort_by_key(|&at| core::cmp::Reverse(self.records[at].sequence()));
        out
    }

    fn misses(&self, at: usize) -> bool {
        self.records[at].named().iter().any(|id| !self.parts.contains(id))
    }

    fn marks(&self, part: usize) -> impl Iterator<Item = Mark> + '_ {
        self.rings[part].iter().flatten().copied()
    }

    /// Whether every part that the record names has it. One that names none is
    /// not a root.
    pub fn complete(&self, at: usize) -> bool {
        let named = self.records[at].named();
        !named.is_empty() && named.iter().all(|id| {
            let here = self.parts.iter().position(|part| part == id);
            here.is_some_and(|part| self.marks(part).any(|mark| mark == Mark::Holds(at)))
        })
    }

    fn unknown(&self) -> bool {
        self.rings.iter().any(|[a, b]| {
            let lost = |one: Mark, other: Mark| one == Mark::Unread && matches!(other, Mark::Unread | Mark::Other);
            a.iter().zip(b).any(|(&a, &b)| lost(a, b) || lost(b, a))
        })
    }

    /// The first line of the format note's table (7.2) that fits.
    pub fn verdict(&self) -> Verdict {
        if let Some(version) = self.version {
            return Verdict::Version(version);
        }
        if self.refused {
            return Verdict::Refused;
        }
        if self.parts.iter().enumerate().any(|(n, part)| self.parts[..n].contains(part)) {
            return Verdict::Copies;
        }
        if !self.parts.is_empty() && (0..self.parts.len()).all(|part| self.marks(part).all(|mark| mark == Mark::Zero)) {
            return Verdict::Blank;
        }
        let Some(highest) = self.records.iter().map(Record::sequence).max() else {
            return Verdict::NoRecord;
        };
        let complete: Vec<usize> = (0..self.records.len()).filter(|&at| self.complete(at)).collect();
        let newest = complete.iter().copied().max_by_key(|&at| self.records[at].sequence());
        if (0..self.records.len()).any(|at| self.records[at].sequence() == highest && self.misses(at)) {
            let before = complete.iter().find(|&&at| self.records[at].sequence() + 1 == highest);
            return before.map_or(Verdict::Missing, |&at| Verdict::BeforeJoining(at));
        }
        if self.unknown() {
            return Verdict::ReadOnly(Why::Unknown);
        }
        let Some(newest) = newest else {
            return Verdict::ReadOnly(Why::NoneComplete);
        };
        let counts = self.records[newest].sequence();
        if complete.iter().filter(|&&at| self.records[at].sequence() == counts).count() > 1 {
            return Verdict::ReadOnly(Why::TwoNewest);
        }
        if highest > counts + 1 {
            return Verdict::ReadOnly(Why::Newer);
        }
        Verdict::Opens(newest)
    }

    /// The slot for the spare copy of a record: the first of the seven that
    /// reads in both rings of every part the record names, and shows neither a
    /// record of its number nor one of the number before in any of them. One of
    /// those may be the only good copy of what was last confirmed. If none will
    /// do, the first (format note, 7.4).
    pub fn spare(&self, at: usize) -> u64 {
        let record = &self.records[at];
        let number = record.sequence();
        let free = |slot: u64| {
            let named = self.parts.iter().zip(&self.rings).filter(|(id, _)| record.names(id));
            named.flat_map(|(_, rings)| rings).all(|ring| match ring[slot as usize] {
                Mark::Unread => false,
                Mark::Zero | Mark::Other => true,
                Mark::Holds(other) => {
                    let other = self.records[other].sequence();
                    other != number && other + 1 != number
                }
            })
        };
        let mut slots = SPARES.map(|on| (number + on) % SLOTS);
        slots.find(|&slot| free(slot)).unwrap_or((number + SPARES.start()) % SLOTS)
    }
}

/// Flushes every part that `record` names.
fn flush<D: BlockDevice, R: Record>(parts: &mut [Part<'_, D>], record: &R) -> Result<(), DeviceError> {
    parts.iter_mut().filter(|part| record.names(&part.id)).try_for_each(|part| part.dev.flush())
}

/// Writes `block` into `slots` of both rings of every part that `record` names,
/// all at once, and makes it durable.
fn put<D: BlockDevice, R: Record>(
    parts: &mut [Part<'_, D>],
    record: &R,
    slots: &[u64],
    block: &[u8],
) -> Result<(), DeviceError> {
    let fua = parts.iter().filter(|part| record.names(&part.id)).all(|part| part.dev.info().fua);
    for part in parts.iter_mut().filter(|part| record.names(&part.id)) {
        let places = (0..2).flat_map(|ring| slots.iter().map(move |&slot| (ring, slot)));
        let extents: Vec<(u64, &[u8])> = places.map(|(ring, slot)| (part.geometry.slot(ring, slot), block)).collect();
        for batch in extents.chunks(BATCH_EXTENTS) {
            part.dev.write_many(batch, fua)?;
        }
    }
    if fua { Ok(()) } else { flush(parts, record) }
}

/// Writes a new root, whose block is `block`, into its own slot of both rings
/// of every part it names. When this returns it is confirmed. The root before
/// it must have been, and all that the new one names must be on the medium.
pub fn write_root<D: BlockDevice, R: Record>(parts: &mut [Part<'_, D>], record: &R, block: &[u8]) -> Result<(), DeviceError> {
    put(parts, record, &[record.sequence() % SLOTS], block)
}

/// An instance's first writes, before any other (format note, 7.3). `record` is
/// the root it opened at, `block` its bytes, and `spare` what [`Look::spare`]
/// said at that opening. When this returns the root is confirmed, and no newer
/// record is left on the parts that it names.
///
/// No place that shows the root, or the one before it, is written before the
/// spare copy is known to be on the medium.
pub fn take_over<D: BlockDevice, R: Record>(
    parts: &mut [Part<'_, D>],
    record: &R,
    block: &[u8],
    spare: u64,
) -> Result<(), DeviceError> {
    flush(parts, record)?;
    put(parts, record, &[spare], block)?;
    let cleared: Vec<u64> = CLEARED.map(|on| (record.sequence() + on) % SLOTS).filter(|&slot| slot != spare).collect();
    put(parts, record, &cleared, &ZEROS)
}

/// Goes back to the older root with index `at`, whose block is `block`, because
/// a person said so: makes sure of it, then erases every newer record, and
/// every slot that did not read, where one may be. The rings have to be looked
/// at again before the take-over that follows.
pub fn roll_back<D: BlockDevice, R: Record>(
    parts: &mut [Part<'_, D>],
    found: &Look<R>,
    at: usize,
    block: &[u8],
) -> Result<(), DeviceError> {
    let record = &found.records[at];
    for part in parts.iter_mut() {
        part.dev.flush()?;
    }
    let spare = found.spare(at);
    put(parts, record, &[spare], block)?;
    for (part, rings) in parts.iter_mut().zip(&found.rings) {
        for (ring, marks) in rings.iter().enumerate() {
            for (slot, mark) in marks.iter().enumerate() {
                let erased = match mark {
                    Mark::Unread => true,
                    Mark::Holds(other) => found.records[*other].sequence() > record.sequence(),
                    Mark::Zero | Mark::Other => false,
                };
                // The spare may have gone over one of them.
                if erased && !(record.names(&part.id) && slot as u64 == spare) {
                    part.dev.write(part.geometry.slot(ring, slot as u64), &ZEROS, false)?;
                }
            }
        }
    }
    parts.iter_mut().try_for_each(|part| part.dev.flush())
}
