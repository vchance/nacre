//! Starting a program in a new domain (docs/domains.md section 4): the `loader`
//! crate parses the image and says what to do, and `Spawner` does it with
//! system calls.

use core::sync::atomic::{AtomicU64, AtomicBool, Ordering::Relaxed};

use loader::place::{BLOCK, Place};
use loader::{
    Access, Builder, ElfError, Limits, Plan, PlanError, Relocations, SpawnError, SpawnRequest,
    Spawned, Stack, execute, parse, parse_needing,
};

pub use loader::{Give, Stage};

use crate::{
    Error, allocate_from, delete, derive, domain_create, domain_end, domain_give, map, map_into,
    rights, thread_create_in, thread_start_at,
};
use crate::mapping::{Addr, Base, Spot};
use crate::{aslr, println};

/// Where a memory object is mapped while the parent fills it, and no longer,
/// with room for one of 8 GiB less the 2 MiB that rounding up to a table may
/// take (a segment is one object whatever its size).
/// Two threads of a program must not spawn at once: the second would find the
/// address taken.
const WINDOW: Spot = crate::spot!(32 << 30, 8 << 30);

/// The address a child's objects are filled through: `WINDOW`, at the start of
/// a table of pages. So an object of up to 2 MiB needs no page table that an
/// earlier one did not, wherever this program's windows are, and what starting
/// a child costs the parent is the same from one child to the next. The window
/// is there only while an object is copied.
pub fn fill_address() -> usize {
    WINDOW.here().next_multiple_of(512 * 4096)
}

/// `bytes` of the window from there, to map: the room is that much less than
/// the window's 8 GiB.
pub(crate) fn fill_at(bytes: usize) -> Addr {
    WINDOW.part(fill_address() - WINDOW.here(), bytes)
}
/// The base of the windows of the child started last.
static CHILD: AtomicU64 = AtomicU64::new(0);
/// The slide of the image of the child started last.
static SLIDE: AtomicU64 = AtomicU64::new(0);

/// Where the windows of the child that was started last, or is being started,
/// are: for what the parent maps into it (`mapping::Spot::in_child`).
pub fn child_base() -> Base {
    match CHILD.load(Relaxed) {
        0 => Base::DEFAULT,
        address => Base::new(address),
    }
}

/// How far from where it was linked the image of the child that was started
/// last, or is being started, is.
pub fn child_slide() -> u64 {
    SLIDE.load(Relaxed)
}

/// Maps into `child`, which does not run yet, one more segment, of `pages`
/// pages of `budget` at `address`: `data` at `offset` in it, each of `writes`,
/// a word and where in `data` it goes, over that, and zeros around.
#[allow(clippy::too_many_arguments)]
pub fn map_segment(
    child: u64,
    budget: u64,
    address: u64,
    pages: u64,
    offset: u64,
    data: &[u8],
    writes: &[(u64, u64)],
    access: Access,
) -> Result<(), Error> {
    let bytes = pages.checked_mul(4096).ok_or(Error::Invalid)?;
    let inside = offset.checked_add(data.len() as u64).is_some_and(|end| end <= bytes)
        && writes.iter().all(|&(at, _)| at.checked_add(8).is_some_and(|end| end <= data.len() as u64));
    if !inside {
        return Err(Error::Invalid);
    }
    let memory = allocate_from(budget, pages as usize)?;
    let made = fill(memory, offset, data, writes).and_then(|()| {
        let access = match access {
            Access::ReadOnly => abi::access::READ_ONLY,
            Access::ReadWrite => abi::access::READ_WRITE,
            Access::ReadExecute => abi::access::READ_EXECUTE,
        };
        map_into(child, memory, Addr::fixed(address as usize), access)
    });
    // The child's mapping holds the memory.
    let removed = delete(memory);
    made.and(removed)
}

/// Writes `data` at `offset` in `memory`, and `writes` over it, which the
/// caller has seen to be inside, through a mapping that is gone again.
fn fill(memory: u64, offset: u64, data: &[u8], writes: &[(u64, u64)]) -> Result<(), Error> {
    let through = derive(memory, rights::READ | rights::WRITE, 0)?;
    let window = fill_address();
    let mapped = map(through, fill_at(offset as usize + data.len()));
    if mapped.is_ok() {
        // SAFETY: the object was just mapped writable at `window`, where
        // nothing else of this program's is, and `offset` and `data`, and each
        // write inside `data`, are inside it; `data` is memory of ours mapped
        // elsewhere. The child does not run yet.
        unsafe {
            let to = (window + offset as usize) as *mut u8;
            core::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
            for &(at, value) in writes {
                to.add(at as usize).cast::<[u8; 8]>().write_unaligned(value.to_le_bytes());
            }
        }
    }
    let removed = delete(through);
    mapped.and(removed)
}

/// The pages of a child's first stack, as the kernel gives the root task.
pub const STACK_PAGES: u64 = 4;

/// The pages of the first stack of the file service, on a partition and on a
/// pool in memory: it opens, inspects and formats pools, which is deeper than
/// 16 KiB (`docs/design-files-on-disk.md`). Measured over the service's test
/// on x86-64 it used 29 KiB on a partition and 16 KiB in memory, and the
/// deepest chain of calls in the binary takes 27 KiB, recursion apart: more
/// than half of these 64 KiB is left.
pub const DEEP_STACK_PAGES: u64 = 16;

#[cfg(target_arch = "aarch64")]
pub const MACHINE: u16 = loader::machine::AARCH64;
#[cfg(target_arch = "x86_64")]
pub const MACHINE: u16 = loader::machine::X86_64;

/// Why a program could not be started. The child, if one was made, has been
/// ended and everything allocated for it released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Image(ElfError),
    Plan(PlanError),
    /// A system call failed, at this stage.
    Call(SpawnError<Error>),
}

/// A program to start.
#[derive(Clone, Copy, Debug)]
pub struct Program<'a> {
    /// The domain's name in the kernel's log.
    pub name: &'a str,
    /// Its ELF image.
    pub image: &'a [u8],
    /// What it gets in its first argument register.
    pub argument: u64,
    /// What goes in its table. Its budget, if it is to have one, is one of
    /// these, at `abi::BUDGET_SLOT`.
    pub capabilities: &'a [Give],
    /// Whether it starts programs itself, and so is handed a seed to place
    /// them with (`aslr.rs`). Without one its children are where they were
    /// linked, and their lines say so.
    pub starts_programs: bool,
}

/// Starts `program`, paid for by the budget in `budget`: the domain, its
/// memory, its stack and its thread. Returns the slots of the capabilities to
/// the domain and the thread, which the caller may delete: the program runs on.
pub fn spawn(program: &Program<'_>, budget: u64) -> Result<Spawned<u64, u64>, Failure> {
    spawn_then(program, budget, &mut |_| {})
}

/// `spawn`, calling `ready` when all is made and the program is about to
/// start, with the slot of the capability to its domain: what the parent does
/// there, such as writing a line or setting a fault handler, comes before
/// anything the child does.
pub fn spawn_then(
    program: &Program<'_>,
    budget: u64,
    ready: &mut dyn FnMut(u64),
) -> Result<Spawned<u64, u64>, Failure> {
    spawn_with(program, budget, STACK_PAGES, ready)
}

/// `spawn_then`, with a first stack of `stack_pages` pages.
pub fn spawn_with(
    program: &Program<'_>,
    budget: u64,
    stack_pages: u64,
    ready: &mut dyn FnMut(u64),
) -> Result<Spawned<u64, u64>, Failure> {
    let argument = program.argument;
    spawn_prepared(program, budget, stack_pages, &mut |child| {
        ready(child);
        Ok(argument)
    })
}

/// `spawn_with`, the child's first thread bound to scheduling context
/// `context` before it runs, so that it never runs without it.
pub fn spawn_bound(
    program: &Program<'_>,
    budget: u64,
    stack_pages: u64,
    context: u64,
    ready: &mut dyn FnMut(u64),
) -> Result<Spawned<u64, u64>, Failure> {
    let argument = program.argument;
    start(program, budget, stack_pages, None, Some(context), &mut |child| {
        ready(child);
        Ok(argument)
    })
}

/// `spawn_with`, whose `ready` also makes what the child is to find at its
/// start: it answers the child's argument, in place of `program.argument`. If
/// it fails, the child does not start.
pub fn spawn_prepared(
    program: &Program<'_>,
    budget: u64,
    stack_pages: u64,
    ready: &mut dyn FnMut(u64) -> Result<u64, Error>,
) -> Result<Spawned<u64, u64>, Failure> {
    start(program, budget, stack_pages, None, None, ready)
}

/// What the caller of [`spawn_linked`] writes into its program: the table, for
/// a program moved by the slide given.
pub type Link<'l> = &'l mut dyn FnMut(u64) -> Result<alloc::vec::Vec<u8>, Error>;

/// [`spawn_prepared`] of a program that needs shared libraries: `link`, told
/// how far the program is moved, answers the words to write into it
/// (`loader::Image::with_relocations`), before anything is made for it.
pub fn spawn_linked(
    program: &Program<'_>,
    budget: u64,
    stack_pages: u64,
    link: Link<'_>,
    ready: &mut dyn FnMut(u64) -> Result<u64, Error>,
) -> Result<Spawned<u64, u64>, Failure> {
    start(program, budget, stack_pages, Some(link), None, ready)
}

fn start(
    program: &Program<'_>,
    budget: u64,
    stack_pages: u64,
    link: Option<Link<'_>>,
    context: Option<u64>,
    ready: &mut dyn FnMut(u64) -> Result<u64, Error>,
) -> Result<Spawned<u64, u64>, Failure> {
    let read = if link.is_some() { parse_needing } else { parse };
    let mut image = read(program.image, MACHINE, &Limits::NACRE).map_err(Failure::Image)?;
    let table;
    let mut stack = Stack::at_default(&Limits::NACRE, stack_pages);
    // Where the child goes: somewhere of its own if this program has a seed
    // and the image can move, or where it was linked (`aslr.rs`).
    // The child's note is written here alone, its seed with it, and wiped
    // below.
    let mut note = [0; BLOCK];
    // An image too widely spread to be placed is refused: loading it where it
    // was linked would turn off its own random addresses.
    if image.position_independent()
        && aslr::places_children()
        && !loader::place::placeable(&Limits::NACRE, image.span(), stack_pages)
    {
        return Err(Failure::Image(loader::ElfError::OutsideUserMemory));
    }
    let placed = if image.position_independent() {
        aslr::child(program.starts_programs, image.span(), stack_pages, &mut note)
    } else {
        None
    };
    if let Some(place) = placed {
        image = image.slid(place.slide).map_err(Failure::Image)?;
        stack.top = place.stack_top;
    }
    if let Some(link) = link {
        table = link(placed.map_or(0, |place| place.slide))
            .map_err(|_| Failure::Image(loader::ElfError::RelocationTable))?;
        image = image.with_relocations(&table).map_err(Failure::Image)?;
    }
    let mut plan = Plan::new(&image, stack, &Limits::NACRE).map_err(Failure::Plan)?;
    if placed.is_some() {
        plan = plan.with_note(&note).map_err(Failure::Plan)?;
    }
    CHILD.store(placed.map_or(0, |place| place.windows), Relaxed);
    SLIDE.store(placed.map_or(0, |place| place.slide), Relaxed);
    let request = SpawnRequest {
        budget,
        capabilities: program.capabilities,
        argument: program.argument,
    };
    let mut spawner = Spawner {
        name: program.name,
        ready,
        context,
        child: 0,
        // `span` is of the image as linked.
        address: image.span().0 + placed.map_or(0, |place| place.slide),
        place: placed,
    };
    let spawned = execute(&mut spawner, &plan, &request).map_err(Failure::Call);
    // It held the child's seed.
    aslr::wipe(&mut note);
    spawned
}

/// Set by a program that starts so many that a line for each is no use.
static QUIET: AtomicBool = AtomicBool::new(false);

/// No more "loaded" lines from this program: for a measurement that starts
/// and destroys programs in a loop.
pub fn quiet() {
    QUIET.store(true, Relaxed);
}

/// `loader::Builder` with the system calls. Capabilities are named by slot.
struct Spawner<'a> {
    name: &'a str,
    ready: &'a mut dyn FnMut(u64) -> Result<u64, Error>,
    /// What the first thread is bound to.
    context: Option<u64>,
    child: u64,
    /// Where the image's lowest page goes, and the rest if it was placed.
    address: u64,
    place: Option<Place>,
}

impl Builder for Spawner<'_> {
    type Error = Error;
    type Memory = u64;
    type Child = u64;
    type Thread = u64;

    fn domain_create(&mut self, budget: u64) -> Result<u64, Error> {
        self.child = domain_create(budget, self.name)?;
        Ok(self.child)
    }

    fn allocate(&mut self, budget: u64, pages: u64) -> Result<u64, Error> {
        allocate_from(budget, pages as usize)
    }

    fn copy(&mut self, memory: u64, offset: u64, bytes: &[u8], relocations: Relocations<'_>) -> Result<(), Error> {
        // Mapped through a capability of its own, which is then deleted: that
        // removes the mapping, and there is no other way to.
        let through = derive(memory, rights::READ | rights::WRITE, 0)?;
        let window = fill_address();
        let mapped = map(through, fill_at(offset as usize + bytes.len()));
        if mapped.is_ok() {
            // SAFETY: the object was just mapped writable at `window`, where
            // nothing else of this program's is, and the plan keeps `offset`
            // and `bytes` inside it; `bytes` is memory of ours mapped
            // elsewhere. The child does not run yet, so nothing else touches
            // the object.
            unsafe {
                let to = (window + offset as usize) as *mut u8;
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
                // Each is eight of the bytes just copied: the loader checked.
                for (at, value) in relocations.iter() {
                    to.add(at as usize).cast::<[u8; 8]>().write_unaligned(value.to_le_bytes());
                }
            }
        }
        let removed = delete(through);
        mapped.and(removed)
    }

    fn map_into(
        &mut self,
        child: u64,
        memory: u64,
        address: u64,
        access: Access,
    ) -> Result<(), Error> {
        let access = match access {
            Access::ReadOnly => abi::access::READ_ONLY,
            Access::ReadWrite => abi::access::READ_WRITE,
            Access::ReadExecute => abi::access::READ_EXECUTE,
        };
        map_into(child, memory, Addr::fixed(address as usize), access)
    }

    fn release(&mut self, memory: u64) -> Result<(), Error> {
        // The child's mapping is derived from this capability and holds the
        // memory, so it stays.
        delete(memory)
    }

    fn give(
        &mut self,
        child: u64,
        slot_here: u64,
        slot_there: u64,
        rights: u64,
        badge: u64,
    ) -> Result<(), Error> {
        domain_give(child, slot_here, slot_there, rights, badge)
    }

    fn thread_create(&mut self, budget: u64, child: u64) -> Result<u64, Error> {
        thread_create_in(budget, child)
    }

    fn thread_start(
        &mut self,
        thread: u64,
        entry: u64,
        stack: u64,
        _argument: u64,
    ) -> Result<(), Error> {
        // The parent's line, not the kernel's: program output is not in the
        // log that `log` shows.
        if !QUIET.load(Relaxed) {
            match self.place {
                Some(place) => println!(
                    "loaded {} at {:#x} (stack {:#x}, heap {:#x})",
                    self.name, self.address, place.stack_top, place.heap
                ),
                None => println!("loaded {} at {:#x} ({})", self.name, self.address, aslr::fixed_because()),
            }
        }
        let argument = (self.ready)(self.child)?;
        if let Some(context) = self.context {
            crate::context_bind(context, thread)?;
        }
        thread_start_at(thread, entry, stack, argument)
    }

    fn abandon(&mut self, child: u64, thread: Option<u64>) {
        let _ = domain_end(child);
        if let Some(thread) = thread {
            let _ = delete(thread);
        }
        let _ = delete(child);
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[WINDOW];
