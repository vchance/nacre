//! Region fault policy (docs/pager.md sections 4–6). Kept separate from
//! supervisor replies, which can redirect or terminate the faulting task.
pub mod binding;
pub mod index;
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
use crate::memory::DomainCell;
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

/// A domain's regions: the index by address (`index`), and how many of them
/// have a pager attached, each a frame of the domain's too.
pub struct Regions<A: Arch> {
    index: index::Tree<A>,
    pub(crate) attached: usize,
}

impl<A: Arch> Default for Regions<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Arch> Regions<A> {
    pub const fn new() -> Self {
        Regions {
            index: index::Tree::new(),
            attached: 0,
        }
    }

    /// What the domain is charged for its regions, in frames.
    #[cfg(any(test, feature = "fake"))]
    pub(crate) fn frames(&self) -> usize {
        self.index.frames() + self.attached
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The region of `address`. Reads at most `index::HEIGHT` frames of the
    /// index and allocates nothing.
    pub fn find(&self, address: usize) -> Option<Region> {
        let r = self.index.floor(address)?;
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
        self.index.above(start).filter(|&next| next < end)
    }

    /// Whether `r` may be inserted, and how many new frames that takes.
    pub fn check(&self, space: &AddressSpace<A>, r: &Region) -> Result<usize, Refusal> {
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
        if self.find(r.start).is_some()
            || self.index.above(r.start).is_some_and(|next| next < end)
            || !space.region_empty(r.start, end).ok_or(Refusal::Long)?
        {
            return Err(Refusal::Occupied);
        }
        self.index.needs(r.start)
    }

    /// Puts in a region that passed `check`. `NoMemory`, with nothing changed,
    /// if the frames for it cannot be had.
    pub fn insert(&mut self, r: Region) -> Result<(), Refusal> {
        self.index.insert(r)
    }

    /// Takes out the region that starts at `start`, and says how many frames
    /// of the index that let go of.
    pub fn remove(&mut self, start: usize) -> Option<(Region, usize)> {
        self.index.remove(start)
    }
}

#[cfg(all(test, not(loom)))]
#[test]
fn pager_regions_boundaries() {
    use crate::fake::{Fake, World};
    use crate::space::{USER_BASE, USER_END};
    let _world = World::new(64);
    let mut space = AddressSpace::<Fake>::new().unwrap();
    let mut table = Regions::<Fake>::new();
    let put = |table: &mut Regions<Fake>, space: &AddressSpace<Fake>, r: Region| {
        table.check(space, &r)?;
        table.insert(r)
    };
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
        let r = Region {
            start,
            pages,
            ..first
        };
        assert_eq!(put(&mut table, &space, r), Err(Refusal::Invalid));
    }
    assert_eq!(
        space.region_empty(USER_BASE, USER_BASE + (64 << 30)),
        Some(true)
    );
    space
        .map_shared(USER_BASE + PAGE, PAGE, Kind::Data)
        .unwrap();
    assert_eq!(put(&mut table, &space, first), Err(Refusal::Occupied));
    space.unmap(USER_BASE + PAGE);
    // Four retained but empty leaf tables cost more than the read limit.
    for n in 1..4 {
        let at = USER_BASE + n * PAGE * 512;
        space.map_shared(at, PAGE, Kind::Data).unwrap();
        space.unmap(at);
    }
    assert_eq!(space.region_empty(USER_BASE, USER_BASE + 2048 * PAGE), None);
    put(&mut table, &space, first).unwrap();
    let inside = Region {
        start: USER_BASE + PAGE,
        ..first
    };
    assert_eq!(put(&mut table, &space, inside), Err(Refusal::Occupied));
    assert_eq!(table.find(USER_BASE + PAGE * 2 - 1), Some(first));
    assert_eq!(table.find(USER_BASE + PAGE * 2), None);
    // Past one frame of the index, and past the 64 there once were.
    for n in (1..300).rev() {
        let r = Region {
            start: USER_BASE + n * 2 * PAGE,
            object: ObjectId::new(n, 1),
            ..first
        };
        put(&mut table, &space, r).unwrap();
    }
    assert_eq!(table.remove(USER_BASE).map(|(r, _)| r), Some(first));
    assert_eq!(
        table.first_in(USER_BASE, USER_END),
        Some(USER_BASE + 2 * PAGE)
    );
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

    /// How many page tables a run of `count` pages from page `page` of the
    /// region lacks; none for a run that `map_start` refuses.
    pub(crate) fn lacking_tables<A: Arch>(
        &self,
        space: &AddressSpace<A>,
        page: usize,
        count: usize,
    ) -> usize {
        if count == 0 || count > 512 || page.checked_add(count).is_none_or(|end| end > self.pages) {
            return 0;
        }
        space.lacking_tables(self.start + page * PAGE, count)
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
    /// The part that changes, under the memory lock of the region's domain.
    pub(crate) state: DomainCell<AttachmentState>,
    pub(crate) links: [Option<crate::records::RecordId>; 2],
    pub(crate) place: usize,
}

pub struct AttachmentState {
    pub(crate) binding: binding::Binding,
    /// The range a `REGION_UNMAP` is part way through.
    pub(crate) unmap: Option<(usize, usize)>,
}
