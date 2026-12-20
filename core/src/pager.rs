//! Region fault policy (docs/pager.md sections 4–6). Kept separate from
//! supervisor replies, which can redirect or terminate the faulting task.
pub mod binding;
use crate::ipc::Parcel;
use abi::fault::{access, reply};

pub use abi::fault::cause::{PAGER_GONE as GONE, PAGER_TIMEOUT as TIMEOUT};
pub use abi::fault::reply::FAIL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Retry,
    Recover(u64),
    Deliver(u64),
}

/// Only called after a region fault has failed. Instruction fetches
/// bypass recovery even when the PC lies in the recovery range.
pub fn failed(cause: u64, access: u64, in_recovery: bool) -> Outcome {
    if in_recovery && matches!(access, access::READ | access::WRITE) {
        Outcome::Recover(cause)
    } else {
        Outcome::Deliver(cause)
    }
}

/// Validate before moving any capabilities. A bad answer loses this
/// fault, without giving the pager any supervisor authority.
pub fn answer(parcel: &Parcel, access: u64, in_recovery: bool) -> Outcome {
    let [cause, b, c, d] = parcel.words;
    if !parcel.has_transfers() && b | c | d == 0 {
        match (parcel.info & abi::info::LABEL) as u32 {
            reply::RESUME if cause == 0 => return Outcome::Retry,
            FAIL if cause <= abi::info::LABEL
                && !matches!(cause, 0 | TIMEOUT | GONE | abi::fault::kind::REGION) =>
            {
                return failed(cause, access, in_recovery);
            }
            _ => {}
        }
    }
    failed(GONE, access, in_recovery)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_retry_or_fail() {
        let mut p = Parcel::EMPTY;
        for label in [0, reply::END_THREAD, reply::END_DOMAIN, 99] {
            p.info = label.into();
            assert_eq!(answer(&p, access::WRITE, true), Outcome::Recover(GONE));
        }
        p.info = reply::RESUME.into();
        assert_eq!(answer(&p, access::READ, true), Outcome::Retry);
        for i in 0..4 {
            p.words[i] = 1;
            assert_eq!(answer(&p, access::READ, false), Outcome::Deliver(GONE));
            p.words[i] = 0;
        }
        p.info = FAIL.into();
        for cause in [
            0,
            GONE,
            TIMEOUT,
            abi::fault::kind::REGION,
            abi::info::LABEL + 1,
        ] {
            p.words[0] = cause;
            assert_eq!(answer(&p, access::READ, true), Outcome::Recover(GONE));
        }
        p.words[0] = 1234;
        assert_eq!(answer(&p, access::EXECUTE, true), Outcome::Deliver(1234));
        assert_eq!(answer(&p, access::READ, true), Outcome::Recover(1234));
        p.transfers[3] = Some(crate::ipc::Transfer {
            slot: 1,
            id: 1,
            rights: 0,
        });
        assert_eq!(answer(&p, access::READ, true), Outcome::Recover(GONE));
    }
}

use crate::arch::Arch;
use crate::cap::{ObjectId, Rights, rights};
use crate::mm::{Kind, PAGE};
use crate::space::{AddressSpace, USER_BASE, USER_END};

/// Per-domain index. Keep the generational region object ID stable as
/// entries move. The object owns its mapping record and ring links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: usize,
    pub pages: usize,
    pub ceiling: Kind,
    pub deadline: u64,
    pub object: ObjectId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Invalid,
    Occupied,
    Full,
    NotPermitted,
    /// No changes made. Retry this many pages, then the remainder.
    SplitAt(usize),
    /// The range takes more reads to check than one hold makes
    /// (`AddressSpace::region_empty`).
    Long,
    NoMemory,
    Gone,
}

/// The index fits in one budgeted page and needs no fault-time allocation.
pub struct Regions {
    entries: [Option<Region>; 64],
    /// Stable endpoint derivation slots, independent of sorted address order.
    pub(crate) places: [Option<ObjectId>; 64],
    len: usize,
}

const _: () = assert!(core::mem::size_of::<Regions>() <= PAGE);

impl crate::frames::Blank for Regions {
    const BLANK: Self = Self {
        entries: [None; 64],
        places: [None; 64],
        len: 0,
    };
}

impl Default for Regions {
    fn default() -> Self {
        <Self as crate::frames::Blank>::BLANK
    }
}

impl Regions {
    #[cfg(any(test, feature = "fake"))]
    pub(crate) fn frames(&self) -> usize {
        1 + self.places.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn before(&self, address: usize) -> usize {
        self.entries[..self.len].partition_point(|r| r.unwrap().start <= address)
    }

    pub fn find(&self, address: usize) -> Option<Region> {
        let r = self.entries[self.before(address).checked_sub(1)?]?;
        ((address - r.start) / PAGE < r.pages).then_some(r)
    }

    /// The lowest reserved address in `start..end`.
    pub fn first_in(&self, start: usize, end: usize) -> Option<usize> {
        if start >= end {
            return None;
        }
        if self.find(start).is_some() {
            return Some(start);
        }
        let next = self.entries.get(self.before(start)).copied().flatten()?;
        (next.start < end).then_some(next.start)
    }

    pub fn insert<A: Arch>(&mut self, space: &AddressSpace<A>, r: Region) -> Result<(), Refusal> {
        let end = r
            .pages
            .checked_mul(PAGE)
            .and_then(|n| r.start.checked_add(n))
            .ok_or(Refusal::Invalid)?;
        if r.pages == 0 || r.start % PAGE != 0 || r.start < USER_BASE || end > USER_END {
            return Err(Refusal::Invalid);
        }
        if !matches!(r.ceiling, Kind::Data | Kind::ReadOnly | Kind::Code) {
            return Err(Refusal::Invalid);
        }
        if self.len == self.entries.len() {
            return Err(Refusal::Full);
        }
        let pos = self.before(r.start);
        if self.find(r.start).is_some()
            || self.entries[pos].is_some_and(|next| next.start < end)
            || !space.region_empty(r.start, end).ok_or(Refusal::Long)?
        {
            return Err(Refusal::Occupied);
        }
        self.entries.copy_within(pos..self.len, pos + 1);
        self.entries[pos] = Some(r);
        self.len += 1;
        Ok(())
    }

    pub fn remove(&mut self, start: usize) -> Option<Region> {
        let pos = self.before(start).checked_sub(1)?;
        let region = self.entries[pos].filter(|r| r.start == start)?;
        self.entries.copy_within(pos + 1..self.len, pos);
        self.len -= 1;
        self.entries[self.len] = None;
        Some(region)
    }
}

#[cfg(all(test, not(loom)))]
#[test]
fn pager_regions_boundaries() {
    use crate::fake::{Fake, World};
    use crate::space::{USER_BASE, USER_END};
    let _world = World::new(64);
    let mut space = AddressSpace::<Fake>::new().unwrap();
    let mut table = Regions::default();
    let first = Region {
        start: USER_BASE,
        pages: 2,
        ceiling: Kind::ReadOnly,
        deadline: 500,
        object: ObjectId::new(0, 1),
    };
    for (start, pages) in [
        (USER_BASE + 1, 1),
        (USER_BASE, 0),
        (USER_END, 1),
        (USER_BASE, usize::MAX),
    ] {
        assert_eq!(
            table.insert(
                &space,
                Region {
                    start,
                    pages,
                    ..first
                }
            ),
            Err(Refusal::Invalid)
        );
    }
    assert_eq!(
        space.region_empty(USER_BASE, USER_BASE + (64 << 30)),
        Some(true)
    );
    space
        .map_shared(USER_BASE + PAGE, PAGE, Kind::Data)
        .unwrap();
    assert_eq!(table.insert(&space, first), Err(Refusal::Occupied));
    space.unmap(USER_BASE + PAGE);
    // Four retained but empty leaf tables cost more than the read limit.
    for n in 1..4 {
        let at = USER_BASE + n * PAGE * 512;
        space.map_shared(at, PAGE, Kind::Data).unwrap();
        space.unmap(at);
    }
    assert_eq!(space.region_empty(USER_BASE, USER_BASE + 2048 * PAGE), None);
    table.insert(&space, first).unwrap();
    assert_eq!(
        table.insert(
            &space,
            Region {
                start: USER_BASE + PAGE,
                ..first
            }
        ),
        Err(Refusal::Occupied)
    );
    assert_eq!(table.find(USER_BASE + PAGE * 2 - 1), Some(first));
    assert_eq!(table.find(USER_BASE + PAGE * 2), None);
    for n in (1..64).rev() {
        table
            .insert(
                &space,
                Region {
                    start: USER_BASE + n * 2 * PAGE,
                    object: ObjectId::new(n, 1),
                    ..first
                },
            )
            .unwrap();
    }
    assert_eq!(table.insert(&space, first), Err(Refusal::Full));
    assert_eq!(table.remove(USER_BASE), Some(first));
    assert_eq!(table.find(USER_BASE), None);
    assert_eq!(
        table.find(USER_BASE + 2 * PAGE).unwrap().object,
        ObjectId::new(1, 1)
    );
}

/// Authority resolved from the pager's source capability. Revalidate the
/// generation under the object lock before installing translations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub object: ObjectId,
    pub pages: usize,
    pub rights: Rights,
}

impl Region {
    /// Whether the ceiling ever allows `mode` (`abi::fault::access`).
    pub fn permits(&self, mode: u64) -> bool {
        match mode {
            access::READ => true,
            access::WRITE => self.ceiling == Kind::Data,
            access::EXECUTE => self.ceiling == Kind::Code,
            _ => false,
        }
    }

    /// Validate both ranges before touching any page table. The caller
    /// checks the old entry permissions separately on replacement.
    pub fn map_start(
        &self,
        source: Source,
        page: usize,
        offset: usize,
        count: usize,
        access: Kind,
    ) -> Result<usize, Refusal> {
        if count == 0
            || count > 512
            || page.checked_add(count).is_none_or(|end| end > self.pages)
            || offset
                .checked_add(count)
                .is_none_or(|end| end > source.pages)
        {
            return Err(Refusal::Invalid);
        }
        let needed = match access {
            Kind::ReadOnly => rights::READ,
            Kind::Data => rights::READ | rights::WRITE,
            Kind::Code => rights::READ | rights::EXECUTE,
            _ => return Err(Refusal::Invalid),
        };
        if source.rights & needed != needed || (access != Kind::ReadOnly && access != self.ceiling)
        {
            return Err(Refusal::NotPermitted);
        }
        self.start
            .checked_add(page.checked_mul(PAGE).ok_or(Refusal::Invalid)?)
            .ok_or(Refusal::Invalid)
    }
}

#[cfg(test)]
#[test]
fn pager_both_bounds_and_both_permissions_apply() {
    let region = Region {
        start: crate::space::USER_BASE,
        pages: 1024,
        ceiling: Kind::Data,
        deadline: 0,
        object: ObjectId::new(1, 1),
    };
    let src = Source {
        object: ObjectId::new(2, 1),
        pages: 513,
        rights: rights::READ,
    };
    assert_eq!(
        region.map_start(src, 512, 1, 512, Kind::ReadOnly),
        Ok(region.start + 512 * PAGE)
    );
    for (page, offset, count) in [
        (0, 0, 0),
        (0, 0, 513),
        (513, 0, 512),
        (0, 2, 512),
        (usize::MAX, 0, 1),
        (0, usize::MAX, 1),
    ] {
        assert_eq!(
            region.map_start(src, page, offset, count, Kind::ReadOnly),
            Err(Refusal::Invalid)
        );
    }
    assert_eq!(
        region.map_start(src, 0, 0, 1, Kind::Data),
        Err(Refusal::NotPermitted)
    );
    let all = Source {
        rights: rights::ALL,
        ..src
    };
    assert_eq!(
        region.map_start(all, 0, 0, 1, Kind::Code),
        Err(Refusal::NotPermitted)
    );
    assert_eq!(region.map_start(all, 0, 0, 1, Kind::Data), Ok(region.start));
}

pub struct Attachment {
    pub(crate) binding: binding::Binding,
    pub(crate) links: [Option<crate::records::RecordId>; 2],
    pub(crate) place: usize,
    pub(crate) unmap: Option<(usize, usize)>,
}
