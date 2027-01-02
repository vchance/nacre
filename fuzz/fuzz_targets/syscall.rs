//! Drives the system-call interface of the scheduler on the simulated machine.
//!
//! The input is a sequence of operations: which of a few fake processes calls,
//! which system call (valid numbers and invalid ones), and eight argument
//! words, many of them chosen to be valid slots or awkward values. The
//! processes start out holding a budget, an endpoint, a notification, a reply
//! object, a memory object, the device control and the kernel's two services
//! (the random number generator and the wall clock), so calls get past the first
//! checks; device interrupts arrive between calls, and programs fault. Some
//! have fault handlers, whose faults queue, are received and are answered,
//! well or badly; some set a recovery range (`RECOVER`) around where they
//! fault, and run on. Mappings are made with unmap notices, which whatever
//! removes them signals. Budgets
//! are split and destroyed, a step at a time, with other calls between. A
//! process
//! that blocks is skipped until a call by another wakes it, or the clock
//! passes its deadline; the run just goes on with the others. An `ALLOCATE`
//! step holds no lock while it zeroes (`docs/locking.md`): the input also
//! picks a call for another core to make right then.
//!
//! After every operation the scheduler's own wait check runs, and the
//! charges and frame accounting that the unit tests' `Rig::check` makes. Every
//! answer must carry one of the abi's statuses.
//!
//! Every call of the ABI is made: `actions` says what each number of the input
//! does, fails at the start if a call is missing, and prints what was done.
//! `MESSAGE` is always refused, as the fake machine remaps no interrupts.
//! An input of exactly eight bytes stands for a long one made from them (`long`).
//!
//! Run with `cargo +nightly fuzz run syscall` from the repository root.
#![no_main]

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use libfuzzer_sys::arbitrary::Unstructured;
use libfuzzer_sys::fuzz_target;
use nacre_core::cap::{Kind, ObjectId, Rights, SLOTS, rights};
use nacre_core::dma::quality;
use nacre_core::fake::{COM_PORTS, DEVICE_BASE, DEVICE_PAGES, Fake, FakeContext, LINES, World};
use nacre_core::fake_dma;
use nacre_core::object::{Account, Object, Service};
use nacre_core::scheduler::{
    After, Event, MAX_DOMAINS, Run, Scheduler, State, WORDS, Yielded, call, status,
};
use nacre_core::space::{USER_BASE, USER_END};

#[path = "syscall/actions.rs"]
mod actions;
use actions::{Action, Reached};

std::thread_local! {
    /// What the inputs of this process have done so far.
    static REACHED: RefCell<Reached> = RefCell::default();
}

fn note(action: Action, answer: Option<u64>) {
    REACHED.with_borrow_mut(|reached| reached.note(action, answer));
}

const PROCESSES: usize = 3;
const FRAMES: usize = 2048;
const BUDGET: usize = 200;
/// Frames in the kernel pool (the floor): few enough to run out, so that
/// kernel objects take frames from sandbox memory and give them back.
const FLOOR: usize = 24;
const BUDGET_SLOT: u64 = abi::BUDGET_SLOT as u64;
/// Where the programs start with their memory object, the device control, the
/// random number generator and the wall clock.
const MEMORY: u64 = 3;
const CONTROL: u64 = 4;
const ENTROPY: u64 = 5;
const CLOCK: u64 = 6;
/// And the print capability.
const PRINT: u64 = 8;
const AWKWARD: [u64; 20] = [
    0,
    1,
    30,
    31,
    32,
    33,
    255,
    256,
    511,
    512,
    513,
    4095,
    4096,
    1 << 32,
    1 << 63,
    u64::MAX,
    u64::MAX - 4095,
    (USER_END - 4096) as u64,
    USER_END as u64,
    (USER_BASE - 4096) as u64,
];

/// A little ELF image with one executable page at `USER_BASE`.
fn program() -> Vec<u8> {
    let mut image = vec![0u8; 64 + 56];
    image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    image[16..18].copy_from_slice(&2u16.to_le_bytes());
    image[18..20].copy_from_slice(&183u16.to_le_bytes());
    image[24..32].copy_from_slice(&(USER_BASE as u64).to_le_bytes());
    image[32..40].copy_from_slice(&64u64.to_le_bytes());
    image[54..56].copy_from_slice(&56u16.to_le_bytes());
    image[56..58].copy_from_slice(&1u16.to_le_bytes());
    let h = 64;
    image[h..h + 4].copy_from_slice(&1u32.to_le_bytes());
    image[h + 4..h + 8].copy_from_slice(&1u32.to_le_bytes());
    image[h + 8..h + 16].copy_from_slice(&120u64.to_le_bytes());
    image[h + 16..h + 24].copy_from_slice(&(USER_BASE as u64).to_le_bytes());
    image[h + 32..h + 40].copy_from_slice(&8u64.to_le_bytes());
    image[h + 40..h + 48].copy_from_slice(&8u64.to_le_bytes());
    image.extend_from_slice(b"nacre!!!");
    image
}

struct Driver {
    /// First, so it is dropped before the machine it frees its frames to.
    /// Shared with what runs in an `ALLOCATE` window.
    scheduler: Rc<Scheduler<Fake>>,
    world: World,
    before: usize,
    budgets: Vec<ObjectId>,
    kernel_frames: usize,
    /// The thread of each program.
    processes: Vec<usize>,
    /// The one whose call is being made.
    caller: Rc<Cell<usize>>,
    /// The finished mappings with an unmap notice at the last check: the
    /// domain, the address, the notification and the bits.
    notices: RefCell<Vec<(usize, usize, ObjectId, u64)>>,
    /// The second result word of every thread woken since the last check:
    /// the bits a waiter was handed are among them.
    woken_words: Cell<u64>,
    /// The call each thread has made and has no answer to yet, by its slot.
    unanswered: BTreeMap<usize, u64>,
    /// A call made by `makes` since this was last cleared was refused.
    refused: bool,
}

impl Driver {
    fn new() -> Driver {
        // The kernel pool holds page tables and objects, and when it is empty
        // the kernel takes sandbox frames; both are counted.
        let world = World::with_pool(FRAMES, FLOOR);
        // Three PCI functions behind the machine's IOMMU, whose model keeps
        // translations cached until they are invalidated (`check_waits`
        // compares the cache with the windows), and one with no IOMMU.
        // The first and third share an isolation group.
        fake_dma::add_function(FUNCTIONS[0], quality::CONFINED | quality::SHARED, 0, 0);
        fake_dma::add_function(FUNCTIONS[1], quality::CONFINED | quality::WEAKER, 0, 0);
        fake_dma::add_function(FUNCTIONS[2], quality::CONFINED | quality::SHARED, 0, 0);
        fake_dma::add_group(&[FUNCTIONS[0], FUNCTIONS[2]]);
        fake_dma::add_function(FUNCTIONS[3], quality::TRUSTED, 0, 0);
        let before = world.free_count() + world.kernel_free_count();
        let mut d = Driver {
            scheduler: Rc::new(Scheduler::new()),
            world,
            before,
            budgets: Vec::new(),
            kernel_frames: 0,
            processes: Vec::new(),
            caller: Rc::new(Cell::new(0)),
            notices: RefCell::new(Vec::new()),
            woken_words: Cell::new(0),
            unanswered: BTreeMap::new(),
            refused: false,
        };
        // Few mapping records a page, so that pages of them come and go and
        // a full one is common. Set before the first record is made.
        d.scheduler.global().records.per_page = 3;
        let endpoint = d.kept(Object::endpoint());
        // And one that lends: a caller with a context (one a program made,
        // set and bound) has its server run on it.
        let donating = d.kept(Object::endpoint());
        d.scheduler.make_donating(donating);
        let notification = d.kept(Object::notification());
        d.kernel_frames += Object::<Fake>::memory_cost(2);
        let memory = d.kept(Object::memory(2, None).expect("memory"));
        let control = d.kept(Object::DeviceControl);
        // Not seeded and not set: a call may be refused, be answered weakly,
        // or seed the one and set the other.
        let entropy = d.kept(Object::Service(Service::Entropy));
        let clock = d.kept(Object::Service(Service::WallClock));
        let print = d.kept(Object::Service(Service::Print));
        let all = rights::ALL;
        let ends = [
            all,
            rights::SEND | rights::RECEIVE,
            rights::SEND | rights::GRANT,
        ];
        for ends in ends {
            let budget = d.kept(Object::budget(BUDGET));
            d.budgets.push(budget);
            let reply = d.kept(Object::reply());
            let caps: [(ObjectId, Rights, u64); 9] = [
                (endpoint, ends, 0),
                (reply, 0, 0),
                (notification, all, 0),
                (memory, all, 0),
                (control, rights::CONTROL, 0),
                (entropy, all, 0),
                (clock, all, 0),
                (donating, ends, 0),
                // One prints whole texts, the others a line under a name.
                (print, all, d.processes.len() as u64),
            ];
            let thread = d
                .scheduler
                .spawn("fuzz", &program(), 7, &caps, budget)
                .expect("spawn");
            let runs = d.world.take_runs();
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].thread, thread);
            d.processes.push(thread);
        }
        // Few tables a step, so that a domain's end takes several, with a
        // thread the kernel makes for it, and other calls come in between.
        d.scheduler.global().table_step = (64, 1);
        // A mapping a hold, so that a `DELETE` of a capability mapped twice
        // is in steps, and other calls find it being deleted.
        d.scheduler.global().unmap_step = (1, 3);
        // And one capability and one derived from it, so that a domain's end
        // is met half done.
        d.scheduler.global().drop_step = (1, 1);
        // And the pass of a `DESTROY` in parts.
        d.scheduler.global().sweep_step = (3, 16);
        // Page trees of frames of 8 entries, so that an object of 9 pages has
        // two levels and one of 41 three, as one of a gigabyte has; mapped 2
        // pages a hold and unmapped and freed 3, so that `MAP`, `DELETE`,
        // `REVOKE`, `DESTROY` and a domain's end meet each other's half-made
        // and half-removed mappings and memory that is being freed.
        d.scheduler.global().tree_fan = 3;
        d.scheduler.global().map_step = 2;
        d
    }

    fn kept(&mut self, object: Object<Fake>) -> ObjectId {
        let id = self.scheduler.create_unowned(object);
        self.scheduler.global().objects.acquire_id(id);
        id
    }

    /// Process `p` takes the event; returns its answer if it got one at once.
    fn event(&mut self, p: usize, event: Event<&'static str>) -> Option<[u64; WORDS]> {
        // Where a `SPLIT` puts its budget, which the accounts must learn of.
        let split_into = match event {
            Event::Syscall {
                number: call::SPLIT,
                args,
            } => Some(args[2]),
            _ => None,
        };
        let faulted = matches!(event, Event::Fault(_));
        let made = match event {
            Event::Syscall { number, .. } => {
                self.unanswered.insert(p, number);
                Some(number)
            }
            // The next step of the call it made before.
            Event::Work => self.unanswered.get(&p).copied(),
            _ => None,
        };
        let mut answer = None;
        // The registers a fault is taken with.
        let context = FakeContext {
            entry: USER_BASE + 0x40,
            stack: USER_BASE + 0x1000,
            argument: USER_BASE + 0x5000,
            result: None,
        };
        let id = self.scheduler.id(p);
        self.caller.set(p);
        match self.scheduler.finish(id, context, event, 0) {
            // A fault its domain recovers from is answered nothing.
            After::Continue(context) if faulted => answer = context.result,
            After::Continue(context) => answer = Some(context.result.expect("answered")),
            After::Switch(run) => {
                assert!(self.scheduler.park(self.scheduler.id(p)).is_none());
                self.woken(run);
            }
            // A step of its `DESTROY` is left, taken when it is picked again.
            After::Work(..) => {}
            After::Stop => {
                // A thread that ended, or was stopped while it ran, is ended by
                // the park its core makes after it has left the tables.
                // One whose own fault failed at its pager and was recovered
                // from in the same hold is handed back, to run on.
                if let Some(run) = self.scheduler.park(self.scheduler.id(p)) {
                    assert!(faulted && run.context.result.is_none(), "woken by its own call");
                }
            }
        }
        if let Some(number) = made {
            // The two that never return have done well once the thread has gone.
            let gone = matches!(number, call::EXIT | call::THREAD_EXIT) && !self.scheduler.alive(p);
            let said = answer.map(|result| result[0]).or(gone.then_some(status::OK));
            if said.is_some() {
                self.unanswered.remove(&p);
            }
            note(actions::made(number), said);
        } else if faulted {
            note(Action::Fault, Some(status::OK));
        }
        if let (Some(slot), Some(result)) = (split_into, answer) {
            if result[0] == status::OK {
                let capability = self.scheduler.capability_of(self.scheduler.domain_of(p), slot).expect("budget");
                self.budgets.push(capability.object);
            }
        }
        self.collect();
        answer
    }

    /// Whether process `p` can make a call now.
    fn ready(&self, p: usize) -> bool {
        self.scheduler.alive(p)
            && self.scheduler.state(p) == State::Ready
            && !self.scheduler.is_working(self.scheduler.id(p))
            && !self.set_aside(p)
    }

    /// The lowest slot of `p`'s table that holds nothing.
    fn free(&self, p: usize) -> Option<u64> {
        let domain = self.scheduler.domain_of(p);
        (0..SLOTS as u64).find(|&slot| self.scheduler.capability_of(domain, slot).is_none())
    }

    /// `p` makes `number`, if it can, and everything is checked: the answer.
    fn makes(&mut self, p: usize, number: u64, args: [u64; WORDS]) -> Option<[u64; WORDS]> {
        if !self.ready(p) {
            return None;
        }
        let answer = self.event(p, Event::Syscall { number, args });
        if let Some(result) = answer {
            assert!(result[0] <= status::NOT_ADMITTED, "call {number} gave status {}", result[0]);
            self.refused |= result[0] != status::OK;
        }
        self.check();
        answer
    }

    /// As `makes`, and takes the steps the call has left, up to a number no
    /// call of a chain needs, with nothing in between.
    fn finishes(&mut self, p: usize, number: u64, args: [u64; WORDS]) -> Option<[u64; WORDS]> {
        let mut answer = self.makes(p, number, args);
        for _ in 0..64 {
            if answer.is_some() || !self.scheduler.alive(p) || !self.scheduler.is_working(self.scheduler.id(p)) {
                break;
            }
            answer = self.event(p, Event::Work);
            self.refused |= answer.is_some_and(|result| result[0] != status::OK);
            self.check();
        }
        answer
    }

    /// `p` makes an object of `kind`: its slot.
    fn makes_object(&mut self, p: usize, kind: u64) -> Option<u64> {
        let slot = self.free(p)?;
        let answer = self.makes(p, call::CREATE, [BUDGET_SLOT, kind, slot, 0, 0, 0, 0, 0])?;
        (answer[0] == status::OK).then_some(slot)
    }

    /// What random calls hardly ever bring together: a thread of `p`'s domain
    /// waits on an object the domain made, another program has room for a
    /// capability, and `p` gives the object away, which the other deletes.
    /// `seed` says what is waited on and how, and where it stops, so that
    /// the rest is left to other calls.
    fn meet(&mut self, p: usize, seed: u64) -> Option<()> {
        const NEVER: u64 = u64::MAX;
        const NONE: u64 = u64::MAX;
        let domain = self.scheduler.domain_of(p);
        let beside = |d: &Driver| {
            let mut all = d.processes.iter().copied();
            all.find(|&t| t != p && d.ready(t) && d.scheduler.domain_of(t) == domain)
        };
        if beside(self).is_none() {
            let thread = self.free(p)?;
            self.makes(p, call::THREAD_CREATE, [BUDGET_SLOT, abi::NO_SLOT, thread, 0, 0, 0, 0, 0])?;
            let entry = USER_BASE as u64 + 0x40;
            self.makes(p, call::THREAD_START, [thread, entry, entry + 0x1000, 0, 0, 0, 0, 0])?;
        }
        let waiter = beside(self)?;
        let kind = if seed & 1 == 0 { abi::kind::NOTIFICATION } else { abi::kind::ENDPOINT };
        let object = self.makes_object(p, kind)?;
        let (number, target) = match seed & 7 {
            1 | 3 => (call::RECEIVE, object | self.makes_object(p, abi::kind::REPLY)? << 16),
            5 | 7 => (call::SEND, object),
            _ => (call::WAIT, object),
        };
        let words = if number == call::WAIT { [0, 0] } else { [0, NONE] };
        self.makes(waiter, number, [target, words[0], words[1], NEVER, 0, 0, 0, 0]);
        if seed & 0x18 == 0 {
            return None;
        }
        // The programs' common endpoint is in slot 0, a reply object in 1.
        let others: Vec<usize> = (self.processes.iter().copied())
            .filter(|&t| self.ready(t) && self.scheduler.domain_of(t) != domain)
            .collect();
        let taker = *others.get((seed >> 8) as usize % others.len().max(1))?;
        let room = self.free(taker)?;
        let accept = 1 << abi::ACCEPT_SHIFT | room << abi::RECEIVE_BASE_SHIFT;
        self.makes(taker, call::RECEIVE, [1 << 16 | accept, 0, NONE, NEVER, 0, 0, 0, 0]);
        if seed & 0x20 != 0 {
            return None;
        }
        self.makes(p, call::SEND, [0, abi::info::MOVE, object | !0xffff, NEVER, 0, 0, 0, 0]);
        if seed & 0x40 == 0 {
            self.makes(taker, call::DELETE, [room, 0, 0, 0, 0, 0, 0, 0]);
        }
        Some(())
    }

    /// `p` makes `number`, which makes a capability in its lowest free slot:
    /// that slot, if the call succeeded.
    fn makes_slot(&mut self, p: usize, number: u64, mut args: [u64; WORDS]) -> Option<u64> {
        let slot = self.free(p)?;
        args[abi::destination_word(number).expect("it makes a capability")] = slot;
        (self.makes(p, number, args)?[0] == status::OK).then_some(slot)
    }

    /// Calls that each need the one before, which random ones hardly ever
    /// make in a row: `seed` says which chain, and with what. What they make
    /// stays, for other calls to use and take apart.
    /// It did well if it came to its end and no call of it was refused.
    fn chain(&mut self, p: usize, seed: u64) {
        self.refused = false;
        let whole = self.links(p, seed).is_some() && !self.refused;
        note(Action::Chain, Some(if whole { status::OK } else { status::INVALID }));
    }

    fn links(&mut self, p: usize, seed: u64) -> Option<()> {
        const NONE: u64 = u64::MAX;
        let at = device_address(seed >> 16);
        // Any budget it holds: one it split can be destroyed under all this.
        let budget = self.named(p, seed >> 40, is_budget)?;
        match seed % 8 {
            // A device that reaches the program's memory.
            0 => {
                let function = u64::from(FUNCTIONS[(seed >> 8) as usize % 3]);
                let claim = [CONTROL, function, 0, abi::dma::accept::SHARED, 0, 0, 0, 0];
                let device = self.makes_slot(p, call::PCI_CLAIM, claim)?;
                let space = self.makes_slot(p, call::DMA_CREATE, [budget,0, 0, 0, 0, 0, 0, 0])?;
                self.makes(p, call::DMA_MAP, [space, MEMORY, at, abi::dma::access::WRITE, 0, 0, 0, 0])?;
                self.makes(p, call::DMA_ATTACH, [space, device, 0, 0, 0, 0, 0, 0])?;
                let reached = fake_dma::device_access(function as u32, at, seed & 1 << 32 != 0);
                note(Action::Access, Some(if reached.is_some() { status::OK } else { status::BAD_ADDRESS }));
                self.makes(p, call::DMA_INFO, [device, 0, 0, 0, 0, 0, 0, 0])?;
                if seed & 1 << 32 == 0 {
                    self.makes(p, call::DMA_UNMAP, [space, at, 0, 0, 0, 0, 0, 0])?;
                }
            }
            // A device with no IOMMU, told where the memory is, which the
            // program maps, with an unmap notice or without.
            1 => {
                let claim = [CONTROL, u64::from(FUNCTIONS[3]), 0, 0, 0, 0, 0, 0];
                let device = self.makes_slot(p, call::PCI_CLAIM, claim)?;
                self.makes(p, call::DMA_PHYSICAL, [device, MEMORY, seed >> 8 & 1, 0, 0, 0, 0, 0])?;
                let place = USER_BASE as u64 + (32 + (seed >> 48) % 16) * 4096;
                self.finishes(p, call::MAP, [MEMORY, place, 2, seed >> 32 & 1, 0, 0, 0, 0])?;
            }
            // A child with a region that the program fills.
            2 => {
                let child = self.makes_slot(p, call::DOMAIN_CREATE, [budget,0, 0, 0, 0, 0, 0, 0])?;
                let start = USER_BASE as u64 + (seed >> 8) % 4 * 4096;
                let region = [child, start, 8, abi::access::READ_WRITE, NONE, 0, 0, 0];
                self.makes(p, call::DOMAIN_CEILING, [child, 1 + (seed >> 34) % 4, 0, 0, 0, 0, 0, 0])?;
                let region = self.makes_slot(p, call::REGION_CREATE, region)?;
                self.makes(p, call::REGION_ATTACH, [region, MEMORY, abi::NO_SLOT, 0, 1, 0, 0, 0])?;
                let page = (seed >> 16) % 8;
                self.makes(p, call::REGION_MAP, [region, page, 0, seed >> 24 & 1, 1, abi::access::READ_WRITE, 0, 0])?;
                // The same memory beside the region, and how the child is.
                let beside = USER_BASE as u64 + (16 + (seed >> 48) % 16) * 4096;
                self.finishes(p, call::MAP_INTO, [child, MEMORY, beside, abi::access::READ_WRITE, 0, 0, 0, 0])?;
                self.makes(p, call::DOMAIN_INFO, [child, 0, 0, 0, 0, 0, 0, 0])?;
                if seed & 1 << 32 != 0 {
                    self.makes(p, call::REGION_UNMAP, [region, page, 1, 0, 0, 0, 0, 0])?;
                    self.makes(p, call::FAULT_HANDLER, [child, 0, 0, 0, 0, 0, 0, 0])?;
                    self.makes(p, call::DOMAIN_END, [child, 0, 0, 0, 0, 0, 0, 0])?;
                }
            }
            // A thread on a context with a budget.
            3 => {
                let context = self.makes_object(p, abi::kind::CONTEXT)?;
                let set = [context, abi::sched::RESERVATION, NONE, abi::sched::BUDGET_MIN_NS, 100_000_000, 0, 0, 0];
                self.makes(p, call::CONTEXT_SET, set)?;
                let thread = [budget, abi::NO_SLOT, 0, 0, 0, 0, 0, 0];
                // One that no core holds is stopped at once.
                let stopped = self.makes_slot(p, call::THREAD_CREATE, thread)?;
                self.makes(p, call::THREAD_STOP, [stopped, 0, 0, 0, 0, 0, 0, 0])?;
                let thread = self.makes_slot(p, call::THREAD_CREATE, thread)?;
                self.makes(p, call::CONTEXT_BIND, [context, thread, 0, 0, 0, 0, 0, 0])?;
                self.makes(p, call::CONTEXT_NOTIFY, [context, 2, 1, 0, 0, 0, 0, 0])?;
                self.makes(p, call::CONTEXT_INFO, [context, 0, 0, 0, 0, 0, 0, 0])?;
                let entry = USER_BASE as u64 + 0x40;
                self.makes(p, call::THREAD_START, [thread, entry, entry + 0x1000, 0, 0, 0, 0, 0])?;
                if seed & 8 == 0 {
                    let domain = self.scheduler.domain_of(p);
                    let mut all = self.processes.iter().copied();
                    let started = all.find(|&t| t != p && self.ready(t) && self.scheduler.domain_of(t) == domain)?;
                    self.makes(started, call::THREAD_EXIT, [0; WORDS]);
                }
            }
            // A budget with something on it, destroyed a step at a time: at
            // once, or the rest of its steps as the thread is picked again.
            4 => {
                let sub = self.makes_slot(p, call::SPLIT, [BUDGET_SLOT, 8 + (seed >> 8) % 8, 0, 0, 0, 0, 0, 0])?;
                self.makes_slot(p, call::ALLOCATE, [sub, 1 + (seed >> 16) % 4, 0, 0, 0, 0, 0, 0])?;
                let destroy = [sub, 0, 0, 0, 0, 0, 0, 0];
                if seed & 8 == 0 {
                    self.finishes(p, call::DESTROY, destroy)?;
                } else {
                    self.makes(p, call::DESTROY, destroy);
                }
            }
            // A call from another program, received and answered.
            5 => {
                let domain = self.scheduler.domain_of(p);
                let mut others = self.processes.iter().copied();
                let caller = others.find(|&t| self.ready(t) && self.scheduler.domain_of(t) != domain)?;
                self.makes(caller, call::CALL, [0, 0, NONE, NONE, 0, 0, 0, 0]);
                self.makes(p, call::RECEIVE, [1 << 16, 0, NONE, 0, 0, 0, 0, 0])?;
                // Another that waits to be heard is taken with the answer.
                let mut others = self.processes.iter().copied();
                let next = others.find(|&t| t != caller && self.ready(t) && self.scheduler.domain_of(t) != domain);
                if let Some(next) = next
                    && seed & 8 != 0
                {
                    self.makes(next, call::SEND, [0, 0, NONE, NONE, 0, 0, 0, 0]);
                    self.makes(p, call::REPLY_RECEIVE, [1 << 16, 0, NONE, 0, 0, 0, 0, 0])?;
                } else {
                    self.makes(p, call::REPLY, [1, 0, NONE, 0, 0, 0, 0, 0])?;
                }
            }
            // The time, a notification, and a line that interrupts.
            6 => {
                let wall = abi::time::EARLIEST + (seed >> 8) % (1 << 50);
                self.makes(p, call::TIME_SET, [CLOCK, wall, 0, 0, 0, 0, 0, 0])?;
                self.makes(p, call::TIME_READ, [CLOCK, 0, 0, 0, 0, 0, 0, 0])?;
                let from = [CLOCK, wall, abi::time::source::SET, (seed >> 16) % (1 << 30), 0, 0, 0, 0];
                self.makes(p, call::TIME_SET_FROM, from)?;
                self.makes(p, call::SIGNAL, [2, 0, 0, 0, 0, 0, 0, 0])?;
                self.makes(p, call::WAIT, [2, 0, 0, 0, 0, 0, 0, 0])?;
                let line = [CONTROL, u64::from(LINES.start) + (seed >> 4) % 4, 0, 0, 0, 0, 0, 0];
                let line = self.makes_slot(p, call::INTERRUPT_CREATE, line)?;
                self.makes(p, call::INTERRUPT_BIND, [line, 2, 1, 0, 0, 0, 0, 0])?;
                self.makes(p, call::INTERRUPT_ACK, [line, 0, 0, 0, 0, 0, 0, 0])?;
            }
            // The serial port the kernel's log goes to, a range in a range,
            // bytes from a generator nobody seeded, or the program did, a
            // text of the program's own memory, and where its faults go on.
            _ => {
                let base = USER_BASE as u64;
                self.makes(p, call::PRINT, [PRINT, base, (seed >> 40) % 65, 0, 0, 0, 0, 0])?;
                self.makes(p, call::RECOVER, [base, base + 0x80, base + 0x80, 0, 0, 0, 0, 0])?;
                let range = self.makes_slot(p, call::RANGE_CREATE, [budget, 8, 32, 1, 0, 0, 0, 0])?;
                self.makes_slot(p, call::RANGE_DERIVE, [range, 8 + (seed >> 8) % 16, 1 + (seed >> 16) % 16, 1, 0, 0, 0, 0])?;
                self.makes(p, call::RANGE_INFO, [range, 0, 0, 0, 0, 0, 0, 0])?;
                let credit = (seed >> 24) % 257;
                self.makes(p, call::ENTROPY_ADD, [ENTROPY, 32 | credit << abi::entropy::CREDIT_SHIFT, seed, 0, 0, 0, 0, 0])?;
                self.makes(p, call::ENTROPY_READ, [ENTROPY, abi::entropy::ALLOW_WEAK, 0, 0, 0, 0, 0, 0])?;
                let (first, count) = COM_PORTS[0];
                let port = [CONTROL, u64::from(first), u64::from(count), 0, 0, 0, 0, 0];
                let port = self.makes_slot(p, call::PORTS_CREATE, port)?;
                self.makes(p, call::CONSOLE_WRITE, [port, (seed >> 32) % 17, 0x0a61_6263, 0, 0, 0, 0, 0])?;
            }
        }
        Some(())
    }

    fn woken(&mut self, run: Run<FakeContext>) {
        assert_eq!(self.scheduler.state(run.thread), State::Ready);
        let Some(result) = run.context.result else {
            // A thread just started, or one a fault handler resumed: one to
            // make calls, on core 1.
            if !self.processes.contains(&run.thread) {
                self.processes.push(run.thread);
            }
            // What the last thread of this slot asked is never answered.
            self.unanswered.remove(&run.thread);
            assert!(self.scheduler.admit(run.id(), 1).is_some());
            return;
        };
        assert!(result[0] <= status::NOT_ADMITTED, "woken with status {}", result[0]);
        if let Some(number) = self.unanswered.remove(&run.thread) {
            note(actions::made(number), Some(result[0]));
        }
        if result[0] == status::OK {
            self.woken_words.set(self.woken_words.get() | result[1]);
        }
    }

    fn collect(&mut self) {
        for run in self.world.take_runs() {
            self.woken(run);
        }
    }

    /// A device interrupts, whether or not its line is unmasked.
    fn interrupt(&mut self, line: u32) {
        self.scheduler.interrupt(line);
        self.collect();
    }

    fn advance(&mut self, nanoseconds: u64) {
        self.world.advance(nanoseconds);
        for (thread, epoch) in self.world.take_due() {
            self.scheduler.timeout(thread, epoch);
        }
        // Threads set aside out of CPU budget whose next period has begun
        // are put back, by whichever core's time has come.
        for core in 0..2 {
            self.scheduler.replenish(core, self.world.now());
        }
        self.collect();
    }

    /// Whether thread `p` is set aside out of CPU budget: no core holds it
    /// and it makes no call until `replenish`, an unbind or a new budget
    /// queues it.
    fn set_aside(&self, p: usize) -> bool {
        // Of the account it runs on, which a loan makes another's.
        self.scheduler.account_of(self.scheduler.account_run_on(p)).is_throttled()
    }

    /// Thread `p`, which makes the next call, has run for `ns`, as its core
    /// would count: charged to its context's budget, and if that is used up
    /// the core gives it up. True if it was set aside.
    fn ran(&mut self, p: usize, ns: u64) -> bool {
        let id = self.scheduler.id(p);
        let now = self.world.now();
        if self.scheduler.charge(id, now, ns) > now {
            return false;
        }
        let run = Run {
            thread: p,
            generation: id.generation,
            domain: self.scheduler.domain_of(p),
            root: 0,
            context: FakeContext {
                entry: USER_BASE + 0x40,
                stack: USER_BASE + 0x1000,
                argument: USER_BASE + 0x5000,
                result: None,
            },
        };
        if !self.scheduler.let_go(run) {
            self.collect();
            return true;
        }
        match self.scheduler.yielded(id, 1) {
            Yielded::Throttled => {
                self.collect();
                true
            }
            // With budget after all (a new period began): taken up again.
            Yielded::Queue { .. } => {
                assert!(self.scheduler.admit(id, 1).is_some());
                false
            }
        }
    }

    /// A slot of process `p` that holds a capability of `kind`, chosen by
    /// `seed`, if it has any.
    fn held(&self, p: usize, kind: Kind, seed: u64) -> Option<u64> {
        let domain = self.scheduler.domain_of(p);
        let held: Vec<u64> = (0..SLOTS as u64)
            .filter(|&slot| {
                self.scheduler
                    .capability_of(domain, slot)
                    .is_some_and(|c| c.kind == kind)
            })
            .collect();
        (!held.is_empty()).then(|| held[seed as usize % held.len()])
    }

    /// As `held`, a capability to an object that `wanted` is true of: many
    /// kinds are `Kind::Other`.
    fn named(&self, p: usize, seed: u64, wanted: fn(&Object<Fake>) -> bool) -> Option<u64> {
        let domain = self.scheduler.domain_of(p);
        let all = (0..SLOTS as u64).filter_map(|slot| Some((slot, self.scheduler.capability_of(domain, slot)?)));
        let all: Vec<(u64, ObjectId)> = all.map(|(slot, c)| (slot, c.object)).collect();
        let global = self.scheduler.global();
        let held: Vec<u64> = (all.iter())
            .filter(|(_, object)| global.objects.get(*object).is_some_and(wanted))
            .map(|&(slot, _)| slot)
            .collect();
        (!held.is_empty()).then(|| held[seed as usize % held.len()])
    }

    /// A way to access memory, mostly one there is.
    fn access(&self, seed: u64, other: u64) -> u64 {
        let access = [
            abi::access::READ_WRITE,
            abi::access::READ_ONLY,
            abi::access::READ_EXECUTE,
            other,
        ];
        access[seed as usize % access.len()]
    }

    /// Has process `q` make call `number` on another core inside the next
    /// `ALLOCATE` window, if there is one and it can then. Not an IPC call,
    /// which might switch threads, nor one that makes a budget the accounts
    /// would have to learn of. `ALLOCATE` and `CREATE` made here enter the world
    /// lock shared, as another core's would beside the first one's step, and
    /// every other call of the table exclusively.
    fn in_window(&self, q: usize, number: u64, args: [u64; WORDS]) {
        let skipped = [
            call::CALL,
            call::SEND,
            call::RECEIVE,
            call::REPLY,
            call::REPLY_RECEIVE,
            call::SIGNAL,
            call::WAIT,
            call::SPLIT,
        ];
        if skipped.contains(&number) {
            return;
        }
        let s = self.scheduler.clone();
        let caller = self.caller.clone();
        self.world.in_next_window(move || {
            // Not the thread whose `ALLOCATE` this is: it is on a core, in it.
            if q == caller.get() {
                return;
            }
            if !s.alive(q) || s.state(q) != State::Ready || s.is_working(s.id(q)) {
                return;
            }
            let id = s.id(q);
            let event = Event::Syscall { number, args };
            // It is in the middle of nothing: the caller is on core 0.
            if let After::Stop = s.finish(id, FakeContext::default(), event, 1) {
                assert!(s.park(id).is_none());
            }
        });
    }

    /// Chooses the destination slot of a call that makes a capability in `p`'s
    /// table: usually the lowest free one, so that runs go on, and now and then
    /// any slot, or one past the table, which the kernel must refuse without a
    /// trace.
    fn place(&self, p: usize, number: u64, args: &mut [u64; WORDS]) {
        let Some(word) = abi::destination_word(number) else {
            return;
        };
        if !self.scheduler.alive(p) {
            return;
        }
        if (args[5] >> 30) & 3 == 0 {
            args[word] %= SLOTS as u64 + 1;
            return;
        }
        let domain = self.scheduler.domain_of(p);
        let free = |&slot: &u64| self.scheduler.capability_of(domain, slot).is_none();
        // One in three from the top, where the user library takes from, so that
        // the places above the budget's are used in every run.
        let found = if (args[5] >> 30) & 3 == 1 {
            (0..SLOTS as u64).rev().find(free)
        } else {
            (0..SLOTS as u64).find(free)
        };
        args[word] = found.unwrap_or(args[word] % SLOTS as u64);
    }

    /// Points the arguments of a call on domains at things `p` holds.
    fn aim(&self, p: usize, number: u64, args: &mut [u64; WORDS]) {
        if !self.scheduler.alive(p) {
            return;
        }
        let seed = args[5];
        let child = self.held(p, Kind::Domain, seed);
        match number {
            call::DOMAIN_CREATE => args[0] = BUDGET_SLOT,
            // A budget it split, and now and then anything else it holds.
            call::DESTROY => args[0] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[0]),
            call::DOMAIN_GIVE => {
                args[0] = child.unwrap_or(args[0]);
                args[1] %= SLOTS as u64;
                args[2] %= SLOTS as u64 + 1;
                args[4] %= 3;
            }
            call::MAP_INTO => {
                args[0] = child.unwrap_or(args[0]);
                // Memory and budgets are both `Other`: either may be named.
                args[1] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[1]);
                args[2] = USER_BASE as u64 + (args[2] % 64) * 4096;
                let access = [
                    abi::access::READ_ONLY,
                    abi::access::READ_WRITE,
                    abi::access::READ_EXECUTE,
                    args[3],
                ];
                args[3] = access[(seed >> 16) as usize % access.len()];
            }
            call::DOMAIN_END | call::DOMAIN_INFO => args[0] = child.unwrap_or(args[0]),
            call::DOMAIN_NOTIFY => {
                args[0] = child.unwrap_or(args[0]);
                args[1] = if seed & 3 == 0 {
                    abi::NONE
                } else {
                    self.held(p, Kind::Notification, seed >> 16).unwrap_or(args[1])
                };
                args[2] %= 9;
            }
            // A context it made, if it did, and sensible values.
            call::CREATE if seed & 1 == 0 => {
                args[3] = 0;
                args[0] = BUDGET_SLOT;
                args[1] = abi::kind::CONTEXT;
            }
            call::CONTEXT_SET => {
                args[0] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[0]);
                // A reservation (0) as often as a level of the band.
                args[1] %= abi::sched::LEVELS + 2;
                if seed & 0x80 != 0 {
                    args[1] = abi::sched::RESERVATION;
                }
                args[2] = [0, abi::NONE, args[2]][seed as usize % 3];
                // A budget and a period, mostly ones that can be: short, so
                // that the little time that passes here uses them up.
                // The words it does not use, which must be 0, mostly are.
                if seed % 16 != 0 {
                    args[5..8].fill(0);
                }
                if seed & 0x30 != 0 {
                    args[3] = abi::sched::BUDGET_MIN_NS + args[3] % 300_000;
                    args[4] = abi::sched::PERIOD_MIN_NS + args[4] % 2_000_000;
                } else if seed & 0x40 != 0 {
                    (args[3], args[4]) = (0, 0);
                }
            }
            call::CONTEXT_NOTIFY => {
                if seed % 16 != 0 {
                    args[3] = 0;
                }
                args[0] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[0]);
                args[1] = if seed & 3 == 0 {
                    abi::NONE
                } else {
                    self.held(p, Kind::Notification, seed >> 16).unwrap_or(args[1])
                };
                args[2] %= 9;
            }
            call::CONTEXT_INFO => {
                if seed % 16 != 0 {
                    args[1] = 0;
                }
                args[0] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[0]);
            }
            call::CONTEXT_BIND => {
                if seed % 16 != 0 {
                    args[2] = 0;
                }
                args[0] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[0]);
                let thread = self.held(p, Kind::Thread, seed >> 16);
                args[1] = if seed & 3 == 0 {
                    abi::NONE
                } else {
                    thread.unwrap_or(args[1])
                };
            }
            call::DOMAIN_CEILING => {
                if seed % 16 != 0 {
                    args[3] = 0;
                }
                args[0] = child.unwrap_or(args[0]);
                args[1] %= abi::sched::LEVELS + 2;
                // A share: none, some, or more than there is.
                args[2] = [0, 150_000, 600_000, args[2]][(seed >> 4) as usize % 4];
            }
            call::THREAD_CREATE => {
                args[0] = BUDGET_SLOT;
                args[1] = match child {
                    Some(child) if seed & 1 == 0 => child,
                    _ => abi::NO_SLOT,
                };
            }
            call::THREAD_START => args[0] = self.held(p, Kind::Thread, seed).unwrap_or(args[0]),
            call::FAULT_HANDLER => {
                let thread = self.held(p, Kind::Thread, seed >> 8);
                let target = if seed & 1 == 0 { child } else { thread };
                args[0] = target.or(child).unwrap_or(args[0]);
                if seed & 6 != 0 {
                    args[1] = self.held(p, Kind::Endpoint, seed >> 16).unwrap_or(args[1]);
                }
                args[2] %= 3;
            }
            // Answers a fault handler gives, and some it must not.
            call::REPLY | call::REPLY_RECEIVE => {
                let reply = self.held(p, Kind::Reply, seed >> 8).unwrap_or(args[0]);
                if number == call::REPLY {
                    args[0] = reply;
                } else {
                    let endpoint = self.held(p, Kind::Endpoint, seed >> 16).unwrap_or(args[0]);
                    args[0] = endpoint | reply << 16;
                    args[3] = 0;
                }
                args[1] %= 5;
                args[2] = u64::MAX;
                args[4] = [0, USER_BASE as u64 + 0x80, args[4]][(seed >> 24) as usize % 3];
                if seed & 1 == 0 {
                    args[5..].fill(0);
                }
            }
            // Moves something a thread may wait on to whoever receives, and
            // the receives that have room for it.
            call::CALL | call::SEND if seed & 7 == 7 => {
                args[0] = self.held(p, Kind::Endpoint, seed >> 8).unwrap_or(args[0]);
                args[1] = abi::info::MOVE;
                let kind = if seed & 8 == 0 { Kind::Notification } else { Kind::Endpoint };
                args[2] = self.held(p, kind, seed >> 16).unwrap_or(2) | !0xffff;
                args[3] = u64::MAX;
            }
            call::RECEIVE if seed & 7 == 7 => {
                let endpoint = self.held(p, Kind::Endpoint, seed >> 8).unwrap_or(args[0]);
                let reply = self.held(p, Kind::Reply, seed >> 16).unwrap_or(args[1]);
                let domain = self.scheduler.domain_of(p);
                let free = (0..SLOTS as u64).find(|&slot| self.scheduler.capability_of(domain, slot).is_none());
                args[0] = endpoint
                    | reply << 16
                    | 1 << abi::ACCEPT_SHIFT
                    | free.unwrap_or(0) << abi::RECEIVE_BASE_SHIFT;
                args[2] = u64::MAX;
                args[3] = u64::MAX;
            }
            // Objects of its own, which go with their last capability: the
            // ones it started with the kernel keeps.
            call::CREATE if seed & 7 == 7 => {
                args[0] = BUDGET_SLOT;
                args[1] = if seed & 8 == 0 { abi::kind::NOTIFICATION } else { abi::kind::ENDPOINT };
                args[3] = 0;
            }
            call::WAIT if seed & 1 != 0 => {
                args[0] = self.held(p, Kind::Notification, seed >> 8).unwrap_or(args[0]);
                args[1] = 0;
                args[3] = u64::MAX;
            }
            // Calls and receives on an endpoint it holds, the donating one
            // among them, with no deadline as often as not.
            call::CALL | call::SEND if seed & 1 == 0 => {
                args[0] = self.held(p, Kind::Endpoint, seed >> 8).unwrap_or(args[0]);
                args[2] = u64::MAX;
                if seed & 6 != 0 {
                    args[3] = u64::MAX;
                }
            }
            call::RECEIVE if seed & 1 == 0 => {
                let endpoint = self.held(p, Kind::Endpoint, seed >> 8).unwrap_or(args[0]);
                let reply = self.held(p, Kind::Reply, seed >> 16).unwrap_or(args[1]);
                args[0] = endpoint | reply << 16;
                args[2] = u64::MAX;
                args[3] = u64::MAX;
            }
            call::REPLY_INFO => args[0] = self.held(p, Kind::Reply, seed >> 8).unwrap_or(args[0]),
            call::CREATE if seed & 7 == 3 => {
                args[0] = BUDGET_SLOT;
                args[1] = abi::kind::ENDPOINT;
                args[3] = abi::endpoint::DONATING;
            }
            // The device control is in slot 4; a few devices, so that claims
            // collide.
            call::DEVICE_MEMORY => {
                args[0] = CONTROL;
                args[1] = DEVICE_BASE as u64 + (seed % (DEVICE_PAGES as u64 + 1)) * 4096;
                args[2] = 1 + (seed >> 8) % 3;
            }
            call::INTERRUPT_CREATE => {
                args[0] = CONTROL;
                args[1] = u64::from(LINES.start) + seed % 4;
            }
            call::PORTS_CREATE => {
                args[0] = CONTROL;
                let (first, count) = COM_PORTS[seed as usize % COM_PORTS.len()];
                args[1] = u64::from(first) + (seed >> 8) % 3;
                args[2] = (seed >> 16) % u64::from(count);
            }
            // PCI functions and DMA: a few functions, spaces and addresses,
            // so that claims, attachments and windows collide.
            call::PCI_INFO => {
                args[0] = CONTROL;
                args[1] %= 6;
                args[2] %= 7;
                args[3] %= 6;
            }
            call::PCI_CLAIM => {
                args[0] = CONTROL;
                args[1] = u64::from(FUNCTIONS[seed as usize % FUNCTIONS.len()]);
                if seed & 0x40 == 0 {
                    args[3] = abi::dma::accept::SHARED;
                }
            }
            call::DMA_CREATE if seed & 3 != 0 => args[0] = BUDGET_SLOT,
            call::DMA_ATTACH => {
                // Now and then the group has changed, or the function's path.
                if seed & 0x70 == 0x70 {
                    fake_dma::with(|iommu| iommu.groups[0].disturbed = true);
                }
                if seed & 0x70 == 0x60 {
                    fake_dma::with(|iommu| iommu.changed.insert(FUNCTIONS[seed as usize % FUNCTIONS.len()]));
                }
                args[0] = self.held(p, Kind::Dma, seed).unwrap_or(args[0]);
                args[1] = self.held(p, Kind::Function, seed >> 8).unwrap_or(args[1]);
            }
            call::DMA_MAP => {
                args[0] = self.held(p, Kind::Dma, seed).unwrap_or(args[0]);
                args[1] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[1]);
                args[2] = device_address(seed >> 16);
                args[3] = if seed & 1 << 40 == 0 { 3 } else { args[3] % 5 };
            }
            call::DMA_UNMAP => {
                args[0] = self.held(p, Kind::Dma, seed).unwrap_or(args[0]);
                args[1] = device_address(seed >> 16);
            }
            call::DMA_INFO => args[0] = self.held(p, Kind::Function, seed).unwrap_or(args[0]),
            call::DMA_PHYSICAL => {
                args[0] = self.held(p, Kind::Function, seed).unwrap_or(args[0]);
                args[1] = self.held(p, Kind::Other, seed >> 8).unwrap_or(args[1]);
                args[2] %= 9;
            }
            call::INTERRUPT_BIND => {
                args[0] = self.held(p, Kind::Interrupt, seed).unwrap_or(args[0]);
                args[1] = 2;
                args[2] %= 4;
            }
            call::INTERRUPT_ACK => {
                args[0] = self.held(p, Kind::Interrupt, seed).unwrap_or(args[0]);
            }
            call::MAP => {
                if seed & 1 == 0 {
                    args[0] = self.held(p, Kind::DeviceMemory, seed >> 8).unwrap_or(args[0]);
                    args[1] = USER_BASE as u64 + (args[1] % 64) * 4096;
                }
                // An unmap notice: a notification it holds, mostly, and a
                // few bits, a badge's or not.
                if seed & 6 != 0 {
                    args[2] = self.held(p, Kind::Notification, seed >> 16).unwrap_or(args[2]);
                    args[3] = [1, 4, 1 << 63, args[3]][(seed >> 24) as usize % 4];
                }
            }
            // Regions of a child, around where its threads fault, with memory
            // and an endpoint for a pager.
            call::REGION_CREATE => {
                args[0] = child.unwrap_or(args[0]);
                args[1] = USER_BASE as u64 + (args[1] % 8) * 4096;
                args[2] = 1 + args[2] % 8;
                args[3] = self.access(seed >> 8, args[3]);
                args[4] = [u64::MAX, 100_000, 0, args[4]][(seed >> 16) as usize % 4];
            }
            call::REGION_ATTACH => {
                args[0] = self.named(p, seed, is_region).unwrap_or(args[0]);
                args[1] = self.named(p, seed >> 8, is_memory).unwrap_or(args[1]);
                args[2] = if seed & 1 << 20 == 0 { abi::NO_SLOT } else { args[1] };
                args[3] = self.held(p, Kind::Endpoint, seed >> 16).unwrap_or(args[3]);
                args[4] %= 3;
            }
            call::REGION_MAP => {
                args[0] = self.named(p, seed, is_region).unwrap_or(args[0]);
                args[1] %= 8;
                args[2] = seed >> 8 & 1;
                args[3] %= 3;
                args[4] = 1 + args[4] % 3;
                args[5] = self.access(seed >> 16, args[5]);
            }
            call::REGION_UNMAP => {
                args[0] = self.named(p, seed, is_region).unwrap_or(args[0]);
                args[1] %= 8;
                args[2] = 1 + args[2] % 4;
            }
            call::RANGE_CREATE | call::RANGE_DERIVE => {
                args[0] = if number == call::RANGE_CREATE {
                    BUDGET_SLOT
                } else {
                    self.named(p, seed, is_range).unwrap_or(args[0])
                };
                args[1] %= 64;
                args[2] = 1 + args[2] % 64;
                args[3] %= 3;
            }
            call::RANGE_INFO => args[0] = self.named(p, seed, is_range).unwrap_or(args[0]),
            call::MESSAGE => {
                args[0] = self.held(p, Kind::Function, seed).unwrap_or(args[0]);
                args[2] %= 3;
            }
            // Its print capability, and text in its one page or past it.
            call::PRINT => {
                args[0] = 8;
                args[1] = USER_BASE as u64 + args[1] % 5000;
                args[2] %= 300;
            }
            call::LIMITS => {
                args[0] = self.named(p, seed, is_budget).unwrap_or(args[0]);
                args[1] = seed >> 8 & 1;
                args[2] %= 4;
                args[3] %= 6;
                args[4] %= 3;
                args[5..].fill(0);
            }
            call::ENTROPY_READ => {
                args[0] = ENTROPY;
                args[1] %= 3;
            }
            call::ENTROPY_ADD => {
                args[0] = ENTROPY;
                args[1] = 32 | (seed % 258) << abi::entropy::CREDIT_SHIFT;
                args[6..].fill(0);
            }
            call::TIME_SET => {
                args[0] = 6;
                args[1] = abi::time::EARLIEST + args[1] % (1 << 60);
            }
            call::TIME_SET_FROM => {
                args[0] = 6;
                args[1] = if seed & 7 == 0 { 0 } else { abi::time::EARLIEST + args[1] % (1 << 60) };
                args[2] = (seed >> 8) % 9;
                args[3] %= 1 << 40;
                args[4] = [0, 1, 2000, 2060, args[4]][(seed >> 16) as usize % 5];
                args[5..].fill(0);
            }
            // A range around where the faults of `event` are taken, or
            // beside it, a place to go on at, and now and then none.
            call::RECOVER => {
                let base = USER_BASE as u64;
                args[0] = base + [0, 0x40, 0x41, 0x80][seed as usize % 4];
                args[1] = args[0] + [1, 0x40, 0x1000, 0][(seed >> 8) as usize % 4];
                args[2] = [base + 0x80, base, args[2]][(seed >> 16) as usize % 3];
                if seed & 7 << 24 == 0 {
                    args[..3].fill(0);
                }
            }
            _ => {}
        }
    }

    /// The oracle for unmap notices (`docs/ipc.md` 4.15): a finished mapping
    /// with a notice that was there at the last check and is not now has
    /// been removed, by whatever it was, and its bits were given: they are
    /// pending in its notification, or a waiter was woken with them. A
    /// notification that has itself gone is owed nothing. (No `WAIT` runs
    /// between two checks beside a removal: a wait is a whole operation,
    /// and is not among the calls made in an `ALLOCATE` window.)
    fn check_notices(&self) {
        let mut now = Vec::new();
        for d in 0..MAX_DOMAINS {
            for (address, notice, bits) in self.scheduler.notices(d) {
                now.push((d, address, notice, bits));
            }
        }
        let woken = self.woken_words.replace(0);
        for gone in self.notices.borrow().iter().filter(|was| !now.contains(was)) {
            let &(d, address, notice, bits) = gone;
            if self.scheduler.global().objects.get(notice).is_none() {
                continue;
            }
            let pending = self.scheduler.notification_bits(notice);
            assert!(
                bits & !(pending | woken) == 0,
                "the mapping at {address:#x} of domain {d} went without its notice: \
                 bits {bits:#x}, pending {pending:#x}, woken with {woken:#x}"
            );
        }
        *self.notices.borrow_mut() = now;
    }

    /// What `Rig::check` of the unit tests checks.
    fn check(&self) {
        self.scheduler.check_waits();
        self.scheduler.check_loans();
        self.check_notices();
        // Charged for an `ALLOCATE` in progress, not yet taken.
        let ahead = self.scheduler.charged_ahead();
        let global = self.scheduler.global();
        for (d, domain) in global.domains.iter().enumerate() {
            let Some(domain) = domain else { continue };
            let guard = self.scheduler.memory(d);
            let memory = guard.get(&domain.memory);
            let owed = memory.space.table_count() + domain.records.pages() + memory.region_frames();
            assert_eq!(memory.charged, owed);
        }
        let mut paid = -(ahead as isize);
        let mut chunks = 0usize;
        let mut budgets: Vec<_> = self.budgets.to_vec();
        budgets.sort_unstable_by_key(|id| (id.index(), id.generation()));
        budgets.dedup();
        for id in budgets {
            if let Some(Account {
                left,
                total,
                parent,
                ..
            }) = global.objects.get(id).and_then(Object::account)
            {
                assert!(left <= total, "a budget holds more than it was given");
                paid += (total - left) as isize;
                if parent.is_some() {
                    paid -= total as isize;
                }
                chunks += global.objects.chunks_paid_by(id);
            }
        }
        let kernel = global.objects.frames_used() - chunks;
        assert_eq!(
            self.before - self.world.free_count() - self.world.kernel_free_count(),
            paid as usize + kernel + self.kernel_frames,
            "frames in use differ from what budgets paid for"
        );
    }
}

fn is_region(object: &Object<Fake>) -> bool {
    matches!(object, Object::Region { .. })
}

fn is_memory(object: &Object<Fake>) -> bool {
    matches!(object, Object::Memory { .. })
}

fn is_range(object: &Object<Fake>) -> bool {
    matches!(object, Object::Range { .. })
}

fn is_budget(object: &Object<Fake>) -> bool {
    matches!(object, Object::Budget { .. })
}

/// The PCI functions of the machine: 00:03.0 to 00:06.0.
const FUNCTIONS: [u32; 4] = [3 << 3, 4 << 3, 5 << 3, 6 << 3];

/// One of a few device addresses, close enough for windows to overlap, and
/// on both sides of a last-level table and of a gigabyte.
fn device_address(seed: u64) -> u64 {
    let base = [0, 0x1f_8000, 0x3fff_c000, 0x7f_ffff_0000][(seed & 3) as usize];
    base + ((seed >> 2) % 12) * 4096
}

fn argument(u: &mut Unstructured) -> u64 {
    match u.arbitrary::<u8>().unwrap_or(0) % 5 {
        0 => AWKWARD[u.arbitrary::<u8>().unwrap_or(0) as usize % AWKWARD.len()],
        // A slot, or a small count.
        1 | 2 => u.arbitrary::<u8>().unwrap_or(0) as u64 % 40,
        // Somewhere in program memory, page aligned.
        3 => USER_BASE as u64 + ((u.arbitrary::<u32>().unwrap_or(0) as u64) << 12 & ((1 << 39) - 1)),
        _ => u.arbitrary::<u64>().unwrap_or(0),
    }
}

/// The bits of a chain's seed that say which of two ways it goes (`chain`).
const OTHER_WAY: u64 = 1 << 32 | 1 << 3;

/// The long input that eight bytes stand for: about a hundred operations with
/// all their arguments. libFuzzer grows its inputs slowly, and the missing end
/// of a short one reads as zeros, so without these the calls that need
/// others made first (a claim, a space, an attachment, a window) hardly succeed.
fn long(seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut next = || {
        // SplitMix64.
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    (0..512).flat_map(|_| next().to_le_bytes()).collect()
}

fuzz_target!(|data: &[u8]| {
    let longer = <[u8; 8]>::try_from(data).ok().map(|seed| long(u64::from_le_bytes(seed)));
    let mut u = Unstructured::new(longer.as_deref().unwrap_or(data));
    static CHECKED: std::sync::Once = std::sync::Once::new();
    CHECKED.call_once(actions::check);
    let mut d = Driver::new();
    assert!(PROCESSES <= MAX_DOMAINS);
    d.check();
    // Eight bytes begin with a chain, which the last byte chooses, on a system
    // where nothing was done yet, so that the eight in the corpus between them do
    // every chain with success whatever the night's luck; then again, going
    // the other way where it can.
    if let Ok(seed) = <[u8; 8]>::try_from(data) {
        let seed = u64::from_be_bytes(seed);
        for seed in [seed, seed ^ OTHER_WAY] {
            let p = d.processes[0];
            if d.ready(p) {
                d.chain(p, seed);
                d.collect();
                d.check();
            }
        }
        // And what is in no chain: the calls that do not exist, and one of
        // the eight meetings, to its end.
        let p = d.processes[0];
        for number in actions::no_calls() {
            d.makes(p, number, [0; WORDS]);
        }
        if d.ready(p) {
            let whole = d.meet(p, seed & 7 | 0x18).is_some();
            note(Action::Meet, Some(if whole { status::OK } else { status::INVALID }));
            d.check();
        }
    }
    while !u.is_empty() {
        let who = u.arbitrary::<u8>().unwrap_or(0) as usize % d.processes.len();
        let p = d.processes[who];
        let action = actions::of(u.arbitrary::<u8>().unwrap_or(0));
        let mode = u.arbitrary::<u8>().unwrap_or(0);
        let mut args = [0u64; WORDS];
        for arg in args.iter_mut() {
            *arg = argument(&mut u);
        }
        // Most calls start with a slot: name one the process holds, often.
        match mode & 3 {
            0 => {}
            1 => args[0] = 31,
            _ => args[0] = (mode >> 2) as u64 % 5,
        }
        if mode & 0x20 != 0 {
            // Small counts get further than huge ones.
            args[1] = args[1] % 600;
        }
        if mode & 0x40 != 0 {
            // Time passes, and deadlines fall due.
            d.advance(args[7] % 200_000);
            d.check();
        }
        if action == Action::Access {
            // A device asks for memory: what it reaches is cached by the
            // IOMMU's model, and checked against the windows from here on.
            let function = FUNCTIONS[args[6] as usize % FUNCTIONS.len()];
            // With success once it reaches memory, through a window.
            let reached = fake_dma::device_access(function, device_address(args[5]), mode & 1 != 0);
            note(action, Some(if reached.is_some() { status::OK } else { status::BAD_ADDRESS }));
            d.check();
            continue;
        }
        if action == Action::Interrupt {
            note(action, Some(status::OK));
            d.interrupt(LINES.start + (args[6] % 4) as u32);
            d.check();
            continue;
        }
        if !d.scheduler.alive(p) || d.scheduler.state(p) != State::Ready || d.set_aside(p) {
            continue;
        }
        // One in the middle of a `DESTROY` has no program to run: it takes
        // its next step, after the other cores have come back, or not.
        if d.scheduler.is_working(d.scheduler.id(p)) {
            if mode & 1 == 0 {
                for &t in &d.processes {
                    if t != p {
                        d.scheduler.interrupted(d.scheduler.id(t));
                    }
                }
                d.collect();
            }
            if d.scheduler.alive(p) && d.scheduler.is_working(d.scheduler.id(p)) {
                let q = d.processes[args[6] as usize % d.processes.len()];
                if d.scheduler.alive(q) && q != p {
                    let other = actions::other_call(args[7]);
                    let mut theirs = args;
                    theirs[0] = if mode & 4 == 0 { BUDGET_SLOT } else { args[5] % 8 };
                    d.aim(q, other, &mut theirs);
                    d.place(q, other, &mut theirs);
                    d.in_window(q, other, theirs);
                }
                d.event(p, Event::Work);
            }
            d.check();
            continue;
        }
        let (fault, number) = match action {
            Action::Call(number) | Action::NoCall(number) => (false, number),
            Action::Fault => (true, u64::MAX),
            Action::Meet => {
                let whole = d.meet(p, args[5]).is_some();
                note(action, Some(if whole { status::OK } else { status::INVALID }));
                d.check();
                continue;
            }
            Action::Chain => {
                d.chain(p, args[5]);
                d.check();
                continue;
            }
            Action::Access | Action::Interrupt => unreachable!("done above"),
        };
        // The calls on domains get nowhere with random slots: often name a
        // domain and a memory object the process holds, and sensible values.
        if mode & 0x08 != 0 {
            d.aim(p, number, &mut args);
        }
        // It ran before it called, and its budget, if it has one, may be
        // used up: then it is set aside and does not call.
        if mode & 0x10 != 0 && d.ran(p, args[7] % 400_000) {
            d.check();
            continue;
        }
        d.place(p, number, &mut args);
        // Keep the process's budget and its exit rare, so runs go on.
        let ends = number == call::EXIT || number == call::THREAD_EXIT;
        if (ends || (number == call::DELETE && args[0] == 31)) && mode & 0x80 == 0 {
            continue;
        }
        let event = if fault {
            Event::Fault(["write", "read", "illegal"][args[0] as usize % 3])
        } else {
            // A start, as the kernel makes it safe, names an address in program memory.
            if number == call::THREAD_START && mode & 0x10 != 0 {
                args[1] = USER_BASE as u64 + 0x40;
                args[2] = USER_BASE as u64 + 0x1000;
            }
            Event::Syscall { number, args }
        };
        // Another core's call, should this one open a window.
        if mode & 0x04 != 0 || number == call::ALLOCATE {
            let q = d.processes[args[6] as usize % d.processes.len()];
            let other = actions::other_call(args[7]);
            let mut theirs = args;
            theirs[0] = if mode & 1 == 0 { BUDGET_SLOT } else { args[5] % 8 };
            if d.scheduler.alive(q) && q != p {
                d.aim(q, other, &mut theirs);
                d.place(q, other, &mut theirs);
                d.in_window(q, other, theirs);
            }
        }
        if let Some(result) = d.event(p, event) {
            assert!(
                result[0] <= status::NOT_ADMITTED,
                "call {number} gave status {}",
                result[0]
            );
        }
        d.check();
    }
    d.check();
});
