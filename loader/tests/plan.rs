//! The plan and the executor.

mod common;

use common::*;
use loader::*;

const L: Limits = Limits::NACRE;

fn plan_of(bytes: &[u8], stack: Stack) -> Result<Plan<'_>, PlanError> {
    Plan::new(&parse(bytes, machine::AARCH64, &L).unwrap(), stack, &L)
}

fn two_segments() -> Vec<u8> {
    let segments = [
        seg(R | X, BASE, 8, 8),
        Seg {
            offset: 8,
            ..seg(R | W, BASE + PAGE + 16, 4, 2 * PAGE)
        },
    ];
    image(BASE + 4, &segments, b"codecodedata")
}

#[test]
fn a_plan_says_what_to_do() {
    let bytes = two_segments();
    let stack = Stack::at_default(&L, 4);
    let plan = plan_of(&bytes, stack).unwrap();
    assert_eq!(plan.entry(), BASE + 4);
    assert_eq!(plan.stack_top(), BASE + (1 << 30));
    let step = |kind, address, pages, offset, data: &'static [u8], access| Step {
        relocations: Relocations::NONE,
        kind,
        address,
        pages,
        offset,
        data,
        access,
    };
    assert_eq!(
        plan.steps().collect::<Vec<_>>(),
        [
            step(
                StepKind::Segment,
                BASE,
                1,
                0,
                b"codecode",
                Access::ReadExecute
            ),
            step(
                StepKind::Segment,
                BASE + PAGE,
                3,
                16,
                b"data",
                Access::ReadWrite
            ),
            step(
                StepKind::Stack,
                stack.top - 4 * PAGE,
                4,
                0,
                b"",
                Access::ReadWrite
            ),
        ]
    );
    assert_eq!(plan.memory_pages(), 8);
    assert_eq!(plan.steps().nth(1).unwrap().zero_fill(), 3 * PAGE - 4);
}

/// A segment is one memory object whatever its size (it was cut into
/// objects of 2 MiB while that was the most the kernel gave).
#[test]
fn a_big_segment_is_one_object() {
    let size = 3 * 512 * PAGE as usize;
    let payload: Vec<u8> = (0..size + 100).map(|i| (i % 251) as u8).collect();
    let length = payload.len() as u64;
    let bytes = image(
        BASE + 1,
        &[seg(X, BASE + 1, length, length + 3 * 512 * PAGE)],
        &payload,
    );
    let plan = plan_of(&bytes, Stack::at_default(&L, 1)).unwrap();
    let steps: Vec<_> = plan.steps().collect();
    assert_eq!(steps.len(), 2);
    assert_eq!((steps[0].address, steps[0].pages), (BASE, 6 * 512 + 1));
    assert_eq!(steps[0].offset, 1);
    assert_eq!(steps[0].data, payload);
    assert_eq!(steps[0].zero_fill(), steps[0].size() - length);
    assert_eq!(plan.memory_pages(), 6 * 512 + 2);
}

/// As many steps as the image has segments, and the stack's.
#[test]
fn a_plan_has_a_step_for_every_segment() {
    let segments: Vec<Seg> = (0..300u64).map(|i| seg(X, BASE + 2 * i * PAGE, 0, 1)).collect();
    let bytes = image(BASE, &segments, b"");
    let plan = plan_of(&bytes, Stack::at_default(&L, 2)).unwrap();
    assert_eq!(plan.steps().count(), 301);
    assert_eq!(plan.memory_pages(), 302);
    let last = plan.steps().last().unwrap();
    assert_eq!((last.kind, last.pages), (StepKind::Stack, 2));
}

#[test]
fn the_stack_is_checked() {
    let bytes = two_segments();
    let fails = |top, pages| plan_of(&bytes, Stack { top, pages }).unwrap_err();
    let top = BASE + (1 << 30);
    assert_eq!(fails(top, 0), PlanError::EmptyStack);
    assert_eq!(fails(top + 1, 1), PlanError::StackAlignment);
    assert_eq!(fails(BASE, 1), PlanError::StackOutsideUserMemory);
    assert_eq!(
        fails(L.user_end + PAGE, 1),
        PlanError::StackOutsideUserMemory
    );
    assert_eq!(fails(top, u64::MAX), PlanError::StackOutsideUserMemory);
    assert_eq!(fails(BASE + 4 * PAGE, 1), PlanError::StackOverlapsSegment);
    assert!(
        plan_of(
            &bytes,
            Stack {
                top: BASE + 5 * PAGE,
                pages: 1
            }
        )
        .is_ok()
    );
    // A stack of any size that fits is one object.
    let plan = plan_of(&bytes, Stack { top, pages: 100_000 }).unwrap();
    assert_eq!(plan.steps().last().unwrap().pages, 100_000);
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum Op {
    Domain(u64),
    Allocate(u64, u64),
    Copy(u32, u64, Vec<u8>),
    Map(u32, u64, Access),
    Release(u32),
    Give(u64, u64, u64, u64),
    Thread(u64),
    Start(u64, u64, u64),
    Abandon(bool),
}

/// Records what it is asked, and fails the call numbered `fail`.
#[derive(Default)]
struct Recorder {
    ops: Vec<Op>,
    memories: u32,
    fail: Option<usize>,
}

impl Recorder {
    fn record(&mut self, op: Op) -> Result<(), usize> {
        let n = self.ops.len();
        self.ops.push(op);
        if self.fail == Some(n) { Err(n) } else { Ok(()) }
    }
}

impl Builder for Recorder {
    type Error = usize;
    type Memory = u32;
    type Child = ();
    type Thread = ();

    fn domain_create(&mut self, budget: u64) -> Result<(), usize> {
        self.record(Op::Domain(budget))
    }
    fn allocate(&mut self, budget: u64, pages: u64) -> Result<u32, usize> {
        self.record(Op::Allocate(budget, pages))?;
        self.memories += 1;
        Ok(self.memories)
    }
    fn copy(&mut self, memory: u32, offset: u64, bytes: &[u8], _: Relocations<'_>) -> Result<(), usize> {
        self.record(Op::Copy(memory, offset, bytes.to_vec()))
    }
    fn map_into(&mut self, (): (), memory: u32, address: u64, a: Access) -> Result<(), usize> {
        self.record(Op::Map(memory, address, a))
    }
    fn release(&mut self, memory: u32) -> Result<(), usize> {
        self.record(Op::Release(memory))
    }
    fn give(&mut self, (): (), from: u64, to: u64, rights: u64, badge: u64) -> Result<(), usize> {
        self.record(Op::Give(from, to, rights, badge))
    }
    fn thread_create(&mut self, budget: u64, (): ()) -> Result<(), usize> {
        self.record(Op::Thread(budget))
    }
    fn thread_start(&mut self, (): (), entry: u64, stack: u64, arg: u64) -> Result<(), usize> {
        self.record(Op::Start(entry, stack, arg))
    }
    fn abandon(&mut self, (): (), thread: Option<()>) {
        self.ops.push(Op::Abandon(thread.is_some()));
    }
}

const REQUEST: SpawnRequest<'static> = SpawnRequest {
    budget: 31,
    capabilities: &[Give {
        from: 2,
        to: 0,
        rights: 1,
        badge: 7,
    }],
    argument: 42,
};

#[test]
fn the_executor_does_the_plan_in_order() {
    let bytes = two_segments();
    let plan = plan_of(&bytes, Stack::at_default(&L, 2)).unwrap();
    let mut recorder = Recorder::default();
    execute(&mut recorder, &plan, &REQUEST).unwrap();
    let top = BASE + (1 << 30);
    assert_eq!(
        recorder.ops,
        [
            Op::Domain(31),
            Op::Allocate(31, 1),
            Op::Copy(1, 0, b"codecode".to_vec()),
            Op::Map(1, BASE, Access::ReadExecute),
            Op::Release(1),
            Op::Allocate(31, 3),
            Op::Copy(2, 16, b"data".to_vec()),
            Op::Map(2, BASE + PAGE, Access::ReadWrite),
            Op::Release(2),
            Op::Allocate(31, 2),
            Op::Map(3, top - 2 * PAGE, Access::ReadWrite),
            Op::Release(3),
            Op::Give(2, 0, 1, 7),
            Op::Thread(31),
            Op::Start(BASE + 4, top, 42),
        ]
    );
}

#[test]
fn a_failure_anywhere_leaves_nothing() {
    let bytes = two_segments();
    let plan = plan_of(&bytes, Stack::at_default(&L, 2)).unwrap();
    for fail in 0..15 {
        let mut recorder = Recorder {
            fail: Some(fail),
            ..Recorder::default()
        };
        let error = execute(&mut recorder, &plan, &REQUEST).unwrap_err();
        assert_eq!(error.error, fail);
        let ops = &recorder.ops;
        let count = |f: fn(&Op) -> bool| ops.iter().filter(|o| f(o)).count();
        // Every object that was made is released.
        assert_eq!(
            count(|o| matches!(o, Op::Release(_))),
            recorder.memories as usize,
            "{fail}"
        );
        match fail {
            0 => assert_eq!(ops.len(), 1),
            _ => assert_eq!(
                ops.last(),
                Some(&Op::Abandon(error.stage == Stage::ThreadStart))
            ),
        }
    }
}
