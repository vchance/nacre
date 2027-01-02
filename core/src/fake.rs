//! A simulated machine, so the portable code runs on the host. Physical memory
//! is a heap buffer, aligned to pages: the sandbox frames first, then the kernel
//! pool. The machine models what the kernel can reach: `kernel_virt` accepts
//! only kernel pool frames, and a sandbox frame is reachable only inside
//! `with_window`, one frame per slot at a time, so a test fails if portable code
//! touches a sandbox frame any other way. (`host` is the tests' own way in.) Page table entries use a simple format of
//! their own, which `decode` reads back.
//!
//! One machine per thread, installed by `World::new` and removed when it is
//! dropped, so tests run in parallel without sharing memory.

use core::fmt;
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::string::String;
use std::vec::Vec;

use crate::arch::Arch;
use crate::frames::{Class, Extents, FrameAllocator};
use crate::mm::{Kind, PAGE};
use crate::scheduler::{FaultReport, Host, Run, ThreadId, WORDS};
use crate::sync::atomic::AtomicU64;

const VALID: u64 = 1;
/// Set for a table or a page, clear for a block.
const TABLE_OR_PAGE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const WRITABLE: u64 = 1 << 3;
const EXECUTABLE: u64 = 1 << 4;
const DEVICE: u64 = 1 << 5;

/// The simulated machine's devices a program may be given: registers at
/// `DEVICE_BASE`, far above its memory, for `DEVICE_PAGES` pages; interrupt
/// lines `LINES`; and the ports of two serial ports.
pub const DEVICE_BASE: usize = 0x1_0000_0000;
pub const DEVICE_PAGES: usize = 16;
pub const LINES: core::ops::Range<u32> = 32..64;
pub const COM_PORTS: [(u16, u16); 2] = [(0x3f8, 8), (0x2f8, 8)];
/// The interrupt line of the serial port of the kernel's log.
pub const CONSOLE_LINE: u32 = 36;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;

#[repr(C, align(4096))]
struct Page([u8; PAGE]);

thread_local! {
    /// Where physical address 0 is, the sandbox allocator and the kernel pool's.
    static MACHINE: Cell<Option<MachineParts>> = const { Cell::new(None) };
    /// The ranges `clean_code` was called for.
    static SYNCED: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
    /// What the scheduler asked the host to do, for tests to look at.
    static HOST: RefCell<HostLog> = const { RefCell::new(HostLog::new()) };
    /// Which window slots are in use, and how often any was mapped.
    static WINDOW: RefCell<WindowLog> = const { RefCell::new(WindowLog { in_use: [false; 2], maps: 0 }) };
    /// The monotonic clock, in nanoseconds; it moves only when a test says.
    static CLOCK: Cell<u64> = const { Cell::new(1_000) };
    /// The number of the core this thread stands for.
    static CORE: Cell<usize> = const { Cell::new(0) };
    /// What happens in the next `ALLOCATE` window (`Host::allocation_filled`).
    static IN_WINDOW: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    /// What happens on this thread each time pages are unmapped from a
    /// domain (`Host::unmapped`): a shootdown, for tests of several cores.
    static ON_UNMAPPED: RefCell<Option<Box<dyn FnMut(usize)>>> = const { RefCell::new(None) };
}

/// From now on, on this thread, `f` is called with the domain each time pages
/// are unmapped from one, where the kernel shoots down, with the locks the
/// call holds there.
pub fn on_unmapped(f: impl FnMut(usize) + 'static) {
    ON_UNMAPPED.with(|hook| *hook.borrow_mut() = Some(Box::new(f)));
}

/// Where physical address 0 is, the sandbox allocator, the kernel pool's, and
/// the sandbox frames the kernel has mapped (`kernel_map`), shared by every
/// thread on the machine.
type MachineParts = (
    Base,
    &'static FrameAllocator,
    &'static FrameAllocator,
    &'static Mapped,
);

/// The sandbox frames mapped in the kernel's half, as the real kernel's tables
/// say it: `kernel_virt` reaches them, the window refuses them.
struct Mapped(std::sync::Mutex<BTreeSet<usize>>);

/// The machine's memory: a pointer to physical address 0, with the whole of
/// the memory's provenance, which every pointer the kernel uses is made from.
#[derive(Clone, Copy)]
struct Base(*mut u8);

// SAFETY: the memory is the `World`'s, which outlives every thread attached to
// it; what the kernel does with it from several threads is its own to order.
unsafe impl Send for Base {}

/// The fake machine's windows: the kernel reaches a sandbox frame only through
/// one, one frame per slot at a time.
struct WindowLog {
    in_use: [bool; 2],
    maps: usize,
}

/// Where a test sees physical address `physical`, bypassing the machine's
/// model of what the kernel can reach: for a test to put bytes in a frame or
/// check them, as a program would. The portable code never calls it.
pub fn host(physical: usize) -> usize {
    MACHINE.get().expect("no machine on this thread").0.0.addr() + physical
}

/// Takes thread `thread`'s entry off the fake run queue, if it is there.
fn take_entry(thread: ThreadId) -> Option<Run<FakeContext>> {
    HOST.with(|host| {
        let mut host = host.borrow_mut();
        // `queue::RunQueues::remove_where` passes every entry of a queue.
        crate::tally::links(host.runs.len());
        let at = host.runs.iter().position(|run| run.id() == thread)?;
        Some(host.runs.remove(at))
    })
}

/// What `Fake`, as a scheduler host, was asked for.
struct HostLog {
    runs: Vec<Run<FakeContext>>,
    output: Vec<u8>,
    /// What the serial line carries, in order: everything `output` has, the
    /// kernel's own lines, and what the console program's writes put out.
    trace: Vec<u8>,
    /// The screen's rows as a model: what `output` and the kernel's lines
    /// write, with the row ended by `screen_break` if something is on it.
    screen: Vec<u8>,
    /// The most bytes the serial port takes at once.
    serial_takes: usize,
    log: Vec<String>,
    unmapped: Vec<(usize, Option<usize>)>,
    /// The sandbox frames free at each of those requests.
    unmapped_free: Vec<usize>,
    started: Vec<usize>,
    deactivations: usize,
    /// What the scheduler asked to be woken for: (core, thread, epoch, time).
    deadlines: Vec<(usize, ThreadId, u64, u64)>,
    /// The cores the scheduler kicked, in order.
    kicks: Vec<usize>,
    /// The cores it asked to reschedule, in order.
    reschedules: Vec<usize>,
    /// Every thread queued: (thread, core, priority), in order.
    enqueued: Vec<(usize, usize, u16)>,
    /// The interrupt controller: lines not masked, and where each is routed.
    unmasked: BTreeSet<u32>,
    routes: BTreeMap<u32, usize>,
    /// Every change to a domain's ports: the domain and its ranges after it.
    ports: Vec<(usize, Vec<(u16, u16)>)>,
    no_ports: bool,
}

impl HostLog {
    const fn new() -> Self {
        HostLog {
            runs: Vec::new(),
            output: Vec::new(),
            trace: Vec::new(),
            screen: Vec::new(),
            serial_takes: usize::MAX,
            log: Vec::new(),
            unmapped: Vec::new(),
            unmapped_free: Vec::new(),
            started: Vec::new(),
            deactivations: 0,
            deadlines: Vec::new(),
            kicks: Vec::new(),
            reschedules: Vec::new(),
            enqueued: Vec::new(),
            unmasked: BTreeSet::new(),
            routes: BTreeMap::new(),
            ports: Vec::new(),
            no_ports: false,
        }
    }
}

/// A program's registers, as far as the scheduler cares: where it starts, and
/// what its last system call returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FakeContext {
    pub entry: usize,
    pub stack: usize,
    pub argument: usize,
    pub result: Option<[u64; WORDS]>,
}

/// The simulated machine, as a type for the portable code to be generic over.
pub struct Fake;

/// What a page table entry says, for tests to check against what was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub address: usize,
    pub block: bool,
    pub user: bool,
    pub writable: bool,
    pub executable: bool,
    pub device: bool,
}

/// A machine's memory. Dropping it removes the machine.
pub struct World {
    /// Owns the machine's memory, which the allocators and `host` point into.
    _memory: Vec<Page>,
    frames: &'static FrameAllocator,
    kernel: &'static FrameAllocator,
    total: usize,
    kernel_total: usize,
    /// Sandbox frames: physical addresses below this.
    sandbox_size: usize,
}

/// Frames in the kernel pool of a world made by `World::new`.
pub const DEFAULT_POOL: usize = 64;

fn allocator(base: usize, frames: usize, class: Class) -> &'static FrameAllocator {
    covering(base, frames, base, frames, class)
}

/// An allocator whose bitmap covers `frames` frames from `base` and has
/// `free` frames from `start` free: the kernel pool covers all memory, so that
/// it can take frames from the sandbox, and has only its own free at first.
fn covering(
    base: usize,
    frames: usize,
    start: usize,
    free: usize,
    class: Class,
) -> &'static FrameAllocator {
    let mut extents = Extents::new();
    extents.add(base, base + frames * PAGE);
    let words: &'static [AtomicU64] =
        std::boxed::Box::leak(
            (0..extents.words() + extents.tag_words())
                .map(|_| AtomicU64::new(0))
                .collect(),
        );
    let allocator = std::boxed::Box::leak(std::boxed::Box::new(FrameAllocator::new(class)));
    allocator.install(&extents, words);
    allocator.add(start, start + free * PAGE);
    allocator
}

impl World {
    /// `frames` frames of sandbox memory, all of them free except frame 0,
    /// and a kernel pool of `DEFAULT_POOL` frames after them.
    pub fn new(frames: usize) -> World {
        World::with_pool(frames, DEFAULT_POOL)
    }

    /// As `new`, with `pool` frames of kernel pool.
    pub fn with_pool(frames: usize, pool: usize) -> World {
        assert!(MACHINE.get().is_none(), "one machine per thread");
        let mut memory: Vec<Page> = (0..frames + pool).map(|_| Page([0xa5; PAGE])).collect();
        let sandbox = allocator(0, frames, Class::Sandbox);
        // The kernel's bitmap covers all memory: it takes sandbox frames when
        // its own pool is out. Page 0 is never a frame (`Extents::add`), so
        // the sandbox's first frame is not the kernel's to take either.
        let kernel = covering(0, frames + pool, frames * PAGE, pool, Class::Kernel);
        let base = Base(memory.as_mut_ptr().cast::<u8>());
        // For the pointers tests make from the numbers `host` and `linear` give.
        let _ = base.0.expose_provenance();
        let mapped: &'static Mapped =
            Box::leak(Box::new(Mapped(std::sync::Mutex::new(BTreeSet::new()))));
        MACHINE.set(Some((base, sandbox, kernel, mapped)));
        SYNCED.with(|synced| synced.borrow_mut().clear());
        HOST.with(|host| *host.borrow_mut() = HostLog::new());
        CLOCK.set(1_000);
        crate::fake_dma::reset();
        WINDOW.with(|w| *w.borrow_mut() = WindowLog { in_use: [false; 2], maps: 0 });
        World {
            _memory: memory,
            frames: sandbox,
            kernel,
            total: sandbox.free_count(),
            kernel_total: kernel.free_count(),
            sandbox_size: frames * PAGE,
        }
    }

    /// This machine, for another thread to stand on: see `Machine::attach`.
    pub fn machine(&self) -> Machine {
        Machine {
            base: MACHINE.get().expect("no machine on this thread").0,
            sandbox: self.frames,
            kernel: self.kernel,
            mapped: MACHINE.get().expect("no machine on this thread").3,
        }
    }

    /// How many frames the kernel pool was given.
    pub fn kernel_total(&self) -> usize {
        self.kernel_total
    }

    /// How many times the kernel mapped a frame in a window.
    pub fn window_maps(&self) -> usize {
        WINDOW.with(|w| w.borrow().maps)
    }

    pub fn kernel_free_count(&self) -> usize {
        self.kernel.free_count()
    }

    /// The kernel pool is a fixed pool: it never takes sandbox frames, as it
    /// did before `docs/limits.md` section 3.
    pub fn fix_the_pool(&self) {
        self.kernel.forbid_growth(true);
    }

    /// `fix_the_pool(true)` or `forbid_growth(false)`: whether the pool may
    /// take sandbox frames.
    pub fn forbid_growth(&self, forbid: bool) {
        self.kernel.forbid_growth(forbid);
    }

    /// How many sandbox frames the kernel has mapped for its own use.
    pub fn grown(&self) -> usize {
        MACHINE.get().expect("no machine on this thread").3 .0.lock().unwrap().len()
    }

    /// How many frames the allocator was given.
    pub fn total(&self) -> usize {
        self.total
    }

    pub fn free_count(&self) -> usize {
        self.frames.free_count()
    }

    /// Physical addresses the machine has.
    pub fn size(&self) -> usize {
        self.sandbox_size
    }

    /// The threads made runnable since the last call, in order, each with
    /// the context it will resume with.
    pub fn take_runs(&self) -> Vec<Run<FakeContext>> {
        HOST.with(|host| core::mem::take(&mut host.borrow_mut().runs))
    }

    /// The threads made runnable by being woken (their contexts hold the
    /// results they were woken with) since the last call, in order. A thread
    /// just started has none, and stays queued, for a test to take with
    /// `take_run`, as a core would.
    pub fn take_woken_runs(&self) -> Vec<Run<FakeContext>> {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            let (woken, fresh): (Vec<_>, Vec<_>) = core::mem::take(&mut host.runs)
                .into_iter()
                .partition(|run| run.context.result.is_some());
            host.runs = fresh;
            woken
        })
    }

    /// The threads on a run queue, in order.
    pub fn queued(&self) -> Vec<ThreadId> {
        HOST.with(|host| host.borrow().runs.iter().map(|run| run.id()).collect())
    }

    /// A core takes thread `thread`'s entry off its queue, if it is there.
    pub fn take_run(&self, thread: ThreadId) -> Option<Run<FakeContext>> {
        take_entry(thread)
    }

    /// What programs asked to have written so far.
    pub fn output(&self) -> Vec<u8> {
        HOST.with(|host| host.borrow().output.clone())
    }

    /// The serial line as the wire has it (`HostLog::trace`).
    pub fn trace(&self) -> Vec<u8> {
        HOST.with(|host| host.borrow().trace.clone())
    }

    /// The screen's rows, each ended by `\n` (`HostLog::screen`).
    pub fn screen(&self) -> Vec<u8> {
        HOST.with(|host| host.borrow().screen.clone())
    }

    /// Forgets `trace` and `screen`.
    pub fn clear_streams(&self) {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            host.trace.clear();
            host.screen.clear();
        });
    }

    /// From now on the serial port takes at most `bytes` at once.
    pub fn serial_takes(&self, bytes: usize) {
        HOST.with(|host| host.borrow_mut().serial_takes = bytes);
    }

    /// The lines the scheduler logged so far, without the `[kernel]` prefix.
    pub fn log(&self) -> Vec<String> {
        HOST.with(|host| host.borrow().log.clone())
    }

    /// Every request to make sure no core reaches pages just unmapped, as
    /// (domain, domain whose thread's system call was being handled).
    pub fn unmapped(&self) -> Vec<(usize, Option<usize>)> {
        HOST.with(|host| host.borrow().unmapped.clone())
    }

    /// The sandbox frames that were free at each request of `unmapped`.
    pub fn free_at_unmaps(&self) -> Vec<usize> {
        HOST.with(|host| host.borrow().unmapped_free.clone())
    }

    /// The domain indexes new domains started at.
    pub fn started(&self) -> Vec<usize> {
        HOST.with(|host| host.borrow().started.clone())
    }

    /// How often the scheduler stopped using a domain's page tables.
    pub fn deactivations(&self) -> usize {
        HOST.with(|host| host.borrow().deactivations)
    }

    /// The time on the machine's clock, in nanoseconds.
    pub fn now(&self) -> u64 {
        CLOCK.get()
    }

    /// Moves the clock on by `nanoseconds`.
    pub fn advance(&self, nanoseconds: u64) {
        CLOCK.set(CLOCK.get() + nanoseconds);
    }

    /// The deadlines the scheduler asked to be woken at and nobody has taken
    /// yet, as (core, thread, epoch, time), in the order asked.
    pub fn deadlines(&self) -> Vec<(usize, ThreadId, u64, u64)> {
        HOST.with(|host| host.borrow().deadlines.clone())
    }

    /// Takes the deadlines that have come, earliest first, as (thread, epoch).
    pub fn take_due(&self) -> Vec<(ThreadId, u64)> {
        let now = CLOCK.get();
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            let (mut due, later): (Vec<_>, Vec<_>) =
                host.deadlines.drain(..).partition(|d| d.3 <= now);
            host.deadlines = later;
            due.sort_by_key(|d| d.3);
            due.into_iter().map(|d| (d.1, d.2)).collect()
        })
    }

    /// The cores the scheduler kicked since the last call, in order.
    pub fn take_kicks(&self) -> Vec<usize> {
        HOST.with(|host| core::mem::take(&mut host.borrow_mut().kicks))
    }

    /// The cores the scheduler asked to reschedule since the last call.
    pub fn take_reschedules(&self) -> Vec<usize> {
        HOST.with(|host| core::mem::take(&mut host.borrow_mut().reschedules))
    }

    /// The threads queued since the last call, as (thread, core, priority).
    pub fn take_enqueued(&self) -> Vec<(usize, usize, u16)> {
        HOST.with(|host| core::mem::take(&mut host.borrow_mut().enqueued))
    }

    /// Whether `line` may interrupt.
    pub fn unmasked(&self, line: u32) -> bool {
        HOST.with(|host| host.borrow().unmasked.contains(&line))
    }

    /// The core `line` is routed to, if it was ever routed.
    pub fn route(&self, line: u32) -> Option<usize> {
        HOST.with(|host| host.borrow().routes.get(&line).copied())
    }

    /// The ports domain `domain` can reach now.
    pub fn ports(&self, domain: usize) -> Vec<(u16, u16)> {
        HOST.with(|host| {
            let host = host.borrow();
            let last = host.ports.iter().rev().find(|(d, _)| *d == domain);
            last.map(|(_, ranges)| ranges.clone()).unwrap_or_default()
        })
    }

    /// From now on the machine has no I/O ports, as AArch64 has none.
    pub fn without_ports(&self) {
        HOST.with(|host| host.borrow_mut().no_ports = true);
    }

    /// From now on this thread stands for `core`.
    pub fn set_core(&self, core: usize) {
        CORE.set(core);
    }

    /// Runs `f` once, in the next `ALLOCATE` step between its zeroing and its
    /// record, when no lock is held: what another core does meanwhile.
    pub fn in_next_window(&self, f: impl FnOnce() + 'static) {
        IN_WINDOW.with(|w| *w.borrow_mut() = Some(Box::new(f)));
    }

    /// The ranges passed to `clean_code` so far, as (address, length).
    pub fn synced(&self) -> Vec<(usize, usize)> {
        SYNCED.with(|synced| synced.borrow().clone())
    }
}

/// A `World`'s machine, which other threads can be put on.
#[derive(Clone, Copy)]
pub struct Machine {
    base: Base,
    sandbox: &'static FrameAllocator,
    kernel: &'static FrameAllocator,
    mapped: &'static Mapped,
}

/// A thread on a machine (`Machine::attach`), until dropped.
pub struct Attached(());

impl Machine {
    /// Puts the calling thread, standing for core `core`, on this machine:
    /// for tests that run several threads on one world, which must outlive
    /// them. The thread's clock and logs are its own.
    pub fn attach(self, core: usize) -> Attached {
        assert!(MACHINE.get().is_none(), "one machine per thread");
        MACHINE.set(Some((self.base, self.sandbox, self.kernel, self.mapped)));
        CORE.set(core);
        Attached(())
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        MACHINE.set(None);
        CORE.set(0);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // First: it may hold the last reference to a scheduler, which frees
        // its frames to this machine.
        IN_WINDOW.with(|w| w.borrow_mut().take());
        MACHINE.set(None);
        CORE.set(0);
    }
}

/// Reads a page table entry made by `Fake`.
pub fn decode(entry: u64) -> Decoded {
    Decoded {
        address: (entry & ADDRESS) as usize,
        block: entry & TABLE_OR_PAGE == 0,
        user: entry & USER != 0,
        writable: entry & WRITABLE != 0,
        executable: entry & EXECUTABLE != 0,
        device: entry & DEVICE != 0,
    }
}

fn permissions(kind: Kind) -> u64 {
    match kind {
        Kind::Code => EXECUTABLE,
        Kind::ReadOnly => 0,
        Kind::Data => WRITABLE,
        Kind::Device => WRITABLE | DEVICE,
        Kind::DeviceReadOnly => DEVICE,
    }
}

impl Arch for Fake {
    const ELF_MACHINE: u16 = 183;

    fn with_window<R>(slot: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R {
        let (base, _, kernel, mapped) = MACHINE.get().expect("no machine on this thread");
        assert!(slot < 2, "no such window slot");
        assert!(
            !kernel.contains(physical)
                && !mapped.0.lock().unwrap().contains(&physical)
                && physical % PAGE == 0,
            "the window is for sandbox frames: {physical:#x}"
        );
        WINDOW.with(|w| {
            let mut w = w.borrow_mut();
            assert!(!w.in_use[slot], "window slot {slot} used twice at once");
            w.in_use[slot] = true;
            w.maps += 1;
        });
        let result = f(base.0.wrapping_add(physical));
        WINDOW.with(|w| w.borrow_mut().in_use[slot] = false);
        result
    }

    fn kernel_virt(physical: usize) -> usize {
        let (base, _, kernel, mapped) = MACHINE.get().expect("no machine on this thread");
        assert!(
            kernel.contains(physical) || mapped.0.lock().unwrap().contains(&physical),
            "kernel touched frame {physical:#x}, which it does not have mapped"
        );
        base.0.addr() + physical
    }

    fn kernel_ptr(physical: usize) -> *mut u8 {
        let at = Self::kernel_virt(physical);
        MACHINE.get().expect("no machine on this thread").0.0.with_addr(at)
    }

    fn kernel_map(physical: usize) {
        let (_, sandbox, kernel, mapped) = MACHINE.get().expect("no machine on this thread");
        assert!(
            physical % PAGE == 0 && !kernel.contains(physical) && sandbox.contains(physical),
            "kernel_map of a frame that is not sandbox memory: {physical:#x}"
        );
        let new = mapped.0.lock().unwrap().insert(physical);
        assert!(new, "frame {physical:#x} mapped in the kernel's half twice");
    }

    fn kernel_unmap(physical: usize) {
        let (_, _, _, mapped) = MACHINE.get().expect("no machine on this thread");
        let was = mapped.0.lock().unwrap().remove(&physical);
        assert!(was, "frame {physical:#x} unmapped from the kernel's half but not mapped");
    }

    fn linear(physical: usize) -> usize {
        MACHINE.get().expect("no machine on this thread").0.0.addr() + physical
    }

    fn core() -> usize {
        CORE.get()
    }

    fn frames() -> &'static FrameAllocator {
        MACHINE.get().expect("no machine on this thread").1
    }

    fn kernel_frames() -> &'static FrameAllocator {
        MACHINE.get().expect("no machine on this thread").2
    }

    fn clean_code(address: usize, length: usize) {
        SYNCED.with(|synced| synced.borrow_mut().push((address, length)));
    }

    fn table_entry(address: usize) -> u64 {
        address as u64 | VALID | TABLE_OR_PAGE
    }

    fn table_address(entry: u64) -> usize {
        (entry & ADDRESS) as usize
    }

    fn is_block(entry: u64) -> bool {
        entry & (VALID | TABLE_OR_PAGE) == VALID
    }

    fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64 {
        let form = if block { 0 } else { TABLE_OR_PAGE };
        address as u64 | VALID | form | permissions(kind)
    }

    fn user_table_entry(address: usize) -> u64 {
        Self::table_entry(address)
    }

    fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
        address as u64 | VALID | TABLE_OR_PAGE | USER | permissions(kind)
    }

    fn user_frame(entry: u64) -> Option<usize> {
        let wanted = VALID | TABLE_OR_PAGE | USER;
        // Not device registers, which the kernel must not read for a program.
        (entry & wanted == wanted && entry & DEVICE == 0).then(|| Self::table_address(entry))
    }

    fn prepare_user_root(_root: &mut [u64; 512]) {}
}

impl Host for Fake {
    type Context = FakeContext;
    type Fault = &'static str;
    fn allocation_filled() {
        let hook = IN_WINDOW.with(|w| w.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    fn report_fault(fault: &&'static str, context: &FakeContext) -> FaultReport {
        use abi::fault::{access, kind};
        // The instruction pointer and stack pointer are the context's `entry`
        // and `stack`; the address of a memory fault is its argument.
        let (kind, access, address) = match *fault {
            "illegal" => (kind::ILLEGAL_INSTRUCTION, access::NONE, 0),
            "breakpoint" => (kind::BREAKPOINT, access::NONE, 0),
            "other" => (kind::OTHER, access::NONE, 0),
            "read" => (kind::MEMORY, access::READ, context.argument),
            "execute" => (kind::MEMORY, access::EXECUTE, context.argument),
            _ => (kind::MEMORY, access::WRITE, context.argument),
        };
        FaultReport {
            kind,
            address: address as u64,
            ip: context.entry as u64,
            access,
            sp: context.stack as u64,
        }
    }

    fn mapping_fault(fault: &&'static str) -> bool {
        // "align" is a write the tables could allow and the machine refuses.
        *fault != "align"
    }

    fn resume_at(context: &mut FakeContext, address: usize) {
        context.entry = address;
    }

    fn recover_at(context: &mut FakeContext, address: usize, unreached: u64, _cause: u64) {
        context.entry = address;
        context.argument = unreached as usize;
    }

    fn new_context(entry: usize, stack: usize, argument: usize) -> FakeContext {
        FakeContext {
            entry,
            stack,
            argument,
            result: None,
        }
    }

    fn set_result(context: &mut FakeContext, values: [u64; WORDS]) {
        context.result = Some(values);
    }

    fn enqueue(core: usize, rank: crate::queue::Rank, run: Run<&FakeContext>) {
        // A copy of what the thread will resume with, for tests to look at.
        let run = Run {
            thread: run.thread,
            generation: run.generation,
            domain: run.domain,
            root: run.root,
            context: run.context.clone(),
        };
        crate::fake_dma::with(|iommu| iommu.order.push(crate::fake_dma::Step::Runnable));
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            host.enqueued.push((run.thread, core, rank.level()));
            // What a core's own queue does (`queue::RunQueues::insert`), all
            // on one core: a look at each entry for an old one of the thread,
            // and, unless it goes to the back, a move of each.
            let passed = if rank > crate::queue::Rank::BEST_EFFORT { 2 } else { 1 };
            crate::tally::links(passed * host.runs.len());
            host.runs.push(run);
        });
    }

    fn reschedule(core: usize) {
        HOST.with(|host| host.borrow_mut().reschedules.push(core));
    }

    fn console_memory(base: usize, pages: usize) -> bool {
        base <= DEVICE_BASE && DEVICE_BASE < base + pages * PAGE
    }

    fn console_line(line: u32) -> bool {
        line == CONSOLE_LINE
    }

    fn console_ports(first: u16, count: u16) -> bool {
        (first..first + count).contains(&COM_PORTS[0].0)
    }

    /// Both are kept with what `WRITE` gives, to be seen in their order.
    fn serial_try_write(bytes: &[u8]) -> usize {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            let taken = bytes.len().min(host.serial_takes);
            host.output.extend_from_slice(&bytes[..taken]);
            host.trace.extend_from_slice(&bytes[..taken]);
            taken
        })
    }

    fn serial_break(bytes: &[u8]) {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            host.output.extend_from_slice(bytes);
            host.trace.extend_from_slice(bytes);
        });
    }

    fn screen_break() {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            if host.screen.last().is_some_and(|&last| last != b'\n') {
                host.screen.push(b'\n');
            }
        });
    }

    fn output(text: &[u8]) {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            host.output.extend_from_slice(text);
            host.trace.extend_from_slice(text);
            host.screen.extend(text.iter().filter(|&&byte| byte != b'\r'));
        });
    }

    fn log(message: fmt::Arguments) {
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            let line = std::format!("[kernel] {message}\n");
            host.trace.extend_from_slice(line.as_bytes());
            host.screen.extend_from_slice(line.as_bytes());
            host.log.push(std::format!("{message}"));
        });
    }

    fn deactivate_paging() {
        HOST.with(|host| host.borrow_mut().deactivations += 1);
    }

    fn unmapped(domain: usize, current: Option<usize>, _pages: usize) {
        let free = <Self as Arch>::frames().free_count();
        HOST.with(|host| {
            let mut host = host.borrow_mut();
            host.unmapped.push((domain, current));
            host.unmapped_free.push(free);
        });
        let hook = ON_UNMAPPED.with(|hook| hook.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook(domain);
            ON_UNMAPPED.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }

    fn started(domain: usize) {
        HOST.with(|host| host.borrow_mut().started.push(domain));
    }

    fn now() -> u64 {
        CLOCK.get()
    }

    fn deadline(core: usize, thread: ThreadId, epoch: u64, deadline: u64) {
        HOST.with(|host| {
            host.borrow_mut()
                .deadlines
                .push((core, thread, epoch, deadline));
        });
    }

    fn kick(core: usize) {
        HOST.with(|host| host.borrow_mut().kicks.push(core));
    }

    fn dequeue(thread: ThreadId) -> bool {
        take_entry(thread).is_some()
    }

    fn device_memory_allowed(base: usize, bytes: usize) -> bool {
        base >= DEVICE_BASE && base + bytes <= DEVICE_BASE + DEVICE_PAGES * PAGE
    }

    fn interrupt_allowed(line: u32) -> bool {
        LINES.contains(&line)
    }

    fn has_ports() -> bool {
        HOST.with(|host| !host.borrow().no_ports)
    }

    fn ports_allowed(first: u16, count: u16) -> bool {
        let end = u32::from(first) + u32::from(count);
        COM_PORTS
            .iter()
            .any(|&(at, n)| first >= at && end <= u32::from(at) + u32::from(n))
    }

    fn mask_line(line: u32) {
        HOST.with(|host| host.borrow_mut().unmasked.remove(&line));
    }

    fn unmask_line(line: u32) {
        HOST.with(|host| host.borrow_mut().unmasked.insert(line));
    }

    fn route_line(line: u32, core: usize) {
        HOST.with(|host| host.borrow_mut().routes.insert(line, core));
    }

    fn set_ports(domain: usize, ranges: &[(u16, u16)]) {
        HOST.with(|host| host.borrow_mut().ports.push((domain, ranges.to_vec())));
    }
}
