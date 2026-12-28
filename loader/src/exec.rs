//! Performs a [`Plan`] through a [`Builder`].

use crate::elf::{Access, Relocations};
use crate::plan::Plan;

/// What a parent can do to build a child. The `user` library implements this
/// with the calls of docs/domains.md section 3; tests record what is asked.
///
/// `budget`, `slot_here` and `slot_there` are capability slots.
pub trait Builder {
    type Error;
    /// A memory object of the parent's.
    type Memory: Copy;
    /// A capability to the child domain.
    type Child: Copy;
    /// A capability to the child's thread.
    type Thread: Copy;

    /// `DOMAIN_CREATE (budget)` (call 24).
    fn domain_create(&mut self, budget: u64) -> Result<Self::Child, Self::Error>;

    /// `ALLOCATE (budget, pages)`: a new zeroed memory object.
    fn allocate(&mut self, budget: u64, pages: u64) -> Result<Self::Memory, Self::Error>;

    /// Writes `bytes` into `memory` from `offset`, then each of `relocations`
    /// (offsets from `offset`, eight bytes each, little-endian, inside
    /// `bytes`), through a mapping in the parent, and leaves no such mapping
    /// behind. There is no unmap call:
    /// mapping through a capability made by `DERIVE` and then deleting that
    /// capability removes the mapping.
    fn copy(
        &mut self,
        memory: Self::Memory,
        offset: u64,
        bytes: &[u8],
        relocations: Relocations<'_>,
    ) -> Result<(), Self::Error>;

    /// `MAP_INTO (child, memory, address, rights)` (call 26).
    fn map_into(
        &mut self,
        child: Self::Child,
        memory: Self::Memory,
        address: u64,
        access: Access,
    ) -> Result<(), Self::Error>;

    /// The parent is done with `memory`: drop its capability. **The child's
    /// mapping of it must stay.** (`DELETE` removes the mappings the caller
    /// made through the capability in its own space.)
    fn release(&mut self, memory: Self::Memory) -> Result<(), Self::Error>;

    /// `DOMAIN_GIVE (child, slot here, slot there, rights, badge)` (call 25).
    fn give(
        &mut self,
        child: Self::Child,
        slot_here: u64,
        slot_there: u64,
        rights: u64,
        badge: u64,
    ) -> Result<(), Self::Error>;

    /// `THREAD_CREATE (budget, child)` (call 20, extended).
    fn thread_create(
        &mut self,
        budget: u64,
        child: Self::Child,
    ) -> Result<Self::Thread, Self::Error>;

    /// `THREAD_START (thread, entry, stack, argument)` (call 21).
    fn thread_start(
        &mut self,
        thread: Self::Thread,
        entry: u64,
        stack: u64,
        argument: u64,
    ) -> Result<(), Self::Error>;

    /// Undoes a child that could not be finished: `DOMAIN_END (child)` (call
    /// 27), then drop the capability to it, and the one to `thread` if there
    /// is one. There is nobody to report a failure to.
    fn abandon(&mut self, child: Self::Child, thread: Option<Self::Thread>);
}

/// A capability the child starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Give {
    /// The parent's slot.
    pub from: u64,
    /// The child's slot.
    pub to: u64,
    /// `abi::rights`, no more than the parent's.
    pub rights: u64,
    pub badge: u64,
}

/// What the plan does not say about a child.
#[derive(Clone, Copy, Debug)]
pub struct SpawnRequest<'g> {
    /// The parent's slot of the budget that pays for everything.
    pub budget: u64,
    pub capabilities: &'g [Give],
    /// What the child's first thread gets in its first argument register.
    pub argument: u64,
}

/// A started child.
#[derive(Debug, PartialEq, Eq)]
pub struct Spawned<C, T> {
    pub child: C,
    pub thread: T,
}

/// Which part of a spawn failed. The index is of the plan's step, or of the
/// capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    DomainCreate,
    Allocate(usize),
    Copy(usize),
    MapInto(usize),
    Release(usize),
    Give(usize),
    ThreadCreate,
    ThreadStart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnError<E> {
    pub stage: Stage,
    pub error: E,
}

fn at<T, E>(stage: Stage, result: Result<T, E>) -> Result<T, SpawnError<E>> {
    result.map_err(|error| SpawnError { stage, error })
}

/// Builds and starts a child: the domain, each step of `plan`, the
/// capabilities, one thread. On failure the child is abandoned and every
/// memory object released.
#[allow(clippy::type_complexity)]
pub fn execute<B: Builder>(
    builder: &mut B,
    plan: &Plan<'_>,
    request: &SpawnRequest<'_>,
) -> Result<Spawned<B::Child, B::Thread>, SpawnError<B::Error>> {
    let child = at(Stage::DomainCreate, builder.domain_create(request.budget))?;
    let mut thread = None;
    let built = build(builder, child, &mut thread, plan, request);
    match built {
        Ok(thread) => Ok(Spawned { child, thread }),
        Err(error) => {
            builder.abandon(child, thread);
            Err(error)
        }
    }
}

fn build<B: Builder>(
    builder: &mut B,
    child: B::Child,
    made: &mut Option<B::Thread>,
    plan: &Plan<'_>,
    request: &SpawnRequest<'_>,
) -> Result<B::Thread, SpawnError<B::Error>> {
    for (i, step) in plan.steps().enumerate() {
        let memory = at(
            Stage::Allocate(i),
            builder.allocate(request.budget, step.pages),
        )?;
        let filled = fill(builder, child, memory, i, &step);
        // Released whether or not it was filled; the first error is the one
        // reported.
        let released = at(Stage::Release(i), builder.release(memory));
        filled.and(released)?;
    }
    for (i, give) in request.capabilities.iter().enumerate() {
        at(
            Stage::Give(i),
            builder.give(child, give.from, give.to, give.rights, give.badge),
        )?;
    }
    let thread = at(
        Stage::ThreadCreate,
        builder.thread_create(request.budget, child),
    )?;
    *made = Some(thread);
    at(
        Stage::ThreadStart,
        builder.thread_start(thread, plan.entry(), plan.stack_top(), request.argument),
    )?;
    Ok(thread)
}

fn fill<B: Builder>(
    builder: &mut B,
    child: B::Child,
    memory: B::Memory,
    i: usize,
    step: &crate::plan::Step<'_>,
) -> Result<(), SpawnError<B::Error>> {
    if !step.data.is_empty() {
        at(Stage::Copy(i), builder.copy(memory, step.offset, step.data, step.relocations))?;
    }
    at(
        Stage::MapInto(i),
        builder.map_into(child, memory, step.address, step.access),
    )
}
