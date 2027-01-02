//! The world the property tests and the random crash tests run in: a store,
//! the model beside it, and steps that are applied to both.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use super::{adds_up, pattern, same, same_head, sound, stamp};
use nacre_fs::model::{self, Answer, Model, Op, observe};
use nacre_fs::*;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

/// A device a test can ask how many requests it has logged.
pub trait Probe: BlockDevice + Sized {
    fn mark(&self) -> usize;
}

impl Probe for MemDevice {
    fn mark(&self) -> usize {
        0
    }
}

impl Probe for FaultDevice {
    fn mark(&self) -> usize {
        self.log().len()
    }
}

pub const BLOCKS: u64 = 8192; // 32 MiB

fn name() -> impl Strategy<Value = String> {
    prop_oneof![
        30 => prop::sample::select(vec!["a", "b", "c", "d"]).prop_map(String::from),
        1 => prop::sample::select(vec!["", ".", "..", "x/y", "é", "a\0"]).prop_map(String::from),
    ]
}

fn path() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(vec!["a", "b", "c", "d"]), 0..3).prop_map(|parts| parts.join("/"))
}

fn data() -> impl Strategy<Value = Vec<u8>> {
    let sized = |range: std::ops::Range<usize>| (range, any::<u64>()).prop_map(|(n, seed)| pattern(seed, n));
    prop_oneof![
        5 => sized(0..64),
        3 => sized(1500..2600),
        3 => sized(3000..20_000),
        1 => sized(100_000..300_000),
    ]
}

fn offset() -> impl Strategy<Value = u64> {
    prop_oneof![4 => 0u64..100, 3 => 0u64..5000, 2 => 0u64..40_000, 1 => 0u64..600_000]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (path(), name(), prop::sample::select(vec![12u8, 13, 17])).prop_map(|(dir, name, shift)| Op::CreateFile { dir, name, shift }),
        2 => (path(), name(), prop::sample::select(vec![12u8, 13]), 0u8..5).prop_map(|(dir, name, shift, flags)| Op::CreateFlagged { dir, name, shift, flags: FileFlags(flags) }),
        1 => (path(), any::<bool>()).prop_map(|(path, on)| Op::SetNeverPurge { path, on }),
        4 => (path(), name()).prop_map(|(dir, name)| Op::Mkdir { dir, name }),
        3 => (path(), name()).prop_map(|(dir, name)| Op::Remove { dir, name }),
        3 => (path(), name(), path(), name()).prop_map(|(from, name, to, to_name)| Op::Rename { from, name, to, to_name }),
        2 => (path(), path(), name()).prop_map(|(file, dir, name)| Op::Link { file, dir, name }),
        8 => (path(), offset(), data()).prop_map(|(path, offset, data)| Op::Write { path, offset, data }),
        3 => (path(), data()).prop_map(|(path, data)| Op::Append { path, data }),
        3 => (path(), offset()).prop_map(|(path, size)| Op::Truncate { path, size }),
        2 => (path(), name(), prop::option::of(prop::collection::vec(any::<u8>(), 0..40)))
            .prop_map(|(path, name, value)| Op::SetAttr { path, name, value }),
        2 => (path(), offset(), 0usize..70_000).prop_map(|(path, offset, length)| Op::Read { path, offset, length }),
        1 => path().prop_map(|dir| Op::List { dir }),
        1 => path().prop_map(|path| Op::Stat { path }),
        1 => (path(), name()).prop_map(|(path, name)| Op::GetAttr { path, name }),
    ]
}

#[derive(Clone, Debug)]
pub enum End {
    Atomic,
    Durable,
    Abort,
}

/// An operation chosen when it runs, among the files and directories the
/// transaction can see then: so that most of them succeed and the volume
/// grows large enough for its tree to have levels.
pub type Guided = (u8, u16, u16, u32, u64);

pub fn guided(view: &Model, (kind, a, b, size, seed): Guided) -> Op {
    let tree = view.tree();
    let dirs: Vec<&String> = tree.iter().filter(|(_, e)| e.facts.kind == Kind::Dir).map(|(p, _)| p).collect();
    let files: Vec<&String> = tree.iter().filter(|(_, e)| e.facts.kind == Kind::File).map(|(p, _)| p).collect();
    let dir = dirs[a as usize % dirs.len()].clone();
    let file = files.get(b as usize % files.len().max(1)).map(|p| (*p).clone());
    let split = |path: &str| match path.rsplit_once('/') {
        Some((dir, name)) => (dir.to_string(), name.to_string()),
        None => (String::new(), path.to_string()),
    };
    let length = match size % 8 {
        0..=3 => size as usize % 3000,
        4..=6 => size as usize % 30_000,
        _ => size as usize % 400_000,
    };
    match (kind % 16, file) {
        (0 | 1, _) | (_, None) if (seed >> 8) % 3 == 0 => Op::CreateFlagged {
            dir,
            name: format!("f{}", b % 12),
            shift: [12, 13, 17][seed as usize % 3],
            flags: FileFlags(1 + (seed >> 12) as u8 % 3),
        },
        (0 | 1, _) | (_, None) => Op::CreateFile { dir, name: format!("f{}", b % 12), shift: [12, 13, 17][seed as usize % 3] },
        (3, Some(path)) if seed % 4 == 0 => Op::SetNeverPurge { path, on: seed & 16 != 0 },
        (2, _) if dir.matches('/').count() < 2 => Op::Mkdir { dir, name: format!("d{}", b % 3) },
        (3, Some(path)) => Op::SetAttr { path, name: format!("big.{}", a % 5), value: Some(pattern(seed, 2000 + size as usize % 2097)) },
        (2..=7, Some(path)) => Op::Write { path, offset: (seed % 300_000) & !(seed >> 60 & 0xfff), data: pattern(seed, length) },
        (8, Some(path)) => Op::Append { path, data: pattern(seed, length % 9000) },
        (9, Some(path)) => Op::Truncate { path, size: seed % 200_000 },
        (10 | 11, Some(path)) => {
            let (dir, name) = split(&path);
            Op::Remove { dir, name }
        }
        (12, Some(path)) => {
            let (from, name) = split(&path);
            Op::Rename { from, name, to: dir, to_name: format!("f{}", a % 12) }
        }
        (13, Some(path)) => Op::Link { file: path, dir, name: format!("l{}", a % 4) },
        (14, Some(path)) => Op::SetAttr { path, name: format!("user.{}", a % 3), value: (seed % 5 != 0).then(|| pattern(seed, size as usize % 4097)) },
        (_, Some(_)) => {
            // Move or remove a directory.
            let victim = dirs[b as usize % dirs.len()];
            let (from, name) = split(victim);
            if seed % 3 == 0 {
                Op::Remove { dir: from, name }
            } else {
                Op::Rename { from, name, to: dir, to_name: format!("d{}", a % 3) }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum Step {
    Busy(Vec<Guided>, End),
    Txn(Vec<Op>, End),
    Race(Vec<Op>, Vec<Op>),
    Checkpoint,
    Pin(u8, u8),
    Unpin(u8),
    Drop(u8),
    Reopen(bool),
    History(u8, u8),
    /// The next of [`World::spare`] becomes a part, if there is one.
    Join,
    /// One of the parts, by this number, begins to leave, if it may.
    Separate(u8),
    /// The same, and a change that nobody waits for comes before its first step.
    SeparateAnd(u8, Vec<Guided>),
    /// So many steps of its move, each of so many blocks. Once it has left it
    /// is a spare partition again.
    Move(u8, u8),
    /// It stays, if it still can.
    Stay,
}

/// [`step`], with joinings and separations among them.
pub fn step_or_parts() -> impl Strategy<Value = Step> {
    prop_oneof![
        30 => step(),
        3 => Just(Step::Join),
        3 => any::<u8>().prop_map(Step::Separate),
        4 => (any::<u8>(), prop::collection::vec(any::<Guided>(), 1..5)).prop_map(|(which, ops)| Step::SeparateAnd(which, ops)),
        // Mostly a few, so that programs' changes come between any two.
        25 => (1u8..4, 1u8..80).prop_map(|(steps, blocks)| Step::Move(steps, blocks)),
        8 => (1u8..80, 1u8..80).prop_map(|(steps, blocks)| Step::Move(steps, blocks)),
        2 => Just(Step::Stay),
    ]
}

pub fn step() -> impl Strategy<Value = Step> {
    let ops = || prop::collection::vec(op(), 1..6);
    let end = || prop_oneof![4 => Just(End::Atomic), 2 => Just(End::Durable), 1 => Just(End::Abort)];
    prop_oneof![
        20 => (prop::collection::vec(any::<Guided>(), 1..8), end()).prop_map(|(o, e)| Step::Busy(o, e)),
        6 => (ops(), prop_oneof![3 => Just(End::Atomic), 2 => Just(End::Durable), 1 => Just(End::Abort)]).prop_map(|(o, e)| Step::Txn(o, e)),
        3 => (ops(), ops()).prop_map(|(a, b)| Step::Race(a, b)),
        3 => Just(Step::Checkpoint),
        1 => (0u8..3, any::<u8>()).prop_map(|(n, c)| Step::Pin(n, c)),
        1 => (0u8..3).prop_map(Step::Unpin),
        2 => any::<u8>().prop_map(Step::Drop),
        2 => any::<bool>().prop_map(Step::Reopen),
        2 => (any::<u8>(), any::<u8>()).prop_map(|(a, b)| Step::History(a, b)),
    ]
}

/// The store, the model, and the model as it was at the last checkpoint:
/// what a crash goes back to.
pub struct World<D: Probe> {
    fs: Option<Fs<D>>,
    pub model: Model,
    pub durable: Model,
    pub clock: u64,
    /// The model at each checkpoint, with how many requests the device had
    /// logged when the checkpoint was acknowledged.
    pub snapshots: Vec<(usize, Model)>,
    /// The store made checkpoints of its own to find space: the snapshots
    /// do not have every one of them.
    pub reclaimed: bool,
    /// What the pool's `DIRTY_LIMIT` is set to after each opening.
    pub dirty_limit: Option<u64>,
    /// Partitions that no volume is on, for [`Step::Join`].
    pub spare: Vec<D>,
    /// Identifiers of parts given out so far, and separations done.
    pub joined: u8,
    pub left: u32,
}

pub fn fail(message: String) -> TestCaseError {
    TestCaseError::fail(message)
}

impl<D: Probe> World<D> {
    pub fn new(fs: Fs<D>) -> Self {
        let mark = fs.device().mark();
        Self {
            fs: Some(fs),
            model: Model::new(),
            durable: Model::new(),
            clock: 1,
            snapshots: vec![(mark, Model::new())],
            reclaimed: false,
            dirty_limit: None,
            spare: Vec::new(),
            joined: 0,
            left: 0,
        }
    }

    pub fn fs(&mut self) -> &mut Fs<D> {
        self.fs.as_mut().unwrap()
    }

    pub fn into_fs(self) -> Fs<D> {
        self.fs.unwrap()
    }

    fn saved(&mut self) {
        self.durable = self.model.clone();
        let mark = self.fs().device().mark();
        self.snapshots.push((mark, self.durable.clone()));
    }

    fn kept(&mut self) -> Vec<u64> {
        self.fs().commits().unwrap().iter().map(|c| c.sequence).collect()
    }

    /// After a checkpoint the store made on request.
    pub fn checkpointed(&mut self, sequence: u64) {
        if sequence > self.model.seq {
            if self.fs().head() == sequence {
                self.model.checkpointed(sequence);
            } else {
                self.model.advanced(sequence);
            }
        }
        self.saved();
    }

    /// Checkpoints that a change of the parts made: the first of them may hold
    /// the head as it was, and the others hold no change.
    fn caught_up(&mut self) {
        let sequence = self.fs().info().sequence;
        if sequence > self.model.seq {
            let head = self.fs().head();
            if !self.model.commits.contains_key(&head) {
                self.model.checkpointed(head);
            }
            if sequence > head {
                self.model.advanced(sequence);
            }
            self.saved();
        }
    }

    /// Brings the model up to date after `commit` answered `result` for a
    /// transaction that ran `ops` and saw `answers`.
    fn settle(&mut self, ops: &[Op], answers: &[Result<Answer, Error>], durable: bool, result: Result<u64, Error>, raced: bool, empty: bool) -> Result<(), TestCaseError> {
        let before = self.model.seq;
        let sequence = self.fs().info().sequence;
        let kept = self.kept();
        // Commits the store dropped to make room: never the head's, never a
        // pinned one.
        let pinned: BTreeSet<u64> = self.model.pins.values().copied().collect();
        let newest = self.model.commits.keys().next_back().copied();
        for gone in self.model.commits.keys().copied().filter(|s| !kept.contains(s)).collect::<Vec<_>>() {
            // The one that was the head may go once a checkpoint made for room
            // holds what it held, and more: that one is looked at below.
            let followed = kept.last().is_some_and(|&last| last > gone);
            prop_assert!(!pinned.contains(&gone) && (Some(gone) != newest || followed), "commit {} was dropped", gone);
            prop_assert!(!self.model.holds_never_purge(gone), "commit {} held a never-purge version and was dropped", gone);
            self.model.commits.remove(&gone);
        }
        // A transaction that changed nothing has nothing to replay: it read
        // the head as it was when it began, and that is where it stands in
        // the order.
        let applied = match result {
            Ok(_) => !empty,
            Err(Error::NoSpace) => false,
            Err(Error::Conflict) if raced => false,
            Err(error) => return Err(fail(format!("commit: {error:?}"))),
        };
        let last = durable && result.is_ok() && sequence > before;
        // Checkpoints made before the transaction was applied hold the head
        // as it was.
        for &made in &kept {
            if !self.model.commits.contains_key(&made) && !(last && made == sequence) {
                self.model.checkpointed(made);
            }
        }
        self.model.seq = if last { sequence - 1 } else { sequence };
        // An opening writes no root of its own, so these made room, also in the
        // first change after one.
        if self.model.seq > before {
            self.reclaimed = true;
            self.saved();
        }
        if applied {
            let quiet = self.model.seq == before;
            for (op, got) in ops.iter().zip(answers) {
                let want = self.model.apply(op);
                // Stamps seen inside the transaction are those of the
                // checkpoint it expected to land in.
                let stamped = matches!(want, Ok(Answer::Facts(_)));
                if quiet || !stamped {
                    prop_assert_eq!(got, &want, "replaying {:?}", op);
                }
            }
        }
        if last {
            self.checkpointed(sequence);
        }
        Ok(())
    }

    pub fn run(&mut self, step: &Step) -> Result<(), TestCaseError> {
        let root = self.fs().root();
        self.clock += 7;
        let now = stamp(self.clock);
        self.fs().set_time(now);
        let chosen;
        let step = match step {
            Step::Busy(raw, end) => {
                // Choose each operation from what the ones before it left.
                let mut view = self.model.clone();
                let mut ops = Vec::new();
                for &one in raw {
                    let op = guided(&view, one);
                    let _ = view.apply(&op);
                    ops.push(op);
                }
                chosen = Step::Txn(ops, end.clone());
                &chosen
            }
            other => other,
        };
        match step {
            Step::Busy(..) => unreachable!(),
            Step::Txn(ops, end) => {
                let mut txn = self.fs().begin();
                let mut view = self.model.clone();
                let mut answers = Vec::new();
                for op in ops {
                    let got = op.run(self.fs.as_mut().unwrap(), &mut txn, &root);
                    prop_assert_eq!(&got, &view.apply(op), "{:?}", op);
                    answers.push(got);
                }
                match end {
                    End::Abort => self.fs().abort(txn),
                    End::Atomic | End::Durable => {
                        let durable = matches!(end, End::Durable);
                        let empty = txn.is_empty();
                        let result = self.fs().commit(txn, if durable { Durability::Durable } else { Durability::Atomic });
                        self.settle(ops, &answers, durable, result, false, empty)?;
                    }
                }
            }
            Step::Race(a, b) => {
                // Two transactions begin on the same head. Each must see
                // only its own changes; the second to commit must either be
                // refused or have seen exactly what the first left.
                let mut first = self.fs().begin();
                let mut second = self.fs().begin();
                let (mut view_a, mut view_b) = (self.model.clone(), self.model.clone());
                let (mut answers_a, mut answers_b) = (Vec::new(), Vec::new());
                for i in 0..a.len().max(b.len()) {
                    if let Some(op) = a.get(i) {
                        let got = op.run(self.fs.as_mut().unwrap(), &mut first, &root);
                        prop_assert_eq!(&got, &view_a.apply(op), "first: {:?}", op);
                        answers_a.push(got);
                    }
                    if let Some(op) = b.get(i) {
                        let got = op.run(self.fs.as_mut().unwrap(), &mut second, &root);
                        prop_assert_eq!(&got, &view_b.apply(op), "second: {:?}", op);
                        answers_b.push(got);
                    }
                }
                let empty = (first.is_empty(), second.is_empty());
                let result = self.fs().commit(first, Durability::Atomic);
                self.settle(a, &answers_a, false, result, false, empty.0)?;
                let result = self.fs().commit(second, Durability::Atomic);
                self.settle(b, &answers_b, false, result, true, empty.1)?;
            }
            Step::Checkpoint => {
                let sequence = self.fs().checkpoint().map_err(|e| fail(format!("checkpoint: {e:?}")))?;
                self.checkpointed(sequence);
                same(self.fs.as_mut().unwrap(), &self.model).map_err(fail)?;
                sound(self.fs.as_mut().unwrap()).map_err(fail)?;
            }
            Step::Pin(n, which) => {
                let kept = self.kept();
                let sequence = kept[*which as usize % kept.len()];
                let name = format!("pin{n}");
                let want = if self.model.pins.contains_key(&name) { Err(Error::Exists) } else { Ok(()) };
                prop_assert_eq!(self.fs().pin(&name, sequence), want);
                if want.is_ok() {
                    self.model.pins.insert(name, sequence);
                }
            }
            Step::Unpin(n) => {
                let name = format!("pin{n}");
                let want = self.model.pins.remove(&name).map(|_| ()).ok_or(Error::NotFound);
                prop_assert_eq!(self.fs().unpin(&name), want);
            }
            Step::Drop(which) => {
                let kept = self.kept();
                let sequence = kept[*which as usize % kept.len()];
                let held = sequence == self.fs().head() || self.model.pins.values().any(|&s| s == sequence);
                let before = self.fs().usage().unwrap();
                let promised = self.fs().would_free(sequence);
                let result = self.fs().drop_commit(sequence);
                if held {
                    prop_assert_eq!(result, Err(Error::Pinned));
                    prop_assert_eq!(promised, Err(Error::Pinned));
                } else if self.model.holds_never_purge(sequence) {
                    prop_assert_eq!(result, Err(Error::NeverPurge));
                    prop_assert_eq!(promised, Err(Error::NeverPurge));
                } else {
                    let freed = result.map_err(|e| fail(format!("drop: {e:?}")))?;
                    prop_assert_eq!(promised, Ok(freed));
                    let after = self.fs().usage().unwrap();
                    prop_assert_eq!(before.history_blocks - freed, after.history_blocks);
                    prop_assert_eq!(before.head_blocks, after.head_blocks);
                    self.model.commits.remove(&sequence);
                }
            }
            Step::Reopen(clean) => {
                if *clean {
                    let sequence = self.fs().checkpoint().map_err(|e| fail(format!("checkpoint: {e:?}")))?;
                    self.checkpointed(sequence);
                }
                // In any order.
                let mut devices = self.fs.take().unwrap().into_devices();
                devices.reverse();
                self.fs = Some(Fs::open_parts(devices, OpenOptions::default()).map_err(|e| fail(format!("open: {e:?}")))?);
                if let Some(limit) = self.dirty_limit {
                    self.fs().set_dirty_limit(limit);
                }
                self.model = self.durable.clone();
                self.model.crash();
                same(self.fs.as_mut().unwrap(), &self.model).map_err(fail)?;
                sound(self.fs.as_mut().unwrap()).map_err(fail)?;
            }
            Step::Join => {
                if self.fs().parts().len() == 4 {
                    return Ok(());
                }
                let Some(device) = self.spare.pop() else { return Ok(()) };
                self.joined += 1;
                let id = self.joined;
                let sequence = self.fs().checkpoint().map_err(|e| fail(format!("checkpoint: {e:?}")))?;
                self.checkpointed(sequence);
                let parts = self.fs().parts().len();
                let before = self.fs().info();
                let fs = self.fs();
                fs.set_smallest_part(256);
                fs.join(device, [id; 16]).map_err(|e| fail(format!("join: {e:?}")))?;
                let info = self.fs().info();
                prop_assert_eq!((self.fs().parts().len(), info.sequence), (parts + 1, sequence + 1));
                prop_assert!(info.data_blocks > before.data_blocks && info.free_blocks > before.free_blocks);
                self.checkpointed(info.sequence);
                same(self.fs.as_mut().unwrap(), &self.model).map_err(fail)?;
                sound(self.fs.as_mut().unwrap()).map_err(fail)?;
            }
            Step::Separate(which) => {
                let parts = self.fs().parts().to_vec();
                let id = parts[*which as usize % parts.len()].id;
                let began = self.fs().separate(&id);
                self.caught_up();
                prop_assert!(
                    matches!(began, Ok(()) | Err(Error::NotSeparated(_) | Error::RoomMissing(_) | Error::NoSpace)),
                    "separate: {:?}",
                    began
                );
                if !self.fs().unsaved() {
                    same(self.fs.as_mut().unwrap(), &self.model).map_err(fail)?;
                    sound(self.fs.as_mut().unwrap()).map_err(fail)?;
                }
            }
            Step::SeparateAnd(which, ops) => {
                self.run(&Step::Separate(*which))?;
                // A pin, an old version, or an overwrite: each changes other
                // leaves of the pool's tree.
                let pin = self.model.pins.keys().nth(*which as usize % self.model.pins.len().max(1)).cloned();
                match (which % 3, pin) {
                    (0, Some(name)) => {
                        prop_assert_eq!(self.fs().unpin(&name), Ok(()));
                        self.model.pins.remove(&name);
                    }
                    (1, _) => self.run(&Step::Drop(*which / 3))?,
                    _ => self.run(&Step::Busy(ops.clone(), End::Atomic))?,
                }
                self.run(&Step::Move(3, 20))?;
            }
            Step::Move(steps, blocks) => {
                let slice = Slice { blocks: u64::from(*blocks), pieces: 1 + *blocks as usize / 4 };
                for _ in 0..*steps {
                    let leaving = self.fs().separation().is_some();
                    let moving = self.fs().move_some(slice).map_err(|e| fail(format!("move: {e:?}")))?;
                    self.caught_up();
                    adds_up(self.fs.as_mut().unwrap()).map_err(fail)?;
                    if !self.fs().unsaved() {
                        sound(self.fs.as_mut().unwrap()).map_err(fail)?;
                    }
                    prop_assert!(moving != Moving::Unread);
                    if moving != Moving::More {
                        if leaving && moving == Moving::Done {
                            self.left += 1;
                            let gone = self.fs().take_separated();
                            prop_assert!(gone.is_some());
                            self.spare.extend(gone);
                        }
                        break;
                    }
                }
            }
            Step::Stay => {
                let stays = self.fs().stop_separating();
                self.caught_up();
                prop_assert!(matches!(stays, Ok(()) | Err(Error::NotFound | Error::NotSeparated(_) | Error::NoSpace)), "stay: {:?}", stays);
            }
            Step::History(a, b) => {
                let kept = self.kept();
                let old = kept[*a as usize % kept.len()];
                let new = kept[*b as usize % kept.len()];
                let (old, new) = (old.min(new), old.max(new));
                let changes = self.fs().diff(old, new).map_err(|e| fail(format!("diff: {e:?}")))?;
                // Everything that differs between the two commits, read out
                // in full, is in the diff.
                let before = by_id(self.fs.as_mut().unwrap(), old);
                let after = by_id(self.fs.as_mut().unwrap(), new);
                let ids: BTreeSet<u64> = changes.iter().map(|c| c.id).collect();
                for id in before.keys().chain(after.keys()) {
                    if before.get(id) != after.get(id) {
                        prop_assert!(ids.contains(id), "object {} differs between {} and {} and is not in the diff", id, old, new);
                    }
                }
                for change in &changes {
                    prop_assert_eq!(change.created, !before.contains_key(&change.id) && after.contains_key(&change.id));
                    prop_assert_eq!(change.removed, before.contains_key(&change.id) && !after.contains_key(&change.id));
                }
                prop_assert!(self.fs().diff(new, new).unwrap().is_empty());
                // The versions of every object of the newer commit: stamps
                // fall, and each names a commit that holds that form.
                let at = self.fs().open_at(&root, new).unwrap();
                for entry in self.fs().list(None, &at, None, 8).unwrap() {
                    let handle = self.fs().lookup(None, &at, &entry.name).unwrap();
                    if self.fs().stat(None, &handle).unwrap().flags.has(FileFlags::NO_HISTORY) {
                        // No history to list from an older commit, and none
                        // to open.
                        prop_assert_eq!(self.fs().versions(&handle), Err(Error::NoHistory));
                        prop_assert_eq!(self.fs().open_at(&handle, new).err(), Some(Error::NoHistory));
                        continue;
                    }
                    let versions = self.fs().versions(&handle).map_err(|e| fail(format!("versions: {e:?}")))?;
                    prop_assert!(!versions.is_empty());
                    prop_assert_eq!(versions[0].commit, Some(new));
                    for pair in versions.windows(2) {
                        prop_assert!(pair[0].changed > pair[1].changed);
                    }
                    for version in versions {
                        let then = self.fs().open_at(&handle, version.commit.unwrap()).unwrap();
                        let stat = self.fs().stat(None, &then).unwrap();
                        prop_assert_eq!((stat.changed, stat.size), (version.changed, version.size));
                    }
                }
            }
        }
        // Where partitions come and go, after every step: it walks all there is.
        if self.joined != 0 {
            adds_up(self.fs.as_mut().unwrap()).map_err(fail)?;
        }
        same_head(self.fs.as_mut().unwrap(), &self.model).map_err(fail)
    }
}

/// Every object of a commit by id: what it is, its bytes, attributes and
/// entries.
#[allow(clippy::type_complexity)]
fn by_id<D: BlockDevice>(fs: &mut Fs<D>, sequence: u64) -> BTreeMap<u64, (model::Entry, Vec<(String, u64)>)> {
    let root = fs.root();
    let at = fs.open_at(&root, sequence).unwrap();
    let mut out = BTreeMap::new();
    let mut stack = vec![at];
    while let Some(handle) = stack.pop() {
        let mut names = Vec::new();
        if handle.kind() == Kind::Dir {
            for entry in fs.list(None, &handle, None, usize::MAX).unwrap() {
                stack.push(fs.lookup(None, &handle, &entry.name).unwrap());
                names.push((entry.name, entry.id));
            }
        }
        let whole = observe(fs, &handle.derive(Rights::READ)).ok();
        let entry = match whole {
            Some(mut tree) => tree.remove("").unwrap(),
            // A directory cannot be listed with READ alone: take its facts.
            None => {
                let stat = fs.stat(None, &handle).unwrap();
                model::Entry {
                    facts: model::Facts {
                        kind: stat.kind,
                        size: stat.size,
                        links: stat.links,
                        created: stat.created,
                        changed: stat.changed,
                        flags: stat.flags,
                    },
                    bytes: Vec::new(),
                    attrs: fs.attrs(None, &handle).unwrap().into_iter().collect(),
                }
            }
        };
        out.insert(handle.id(), (entry, names));
    }
    out
}

