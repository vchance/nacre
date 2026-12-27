//! Devices (`docs/devices.md`): the calls that make device memory, interrupt
//! and port capabilities, binding and delivering interrupts, and what goes
//! with a device capability when it goes.
//!
//! # Locks, and why signalling from an interrupt cannot deadlock
//!
//! A line's state is behind a lock of rank `INTERRUPT`: above every capability
//! table, below every IPC object. Delivery takes that lock, then the bound
//! notification's, then, as any signal does, the threads', and a run queue's:
//! strictly upwards. `INTERRUPT_ACK` takes its caller's table and then the
//! line, and deletion holds the global lock and every table and then takes the
//! line: upwards too. So no two of them can wait for each other in a circle.
//!
//! Nor can an interrupt come while its own core holds a lock. The kernel runs
//! with interrupts masked; they are taken only while a program runs, or in the
//! idle loop, and there the handler only masks the line at the controller,
//! acknowledges it, and notes it in a per-core set of pending lines (with no
//! lock that anything else holds with interrupts enabled). The run loop calls
//! `Scheduler::interrupt` afterwards, holding nothing, so it is an ordinary
//! caller of these locks and not a handler that nests in their holders. A
//! core spinning in a TLB or port shootdown waits for cores to leave their
//! programs, which a core does before it delivers anything, and no line's lock
//! is held across a shootdown.
//!
//! # Why a revoke cannot race a delivery
//!
//! A binding holds a reference to its notification object, which is released
//! only after the binding has been removed under the line's lock. A delivery
//! holds that lock from reading the binding until it has signalled, so it
//! signals a notification that still exists, or finds no binding and leaves
//! the line masked. Only `INTERRUPT_BIND` and `INTERRUPT_ACK` unmask, under
//! the line's lock and only while it is bound, so once a binding is removed
//! the line stays masked.

use super::*;

/// How many device objects (ranges of device memory, interrupt lines and
/// ranges of ports, together) can exist at once.
pub(super) const DEVICE_SLOTS: usize = if cfg!(loom) { 2 } else { 32 };

/// No line, in `Scheduler::line_numbers`.
pub(super) const NO_LINE: u32 = u32::MAX;

/// What a device slot's holder has to itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Claim {
    /// Physical `base..end`.
    Memory { base: u64, end: u64 },
    Line(u32),
    /// Ports `first..end`.
    Ports { first: u32, end: u32 },
    /// The PCI function at this address (`scheduler::dma`).
    Function(u32),
}

impl Claim {
    fn overlaps(self, other: Claim) -> bool {
        match (self, other) {
            (Claim::Memory { base: a, end: b }, Claim::Memory { base: c, end: d }) => a < d && c < b,
            (Claim::Line(a), Claim::Line(b)) | (Claim::Function(a), Claim::Function(b)) => a == b,
            (Claim::Ports { first: a, end: b }, Claim::Ports { first: c, end: d }) => {
                a < d && c < b
            }
            _ => false,
        }
    }
}

/// Where an interrupt line signals. It stays with the capability it was made
/// through, wherever `MOVE` takes that, and ends when that capability is
/// deleted. (A move happens with IPC objects' locks held, which rank above a
/// line's.)
#[derive(Clone, Copy)]
pub(super) struct Binding {
    /// The id of the interrupt capability it was bound through: the binding
    /// goes with it, as a mapping goes with its capability.
    pub(super) via: u64,
    /// The notification's object, which the binding holds a reference to, and
    /// its slot.
    pub(super) object: ObjectId,
    pub(super) slot: Slot,
    pub(super) bits: u64,
}

/// An interrupt line's state, under its own lock.
pub(super) struct Line {
    pub(super) number: u32,
    pub(super) bound: Option<Binding>,
    /// Masked at the controller, as far as the kernel has decided.
    pub(super) masked: bool,
    /// How many times it has fired while this object had it.
    pub(super) count: u64,
}

impl Line {
    pub(super) const fn new() -> Self {
        Line {
            number: NO_LINE,
            bound: None,
            masked: true,
            count: 0,
        }
    }
}

impl<H: Host> Scheduler<H> {
    pub(super) fn line(&self, slot: usize) -> Guard<'_, Line> {
        self.lines[slot].lock_rank(rank::INTERRUPT | slot as u32)
    }

    /// Interrupt `line` fired: signals the notification it is bound to, and
    /// leaves it masked until `INTERRUPT_ACK`. A line nothing is bound to
    /// stays masked. The caller holds no lock.
    pub fn interrupt(&self, line: u32) {
        for slot in 0..DEVICE_SLOTS {
            if self.line_numbers[slot].load(Acquire) != line {
                continue;
            }
            let mut state = self.line(slot);
            if state.number != line {
                continue;
            }
            state.count += 1;
            H::mask_line(line);
            state.masked = true;
            if let Some(bound) = state.bound {
                self.signal_bound(bound);
            }
            return;
        }
        // Nothing holds it: whatever raised it must not raise it again.
        H::mask_line(line);
    }

    /// Sets a binding's bits and wakes who waits for them. Holds the line's
    /// lock, so that the binding stays.
    fn signal_bound(&self, bound: Binding) {
        let mut notification = self.notification(bound.slot);
        notification.signal(bound.bits);
        while let Some((waiter, bits)) = notification.next_waiter(&self.threads) {
            self.wake(waiter, short([status::OK, bits, 0, 0]));
        }
    }

    /// Signals the serial port's interrupt as bound, if the console program is
    /// owed that (`serial::Console`): the line is neither masked nor counted.
    /// Whoever bound the line is signalled; `false` if nobody has. The caller
    /// holds no lock: a core calls this each turn of its loop, before it runs
    /// a program, and once more before it sleeps.
    #[inline]
    pub fn console_signal(&self) -> bool {
        self.console.take_owed() && self.signal_console()
    }

    #[cold]
    fn signal_console(&self) -> bool {
        let slot = self.console_interrupt.load(Acquire);
        if slot == NO_CONSOLE {
            return false;
        }
        let state = self.line(slot as usize);
        // The slot may have gone to another line before the lock was had.
        if self.console_interrupt.load(Acquire) != slot {
            return false;
        }
        let Some(bound) = state.bound else {
            return false;
        };
        self.signal_bound(bound);
        true
    }

    /// How many times `line` has fired since its object was made.
    pub fn interrupt_count(&self, line: u32) -> u64 {
        (0..DEVICE_SLOTS)
            .map(|slot| self.line(slot))
            .find(|state| state.number == line)
            .map_or(0, |state| state.count)
    }

    /// Whether some line is bound and unmasked, so that a thread waiting for
    /// its notification may yet be woken.
    pub(super) fn has_armed_interrupts(&self) -> bool {
        (0..DEVICE_SLOTS).any(|slot| {
            let state = self.line(slot);
            state.bound.is_some() && !state.masked
        })
    }

    /// `INTERRUPT_ACK`, by thread `i`: takes only the caller's table and the
    /// line's lock.
    pub(super) fn interrupt_ack(&self, i: usize, slot: u64) -> Flow {
        let domain = self.domain_of(i);
        let reply = {
            let table = self.table(domain);
            ipc_capability(&table, slot, rights::CONTROL, Kind::Interrupt).and_then(|capability| {
                let mut state = self.line(usize::from(capability.slot));
                if state.bound.is_none() {
                    return Err(status::INVALID);
                }
                if state.masked {
                    state.masked = false;
                    H::unmask_line(state.number);
                }
                DONE
            })
        };
        self.complete(i, reply)
    }
}

impl<H: Host> Locked<'_, '_, H> {
    /// The capability in `slot` of domain `d` is the authority to make device
    /// objects.
    pub(super) fn device_control(&self, d: usize, slot: u64) -> Result<(), u64> {
        self.capability(d, slot, rights::CONTROL, |object| {
            matches!(object, Object::DeviceControl)
        })
        .map(drop)
    }

    /// Takes a device slot for `claim` and makes the object `make` returns for
    /// it, with a capability in domain `d`. The object sits in a chunk of the
    /// kernel's: the call names no budget, and `DEVICE_SLOTS` bounds how many
    /// there are.
    pub(super) fn claim(
        &mut self,
        d: usize,
        claim: Claim,
        rights: Rights,
        destination: u64,
        make: impl FnOnce(Slot) -> Object<H>,
    ) -> Reply {
        let (destination, slot) = self.claimable(d, claim, destination)?;
        // It goes with the budget of the domain that makes it (`DESTROY`).
        let owner = self.domain(d).budget;
        let object = self
            .g
            .objects
            .create(make(slot as Slot))
            .ok_or(status::NO_MEMORY)?;
        self.g.devices[slot] = Some(claim);
        self.g.objects.hold(owner);
        self.g.device_objects[slot] = Some((object.id(), owner));
        if let Claim::Line(line) = claim {
            *self.s.line(slot) = Line {
                number: line,
                ..Line::new()
            };
            self.s.line_numbers[slot].store(line, Release);
            H::mask_line(line);
        }
        let capability = self.new_capability(object, rights);
        // The destination is free (checked above), so this cannot fail.
        self.install_at(d, destination, capability, None)?;
        self.note_ports(d, capability.kind);
        DONE
    }

    /// The checks of [`Self::claim`] that come before anything is made: the
    /// claim overlaps none held, the destination is free, a device slot is,
    /// and the domain's budget is not going. The destination and the slot.
    pub(super) fn claimable(&mut self, d: usize, claim: Claim, destination: u64) -> Result<(usize, usize), u64> {
        if self.g.devices.iter().flatten().any(|c| c.overlaps(claim)) {
            return Err(status::FULL);
        }
        let destination = self.tables[d].check_free(destination).map_err(status_of)?;
        let slot = self
            .g
            .devices
            .iter()
            .position(Option::is_none)
            .ok_or(status::NO_MEMORY)?;
        let owner = self.domain(d).budget;
        if self.g.objects.doomed(owner) {
            return Err(status::GONE);
        }
        Ok((destination, slot))
    }

    /// `DEVICE_MEMORY`.
    pub(super) fn device_memory(
        &mut self,
        d: usize,
        control: u64,
        base: u64,
        pages: u64,
        destination: u64,
    ) -> Reply {
        self.device_control(d, control)?;
        if base % PAGE as u64 != 0 || !(1..=abi::device::MAX_PAGES).contains(&pages) {
            return Err(status::INVALID);
        }
        let bytes = pages * PAGE as u64;
        // Physical addresses an entry can hold.
        let end = base
            .checked_add(bytes)
            .filter(|&end| end <= 1 << 48)
            .ok_or(status::INVALID)?;
        if !H::device_memory_allowed(base as usize, bytes as usize) {
            return Err(status::NOT_PERMITTED);
        }
        let (scheduler, console) = (self.s, H::console_memory(base as usize, pages as usize));
        let mut taken = None;
        let made = self.claim(
            d,
            Claim::Memory { base, end },
            rights::READ | rights::WRITE,
            destination,
            |slot| {
                taken = Some(slot);
                Object::DeviceMemory {
                    base: base as usize,
                    pages: pages as usize,
                    slot,
                    mapped: None,
                }
            },
        )?;
        // Only now: a claim that failed leaves the slot to the next one.
        if console && let Some(slot) = taken {
            scheduler.console_device.store(u32::from(slot), Release);
        }
        H::device_memory_given(base as usize, bytes as usize);
        Ok(made)
    }

    /// `INTERRUPT_CREATE`.
    pub(super) fn interrupt_create(&mut self, d: usize, control: u64, line: u64, destination: u64) -> Reply {
        self.device_control(d, control)?;
        let line = u32::try_from(line)
            .ok()
            .filter(|&line| line != NO_LINE && H::interrupt_allowed(line))
            .ok_or(status::NOT_PERMITTED)?;
        let mut taken = None;
        let made = self.claim(d, Claim::Line(line), rights::CONTROL, destination, |slot| {
            taken = Some(slot);
            Object::Interrupt { line, slot }
        })?;
        if H::console_line(line)
            && let Some(slot) = taken
        {
            self.s.console_interrupt.store(u32::from(slot), Release);
        }
        Ok(made)
    }

    /// `PORTS_CREATE`.
    pub(super) fn ports_create(
        &mut self,
        d: usize,
        control: u64,
        first: u64,
        count: u64,
        destination: u64,
    ) -> Reply {
        self.device_control(d, control)?;
        if !H::has_ports() || first > 0xffff || !(1..=0xffff).contains(&count) {
            return Err(status::INVALID);
        }
        if first + count > 1 << 16 {
            return Err(status::INVALID);
        }
        let (first, count) = (first as u16, count as u16);
        if !H::ports_allowed(first, count) {
            return Err(status::NOT_PERMITTED);
        }
        let claim = Claim::Ports {
            first: u32::from(first),
            end: u32::from(first) + u32::from(count),
        };
        let (scheduler, console) = (self.s, H::console_ports(first, count));
        let mut taken = None;
        let made = self.claim(d, claim, rights::READ | rights::WRITE, destination, |slot| {
            taken = Some(slot);
            Object::Ports { first, count, slot }
        })?;
        if console && let Some(slot) = taken {
            scheduler.console_device.store(u32::from(slot), Release);
        }
        Ok(made)
    }

    /// `INTERRUPT_BIND` by thread `t` of domain `d`.
    pub(super) fn interrupt_bind(
        &mut self,
        t: usize,
        d: usize,
        interrupt: u64,
        notification: u64,
        bits: u64,
    ) -> Reply {
        let line = ipc_capability(&self.tables[d], interrupt, rights::CONTROL, Kind::Interrupt)?;
        let signalled = ipc_capability(
            &self.tables[d],
            notification,
            rights::SIGNAL,
            Kind::Notification,
        )?;
        if bits == 0 {
            return Err(status::INVALID);
        }
        // A badge says which bits its holder may set.
        if signalled.badge != 0 && bits & !signalled.badge != 0 {
            return Err(status::NOT_PERMITTED);
        }
        self.g.objects.hold(signalled.object);
        let core = self.s.thread(t).last_core;
        let old = {
            let mut state = self.s.line(usize::from(line.slot));
            let old = state.bound.replace(Binding {
                via: line.id,
                object: signalled.object,
                slot: signalled.slot,
                bits,
            });
            state.masked = false;
            H::route_line(state.number, core);
            H::unmask_line(state.number);
            old
        };
        if let Some(old) = old {
            self.release(old.object);
        }
        DONE
    }

    /// The interrupt capability `id` of line slot `slot` is going: if the line was bound through it, the binding goes and the line is
    /// masked.
    pub(super) fn unbind_through(&mut self, slot: Slot, id: u64) {
        let old = {
            let mut state = self.s.line(usize::from(slot));
            if !state.bound.is_some_and(|bound| bound.via == id) {
                return;
            }
            H::mask_line(state.number);
            state.masked = true;
            state.bound.take()
        };
        if let Some(old) = old {
            self.release(old.object);
        }
    }

    /// A device object has gone: its claim is free again, and an interrupt
    /// line is masked. (A binding went with the capability it was made
    /// through, so none is left.)
    pub(super) fn free_device(&mut self, kind: Kind, slot: Slot) {
        // No capability for it is left: the slot may be another's next.
        let _ = self.s.console_device.compare_exchange(u32::from(slot), NO_CONSOLE, Release, Relaxed);
        let _ = self.s.console_interrupt.compare_exchange(u32::from(slot), NO_CONSOLE, Release, Relaxed);
        let slot = usize::from(slot);
        if kind == Kind::Interrupt {
            let mut state = self.s.line(slot);
            assert!(state.bound.is_none(), "an interrupt goes while bound");
            H::mask_line(state.number);
            self.s.log(format_args!(
                "interrupt {}: fired {} times",
                state.number, state.count
            ));
            self.s.line_numbers[slot].store(NO_LINE, Release);
            *state = Line::new();
        }
        assert!(self.g.devices[slot].take().is_some(), "device slot freed twice");
        if let Some((_, owner)) = self.g.device_objects[slot].take() {
            self.release(owner);
        }
    }

    /// Domain `d`'s table gained or lost a capability of `kind`: if it is a
    /// port capability, brings the ports the domain can reach up to date, and
    /// returns only when no core can use what it lost.
    pub(super) fn note_ports(&mut self, d: usize, kind: Kind) {
        if kind != Kind::Ports {
            return;
        }
        let both = rights::READ | rights::WRITE;
        let mask = self.tables[d]
            .iter()
            .filter(|(_, c)| c.kind == Kind::Ports && c.rights & both == both)
            .fold(0u64, |mask, (_, c)| mask | 1 << c.slot);
        if self.g.port_masks[d] == mask {
            return;
        }
        self.g.port_masks[d] = mask;
        let mut ranges = [(0u16, 0u16); DEVICE_SLOTS];
        let mut count = 0;
        for (slot, claim) in self.g.devices.iter().enumerate() {
            if let Some(Claim::Ports { first, end }) = claim {
                if mask & (1 << slot) != 0 {
                    ranges[count] = (*first as u16, (*end - *first) as u16);
                    count += 1;
                }
            }
        }
        H::set_ports(d, &ranges[..count]);
    }
}
