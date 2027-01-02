//! The calls that hand out PCI functions and make DMA windows, and what goes
//! when a capability, an object or a budget goes (`docs/iommu.md` sections 11
//! and 12). The tables and the rule about reuse are in `crate::dma`.
//!
//! What holds what:
//!
//! - a **window** holds a reference to its memory object, and goes with the
//!   memory capability it was made through (as a mapping does), with the
//!   memory object if that is destroyed, and with its space;
//! - a **space** holds a reference to the budget that pays for its frames,
//!   and is emptied (windows, then the device, then tables) before its last
//!   capability or its object goes, in steps a hold can afford;
//! - a **function** is detached from its space when its object goes, which is
//!   one bounded wait.
//!
//! In every one of these the IOMMU has confirmed that the device cannot
//! reach a frame before the reference that keeps the frame is dropped
//! (`Space::unmap`, `Space::detach`).

use super::devices::{Claim, DEVICE_SLOTS};
use super::mapping::Allowance;
use super::teardown::Work;
use super::{DONE, Flow, Host, Locked, Reply, every_domain, every_thread, is_budget, short, status_of};
use crate::cap::{self, Kind, ObjectId, rights};
use crate::dma::{self, Held, MapError, Space, Window, quality};
use crate::object::{Object, Slot, Table};
use crate::sync::atomic::Ordering::Relaxed;
use abi::status;

const _: () = assert!(dma::FUNCTIONS == DEVICE_SLOTS);

/// The most tables one window needs made: two last-level tables, each under
/// a table of its own.
const WINDOW_TABLES: usize = 4;

/// A function's address as it is printed: `segment:bus:device.function`.
struct Bdf(u32);

impl core::fmt::Display for Bdf {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let a = self.0;
        write!(f, "{:04x}:{:02x}:{:02x}.{}", a >> 16, (a >> 8) & 0xff, (a >> 3) & 0x1f, a & 7)
    }
}

/// The functions of the device of the first that the mask names.
struct Functions(u32, u64);

impl core::fmt::Display for Functions {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let mut first = true;
        for number in (0..8).filter(|n| self.1 & 1 << n != 0) {
            if !core::mem::take(&mut first) {
                f.write_str(", ")?;
            }
            Bdf(self.0 & !7 | number).fmt(f)?;
        }
        Ok(())
    }
}

fn is_space<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Dma { .. })
}

fn is_function<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Function { .. })
}

fn is_ram<H: Host>(object: &Object<H>) -> bool {
    matches!(object, Object::Memory { .. })
}

impl<H: Host> super::Scheduler<H> {
    /// What has been counted of DMA since boot. The counts are kept beside
    /// what they count, under the world lock, as the entropy counts are
    /// under theirs (`docs/metrics.md`).
    pub fn dma_counts(&self) -> dma::Counts {
        let mut slow = self.lock_slow(None);
        slow.view().g.dma.counts
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// The slot of the space the capability in `slot` of domain `d` names.
    fn space_named(&self, d: usize, slot: u64) -> Result<usize, u64> {
        let capability = self.capability(d, slot, rights::CONTROL, is_space::<H>)?;
        Ok(usize::from(capability.slot))
    }

    /// The device slot of the function the capability in `slot` names, and
    /// what is held there.
    fn function_named(&self, d: usize, slot: u64) -> Result<(usize, Held), u64> {
        let capability = self.capability(d, slot, rights::CONTROL, is_function::<H>)?;
        let slot = usize::from(capability.slot);
        Ok((slot, self.g.dma.held[slot].expect("a function object has its slot")))
    }

    /// `PCI_INFO`: what the machine found at boot, a function a call, and for
    /// each what the rule says of it.
    pub(super) fn pci_info(
        &mut self,
        d: usize,
        control: u64,
        index: u64,
        bar: u64,
        which: u64,
    ) -> Reply {
        self.device_control(d, control)?;
        let function = usize::try_from(index)
            .ok()
            .and_then(H::pci_function)
            .ok_or(status::INVALID)?;
        let held = self.g.dma.held.iter().flatten().any(|h| h.address == function.address);
        let state = function.state | if held { quality::CLAIMED } else { 0 };
        let (bar, offset, length, last) = if which == 0 {
            let &(base, pages) = usize::try_from(bar)
                .ok()
                .and_then(|bar| function.bars.get(bar))
                .ok_or(status::INVALID)?;
            let (faults, _) = H::dma_faults(function.address);
            (base, pages, faults, 0)
        } else if which == 5 {
            let [number, members, off, claimed] = H::pci_group(function.address).unwrap_or_default();
            (number, members, off, claimed)
        } else if matches!(which, 1..=4) {
            // A length of zero is "none", including a multiplier of zero on a
            // notify region that does exist: that one comes back with a length.
            H::pci_virtio(function.address, which).unwrap_or((0, 0, 0, 0))
        } else {
            return Err(status::INVALID);
        };
        Ok(Some([
            status::OK,
            u64::from(function.address),
            function.ids,
            state,
            bar,
            offset,
            length,
            last,
        ]))
    }

    /// `PCI_CLAIM`: a capability for the function at `address`, if the rule
    /// lets it be handed out (`DmaHost::pci_quality`), and its mark. What is
    /// in its path is set up (`DmaHost::pci_prepare`) only once the claim's
    /// own checks have passed: a call that names a taken destination or a
    /// held function touches nothing on the machine.
    pub(super) fn pci_claim(&mut self, d: usize, control: u64, address: u64, destination: u64, accept: u64) -> Reply {
        self.device_control(d, control)?;
        let address = u32::try_from(address).map_err(|_| status::INVALID)?;
        if accept & !dma::accept::SHARED != 0 {
            return Err(status::INVALID);
        }
        let quality = H::pci_quality(address);
        // A claim of another function of a claimed group reads the group
        // again, whatever it is answered.
        self.cut_marked();
        let mark = quality?;
        if mark & quality::SHARED != 0 && accept & dma::accept::SHARED == 0 {
            self.s.log(format_args!(
                "pci {}: claim refused: it shares its isolation group, and the program does not take SHARED functions",
                Bdf(address),
            ));
            return Err(status::NOT_PERMITTED);
        }
        self.claimable(d, Claim::Function(address), destination)?;
        let scheduler = self.s;
        // Under the console lock, one line at a time.
        let log = |line: core::fmt::Arguments| scheduler.log(line);
        if let Err(why) = H::pci_prepare(address, &log) {
            self.s.log(format_args!("pci {}: claim refused: {why}", Bdf(address)));
            self.cut_marked();
            return Err(status::NOT_PERMITTED);
        }
        // Only making the object can fail from here (`NO_MEMORY`); the port
        // stays set up, which isolates more, not less.
        self.claim(d, Claim::Function(address), rights::CONTROL, destination, |slot| {
            Object::Function { address, slot }
        })?;
        let slot = self
            .g
            .devices
            .iter()
            .position(|claim| *claim == Some(Claim::Function(address)))
            .expect("claimed above");
        self.g.dma.held[slot] = Some(Held {
            address,
            quality: mark,
            space: None,
        });
        let counts = &mut self.g.dma.counts;
        if mark & quality::TRUSTED != 0 {
            counts.trusted += 1;
        } else if mark & quality::WEAKER != 0 {
            counts.weaker += 1;
        } else {
            counts.confined += 1;
        }
        if mark & quality::SHARED != 0 {
            counts.shared += 1;
        }
        H::pci_claimed(address, &log);
        if mark & quality::SHARED != 0 {
            let off = H::pci_group(address).map_or(0, |[_, _, off, _]| off);
            self.s.log(format_args!(
                "pci {}: handed out, confined, SHARED: held off for this boot: {}",
                Bdf(address),
                Functions(address, off),
            ));
            return Ok(Some(short([status::OK, mark, 0, 0])));
        }
        self.s.log(format_args!(
            "pci {}: handed out, {}",
            Bdf(address),
            if mark & quality::TRUSTED != 0 {
                "TRUSTED (no IOMMU: it reaches all of memory)"
            } else if mark & quality::WEAKER != 0 {
                "confined, WEAKER (no interrupt remapping)"
            } else {
                "confined"
            }
        ));
        Ok(Some(short([status::OK, mark, 0, 0])))
    }

    /// Detaches every function the machine found it must cut off: its group
    /// changed, or a function of it did not stay switched off. Its holder
    /// keeps the capability and cannot attach it again.
    fn cut_marked(&mut self) {
        while let Some((address, why)) = H::pci_cut() {
            let space = self.g.dma.held.iter().flatten().find(|h| h.address == address).and_then(|h| h.space);
            if let Some(space) = space {
                self.detach_space(space);
            }
            self.s.log(format_args!(
                "pci {}: {why}: {}refused for this boot",
                Bdf(address),
                if space.is_some() { "its DMA is cut off, and it is " } else { "" },
            ));
        }
    }

    /// `MESSAGE`: one interrupt the function in `function` raises by a message.
    /// `how` is `abi::message::DEFAULT` or `abi::message::MSI`; others are `INVALID`.
    pub(super) fn message(&mut self, d: usize, function: u64, destination: u64, how: u64) -> Reply {
        if how != abi::message::DEFAULT && how != abi::message::MSI {
            return Err(status::INVALID);
        }
        let (_, held) = self.function_named(d, function)?;
        // A slot that is taken fails here, before the machine programs anything:
        // a message that cannot be handed out must not disturb the one before.
        self.tables[d].check_free(destination).map_err(status_of)?;
        let line = H::pci_message(held.address, how == abi::message::MSI).ok_or(status::NOT_PERMITTED)?;
        match self.claim(d, Claim::Line(line), rights::CONTROL, destination, |slot| {
            Object::Interrupt { line, slot }
        }) {
            Ok(made) => Ok(made),
            Err(status) => {
                H::pci_message_drop(line);
                Err(status)
            }
        }
    }

    /// A function object has gone: it is detached and may master the bus no
    /// longer.
    pub(super) fn free_function(&mut self, slot: Slot) {
        let held = self.g.dma.held[usize::from(slot)].take().expect("a function in its slot");
        if let Some(space) = held.space {
            let space = self.g.dma.spaces[space].as_mut().expect("attached to a space");
            space.detach();
            self.g.dma.counts.detached += 1;
        }
        H::pci_released(held.address);
    }

    /// `DMA_CREATE`: an empty space, paid for by the budget in `budget`.
    pub(super) fn dma_create(&mut self, d: usize, budget: u64, destination: u64) -> Reply {
        let budget = self.capability(d, budget, rights::SPEND, is_budget::<H>)?.object;
        let destination = self.tables[d].check_free(destination).map_err(status_of)?;
        let slot = self.g.dma.spaces.iter().position(Option::is_none).ok_or(status::FULL)?;
        let cost = Space::<H>::cost();
        if !self.g.objects.charge_slot(budget, Table::Dma) {
            return Err(status::NO_MEMORY);
        }
        if !self.g.objects.charge(budget, cost) {
            self.g.objects.refund_slot(budget, Table::Dma);
            return Err(status::NO_MEMORY);
        }
        let Some(space) = Space::<H>::new(slot as u16 + 1, budget) else {
            self.g.objects.refund(budget, cost);
            self.g.objects.refund_slot(budget, Table::Dma);
            return Err(status::NO_MEMORY);
        };
        let made = self.create_charged(budget, 0, |_| Some(Object::Dma { slot: slot as Slot }));
        let object = match made {
            Ok(object) => object,
            Err(status) => {
                drop(space);
                self.g.objects.refund(budget, cost);
                self.g.objects.refund_slot(budget, Table::Dma);
                return Err(status);
            }
        };
        // The space's own reference: its frames are refunded when it goes.
        self.g.objects.hold(budget);
        self.g.dma.spaces[slot] = Some(space);
        let capability = self.new_capability(object, rights::CONTROL);
        // The destination is free (checked above), so this cannot fail.
        self.install_at(d, destination, capability, None)?;
        DONE
    }

    /// A space object has gone, emptied before (`dma_blocks`, `dma_destroy`):
    /// its first tables and its list go, and its budget has its pages back.
    pub(super) fn free_dma(&mut self, slot: Slot) {
        let space = self.g.dma.spaces[usize::from(slot)].take().expect("a space in its slot");
        assert!(space.is_empty(), "a space goes with windows, a device or tables");
        let (frames, budget) = (space.frames(), space.budget);
        // The frames are free before they are refunded.
        drop(space);
        self.g.objects.refund(budget, frames);
        self.g.objects.refund_slot(budget, Table::Dma);
        self.release(budget);
    }

    /// `GONE` if domain `d` is ending or its budget is being destroyed.
    fn refuse_going(&self, d: usize) -> Result<(), u64> {
        if self.g.domains[d].as_ref().is_some_and(|domain| domain.ending) {
            return Err(status::GONE);
        }
        self.refuse_dying(d)
    }

    /// `DMA_ATTACH`: the function may reach the space's windows, and nothing
    /// else, from now on.
    pub(super) fn dma_attach(&mut self, d: usize, space: u64, device: u64) -> Reply {
        // A domain that is going must not give a device that was just
        // blocked for its end a way to master the bus again.
        self.refuse_going(d)?;
        let named = [space, device];
        let space = self.space_named(d, space)?;
        let (slot, held) = self.function_named(d, device)?;
        for place in named {
            self.refuse_doomed(self.tables[d].get(place).map_err(status_of)?.object)?;
        }
        if held.quality & quality::CONFINED == 0 {
            // A trusted function has no IOMMU to attach it through.
            return Err(status::REFUSED);
        }
        let state = self.g.dma.spaces[space].as_mut().expect("a space object has its slot");
        if held.space.is_some() || state.device.is_some() {
            return Err(status::OCCUPIED);
        }
        if state.windows().any(|(_, w)| H::dma_shadowed(held.address, w.address, w.pages as usize)) {
            return Err(status::INVALID);
        }
        let intact = H::pci_group_intact(held.address);
        self.cut_marked();
        if !intact {
            return Err(status::NOT_PERMITTED);
        }
        if !H::pci_unchanged(held.address) {
            // What it rests on may hold others up too.
            self.cut_marked();
            let a = held.address;
            self.s.log(format_args!(
                "pci {:04x}:{:02x}:{:02x}.{}: attach refused: it or its root port changed since the claim, or a BAR of it was refused",
                a >> 16,
                (a >> 8) & 0xff,
                (a >> 3) & 0x1f,
                a & 7,
            ));
            return Err(status::NOT_PERMITTED);
        }
        let state = self.g.dma.spaces[space].as_mut().expect("a space object has its slot");
        state.attach(held.address);
        self.g.dma.held[slot] = Some(Held {
            space: Some(space),
            ..held
        });
        self.g.dma.counts.attached += 1;
        DONE
    }

    /// `DMA_MAP`: the whole of the memory object in `memory` as a window at
    /// device address `address`, which the device may read, and write if
    /// `access` says so and the capability allows it.
    pub(super) fn dma_map(&mut self, d: usize, space: u64, memory: u64, address: u64, access: u64) -> Reply {
        self.refuse_going(d)?;
        let slot = self.space_named(d, space)?;
        let write = match access {
            dma::access::READ => false,
            dma::access::WRITE => true,
            _ => return Err(status::INVALID),
        };
        let needed = rights::READ | if write { rights::WRITE } else { 0 };
        // RAM only: a window on a device's registers would let one device
        // drive another.
        let capability = self.capability(d, memory, needed, is_ram::<H>)?;
        self.refuse_doomed(capability.object)?;
        self.refuse_closed(d, memory)?;
        let g = &mut *self.g;
        let object = g.objects.get(capability.object).expect("checked above");
        let pages = object.page_count();
        if !dma::allowed(address, pages) {
            return Err(status::INVALID);
        }
        let state = g.dma.spaces[slot].as_mut().expect("a space object has its slot");
        if state.device.is_some_and(|function| H::dma_shadowed(function, address, pages)) {
            return Err(status::INVALID);
        }
        let budget = state.budget;
        // Nothing is added to what a budget being destroyed pays for.
        if g.objects.doomed(budget) {
            return Err(status::GONE);
        }
        if !g.objects.charge(budget, WINDOW_TABLES) {
            return Err(status::NO_MEMORY);
        }
        let before = state.table_count();
        let window = Window {
            address,
            object: capability.object,
            via: capability.id,
            pages: pages as u32,
            write,
        };
        let mapped = state.map(window, |page| object.page_address(page));
        // Tables made stay, and stay paid for, whether or not it mapped.
        g.objects.refund(budget, WINDOW_TABLES - (state.table_count() - before));
        mapped.map_err(|error| match error {
            MapError::Full => status::FULL,
            MapError::Taken => status::OCCUPIED,
            MapError::NoMemory => status::NO_MEMORY,
        })?;
        g.objects.hold(capability.object);
        g.dma.windows += 1;
        g.dma.counts.mapped += 1;
        g.dma.counts.pages_mapped += pages as u64;
        DONE
    }

    /// Unmaps the window in place `place` of the space in `slot`, and only
    /// then lets go of its memory.
    fn drop_window(&mut self, slot: usize, place: usize) -> usize {
        let space = self.g.dma.spaces[slot].as_mut().expect("a space");
        let window = space.unmap(place);
        self.g.dma.windows -= 1;
        self.g.dma.counts.unmapped += 1;
        self.g.dma.counts.pages_unmapped += u64::from(window.pages);
        self.release(window.object);
        window.pages as usize
    }

    /// `DMA_UNMAP` by thread `t`: the window at `address` goes. `Err` is what
    /// is left of the thread if that dropped memory too large to free in
    /// this hold.
    pub(super) fn dma_unmap(&mut self, t: usize, d: usize, space: u64, address: u64) -> Result<Reply, Flow> {
        let slot = match self.space_named(d, space) {
            Ok(slot) => slot,
            Err(status) => return Ok(Err(status)),
        };
        let found = self.g.dma.spaces[slot].as_ref().and_then(|space| space.find(address));
        let Some(place) = found else {
            return Ok(Err(status::INVALID));
        };
        let mut allowance = Allowance::new(self.g.unmap_step);
        self.g.queued = None;
        let pages = self.drop_window(slot, place);
        allowance.took(pages);
        match self.g.queued.take() {
            Some(owed) if !self.drain(owed, &mut allowance) => {
                self.s.working.fetch_or(1 << t, Relaxed);
                self.s.thread(t).work = Some(Work::Free(super::mapping::Freeing {
                    owed,
                    status: status::OK,
                }));
                Err(Flow::Working(false))
            }
            _ => Ok(DONE),
        }
    }

    /// `DMA_INFO`: the mark on the function in `device`, how many of its
    /// requests were refused, and how many windows its space has.
    pub(super) fn dma_info(&mut self, d: usize, device: u64) -> Reply {
        let (_, held) = self.function_named(d, device)?;
        let (faults, off) = H::dma_faults(held.address);
        let windows = held
            .space
            .and_then(|space| self.g.dma.spaces[space].as_ref())
            .map_or(0, |space| space.window_count());
        let mark = held.quality
            | quality::CLAIMED
            | if off { quality::FAULTS_OFF } else { 0 }
            | if held.space.is_some() { quality::ATTACHED } else { 0 };
        Ok(Some(short([status::OK, mark, faults, windows as u64])))
    }

    /// `DMA_PHYSICAL`: where page `page` of the memory object in `memory` is
    /// in physical memory, for the holder of a trusted function, whose device
    /// is given physical addresses because nothing translates for it.
    pub(super) fn dma_physical(&mut self, d: usize, device: u64, memory: u64, page: u64) -> Reply {
        let (_, held) = self.function_named(d, device)?;
        if held.quality & quality::TRUSTED == 0 {
            return Err(status::NOT_PERMITTED);
        }
        let capability = self.capability(d, memory, rights::READ | rights::WRITE, is_ram::<H>)?;
        let object = self.g.objects.get(capability.object).expect("checked above");
        let page = usize::try_from(page)
            .ok()
            .filter(|&page| page < object.page_count())
            .ok_or(status::INVALID)?;
        Ok(Some(short([status::OK, object.page_address(page) as u64, 0, 0])))
    }

    /// The space the capability in `slot` of domain `d` is the last usable
    /// one to, if it is not yet as empty as it was made. "Usable" is as
    /// `held_elsewhere` counts it, so a doomed holder counts here: this is
    /// where a capability's own deletion empties its space, one that stays
    /// until that holder's own end empties it. It differs on purpose from
    /// `detach_ending`, which does not wait for holders about to go.
    fn last_to_space(&self, d: usize, slot: usize) -> Option<usize> {
        let capability = self.tables[d].peek(slot)?;
        if capability.kind != Kind::Dma {
            return None;
        }
        let space = usize::from(capability.slot);
        let empty = self.g.dma.spaces[space].as_ref().is_none_or(Space::is_empty);
        (!empty && !self.held_elsewhere(d, slot, capability.object)).then_some(space)
    }

    /// Whether something of DMA must go before the capability in `slot` of
    /// domain `d` can: a window made through it, or, if it is the last to a
    /// space, what the space still has.
    pub(super) fn dma_blocks(&self, d: usize, slot: usize) -> bool {
        let Some(capability) = self.tables[d].peek(slot) else {
            return false;
        };
        self.g.dma.window_via(capability.id).is_some() || self.last_to_space(d, slot).is_some()
    }

    /// One step of removing what `dma_blocks` found, counted in `allowance`.
    pub(super) fn dma_unblock(&mut self, d: usize, slot: usize, allowance: &mut Allowance) {
        let capability = self.tables[d].peek(slot).expect("blocked");
        if let Some((space, place)) = self.g.dma.window_via(capability.id) {
            let pages = self.drop_window(space, place);
            allowance.took(pages);
        } else if let Some(space) = self.last_to_space(d, slot) {
            let freed = self.empty_step(space);
            allowance.took(freed);
        }
    }

    /// Blocks the device attached to the space in `slot`, if there is one:
    /// bus mastering off, its table taken away, and what it had asked for
    /// waited for (`Space::detach`). Bounded: one IOMMU wait. After it no
    /// window of the space can be reached by the device, so the windows may
    /// be unmapped and their memory reused without any more invalidation
    /// (`Space::unmap` waits only while a device is attached). Returns whether
    /// there was a device.
    fn detach_space(&mut self, slot: usize) -> bool {
        let space = self.g.dma.spaces[slot].as_mut().expect("a space");
        let Some(address) = space.device else {
            return false;
        };
        space.detach();
        self.g.dma.counts.detached += 1;
        if let Some(held) = self.g.dma.held.iter_mut().flatten().find(|h| h.address == address) {
            held.space = None;
        }
        true
    }

    /// Domain `d` is ending, and its capabilities are about to go (and with
    /// them its endpoints and reply objects, which wake whoever waits for it
    /// with `GONE`): every space and every function it is the last to hold
    /// is blocked first, so that a client that sees `GONE` and reuses a
    /// buffer the device could reach finds the device stopped. "Last" leaves
    /// out holders that are ending or doomed (`survives`). A trusted function
    /// has no IOMMU: it is told to stop mastering the bus (`pci_quiesce`),
    /// with nothing drained. Bounded by `SPACES` detachments, one IOMMU wait
    /// each, and a scan of the capability tables. The windows and tables go
    /// later, in steps (`dma_unblock`), and with no device attached
    /// `Space::unmap` has no invalidation to wait for. A space or function a
    /// live domain still holds keeps its device: that holder may use it, and
    /// the windows made through the driver's capability stay mapped until the
    /// steps that free the domain.
    pub(super) fn detach_ending(&mut self, d: usize) {
        let ours = |c: &crate::cap::Capability| matches!(c.kind, Kind::Dma | Kind::Function);
        // The objects the domain holds, each once, and how many capabilities
        // to it domains that a running `DESTROY` has doomed hold.
        let mut tally: [Option<(ObjectId, u32)>; cap::SLOTS] = [None; cap::SLOTS];
        let mut count = 0;
        for slot in 0..cap::SLOTS {
            if let Some(c) = self.tables[d].peek(slot).filter(|c| ours(c)) {
                self.set_deleting(d, slot);
                if !tally[..count].iter().flatten().any(|&(o, _)| o == c.object) {
                    tally[count] = Some((c.object, 0));
                    count += 1;
                }
            }
        }
        // Most domains hold none, and then nobody else's tables matter.
        if count == 0 {
            return;
        }
        let doomed = self.doomed_domains();
        for e in every_domain().filter(|&e| e != d && doomed[e]) {
            for slot in 0..cap::SLOTS {
                let Ok(c) = self.tables[e].get(slot as u64) else { continue };
                if !ours(&c) {
                    continue;
                }
                if let Some((_, n)) = tally[..count].iter_mut().flatten().find(|(o, _)| *o == c.object) {
                    *n += 1;
                }
            }
        }
        for slot in 0..cap::SLOTS {
            let Some(capability) = self.tables[d].peek(slot) else { continue };
            if !ours(&capability) {
                continue;
            }
            let doomed_holders = tally[..count]
                .iter()
                .flatten()
                .find(|(o, _)| *o == capability.object)
                .map_or(0, |&(_, n)| n);
            // Something else that can be used holds it, and is not about to go.
            if self.g.objects.held(capability.object).0 > doomed_holders {
                continue;
            }
            match capability.kind {
                Kind::Dma => {
                    self.detach_space(usize::from(capability.slot));
                }
                // The last capability to a function frees it, which blocks
                // it (`free_function`): in this hold, but not before a
                // client may have been woken, if its slot came later.
                Kind::Function => {
                    let held = self.g.dma.held[usize::from(capability.slot)];
                    match held {
                        Some(Held { space: Some(space), .. }) => {
                            self.detach_space(space);
                        }
                        // No IOMMU stands in front of a trusted function:
                        // all that can be done is to stop it asking. (Nothing
                        // drains what it has already asked.)
                        Some(held) if held.quality & quality::TRUSTED != 0 => H::pci_quiesce(held.address),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    /// The domains, not yet ending, that a `DESTROY` in progress will end: a
    /// thread that is alive has `Work::Destroy(root)` and the domain's budget
    /// is `root` or below it. A budget marked dying whose `DESTROY` was
    /// abandoned (its thread stopped or faulted) has no such thread, and what
    /// is in it is not doomed: nothing will end it. At most `MAX_THREADS`
    /// roots, then for each domain at most `MAX_DEPTH` ancestors looked up
    /// among them.
    fn doomed_domains(&self) -> [bool; super::MAX_DOMAINS] {
        let mut roots: [Option<ObjectId>; super::MAX_THREADS] = [None; super::MAX_THREADS];
        let mut n = 0;
        for t in every_thread() {
            let thread = self.s.thread(t);
            if let (true, Some(Work::Destroy(root, _))) = (thread.alive, thread.work) {
                roots[n] = Some(root);
                n += 1;
            }
        }
        let mut doomed = [false; super::MAX_DOMAINS];
        if n == 0 {
            return doomed;
        }
        for e in every_domain() {
            let Some(domain) = self.g.domains[e].as_ref().filter(|d| !d.ending) else { continue };
            doomed[e] = roots[..n].iter().flatten().any(|&root| self.g.objects.within(domain.budget, root));
        }
        doomed
    }

    /// One step of emptying the space in `slot`: a window, or its device, or
    /// some of its tables. Returns how many pages it unmapped or freed.
    fn empty_step(&mut self, slot: usize) -> usize {
        let first = self.g.dma.spaces[slot].as_ref().and_then(|space| space.windows().next());
        if let Some((place, _)) = first {
            return self.drop_window(slot, place);
        }
        if self.detach_space(slot) {
            return 1;
        }
        let space = self.g.dma.spaces[slot].as_mut().expect("a space");
        let (look, most) = self.g.table_step;
        let freed = space.trim(look, most);
        let budget = space.budget;
        self.g.objects.refund(budget, freed);
        freed
    }

    /// Memory object `id` is being destroyed: unmaps one window of it, if it
    /// has one. True if it did.
    pub(super) fn dma_destroy_window(&mut self, id: ObjectId) -> bool {
        match self.g.dma.window_of(id) {
            Some((space, place)) => {
                self.drop_window(space, place);
                true
            }
            None => false,
        }
    }

    /// The space in `slot` is being destroyed: one step of emptying it. True
    /// if there was something to do.
    pub(super) fn dma_destroy(&mut self, slot: Slot) -> bool {
        let slot = usize::from(slot);
        if self.g.dma.spaces[slot].as_ref().is_none_or(Space::is_empty) {
            return false;
        }
        self.empty_step(slot);
        true
    }

    /// Panics unless what is counted of DMA is what is there. For tests.
    #[cfg(any(test, feature = "fake"))]
    pub(super) fn check_dma(&self) {
        let mut windows = 0;
        for (slot, space) in self.g.dma.spaces.iter().enumerate() {
            let Some(space) = space else { continue };
            assert_eq!(usize::from(space.domain), slot + 1);
            assert_eq!(space.windows().count(), space.window_count());
            windows += space.window_count();
            for (_, window) in space.windows() {
                assert!(self.g.objects.get(window.object).is_some(), "a window's memory is gone");
                assert!(dma::allowed(window.address, window.pages as usize));
            }
            if let Some(address) = space.device {
                let held = self.g.dma.held.iter().flatten().find(|h| h.address == address);
                assert_eq!(held.and_then(|h| h.space), Some(slot), "attached to a function not held");
            }
        }
        assert_eq!(windows, self.g.dma.windows);
        // A device stays attached only to something a capability that can be
        // used names, the space or the function, unless a step of a
        // `DELETE`, `REVOKE` or `DESTROY` is in progress (its windows go
        // first, then the device): the end of a domain blocks first
        // (`detach_ending`), so nothing a domain's end leaves has a device
        // attached and no holder.
        if self.s.working.load(Relaxed) == 0 {
            for (slot, space) in self.g.dma.spaces.iter().enumerate() {
                let Some(address) = space.as_ref().and_then(|space| space.device) else { continue };
                let function = self.g.dma.held.iter().position(|h| h.is_some_and(|h| h.address == address));
                let held = (0..super::MAX_DOMAINS).any(|e| {
                    // A capability being deleted by a step that was
                    // abandoned (its thread stopped) stays in its table, and
                    // keeps the device: only a domain that is ending has
                    // nothing left that counts.
                    let ending = self.g.domains[e].as_ref().is_some_and(|domain| domain.ending);
                    self.g.domains[e].is_some()
                        && (0..cap::SLOTS).any(|k| {
                            let c = if ending { self.tables[e].get(k as u64).ok() } else { self.tables[e].peek(k) };
                            c.is_some_and(|c| {
                                (c.kind == Kind::Dma && usize::from(c.slot) == slot)
                                    || (c.kind == Kind::Function && Some(usize::from(c.slot)) == function)
                            })
                        })
                });
                assert!(held, "space {slot} has its device attached and no holder of it or of the device");
            }
        }
        // The rule of `crate::dma`, as the hardware sees it: whatever the
        // IOMMU has cached is a page of a window that is there now, of memory
        // that is therefore kept, with no more access than the window gives.
        H::dma_cached(&mut |domain, page, frame, write| {
            let space = usize::from(domain)
                .checked_sub(1)
                .and_then(|slot| self.g.dma.spaces.get(slot)?.as_ref())
                .expect("a translation cached for a space that is gone");
            let at = page << 12;
            let found = space.windows().any(|(_, window)| {
                let inside = at >= window.address && at < window.address + u64::from(window.pages) * 4096;
                inside && (window.write || !write) && {
                    let object = self.g.objects.get(window.object).expect("kept by the window");
                    object.page_address(((at - window.address) / 4096) as usize) == frame
                }
            });
            assert!(found, "the IOMMU has {at:#x} of domain {domain} cached, which no window maps");
        });
        assert!(dma::SPACES * dma::WINDOWS >= windows);
        for (slot, held) in self.g.dma.held.iter().enumerate() {
            let Some(held) = held else { continue };
            assert_eq!(self.g.devices[slot], Some(Claim::Function(held.address)));
            if let Some(space) = held.space {
                let space = self.g.dma.spaces[space].as_ref().expect("attached to no space");
                assert_eq!(space.device, Some(held.address));
            }
        }
    }
}
