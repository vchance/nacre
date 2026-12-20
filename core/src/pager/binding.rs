//! Region attachment under the domain's mapping lock. The object owner
//! links sources and retains the derived endpoint in the capability tree.
//! This record makes no independent reference to physical frames.
use super::{Refusal, Region, Source, access};
use crate::cap::{Capability, Kind, ObjectId, rights};
use crate::mm::{Kind as Access, PAGE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub endpoint: Capability,
    pub words: [u64; 4],
    /// Absolute clock time. None means no timer.
    pub deadline: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Binding {
    region: Region,
    sources: [Option<Source>; 2],
    endpoint: Option<Capability>,
    badge: u64,
    /// Includes cleared translations until their shootdown completes.
    present: usize,
    draining: bool,
    cursor: Option<(usize, usize)>,
}

impl Binding {
    pub fn new(region: Region) -> Self {
        Self {
            region,
            sources: [None; 2],
            endpoint: None,
            badge: 0,
            present: 0,
            draining: false,
            cursor: None,
        }
    }

    /// The endpoint is an already derived SEND child. Caller must drop
    /// the displaced child on success, or the new one on refusal.
    pub fn attach(
        &mut self,
        sources: [Option<Source>; 2],
        endpoint: Capability,
        badge: u64,
    ) -> Result<Option<Capability>, Refusal> {
        if endpoint.kind != Kind::Endpoint || sources == [None; 2] {
            return Err(Refusal::Invalid);
        }
        if endpoint.rights & rights::SEND == 0 {
            return Err(Refusal::NotPermitted);
        }
        // Even changing rights on the same object could leave an entry
        // with greater access than the new capability allows.
        if self.draining || self.cursor.is_some() || (self.present != 0 && self.sources != sources)
        {
            return Err(Refusal::Occupied);
        }
        self.sources = sources;
        self.badge = badge;
        Ok(self.endpoint.replace(endpoint))
    }

    /// The endpoint can be revoked independently. A delayed revocation
    /// of an older child must not close its replacement.
    pub fn close(&mut self, child: u64) -> bool {
        if self.endpoint.is_some_and(|ep| ep.id == child) {
            self.endpoint = None;
            return true;
        }
        false
    }

    /// Only for a user fault. Kernel copies must continue to use lookup
    /// directly, including when a program has installed RECOVER.
    pub fn delivery(&self, address: usize, mode: u64, now: u64) -> Option<Delivery> {
        let page = address.checked_sub(self.region.start)? / PAGE;
        if self.draining
            || page >= self.region.pages
            || !matches!(mode, access::READ | access::WRITE | access::EXECUTE)
        {
            return None;
        }
        let deadline = (self.region.deadline != abi::NEVER)
            .then(|| now.saturating_add(self.region.deadline).min(abi::NEVER - 1));
        Some(Delivery {
            endpoint: self.endpoint?,
            words: [self.badge, page as u64, mode, 0],
            deadline,
        })
    }

    /// Resolve the generation while the object and mapping locks are held.
    /// The caller sets the address space's table limit to the domain budget
    /// before entry and charges the difference in table_count afterwards.
    pub fn map_pages<A: crate::arch::Arch>(
        &mut self,
        space: &mut crate::space::AddressSpace<A>,
        objects: &crate::object::Objects<A>,
        index: usize,
        page: usize,
        offset: usize,
        count: usize,
        access: Access,
        shootdown: impl FnOnce(usize),
    ) -> Result<(), Refusal> {
        self.map(index, page, offset, count, access, |source, start| {
            let object = objects.get(source.object).ok_or(Refusal::Gone)?;
            if !matches!(object, crate::object::Object::Memory { .. })
                || object.page_count() != source.pages
            {
                return Err(Refusal::Invalid);
            }
            space.map_region(
                start,
                count,
                access,
                |n| object.page_address(offset + n),
                shootdown,
            )
        })
    }

    /// Install only through the validated source. The callback rechecks
    /// object liveness and old permissions, commits the entire range or
    /// rolls it back, and reports how many holes it filled. Replacement
    /// translations require a shootdown before it returns.
    fn map(
        &mut self,
        index: usize,
        page: usize,
        offset: usize,
        count: usize,
        access: Access,
        install: impl FnOnce(Source, usize) -> Result<usize, Refusal>,
    ) -> Result<(), Refusal> {
        if self.draining || self.cursor.is_some() {
            return Err(Refusal::Occupied);
        }
        let source = self
            .sources
            .get(index)
            .copied()
            .flatten()
            .ok_or(Refusal::Invalid)?;
        let start = self.region.map_start(source, page, offset, count, access)?;
        let filled = install(source, start)?;
        assert!(filled <= count && filled <= self.region.pages - self.present);
        self.present += filled;
        Ok(())
    }

    /// Begin a bounded unmap. During the walk no new entry can appear
    /// behind the cursor. Source loss may widen the walk to the full range.
    pub fn begin_unmap(&mut self, page: usize, count: usize) -> Result<(), Refusal> {
        if self.draining || self.cursor.is_some() {
            return Err(Refusal::Occupied);
        }
        if count == 0
            || page
                .checked_add(count)
                .is_none_or(|end| end > self.region.pages)
        {
            return Err(Refusal::Invalid);
        }
        self.cursor = Some((page, page + count));
        Ok(())
    }

    /// The callback must synchronously invalidate translations on all
    /// cores that can use this domain. Returns true on the last hold.
    pub fn unmap_step<A: crate::arch::Arch>(
        &mut self,
        space: &mut crate::space::AddressSpace<A>,
        shootdown: impl FnOnce(usize),
    ) -> Result<bool, Refusal> {
        self.unmap_within(space, 512, shootdown)
    }

    pub(crate) fn unmap_within<A: crate::arch::Arch>(
        &mut self,
        space: &mut crate::space::AddressSpace<A>,
        limit: usize,
        shootdown: impl FnOnce(usize),
    ) -> Result<bool, Refusal> {
        let (page, end) = self.cursor.ok_or(Refusal::Invalid)?;
        let address = |n: usize| {
            n.checked_mul(PAGE)
                .and_then(|v| self.region.start.checked_add(v))
                .ok_or(Refusal::Invalid)
        };
        let stop = address(end)?;
        let step = space
            .region_unmap_within(address(page)?, stop, limit, shootdown)
            .ok_or(Refusal::Invalid)?;
        if step.needs_shootdown() {
            self.present = self
                .present
                .checked_sub(step.pages)
                .expect("unmapped more than was present");
        }
        self.cursor = (self.present != 0 && step.next < stop)
            .then_some(((step.next - self.region.start) / PAGE, end));
        Ok(self.cursor.is_none())
    }

    /// Losing either source freezes both until the last translation is
    /// removed. A stale object generation cannot affect a fresh binding.
    pub fn lose_source(&mut self, source: ObjectId) -> bool {
        if !self.sources.iter().flatten().any(|s| s.object == source) {
            return false;
        }
        if !self.draining {
            self.draining = true;
            self.cursor = (self.present != 0).then_some((0, self.region.pages));
        }
        true
    }

    /// Caller unlinks both rings and drops the returned child under the
    /// same lock. A pending shootdown keeps the binding in drain state.
    pub fn finish_detach(&mut self) -> Result<Option<Capability>, Refusal> {
        if !self.draining || self.present != 0 || self.cursor.is_some() {
            return Err(Refusal::Occupied);
        }
        self.sources = [None; 2];
        self.draining = false;
        Ok(self.endpoint.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::USER_BASE;

    fn endpoint(id: u64) -> Capability {
        Capability {
            id,
            object: ObjectId::new(3, 1),
            kind: Kind::Endpoint,
            slot: 1,
            rights: rights::SEND,
            badge: 13,
        }
    }

    fn source(index: usize) -> Source {
        Source {
            object: ObjectId::new(index, 1),
            pages: 1024,
            rights: rights::READ,
        }
    }

    fn binding(deadline: u64) -> Binding {
        Binding::new(Region {
            start: USER_BASE,
            pages: 1024,
            ceiling: Access::ReadOnly,
            deadline,
            object: ObjectId::new(4, 1),
        })
    }

    #[test]
    fn only_a_live_child_receives_page_offsets() {
        let mut b = binding(25);
        let s = [Some(source(1)), None];
        assert_eq!(b.attach([None; 2], endpoint(1), 5), Err(Refusal::Invalid));
        assert_eq!(
            b.attach(
                s,
                Capability {
                    rights: 0,
                    ..endpoint(1)
                },
                5
            ),
            Err(Refusal::NotPermitted)
        );
        assert!(b.delivery(USER_BASE, access::READ, 1).is_none());
        b.attach(s, endpoint(1), 5).unwrap();
        assert_eq!(b.attach(s, endpoint(2), 7), Ok(Some(endpoint(1))));
        assert!(!b.close(1));
        let request = b.delivery(USER_BASE + PAGE + 37, access::READ, 12).unwrap();
        assert_eq!(request.words, [7, 1, access::READ, 0]);
        assert_eq!(request.endpoint, endpoint(2));
        assert_eq!(request.deadline, Some(37));
        assert_eq!(
            b.delivery(USER_BASE, access::WRITE, abi::NEVER - 2)
                .unwrap()
                .deadline,
            Some(abi::NEVER - 1)
        );
        assert!(b.delivery(USER_BASE - 1, access::READ, 0).is_none());
        assert!(
            b.delivery(USER_BASE + PAGE * 1024, access::READ, 0)
                .is_none()
        );
        assert!(b.close(2));
        assert!(b.delivery(USER_BASE, access::READ, 0).is_none());
    }

    #[cfg(not(loom))]
    #[test]
    fn both_sources_stay_linked_through_final_shootdown() {
        use crate::fake::{Fake, World};
        let _world = World::new(64);
        let mut space = crate::space::AddressSpace::<Fake>::new().unwrap();
        let mut b = binding(abi::NEVER);
        let s = [Some(source(1)), Some(source(2))];
        b.attach(s, endpoint(1), 5).unwrap();
        assert_eq!(
            b.delivery(USER_BASE, access::READ, 0).unwrap().deadline,
            None
        );
        for (i, page, count) in [(0, 0, 512), (1, 513, 1)] {
            b.map(i, page, 0, count, Access::ReadOnly, |src, at| {
                assert_eq!(Some(src), s[i]);
                for n in 0..count {
                    space
                        .map_shared(at + n * PAGE, PAGE, Access::ReadOnly)
                        .unwrap();
                }
                Ok(count)
            })
            .unwrap();
        }
        let changed = [Some(source(5)), None];
        assert_eq!(b.attach(changed, endpoint(2), 3), Err(Refusal::Occupied));
        assert!(!b.lose_source(ObjectId::new(1, 2)));
        b.begin_unmap(513, 1).unwrap();
        assert!(b.lose_source(source(1).object));
        assert!(b.delivery(USER_BASE, access::READ, 0).is_none());
        assert_eq!(
            b.map(1, 0, 0, 1, Access::ReadOnly, |_, _| panic!()),
            Err(Refusal::Occupied)
        );
        let mut shoots = 0;
        assert!(!b.unmap_step(&mut space, |_| shoots += 1).unwrap());
        assert_eq!(b.finish_detach(), Err(Refusal::Occupied));
        assert!(b.lose_source(source(2).object));
        assert!(b.unmap_step(&mut space, |_| shoots += 1).unwrap());
        assert_eq!(shoots, 2);
        assert_eq!(b.finish_detach(), Ok(Some(endpoint(1))));
        assert_eq!(
            b.map(1, 0, 0, 1, Access::ReadOnly, |_, _| panic!()),
            Err(Refusal::Invalid)
        );
        assert_eq!(b.attach(changed, endpoint(2), 3), Ok(None));
        b.begin_unmap(0, 1).unwrap();
        assert!(b.unmap_step(&mut space, |_| panic!("hole")).unwrap());
    }
    #[cfg(not(loom))]
    #[test]
    fn stage_then_publish_or_restore_budget() {
        use crate::fake::{Fake, World};
        use crate::object::{Object, Objects};
        let _world = World::new(64);
        let mut objects = Objects::<Fake>::new();
        let mut space = crate::space::AddressSpace::<Fake>::new().unwrap();
        let mut b = binding(abi::NEVER);
        b.region.ceiling = Access::Data;
        let mut bytes = vec![41; PAGE * 3];
        bytes[2 * PAGE] = 42;
        let held = objects
            .create(Object::memory_holding(&bytes).unwrap())
            .unwrap();
        let src = Source {
            object: held.id(),
            pages: 3,
            rights: rights::READ | rights::WRITE,
        };
        b.attach([Some(src), None], endpoint(1), 0).unwrap();
        let before = space.table_count();
        for room in 0..3 {
            space.set_limit(before + room);
            assert_eq!(
                b.map_pages(
                    &mut space,
                    &objects,
                    0,
                    0,
                    0,
                    1,
                    Access::ReadOnly,
                    |_| panic!("unexpected shootdown")
                ),
                Err(Refusal::NoMemory)
            );
            assert_eq!(space.table_count(), before);
            assert!(space.entry(USER_BASE).is_none());
        }
        space.set_limit(before + 6);
        // Two leaf tables and two ancestor tables exceed the per-call limit.
        assert_eq!(
            b.map_pages(
                &mut space,
                &objects,
                0,
                511,
                1,
                2,
                Access::ReadOnly,
                |_| panic!("unexpected shootdown")
            ),
            Err(Refusal::SplitAt(1))
        );
        assert_eq!(space.table_count(), before);
        for (page, offset) in [(511, 1), (512, 2)] {
            b.map_pages(
                &mut space,
                &objects,
                0,
                page,
                offset,
                1,
                Access::Data,
                |_| panic!("hole"),
            )
            .unwrap();
        }
        let mut pair = [0; 2];
        assert!(space.read(USER_BASE + 512 * PAGE - 1, &mut pair));
        assert_eq!(pair, [41, 42]);
        let mut shoots = 0;
        // A downgrade spanning two tables needs just one shootdown.
        b.map_pages(&mut space, &objects, 0, 511, 0, 2, Access::ReadOnly, |_| {
            shoots += 1
        })
        .unwrap();
        assert_eq!(shoots, 1);
        assert!(space.read(USER_BASE + 512 * PAGE - 1, &mut pair));
        assert_eq!(pair, [41, 41]);
        let old = space.entry(USER_BASE + 511 * PAGE);
        assert_eq!(
            b.map_pages(&mut space, &objects, 0, 510, 0, 2, Access::Data, |_| panic!(
                "refused"
            )),
            Err(Refusal::Invalid)
        );
        assert!(space.entry(USER_BASE + 510 * PAGE).is_none());
        assert_eq!(old, space.entry(USER_BASE + 511 * PAGE));
        b.map_pages(&mut space, &objects, 0, 510, 1, 2, Access::ReadOnly, |_| {
            shoots += 1
        })
        .unwrap();
        assert_eq!(shoots, 2);
        assert_eq!(b.present, 3);
        assert!(b.lose_source(held.id()));
        assert!(b.unmap_step(&mut space, |_| {}).unwrap());
        b.finish_detach().unwrap();
        objects.release(held);
        b.attach([Some(src), None], endpoint(2), 0).unwrap();
        assert_eq!(
            b.map_pages(
                &mut space,
                &objects,
                0,
                0,
                0,
                1,
                Access::ReadOnly,
                |_| panic!("unexpected shootdown")
            ),
            Err(Refusal::Gone)
        );
    }
}

impl Binding {
    pub(crate) fn endpoint(&self) -> Option<Capability> {
        self.endpoint
    }
    pub(crate) fn sources(&self) -> [Option<Source>; 2] {
        self.sources
    }
    pub(crate) fn badge(&self) -> u64 {
        self.badge
    }
    pub(crate) fn pending(&self) -> bool {
        self.cursor.is_some()
    }
    pub(crate) fn draining(&self) -> bool {
        self.draining
    }
}
