//! The file service (`files/`, docs/filesystem-service.md) over a drive in
//! memory with a volatile cache. The input is a sequence of steps: a few
//! clients open sessions with their own rights and make requests, sensible
//! and not (handles and transactions of others and of the past, offsets and
//! lengths out of range, broken names, any label with any words); commits are
//! grouped and flushed; the clock moves; clients vanish; a device call fails
//! or the driver goes at any of them and the pool is put on a new one; the
//! service is restarted on the same drive, with or without a power cut. In
//! `files` a second partition of the drive joins the pool while all that goes on,
//! and either of the two leaves it again.
//!
//! Every `OK` is judged against a small model of the volume and of each
//! session: the handle must be one that session was given and not one more,
//! the rights it was given must allow the operation, what a transaction has
//! not committed is seen by nobody else, what is read is what the model holds
//! (in an older commit too), and a commit that succeeds must still apply to
//! the head. After the pool is opened again, whatever the reason, it holds
//! the model at its checkpoint, never one older than what was answered as
//! durable. At the end the pool passes the engine's check (`Fs::check`, what
//! `nacre-fs check` runs) and reads back after a power cut.
//!
//! Run with `cargo +nightly fuzz run files` from the repository root.
//!
//! **`files_damage`** (`files_damage.rs`, this file under another name) is the
//! same service and the same model over a drive that also returns damaged
//! data: flipped bits, what the block held before, another block's bytes,
//! zeros or noise; once, until the block is written, or for good; in any
//! block, labels and root records among them; also while the pool is opened,
//! opened again and put on a new driver. Then:
//!
//! - nothing panics, runs without end or grows without bound;
//! - every `OK` is still judged against the model, so no damaged byte is ever
//!   answered as data, and damage in one file does not show in another;
//! - `CORRUPT` and `FAILED` are answered only when something was damaged;
//! - an opening for writing shows nothing older than what was answered as
//!   durable, within one instance of the service always, and at a new instance
//!   unless both copies of the newest such root were read wrongly;
//! - an opening for reading only writes nothing, and where the checker and the
//!   scrub then report nothing, everything reads, as the model has it.
//!
//! A new instance that reads both copies of the newest root wrongly takes the
//! older pool (the format note's section 7 says so). What was durable after it
//! is given up, and the model goes back with it. Where the pool can then be
//! more than one of the model's histories, the run ends.
#![no_main]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use libfuzzer_sys::fuzz_target;
use nacre_files::open::{open_pool, open_volume};
use nacre_files::proto::{self, BUFFER, DURABLE, HANDLES, OP_MASK, ROOT_HANDLE, SESSIONS, TXN_BYTES, TXNS, kind, mark, op, status};
use nacre_files::service::group::{Flushed, Submitted};
use nacre_files::service::{Clock, Config, Interrupted, Joined, Reply, RewireError, Separated, Service};
use nacre_fs::device::BLOCK;
use nacre_fs::format::PartState;
use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, Error, FormatOptions, Fs, Kind, MemDevice, Moving, OpenOptions, Retention, Rights, Stamp, WallClock};

const SECOND: u64 = 1_000_000_000;
const PAGE: u64 = 4096;
/// Steps of one run at most.
const STEPS: usize = 160;
const TXN_AGE: u64 = 30 * SECOND;
const IDLE: u64 = 60 * SECOND;
/// Which of the two targets this is.
const DAMAGE: bool = same(env!("CARGO_BIN_NAME"), "files_damage");
/// Blocks of the drive's second partition, which is blank and may join the pool
/// (`files` only: what `files_damage` knows of where the labels and the roots are
/// is of a drive with one).
const SECOND_PART: u64 = 256;
/// A root slot's ring holds this many.
const SLOTS: u64 = nacre_fs::format::SLOTS;

const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut at = 0;
    while at < a.len() && at < b.len() && a[at] == b[at] {
        at += 1;
    }
    at == a.len() && at == b.len()
}

// ---------------------------------------------------------------- the drive

/// What the drive holds, and what it has only in its volatile cache.
struct Drive {
    stable: Vec<u8>,
    cache: BTreeMap<u64, Box<[u8]>>,
    /// What a failed flush gave up: reads still show it, the medium never
    /// gets it, and no later flush says so.
    given_up: BTreeMap<u64, Box<[u8]>>,
    /// Device calls that met a fault, damaged reads among them.
    faults: u32,
    /// The reads among them that were answered with a medium error.
    unread: u32,
    damage: Damage,
}

/// What the drive reads wrongly (`files_damage`).
#[derive(Default)]
struct Damage {
    /// What each block held before it was last written.
    before: BTreeMap<u64, Box<[u8]>>,
    /// The blocks written last, newest at the end.
    recent: Vec<u64>,
    /// Blocks that read wrongly, at every read.
    bad: BTreeMap<u64, Rot>,
    /// Reads of one block that go wrong once: the blocks read until then.
    once: Vec<(u32, Rot)>,
    /// Wrong blocks handed out so far.
    lies: u32,
    /// Which blocks they were, in order.
    lied: Vec<u64>,
    /// The root slots a wrong block was handed out of, by ring.
    roots: [u64; 2],
}

#[derive(Clone, Copy)]
struct Rot {
    how: u8,
    seed: u32,
    /// Writing the block does not mend it.
    sticky: bool,
}

impl Drive {
    fn blocks(&self) -> u64 {
        (self.stable.len() / BLOCK) as u64
    }

    fn held(&self, at: u64) -> &[u8] {
        match self.cache.get(&at).or_else(|| self.given_up.get(&at)) {
            Some(held) => held,
            None => &self.stable[at as usize * BLOCK..][..BLOCK],
        }
    }

    /// Makes `part`, block `at` as it is held, read as `rot` has it.
    fn spoil(&mut self, at: u64, part: &mut [u8], rot: Rot) {
        let seed = rot.seed as usize;
        match rot.how % 5 {
            // A few bits, or one.
            0 => {
                for n in 0..1 + seed % 4 {
                    // Early bytes are where the records are.
                    let byte = if seed & 0x100 == 0 { (seed >> 9) % 512 } else { (seed >> 9) % BLOCK };
                    part[(byte + n * 37) % BLOCK] ^= 1 << (seed % 8);
                }
            }
            // What was there before the last write.
            1 => match self.damage.before.get(&at) {
                Some(before) => part.copy_from_slice(before),
                None => part.fill(0),
            },
            // Another block's bytes: one written lately, the same block of the
            // other ring or the other label, or any.
            2 => {
                let blocks = self.blocks();
                let from = match seed % 3 {
                    0 if !self.damage.recent.is_empty() => self.damage.recent[(seed >> 2) % self.damage.recent.len()],
                    1 => (at + 1 + (seed as u64 >> 2) % 4) % blocks,
                    _ => (seed as u64 >> 2) % blocks,
                };
                let from = self.held(from).to_vec();
                part.copy_from_slice(&from);
            }
            3 => part.fill(0),
            _ => {
                let mut x = rot.seed | 1;
                for byte in part.iter_mut() {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    *byte = x as u8;
                }
            }
        }
    }

    /// One block of a read: `part` as it is held comes out as it is read.
    fn damaged(&mut self, at: u64, part: &mut [u8], quiet: bool) {
        let mut rot = self.damage.bad.get(&at).copied();
        if !quiet {
            let mut n = 0;
            while n < self.damage.once.len() {
                if self.damage.once[n].0 == 0 {
                    rot = Some(self.damage.once.remove(n).1);
                } else {
                    self.damage.once[n].0 -= 1;
                    n += 1;
                }
            }
        }
        let Some(rot) = rot else { return };
        let true_bytes = part.to_vec();
        self.spoil(at, part, rot);
        if part == true_bytes {
            return;
        }
        self.damage.lies += 1;
        self.damage.lied.push(at);
        if !quiet {
            self.faults += 1;
        }
        let blocks = self.blocks();
        for (ring, first) in [1, blocks - 1 - SLOTS].into_iter().enumerate() {
            if (first..first + SLOTS).contains(&at) {
                self.damage.roots[ring] |= 1 << (at - first);
            }
        }
    }

    /// Whether the blocks read wrongly since there were `from` of them are
    /// more than one copy of something a pool keeps two of: one of the
    /// labels, and of each root record one ring. A pool that could not be
    /// opened needs more than that to have gone wrong.
    fn beyond_one_copy(&self, from: usize) -> bool {
        let (blocks, lied) = (self.blocks(), &self.damage.lied[from..]);
        let mut labels = [false; 2];
        let mut slots = [0u64; 2];
        for &at in lied {
            if at == 0 || at == blocks - 1 {
                labels[usize::from(at != 0)] = true;
            } else if (1..1 + SLOTS).contains(&at) {
                slots[0] |= 1 << (at - 1);
            } else if (blocks - 1 - SLOTS..blocks - 1).contains(&at) {
                slots[1] |= 1 << (at - (blocks - 1 - SLOTS));
            } else {
                return true;
            }
        }
        labels == [true; 2] || slots[0] & slots[1] != 0
    }

    /// Every root slot that holds something was read wrongly, at some time.
    fn every_root_lied(&self) -> bool {
        let firsts = [1, self.blocks() - 1 - SLOTS];
        firsts.into_iter().zip(self.damage.roots).all(|(first, lied)| {
            (0..SLOTS).all(|slot| lied >> slot & 1 == 1 || self.held(first + slot).iter().all(|&b| b == 0))
        })
    }

    /// Both copies of the root record of checkpoint `sequence` were read
    /// wrongly, at some time.
    fn root_lost(&self, sequence: u64) -> bool {
        self.damage.roots.iter().all(|ring| ring >> (sequence % SLOTS) & 1 == 1)
    }
}

#[derive(Default)]
struct Plan {
    /// Device calls before the driver goes.
    lose: Cell<Option<u32>>,
    /// Device calls before one fails, and how.
    fail: Cell<Option<(u32, bool)>>,
    /// A write the loss interrupts has landed.
    apply: Cell<bool>,
    /// Which of the cached writes a failed flush gives up, also one that ends
    /// with the driver.
    forget: Cell<u8>,
    /// Flushes that succeed before one fails.
    fail_flush: Cell<Option<u32>>,
    gone: Cell<bool>,
    /// Set while the model looks at the pool: nothing is counted or injected.
    quiet: Cell<bool>,
    calls_after_loss: Cell<u32>,
}

#[derive(Clone)]
struct Driver {
    drive: Rc<RefCell<Drive>>,
    plan: Rc<Plan>,
    read_only: bool,
    /// The partition of the drive: where it begins, and its blocks.
    from: u64,
    blocks: u64,
}

impl Driver {
    /// The drive's first partition, where the pool was made: all before the
    /// second.
    fn on(drive: Rc<RefCell<Drive>>, plan: Rc<Plan>, read_only: bool) -> Self {
        let blocks = drive.borrow().blocks() - if DAMAGE { 0 } else { SECOND_PART };
        Self { drive, plan, read_only, from: 0, blocks }
    }

    /// The second partition, by the same driver.
    fn beside(&self) -> Self {
        assert!(!DAMAGE && self.from == 0);
        Self { from: self.blocks, blocks: SECOND_PART, ..self.clone() }
    }

    fn step(&self) -> Result<(), DeviceError> {
        let plan = &self.plan;
        if plan.quiet.get() {
            return if plan.gone.get() { Err(DeviceError::Gone) } else { Ok(()) };
        }
        if plan.gone.get() {
            self.drive.borrow_mut().faults += 1;
            plan.calls_after_loss.set(plan.calls_after_loss.get() + 1);
            return Err(DeviceError::Gone);
        }
        match plan.lose.get() {
            Some(0) => {
                plan.lose.set(None);
                plan.gone.set(true);
                self.drive.borrow_mut().faults += 1;
                return Err(DeviceError::Gone);
            }
            Some(n) => plan.lose.set(Some(n - 1)),
            None => {}
        }
        match plan.fail.get() {
            Some((0, timeout)) => {
                plan.fail.set(None);
                self.drive.borrow_mut().faults += 1;
                return Err(if timeout { DeviceError::Timeout } else { DeviceError::Medium(0) });
            }
            Some((n, t)) => plan.fail.set(Some((n - 1, t))),
            None => {}
        }
        Ok(())
    }

    fn put(&self, block: u64, data: &[u8]) {
        let mut drive = self.drive.borrow_mut();
        for (n, part) in data.chunks(BLOCK).enumerate() {
            let at = self.from + block + n as u64;
            if DAMAGE {
                let before = drive.held(at).into();
                drive.damage.before.insert(at, before);
                drive.damage.recent.retain(|&b| b != at);
                drive.damage.recent.push(at);
                if drive.damage.recent.len() > 48 {
                    drive.damage.recent.remove(0);
                }
                if drive.damage.bad.get(&at).is_some_and(|rot| !rot.sticky) {
                    drive.damage.bad.remove(&at);
                }
            }
            drive.given_up.remove(&at);
            drive.cache.insert(at, part.into());
        }
    }

    fn range(&self, block: u64, length: usize) -> Result<(), DeviceError> {
        match block.checked_add((length / BLOCK) as u64) {
            Some(end) if end <= self.blocks && length % BLOCK == 0 => Ok(()),
            _ => panic!("the engine asked past the partition"),
        }
    }
}

impl BlockDevice for Driver {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            blocks: self.blocks,
            atomic_bytes: BLOCK as u32,
            volatile_cache: true,
            flush: true,
            fua: false,
            read_only: self.read_only,
        }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.range(block, buffer.len())?;
        if let Err(error) = self.step() {
            self.drive.borrow_mut().unread += u32::from(matches!(error, DeviceError::Medium(_)));
            return Err(error);
        }
        let drive = &mut *self.drive.borrow_mut();
        for (n, part) in buffer.chunks_mut(BLOCK).enumerate() {
            let at = self.from + block + n as u64;
            part.copy_from_slice(drive.held(at));
            if DAMAGE {
                drive.damaged(at, part, self.plan.quiet.get());
            }
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        self.range(block, data.len())?;
        assert!(!self.read_only, "a write to a read-only device");
        // A write that fails, however, may have landed all the same.
        let faulty = self.plan.lose.get() == Some(0) || matches!(self.plan.fail.get(), Some((0, _)));
        let apply = self.plan.apply.get() && faulty && !self.plan.gone.get();
        if apply {
            self.put(block, data);
        }
        self.step()?;
        self.put(block, data);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        let mut flushed = self.step();
        if flushed.is_ok() && !self.plan.quiet.get() {
            match self.plan.fail_flush.get() {
                Some(0) => {
                    self.plan.fail_flush.set(None);
                    self.drive.borrow_mut().faults += 1;
                    flushed = Err(DeviceError::Timeout);
                }
                Some(n) => self.plan.fail_flush.set(Some(n - 1)),
                None => {}
            }
        }
        if let Err(error) = flushed {
            // A flush that failed, or whose driver went under it, may have
            // given writes up.
            let drive = &mut *self.drive.borrow_mut();
            let mask = self.plan.forget.get();
            for (n, (at, part)) in std::mem::take(&mut drive.cache).into_iter().enumerate() {
                let to = if mask >> (n % 8) & 1 == 1 { &mut drive.given_up } else { &mut drive.cache };
                to.insert(at, part);
            }
            return Err(error);
        }
        let mut drive = self.drive.borrow_mut();
        let held = std::mem::take(&mut drive.cache);
        for (at, part) in held {
            drive.stable[at as usize * BLOCK..][..BLOCK].copy_from_slice(&part);
        }
        Ok(())
    }

    fn lost(&self) -> bool {
        self.plan.gone.get()
    }

    fn place(&self) -> Option<u64> {
        Some(self.from * BLOCK as u64)
    }
}

fn options() -> FormatOptions {
    FormatOptions { pool: *b"file fuzz pool!!", retention: Retention::DEFAULT, ..FormatOptions::default() }
}

/// A pool as it was formatted, one of each size.
fn image(size: usize) -> &'static [u8] {
    static IMAGES: [OnceLock<Vec<u8>>; 3] = [const { OnceLock::new() }; 3];
    IMAGES[size].get_or_init(|| {
        let blocks = [256, 384, 1024][size];
        let fs = Fs::format(MemDevice::new(blocks), options()).unwrap();
        fs.into_device().into_image()
    })
}

// ---------------------------------------------------------------- the model

#[derive(Clone, PartialEq, Eq)]
struct Node {
    dir: bool,
    marks: u64,
    size: u64,
    /// The pages that were written; the rest are zeros.
    pages: BTreeMap<u64, Rc<[u8]>>,
    names: BTreeMap<String, u32>,
}

impl Node {
    fn new(dir: bool, marks: u64) -> Self {
        Self { dir, marks, size: 0, pages: BTreeMap::new(), names: BTreeMap::new() }
    }

    fn read(&self, offset: u64, length: u64) -> Vec<u8> {
        let end = self.size.min(offset.saturating_add(length));
        let mut out = vec![0; end.saturating_sub(offset) as usize];
        let mut at = offset;
        while at < end {
            let (page, within) = (at / PAGE, (at % PAGE) as usize);
            let n = (PAGE - at % PAGE).min(end - at) as usize;
            if let Some(bytes) = self.pages.get(&page) {
                out[(at - offset) as usize..][..n].copy_from_slice(&bytes[within..within + n]);
            }
            at += n as u64;
        }
        out
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let (page, within) = (at / PAGE, (at % PAGE) as usize);
            let n = (PAGE as usize - within).min(data.len() - done);
            let mut bytes = self.pages.get(&page).map_or_else(|| vec![0; PAGE as usize], |p| p.to_vec());
            bytes[within..within + n].copy_from_slice(&data[done..done + n]);
            self.pages.insert(page, bytes.into());
            done += n;
        }
        self.size = self.size.max(offset + data.len() as u64);
    }

    fn truncate(&mut self, size: u64) {
        if size < self.size {
            self.pages.split_off(&size.div_ceil(PAGE));
            if let Some(last) = self.pages.get_mut(&(size / PAGE)) {
                let mut bytes = last.to_vec();
                bytes[(size % PAGE) as usize..].fill(0);
                *last = bytes.into();
            }
        }
        self.size = size;
    }
}

const ROOT: u32 = 0;

/// The volume: objects by the model's own numbers, which are never used again.
#[derive(Clone, PartialEq, Eq)]
struct Tree(BTreeMap<u32, Rc<Node>>);

#[derive(Clone)]
enum Change {
    Create { dir: u32, name: String, object: u32, folder: bool, marks: u64 },
    Remove { dir: u32, name: String, object: u32 },
    Rename { from: u32, name: String, to: u32, new: String, object: u32 },
    Write { object: u32, offset: u64, data: Rc<[u8]> },
    Truncate { object: u32, size: u64 },
    NeverPurge { object: u32, on: bool },
}

impl Change {
    fn may_be_nothing(&self) -> bool {
        match self {
            Change::Truncate { .. } | Change::NeverPurge { .. } => true,
            Change::Write { data, .. } => data.is_empty(),
            _ => false,
        }
    }
}

impl Tree {
    fn new() -> Self {
        Tree(BTreeMap::from([(ROOT, Rc::new(Node::new(true, 0)))]))
    }

    fn get(&self, object: u32) -> Option<&Node> {
        self.0.get(&object).map(|n| &**n)
    }

    fn node(&mut self, object: u32, what: &str) -> &mut Node {
        Rc::make_mut(self.0.get_mut(&object).unwrap_or_else(|| panic!("OK on an object that is not there: {what}")))
    }

    fn child(&self, dir: u32, name: &str) -> Option<u32> {
        self.get(dir)?.names.get(name).copied()
    }

    fn below(&self, object: u32, of: u32) -> bool {
        object == of || self.get(of).is_some_and(|n| n.names.values().any(|&c| self.below(object, c)))
    }

    /// Applies a change the service answered `OK`: it must still be possible.
    fn apply(&mut self, change: &Change) {
        match change {
            Change::Create { dir, name, object, folder, marks } => {
                assert!(proto_name(name), "a broken name was made: {name:?}");
                assert!(self.child(*dir, name).is_none(), "made over a name that is taken: {name}");
                let parent = self.node(*dir, "create");
                assert!(parent.dir, "made in a file");
                parent.names.insert(name.clone(), *object);
                self.0.insert(*object, Rc::new(Node::new(*folder, *marks)));
            }
            Change::Remove { dir, name, object } => {
                assert_eq!(self.child(*dir, name), Some(*object), "removed a name that is not as it was: {name}");
                assert!(self.get(*object).is_some_and(|n| n.names.is_empty()), "removed a folder that is not empty");
                self.node(*dir, "remove").names.remove(name);
                self.0.remove(object);
            }
            Change::Rename { from, name, to, new, object } => {
                assert!(proto_name(new), "a broken name was made: {new:?}");
                assert_eq!(self.child(*from, name), Some(*object), "renamed a name that is not as it was: {name}");
                assert!(self.get(*to).is_some_and(|n| n.dir) && self.child(*to, new).is_none(), "renamed onto a name");
                assert!(!self.below(*to, *object), "a folder moved into itself");
                self.node(*from, "rename").names.remove(name);
                self.node(*to, "rename").names.insert(new.clone(), *object);
            }
            Change::Write { object, offset, data } => self.node(*object, "write").write(*offset, data),
            Change::Truncate { object, size } => self.node(*object, "truncate").truncate(*size),
            Change::NeverPurge { object, on } => {
                let node = self.node(*object, "mark");
                node.marks = node.marks & !mark::NEVER_PURGE | if *on { mark::NEVER_PURGE } else { 0 };
            }
        }
    }

    fn applied(&self, changes: &[Change]) -> Tree {
        let mut tree = self.clone();
        changes.iter().for_each(|c| tree.apply(c));
        tree
    }
}

fn proto_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name != "." && name != ".." && !name.bytes().any(|b| b == b'/' || b == 0)
}

/// Whether `error` is what damage may make of a read.
fn unreadable(error: &Error) -> bool {
    DAMAGE && matches!(error, Error::Corrupt(_) | Error::Mismatch(_))
}

/// Whether the pool's head is `tree`, so far as it reads: `false` if something
/// did not.
fn holds(fs: &mut Fs<Driver>, tree: &Tree) -> Result<bool, String> {
    let root = fs.root();
    holds_at(fs, root, tree, false)
}

/// The same for the tree below `root`; `old` if it is a kept commit's, where a
/// file that keeps no history has no content.
fn holds_at(fs: &mut Fs<Driver>, root: nacre_fs::Handle, tree: &Tree, old: bool) -> Result<bool, String> {
    let mut all = true;
    macro_rules! read {
        ($result:expr, $($what:tt)+) => {
            match $result {
                Ok(found) => found,
                Err(e) if unreadable(&e) => {
                    all = false;
                    continue;
                }
                Err(e) => return Err(format!("{}: {e:?}", format_args!($($what)+))),
            }
        };
    }
    let mut stack = vec![(root, ROOT, String::new())];
    while let Some((handle, object, path)) = stack.pop() {
        let node = tree.get(object).ok_or_else(|| format!("{path}: not in the model"))?;
        let stat = read!(fs.stat(None, &handle), "{path}: stat");
        if (stat.kind == Kind::Dir) != node.dir {
            return Err(format!("{path}: kind"));
        }
        if node.dir {
            let entries = read!(fs.list(None, &handle, None, usize::MAX), "{path}: list");
            if entries.iter().map(|e| &e.name).ne(node.names.keys()) {
                let found: Vec<&String> = entries.iter().map(|e| &e.name).collect();
                return Err(format!("{path}/: names {found:?}, the model has {:?}", node.names.keys()));
            }
            for (name, &child) in &node.names {
                let found = read!(fs.lookup(None, &handle, name), "{path}/{name}");
                stack.push((found, child, format!("{path}/{name}")));
            }
            continue;
        }
        if stat.size != node.size || u64::from(stat.flags.0) != node.marks {
            return Err(format!("{path}: size {} marks {}, the model has {} {}", stat.size, stat.flags.0, node.size, node.marks));
        }
        // All of a small file; of a sparse one the pages written and the ends.
        let mut pages: BTreeSet<u64> = node.pages.keys().copied().collect();
        if node.size <= 1 << 19 {
            pages.extend(0..node.size.div_ceil(PAGE));
        } else {
            pages.extend([0, (node.size - 1) / PAGE]);
        }
        if old && node.marks & mark::NO_HISTORY != 0 {
            continue;
        }
        for page in pages {
            let got = read!(fs.read(None, &handle, page * PAGE, PAGE as usize), "{path}: read");
            if got != node.read(page * PAGE, PAGE) {
                return Err(format!("{path}: the bytes of page {page}"));
            }
        }
    }
    Ok(all)
}

#[derive(Clone, Copy)]
struct Held {
    object: u32,
    dir: bool,
    rights: Rights,
    /// The commit it is fixed at.
    at: Option<u64>,
}

struct Open {
    changes: Vec<Change>,
    born: u64,
    /// The head's change count when it began.
    began: u64,
    /// The head at its beginning with its changes: what it sees while nothing
    /// else is committed.
    view: Tree,
}

struct Map {
    held: Held,
    start: u64,
    len: u64,
    /// What was stored in a private map and not written back.
    dirty: BTreeMap<u64, u8>,
}

struct Client {
    slot: usize,
    badge: u64,
    used: u64,
    handles: BTreeMap<u64, Held>,
    txns: BTreeMap<u64, Open>,
    seen_txns: BTreeSet<u64>,
    maps: BTreeMap<u64, Map>,
    /// The ticket of the call it is blocked in.
    waiting: Option<u64>,
}

struct Parked {
    /// The checkpoint its answer waits for: the next, or the last if nothing was unsaved.
    target: u64,
    /// The handle the create it is was given.
    handle: Option<u64>,
    /// The opening of the pool it was applied to.
    generation: u64,
}

/// A request as it was made.
#[derive(Clone)]
struct Call {
    slot: usize,
    label: u32,
    words: [u64; 4],
    input: Vec<u8>,
}

/// A request the program keeps until the pool is open again.
struct Kept {
    request: Interrupted,
    call: Call,
    badge: u64,
    /// What it would have changed, decided when it was interrupted.
    doubt: Vec<Change>,
}

struct Rig {
    service: Service<Driver>,
    driver: Driver,
    buffer: Vec<u8>,
    now: u64,
    instance: u32,
    confirmed: bool,

    head: Tree,
    /// The head after the last change of each sequence number.
    at: BTreeMap<u64, Tree>,
    /// How many times the head changed.
    changes: u64,
    /// No reopening may leave the pool below this.
    durable: u64,
    generation: u64,
    next_object: u32,
    clients: Vec<Option<Client>>,
    parked: BTreeMap<u64, Parked>,
    next_ticket: u64,
    /// A request the driver's loss interrupted.
    interrupted: Option<Kept>,
    /// The faults that have been answered for by a reopening.
    seen: u32,
    /// How many wrong blocks had been handed out when what is being answered
    /// was asked.
    asked_at: usize,
    /// The same of reads that met a block that does not read.
    unread_at: u32,
    /// Whether the pool was then at a checkpoint the model does not know to
    /// be durable: one only read, which a failed flush may lose.
    asked_newer: bool,
    /// Histories the model left behind when the pool was found older: what
    /// the drive still has of one may come to be read again.
    forks: Vec<BTreeMap<u64, Tree>>,
    /// The model no longer knows which history the pool has: the run ends.
    blind: bool,
    /// Which of the drive's two partitions the pool is given: those that are parts
    /// of it or may be.
    given: [bool; 2],
    /// Which of them it needs, as the last root says that is known to be on the
    /// drive; `None` while a change of that is in doubt. No opening may find
    /// anything else.
    known: Option<[bool; 2]>,
    /// Which of them began to leave, at some time: what they hold since may be the
    /// remains of a part, and keep them from joining.
    left: [bool; 2],
    /// How often one was to join: each time it gets an identifier of its own.
    joins: u8,
}

impl Rig {
    fn new(size: usize) -> Self {
        let mut stable = image(size).to_vec();
        if !DAMAGE {
            stable.resize(stable.len() + SECOND_PART as usize * BLOCK, 0);
        }
        let drive = Drive {
            stable,
            cache: BTreeMap::new(),
            given_up: BTreeMap::new(),
            faults: 0,
            unread: 0,
            damage: Damage::default(),
        };
        let driver = Driver::on(Rc::new(RefCell::new(drive)), Rc::default(), false);
        let (fs, _) = open_pool(driver.clone(), None).unwrap();
        let durable = fs.info().sequence;
        let service = Service::new(fs, Config::F3).with_instance(1).unwrap();
        let generation = service.generation();
        Rig {
            service,
            driver,
            buffer: vec![0; BUFFER],
            now: SECOND,
            instance: 1,
            confirmed: false,
            head: Tree::new(),
            at: BTreeMap::new(),
            changes: 0,
            durable,
            generation,
            next_object: ROOT + 1,
            clients: (0..SESSIONS).map(|_| None).collect(),
            parked: BTreeMap::new(),
            next_ticket: 1,
            interrupted: None,
            seen: 0,
            asked_at: 0,
            unread_at: 0,
            asked_newer: false,
            forks: Vec::new(),
            blind: false,
            given: [true, false],
            known: Some([true, false]),
            left: [false; 2],
            joins: 0,
        }
    }

    /// A partition of the drive, by the driver there is now.
    fn partition(&self, at: usize) -> Driver {
        if at == 0 { self.driver.clone() } else { self.driver.beside() }
    }

    /// Those of them, as the pool is given them when it is opened.
    fn devices(&self, which: [bool; 2]) -> Vec<Driver> {
        (0..2).filter(|&at| which[at]).map(|at| self.partition(at)).collect()
    }

    /// Which partitions the pool has open, parts or not, and which it needs: one
    /// that is out is named by the root until it is cleared, and not needed.
    fn partitions(&mut self) -> Option<([bool; 2], [bool; 2])> {
        self.look(|fs| {
            let (mut held, mut needed) = ([false; 2], [false; 2]);
            for (_, device, state) in fs.partitions() {
                let at = usize::from(device.from != 0);
                assert!(!held[at], "the pool has partition {at} twice");
                held[at] = true;
                needed[at] = state.is_some_and(|state| state != PartState::Out);
            }
            (held, needed)
        })
    }

    /// The state of the part that is not in use, if there is one.
    fn leaving(&mut self) -> Option<PartState> {
        self.look(|fs| fs.parts().iter().map(|part| part.state).find(|&state| state != PartState::InUse)).flatten()
    }

    /// What the pool says of its partitions is taken for good, where all it
    /// answers from is on the drive.
    fn learn(&mut self) {
        if self.look(|fs| fs.info().failed || fs.durable_pending()) != Some(false) {
            return;
        }
        self.known = self.partitions().map(|(_, needed)| needed);
        self.durable = self.durable.max(self.service.pool_sequence());
    }

    /// The program closes a partition that the pool does not have, and gives it
    /// back (`proto::separate::LET_GO`): it may join then, or again.
    fn let_go(&mut self) {
        while self.given == [true; 2] && !self.service.detached() {
            let Some(at) = self.service.not_held(&self.devices(self.given)) else { return };
            assert!(self.known.is_none_or(|known| !known[at]), "partition {at} is a part and was let go of");
            self.given[at] = false;
            met("a partition let go of");
        }
    }

    /// The driver goes, or a call of it fails, at some point of what comes next, in
    /// five of eight cases.
    fn trouble(&mut self, input: &mut Input) {
        let how = input.byte();
        if how < 160 {
            let after = u32::from(input.byte() % 64);
            if how < 80 {
                self.driver.plan.lose.set(Some(after));
            } else if how < 120 {
                self.driver.plan.fail.set(Some((after, how & 1 == 1)));
            } else {
                self.driver.plan.fail_flush.set(Some(after % 12));
            }
            self.driver.plan.apply.set(how & 2 == 2);
            self.driver.plan.forget.set(input.byte());
        }
    }

    /// The partition that is not in the pool joins it, as the root task has it
    /// (`Service::join`), with the driver lost or a call failed at any point.
    fn join(&mut self, input: &mut Input) {
        // As the program does: what waits for a group checkpoint is answered first.
        self.flush();
        let Some((held, needed)) = self.partitions() else { return };
        // One that may be a part is not offered again, one that is may be asked for.
        let member = needed == [true; 2];
        if self.given == [true; 2] && !member {
            return;
        }
        assert!((0..2).all(|at| self.given[at] || !held[at]), "the pool has {held:?} and was given {:?}", self.given);
        let at = self.given.iter().position(|&given| !given).unwrap_or(1);
        self.trouble(input);
        self.look(|fs| fs.set_smallest_part(SECOND_PART));
        let Some(info) = self.look(|fs| fs.info()) else { return };
        let generation = self.service.generation();
        let faults = self.faults();
        self.asked();
        self.joins = self.joins.wrapping_add(1);
        self.known = None;
        let said = self.service.join(self.partition(at), [b'j', self.joins, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]);
        let hit = self.hit(faults);
        self.driver.plan.fail_flush.set(None);
        met(match said {
            Joined::Done if hit => "a join done after a failure",
            Joined::Done => "a join done",
            Joined::Unknown => "a join in doubt",
            Joined::Failed => "a join that failed",
            Joined::Refused(_) => "a join refused",
            Joined::ReadOnly => "a join of a read-only pool",
        });
        match said {
            Joined::Done => {
                assert!(!info.read_only && !member, "a partition joined a pool that takes none");
                self.given[at] = true;
                if self.left[at] {
                    met("a partition that had left joined again");
                }
            }
            Joined::Unknown => {
                assert!(hit, "a join ended in doubt with nothing wrong");
                self.given[at] = true;
            }
            Joined::ReadOnly => assert!(info.read_only, "READ_ONLY of a pool that takes writes"),
            Joined::Failed => assert!(hit || info.failed, "a join failed by itself"),
            Joined::Refused(why) => {
                let why = nacre_fs::join::REASONS[why];
                assert!(hit || self.left[at] || member && why.contains("already"), "a blank partition was refused: {why}");
            }
        }
        self.notice_reopen(&[]);
        // Nothing of the sessions changes where nothing failed.
        assert!(hit || self.service.generation() == generation, "a join opened the pool again");
        if self.service.detached() {
            let _ = self.service.take_interrupted();
            return;
        }
        if let Some((held, needed)) = self.partitions() {
            assert_eq!(held[at], self.given[at], "{said:?}: whether the pool has the partition");
            if said == Joined::Done {
                // With all there was before it.
                assert!(self.service.fs().is_some_and(|fs| !fs.durable_pending()), "a join was said of a root that may be lost");
                assert!(needed[at], "a partition joined and is no part");
            } else {
                assert!(member || said == Joined::Unknown || !needed[at], "{said:?}, and the partition is a part");
            }
        }
        self.learn();
        self.let_go();
        self.as_before("a join");
    }

    /// A part leaves, one of `separate`'s requests or some steps of the move, as
    /// the program makes them between two requests, and with the same faults.
    /// That what does not read is given up is asked for with a wrong mark only: what
    /// is lost by it is for the tests of `files/tests/rewire.rs`.
    fn separation(&mut self, input: &mut Input) {
        match input.byte() {
            0..=79 => self.separate(input),
            80..=219 => self.moves(input),
            220..=239 => self.change_parts(input, "stop", |service| service.stop_separating()),
            _ => {
                let Some(mark) = self.look(|fs| fs.unread_mark()) else { return };
                let said = self.service.give_up_unread(mark ^ 1);
                assert_eq!(said, if self.service.fs().is_none() { Separated::Failed } else { Separated::Refused(3) }, "given up unseen");
            }
        }
    }

    fn separate(&mut self, input: &mut Input) {
        let at = input.below(2);
        let place = if at == 0 { 0 } else { self.driver.blocks * BLOCK as u64 };
        self.change_parts(input, "separate", |service| service.separate(place));
        // Whatever was said: it may have begun where that is in doubt.
        self.left[at] = true;
    }

    /// A part begins to leave, or stays after all.
    fn change_parts(&mut self, input: &mut Input, what: &str, ask: impl FnOnce(&mut Service<Driver>) -> Separated) {
        self.flush();
        let (Some((_, needed)), before) = (self.partitions(), self.leaving()) else { return };
        let begins = what == "separate";
        self.trouble(input);
        let Some(info) = self.look(|fs| fs.info()) else { return };
        let (generation, faults) = (self.service.generation(), self.faults());
        self.asked();
        self.known = None;
        let said = ask(&mut self.service);
        let hit = self.hit(faults);
        self.driver.plan.fail_flush.set(None);
        met(match (begins, said) {
            (true, Separated::Done) => "a separation begun",
            (true, Separated::Missing(_)) => "a separation without room",
            (true, Separated::Failed) => "a separation that failed",
            (true, _) => "a separation refused",
            (false, Separated::Done) => "a separation stopped",
            (false, Separated::Failed) => "a stop that failed",
            (false, _) => "a stop refused",
        });
        match said {
            Separated::Done if begins => assert!(!info.read_only && before.is_none() && needed == [true; 2], "a part leaves that cannot"),
            Separated::Done => assert!(!info.read_only && before == Some(PartState::Leaving), "{before:?}, and it stays"),
            Separated::Missing(blocks) => assert!(begins && blocks > 0, "{what}: {blocks} blocks are missing"),
            Separated::Refused(0) => assert!(begins && before.is_some(), "{what}: one leaves already"),
            Separated::Refused(1) => assert!(begins && needed != [true; 2], "{what}: it is the only one"),
            Separated::Refused(2) => assert!(!begins && before.is_some_and(|state| state != PartState::Leaving), "{what}: it is empty"),
            Separated::NotFound => assert!(if begins { needed != [true; 2] } else { before.is_none() }, "{what}: not found"),
            Separated::ReadOnly => assert!(info.read_only, "{what}: READ_ONLY of a pool that takes writes"),
            Separated::Failed => assert!(hit || info.failed, "{what}: it failed by itself"),
            Separated::Refused(why) => panic!("{what}: refused for {why}"),
        }
        self.notice_reopen(&[]);
        assert!(hit || self.service.generation() == generation, "{what} opened the pool again");
        if self.service.detached() {
            return;
        }
        if said == Separated::Done && self.look(|fs| fs.durable_pending()).is_some_and(|pending| pending) {
            panic!("{what} was said of a root that may be lost");
        }
        if said == Separated::Done && self.partitions().is_some() {
            assert_eq!(self.leaving(), begins.then_some(PartState::Leaving), "{what}: done");
        }
        self.learn();
        self.let_go();
        self.as_before(what);
    }

    /// Steps of the move, each when it is due.
    fn moves(&mut self, input: &mut Input) {
        self.flush();
        let turns = 1 + input.byte() % 64;
        self.trouble(input);
        for _ in 0..turns {
            self.tick();
            let Some(due) = self.service.move_due(self.now) else { break };
            self.now = self.now.max(due);
            let clock = self.clock();
            let faults = self.faults();
            self.asked();
            self.known = None;
            let moved = self.service.move_on(&clock);
            let hit = self.hit(faults);
            met(match moved {
                None => "a step of a move that failed",
                Some(Moving::More) => "a step of a move",
                Some(Moving::NoRoom) => "a move without room",
                Some(Moving::Unread) => "a move held up by what does not read",
                Some(Moving::Done) => "a part that left",
            });
            match moved {
                None => assert!(hit, "a step of a move failed by itself"),
                Some(Moving::Unread) => assert!(self.driver.drive.borrow().unread > 0, "every block reads, and some do not"),
                Some(Moving::Done) => assert!(self.leaving().is_none(), "the move is done and a part still leaves"),
                Some(Moving::More | Moving::NoRoom) => {}
            }
            self.notice_reopen(&[]);
            if self.service.detached() {
                break;
            }
            self.learn();
            self.let_go();
            if moved == Some(Moving::Done) {
                break;
            }
        }
        self.driver.plan.fail_flush.set(None);
        if !self.service.detached() {
            self.as_before("a move");
        }
    }

    fn clock(&self) -> Clock {
        let wall = 1_800_000_000 + (self.now / SECOND) as i64;
        Clock {
            time: Default::default(),
            monotonic: self.now,
            wall: if self.confirmed { WallClock::Confirmed(wall) } else { WallClock::Unconfirmed },
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: Some(wall) },
        }
    }

    /// The volume as commit `sequence` has it.
    fn then(&self, sequence: u64) -> Tree {
        self.at.range(..=sequence).next_back().map_or_else(Tree::new, |(_, tree)| tree.clone())
    }

    fn land(&mut self, changes: &[Change], sequence: u64) {
        if changes.is_empty() {
            return;
        }
        let before = self.head.clone();
        for change in changes {
            self.head.apply(change);
        }
        // What leaves the volume as it was (a size it has already) may make
        // no commit.
        self.changes += 1;
        if self.head != before {
            self.at.insert(sequence, self.head.clone());
        }
    }

    fn expire(&mut self) {
        let now = self.now;
        for client in self.clients.iter_mut().flatten() {
            client.txns.retain(|_, open| now - open.born < TXN_AGE);
        }
    }

    /// Looks at the pool itself, with nothing injected.
    fn look<T>(&mut self, what: impl FnOnce(&mut Fs<Driver>) -> T) -> Option<T> {
        if self.service.detached() || self.driver.plan.gone.get() {
            return None;
        }
        self.driver.plan.quiet.set(true);
        let out = self.service.fs().map(what);
        self.driver.plan.quiet.set(false);
        out
    }

    /// After a request that only asks about the volume: it holds what it held.
    /// Where something on the drive is damaged, a file may not read.
    fn as_before(&mut self, what: &str) {
        if self.lies() > 0 {
            return;
        }
        let head = self.head.clone();
        if let Some(Err(error)) = self.look(|fs| holds(fs, &head)) {
            panic!("{what} changed the volume: {error}");
        }
    }

    /// The pool was opened again: it holds the model at its checkpoint, with
    /// or without `doubt`, the changes of a request whose end is not known.
    /// Says whether they are there. `new` for a new instance of the service,
    /// which has nothing to hold the drive to.
    fn reopened(&mut self, doubt: &[Change], new: bool) -> bool {
        let Some(info) = self.look(|fs| fs.info()) else {
            // No pool at all: nothing is served until there is one.
            if !self.service.detached() {
                self.generation = self.service.generation();
                self.clients.iter_mut().flatten().for_each(|c| c.txns.clear());
            }
            return false;
        };
        let sequence = info.sequence;
        if let (Some(known), Some((_, needed))) = (self.known, self.partitions()) {
            assert_eq!(needed, known, "the partitions the pool needs, at {sequence}");
        }
        // A newer root that is there, with trees that do not read, is named.
        let shown = info.rolled_back_from.unwrap_or(sequence);
        assert!(info.rolled_back_from.is_none() || (info.read_only && self.lies() > 0), "an older root is written on");
        if shown < self.durable {
            assert!(
                new && self.driver.drive.borrow().root_lost(self.durable),
                "what was durable at {} is lost: the pool is at {sequence}",
                self.durable
            );
            // Given up for good once the pool is written.
            if !info.read_only {
                self.durable = sequence;
            }
        }
        let base = self.then(sequence);
        let without = self.look(|fs| holds(fs, &base)).unwrap();
        let mut landed = false;
        let mut found = match &without {
            Ok(_) => Some(base.clone()),
            Err(_) => None,
        };
        // With a part that does not read, the request may or may not be there.
        // The request can only be in a pool that holds all there was before it.
        if !doubt.is_empty() && !matches!(without, Ok(true)) && base == self.head {
            let with = base.applied(doubt);
            match self.look(|fs| holds(fs, &with)).unwrap() {
                Ok(_) if found.is_some() => self.blind |= with != base,
                Ok(_) => {
                    found = Some(with);
                    landed = true;
                }
                Err(second) if found.is_none() => {
                    panic!("the reopened pool at {sequence} is neither: {}; with the request: {second}", without.clone().unwrap_err())
                }
                Err(_) => {}
            }
        }
        // A history the model left behind.
        for fork in std::mem::take(&mut self.forks) {
            let then = fork.range(..=sequence).next_back().map_or_else(Tree::new, |(_, tree)| tree.clone());
            if self.look(|fs| holds(fs, &then)).unwrap().is_ok() {
                match &found {
                    Some(tree) => self.blind |= *tree != then,
                    None => {
                        found = Some(then);
                        self.at.clone_from(&fork);
                    }
                }
            }
            self.forks.push(fork);
        }
        let Some(tree) = found else {
            panic!("the reopened pool at {sequence} is not as it was then: {}", without.unwrap_err());
        };
        self.head = tree;
        if DAMAGE && self.at.keys().next_back().is_some_and(|&last| last > sequence) && self.forks.len() < 8 {
            self.forks.push(self.at.clone());
        }
        self.at.split_off(&sequence);
        self.at.insert(sequence, self.head.clone());
        self.changes += 1;
        self.generation = self.service.generation();
        for client in self.clients.iter_mut().flatten() {
            client.txns.clear();
            client.maps.clear();
        }
        landed
    }

    fn lies(&self) -> u32 {
        self.driver.drive.borrow().damage.lies
    }

    /// How many reads of what is being answered met a block that does not read.
    fn unread(&self) -> u32 {
        self.driver.drive.borrow().unread - self.unread_at
    }

    fn faults(&self) -> u32 {
        self.driver.drive.borrow().faults
    }

    /// Whether what was asked since there were `before` faults met one, or
    /// there is no pool to ask.
    fn hit(&mut self, before: u32) -> bool {
        self.faults() != before || self.service.detached() || self.service.fs().is_none()
    }

    fn asked(&mut self) {
        self.asked_at = self.driver.drive.borrow().damage.lied.len();
        self.unread_at = self.driver.drive.borrow().unread;
        self.asked_newer = self.service.pool_sequence() > self.durable;
    }

    fn notice_reopen(&mut self, doubt: &[Change]) {
        if self.service.generation() != self.generation && !self.service.detached() {
            assert!(self.faults() > self.seen, "the pool failed by itself");
            self.seen = self.faults();
            self.reopened(doubt, false);
            if self.service.fs().is_none() {
                let drive = self.driver.drive.borrow();
                assert!(
                    self.asked_newer || drive.beyond_one_copy(self.asked_at),
                    "the pool was given up, and one copy would have done"
                );
            }
        }
    }

    fn tick(&mut self) {
        let clock = self.clock();
        self.expire();
        self.service.tick(&clock);
        self.notice_reopen(&[]);
    }

    fn open(&mut self, rights: u16, cap: u32) {
        let grant = 0x1_0000 | u64::from(rights);
        let grant = if cap == 0 { grant } else { proto::capped(grant, cap) };
        match self.service.open(grant, proto::VERSION, self.now) {
            Ok(opened) => {
                if let Some(old) = &self.clients[opened.slot] {
                    assert!(self.clients.iter().all(Option::is_some), "a place in use was taken with one free");
                    assert!(self.now - old.used > IDLE, "a session that is not idle lost its place");
                    assert!(self.service.session_of(old.badge).is_none());
                }
                assert_eq!(self.service.session_of(opened.badge), Some(opened.slot));
                assert!(self.clients.iter().flatten().all(|c| c.badge != opened.badge));
                let root = Held { object: ROOT, dir: true, rights: Rights(rights & Rights::ALL.0), at: None };
                self.clients[opened.slot] = Some(Client {
                    slot: opened.slot,
                    badge: opened.badge,
                    used: self.now,
                    handles: BTreeMap::from([(ROOT_HANDLE, root)]),
                    txns: BTreeMap::new(),
                    seen_txns: BTreeSet::new(),
                    maps: BTreeMap::new(),
                    waiting: None,
                });
                self.orphans();
            }
            Err(s) => assert!(matches!(s, status::FULL | status::FAILED), "open: {s}"),
        }
        assert!(self.service.sessions() <= SESSIONS);
    }

    fn close(&mut self, slot: usize) {
        self.service.close(slot);
        self.clients[slot] = None;
        self.orphans();
    }

    fn orphans(&mut self) {
        for ticket in self.service.take_orphans() {
            assert!(self.parked.remove(&ticket).is_some(), "an orphan nobody waits for");
        }
    }

    /// A client calls.
    fn request(&mut self, call: Call, grouped: bool) {
        let slot = call.slot;
        // Blocked in a call already; or the driver is gone, and the program
        // keeps the call from the service until it has a new one.
        if self.clients[slot].as_ref().is_some_and(|c| c.waiting.is_some()) || self.service.detached() {
            return;
        }
        self.now += 1_000_000;
        let faults = self.faults();
        self.asked();
        // The request's own periodic work, done first, so that the model sees a
        // pool it reopens before it judges the answer. If it finds the driver
        // gone the request still goes in, as it would have.
        self.tick();
        self.buffer.fill(0x5a);
        self.buffer[..call.input.len()].copy_from_slice(&call.input);
        let clock = self.clock();
        let was_detached = self.service.detached();
        let calls = self.driver.plan.calls_after_loss.get();
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let submitted = if grouped {
            self.service.request_grouped(slot, ticket, call.label, call.words, &mut self.buffer, &clock)
        } else {
            Submitted::Done(self.service.request(slot, call.label, call.words, &mut self.buffer, &clock))
        };
        if was_detached {
            assert_eq!(self.driver.plan.calls_after_loss.get(), calls, "the lost device was used");
        }
        if let Some(client) = &mut self.clients[slot] {
            client.used = self.now;
        }
        match submitted {
            Submitted::Parked => {
                // With nothing unsaved it waits for the take-over alone (format note, 7.3), which writes no new root. Then it may
                // have changed nothing either.
                let unsaved = self.service.fs().is_none_or(|fs| fs.unsaved());
                let target = self.service.pool_sequence() + u64::from(unsaved);
                let before = (!unsaved).then(|| self.head.clone());
                // Not on the pool's word alone: what was answered before is in its last checkpoint.
                let last = self.at.keys().next_back().copied().unwrap_or(0);
                assert!(unsaved || last <= target, "nothing is unsaved, and {last} is not written");
                let out = self.judge(&call, None, target);
                assert!(before.is_none_or(|before| before == self.head), "a change is parked, and the pool has nothing unsaved");
                let client = self.clients[slot].as_mut().expect("a request with no session was parked");
                client.waiting = Some(ticket);
                let generation = self.service.generation();
                self.parked.insert(ticket, Parked { target, handle: out, generation });
            }
            Submitted::Done(reply) => {
                let hit = self.hit(faults);
                self.done(&call, reply, was_detached, hit);
            }
        }
        self.orphans();
    }

    /// An answer given at once.
    fn done(&mut self, call: &Call, reply: Reply, was_detached: bool, hit: bool) {
        let slot = call.slot;
        assert!(reply.out <= BUFFER);
        assert!(hit || reply.status != status::FAILED, "{}: FAILED with nothing wrong", call.label);
        assert!(reply.status != status::CORRUPT || (hit && (self.lies() > 0 || self.unread() > 0)), "{}: CORRUPT with nothing damaged", call.label);
        if reply.status != status::OK {
            assert_eq!(reply.out, 0);
        }
        let interrupted = self.service.take_interrupted();
        let reopening = self.service.detached() || self.service.generation() != self.generation;
        if self.clients[slot].is_none() {
            assert!(
                matches!(reply.status, status::NO_SESSION | status::TOO_LARGE),
                "{}: answered without a session: {}",
                call.label,
                reply.status
            );
            assert!(interrupted.is_none());
            return;
        }
        let doubt = if reopening && !was_detached { self.doubt(call) } else { Vec::new() };
        if let Some(request) = interrupted {
            assert!(self.service.detached());
            assert_eq!((request.slot, request.label, request.words), (slot, call.label, call.words));
            let client = self.clients[slot].as_mut().unwrap();
            client.waiting = Some(0);
            let doubt = if request.ran { doubt.clone() } else { Vec::new() };
            self.interrupted = Some(Kept { request, call: call.clone(), badge: client.badge, doubt });
        }
        if reopening {
            assert!(hit, "the pool failed by itself");
            assert_eq!(reply.status, status::FAILED, "{}: the pool failed under it", call.label);
            self.notice_reopen(&doubt);
        } else {
            self.settled(call, reply, hit);
        }
    }

    /// An answer given at once, the pool not reopened under it.
    fn settled(&mut self, call: &Call, reply: Reply, hit: bool) {
        if reply.status != status::OK {
            self.refused(call, reply.status, hit);
            return;
        }
        let sequence = reply.words[2];
        let before = self.changes;
        let head = self.head.clone();
        self.judge(call, Some(reply), sequence);
        let op = call.label & OP_MASK;
        let changing = matches!(op, op::CREATE..=op::RENAME | op::WRITE..=op::SET_NEVER_PURGE | op::COMMIT | op::WRITE_BACK);
        let in_txn = !matches!(op, op::COMMIT | op::WRITE_BACK) && call.words[1] != 0;
        if call.label & DURABLE != 0 && changing && !in_txn && before != self.changes {
            let held = self.service.pool_sequence();
            assert!(head == self.head || held >= sequence, "durable at {sequence}, and the pool is at {held}");
            self.durable = self.durable.max(sequence.min(held));
        }
    }

    /// A refusal: nothing to apply. A plain read of what is there must not be
    /// refused when nothing was ever injected.
    fn refused(&mut self, call: &Call, answered: u32, hit: bool) {
        let [a, b, c, d] = call.words;
        // Whether the service gave up the transaction with the refusal: a
        // commit it took, or a change that may have left it half done. Where
        // the model cannot tell, the client aborts it.
        let op = call.label & OP_MASK;
        // A change in a transaction that met damage may have left it half
        // done: the service has given it up.
        let changes = matches!(op, op::CREATE | op::REMOVE | op::RENAME | op::WRITE..=op::TRUNCATE | op::SET_NEVER_PURGE);
        if changes && b != 0 && answered == status::CORRUPT {
            let clock = self.clock();
            let next = self.service.request(call.slot, op::STAT, [ROOT_HANDLE, b, 0, 0], &mut self.buffer, &clock);
            self.notice_reopen(&[]);
            assert!(
                matches!(next.status, status::ABORTED | status::FAILED | status::NO_SESSION),
                "{op}: a transaction goes on after damage in it: {}",
                next.status
            );
            if let Some(client) = &mut self.clients[call.slot] {
                client.txns.remove(&b);
            }
        }
        let given_up = match op {
            op::COMMIT => Some(a).filter(|_| !matches!(answered, status::LATER | status::FULL | status::INVALID)),
            op::LOOKUP..=op::TRUNCATE | op::SET_NEVER_PURGE | op::LIST_STAT => {
                Some(b).filter(|_| matches!(answered, status::FULL | status::NO_SPACE | status::CONFLICT))
            }
            _ => None,
        };
        if let Some(txn) = given_up {
            if self.clients[call.slot].as_mut().is_some_and(|c| c.txns.remove(&txn).is_some()) {
                let clock = self.clock();
                self.service.request(call.slot, op::ABORT, [txn, 0, 0, 0], &mut self.buffer, &clock);
                self.notice_reopen(&[]);
            }
        }
        let Some(client) = &self.clients[call.slot] else { return };
        // A handle of the head to what is there never says it is gone.
        if answered == status::REMOVED && b == 0 && matches!(op, op::LOOKUP | op::CREATE | op::REMOVE | op::LIST..=op::TRUNCATE | op::LIST_STAT) {
            if let Some(held) = client.handles.get(&a) {
                // A handle may have been given up with a pool found older.
                assert!(held.at.is_some() || self.head.get(held.object).is_none() || !self.forks.is_empty(), "{op}: REMOVED on a handle to what is there");
            }
        }
        if hit || op != op::READ || b != 0 || d > BUFFER as u64 {
            return;
        }
        let Some(held) = client.handles.get(&a) else { return };
        if held.at.is_none() && !held.dir && held.rights.has(Rights::READ) && self.head.get(held.object).is_some() && c < 1 << 62 {
            panic!("a read that should be served was refused: {answered}");
        }
    }

    /// What `call` would have changed, had it been answered `OK`.
    fn doubt(&mut self, call: &Call) -> Vec<Change> {
        let [a, b, c, d] = call.words;
        let next = self.next_object;
        let Some(client) = &self.clients[call.slot] else { return Vec::new() };
        let held = |h: u64| client.handles.get(&h).filter(|h| h.at.is_none()).copied();
        let text = |from: usize, to: usize| call.input.get(from..to).and_then(|s| std::str::from_utf8(s).ok()).map(String::from);
        let op = call.label & OP_MASK;
        if op == op::COMMIT {
            return client.txns.get(&a).map_or_else(Vec::new, |t| t.changes.clone());
        }
        if op == op::WRITE_BACK {
            return client.maps.get(&a).map_or_else(Vec::new, |m| write_back(m, c, d));
        }
        if b != 0 {
            return Vec::new();
        }
        let Some(dir) = held(a) else { return Vec::new() };
        let head = &self.head;
        let change = match op {
            op::CREATE => text(0, c as usize)
                .filter(|n| dir.dir && proto_name(n) && head.get(dir.object).is_some() && head.child(dir.object, n).is_none())
                .filter(|_| matches!(d & 0xff, kind::FILE | kind::DIR))
                .map(|name| Change::Create { dir: dir.object, name, object: next, folder: d & 0xff == kind::DIR, marks: d >> 8 & 0xff }),
            op::REMOVE => text(0, c as usize).and_then(|name| {
                let object = head.child(dir.object, &name)?;
                head.get(object)?.names.is_empty().then_some(Change::Remove { dir: dir.object, name, object })
            }),
            op::RENAME => {
                let first = (d & 0xffff_ffff) as usize;
                (|| {
                    let (name, new) = (text(0, first)?, text(first, call.input.len())?);
                    let to = held(c)?;
                    let object = head.child(dir.object, &name)?;
                    let fine = proto_name(&new) && head.get(to.object)?.dir && head.child(to.object, &new).is_none() && !head.below(to.object, object);
                    fine.then_some(Change::Rename { from: dir.object, name, to: to.object, new, object })
                })()
            }
            op::WRITE | op::APPEND => head.get(dir.object).filter(|n| !n.dir).and_then(|n| {
                let offset = if op == op::APPEND { n.size } else { c };
                offset.checked_add(d).filter(|&end| end <= 1 << 62)?;
                Some(Change::Write { object: dir.object, offset, data: call.input[..].into() })
            }),
            op::TRUNCATE => head.get(dir.object).filter(|n| !n.dir && c <= 1 << 62).map(|_| Change::Truncate { object: dir.object, size: c }),
            op::SET_NEVER_PURGE => head.get(dir.object).filter(|n| !n.dir && c <= 1).map(|_| Change::NeverPurge { object: dir.object, on: c == 1 }),
            _ => None,
        };
        if matches!(change, Some(Change::Create { .. })) {
            self.next_object += 1;
        }
        change.into_iter().collect()
    }

    /// Judges an `OK` (`reply`), or a parked request (`None`), against the
    /// model and applies it: `sequence` is the checkpoint it is in. Answers
    /// the handle a `CREATE` gave.
    fn judge(&mut self, call: &Call, reply: Option<Reply>, sequence: u64) -> Option<u64> {
        let [a, b, c, d] = call.words;
        let op = call.label & OP_MASK;
        let slot = call.slot;
        let now = self.now;
        if op == op::CLOSE {
            self.clients[slot] = None;
            self.orphans();
            return None;
        }
        // Out of the list while it is looked at.
        let mut client = self.clients[slot].take().expect("OK without a session");
        assert_eq!(client.slot, slot);
        assert!(!self.service.detached(), "{op}: served with no driver");
        let words = reply.map_or([0; 4], |r| r.words);
        let out: Vec<u8> = reply.map_or_else(Vec::new, |r| self.buffer[..r.out].to_vec());

        let held = |client: &Client, h: u64| *client.handles.get(&h).unwrap_or_else(|| panic!("{op}: OK on handle {h}, which this session does not hold"));
        let need = |h: &Held, right: Rights, what: &str| assert!(h.rights.has(right), "{what}: OK without the right (has {:#x})", h.rights.0);
        let text = |from: usize, to: usize| String::from(std::str::from_utf8(&call.input[from..to]).expect("OK for a name that is not UTF-8"));

        // The volume as this request sees it, and whether the model knows it.
        let takes_txn = matches!(op, op::LOOKUP..=op::TRUNCATE | op::SET_NEVER_PURGE | op::LIST_STAT);
        let txn = if takes_txn { b } else { 0 };
        let mut view = None;
        let mut known = true;
        if txn != 0 {
            let open = client.txns.get(&txn).unwrap_or_else(|| panic!("{op}: OK in transaction {txn}, which this session does not have"));
            known = open.began == self.changes;
            if known {
                view = Some(open.view.clone());
            }
        }
        // The head is borrowed by value: cloning a tree clones only its index.
        let view = view.unwrap_or_else(|| self.head.clone());
        // A handle of the head names something in this view.
        let alive = |h: &Held, what: &str| {
            if known && h.at.is_none() {
                assert!(view.get(h.object).is_some(), "{what}: OK on a removed object");
            }
        };
        let mut changes = Vec::new();
        let mut made = None;
        let keep = |client: &mut Client, number: u64, new: Held| {
            assert!(number >= 1 && number <= HANDLES as u64, "handle number {number}");
            assert!(client.handles.insert(number, new).is_none(), "handle {number} given out twice");
        };

        match op {
            op::INFO => {}
            op::VOLUME => {
                let name = options().name;
                assert!(out.len() == 16 + name.len() && out[..16] == options().pool && out[16..] == *name.as_bytes(), "the volume's identifier and name: {out:?}");
                assert_eq!((words[0], words[1]), (out.len() as u64, 0), "the volume");
                self.as_before("VOLUME");
            }
            // What is lost with the blocks that do not read: of those only, and in a
            // form that can be read.
            op::UNREAD => {
                let unread = self.look(|fs| fs.separation().map_or(0, |separation| separation.unread));
                assert_eq!(words[0], out.len() as u64, "what is lost");
                assert!(words[1] <= proto::unread::LAST && (words[1] != proto::unread::LOOKING || out.is_empty()), "what is lost: {words:?}");
                assert!(unread != Some(0) || (words[1], out.len()) == (proto::unread::LAST, 0), "everything reads, and {words:?}");
                let mut rest = out.as_slice();
                while !rest.is_empty() {
                    rest = proto::take_lost(rest).expect("a line of what is lost").1;
                }
                assert_eq!(words[3], self.service.generation(), "UNREAD of another generation");
                self.as_before("UNREAD");
            }
            // The volume has one partition here, or two, and one of them may be leaving.
            op::PARTS => {
                let (lines, rest) = out.as_slice().as_chunks();
                let lines: Vec<_> = lines.iter().map(proto::PartLine::decode).collect();
                assert!(rest.is_empty() && !lines.is_empty(), "the partitions: {} bytes", out.len());
                let (mut held, mut needed) = ([false; 2], [false; 2]);
                for line in &lines {
                    let at = usize::from(line.place != Some(0));
                    let (place, blocks) = [(0, self.driver.blocks), (self.driver.blocks * BLOCK as u64, if DAMAGE { 0 } else { SECOND_PART })][at];
                    assert_eq!((line.place, line.blocks), (Some(place), blocks), "partition {at}");
                    assert!(line.state <= PartState::Out as u64 && !held[at], "partition {at}: state {}", line.state);
                    assert!(line.left == 0 || line.state == PartState::Leaving as u64, "partition {at}: {} blocks to move", line.left);
                    (held[at], needed[at]) = (true, line.state != 0 && line.state != PartState::Out as u64);
                }
                if let Some(now) = self.partitions() {
                    assert_eq!((held, needed), now, "the partitions");
                }
                assert!(self.known.is_none_or(|known| known == needed), "the parts are {needed:?}, and were {:?}", self.known);
                let blocks: u64 = lines.iter().map(|line| line.blocks).sum();
                assert_eq!(words[0], out.len() as u64, "the partitions");
                assert!(words[1] <= words[2] && words[2] < blocks, "{} blocks free, {} for data, of {blocks}", words[1], words[2]);
                assert_eq!(words[3], self.service.generation(), "PARTS of another generation");
                self.as_before("PARTS");
            }
            op::LOOKUP => {
                let dir = held(&client, a);
                need(&dir, Rights::LOOKUP, "lookup");
                alive(&dir, "lookup");
                let path = text(0, c as usize);
                let tree = dir.at.map_or_else(|| view.clone(), |s| self.then(s));
                let number = words[0];
                let mut object = dir.object;
                let mut there = true;
                for name in path.split('/') {
                    assert!(proto_name(name), "lookup walked {name:?}");
                    match tree.child(object, name) {
                        Some(next) => object = next,
                        None => there = false,
                    }
                }
                if known {
                    assert!(there, "lookup found {path:?}, which is not there");
                    let dir_kind = tree.get(object).unwrap().dir;
                    assert_eq!(words[1], if dir_kind { kind::DIR } else { kind::FILE });
                    keep(&mut client, number, Held { object, dir: dir_kind, ..dir });
                } else {
                    // Somebody else committed since the transaction began: the
                    // model does not know this view, so not what was found.
                    // Given back at once.
                    let clock = self.clock();
                    let release = self.service.request(slot, op::RELEASE, [number, 0, 0, 0], &mut self.buffer, &clock);
                    assert!(release.status != status::OK || number != ROOT_HANDLE);
                }
            }
            op::CREATE => {
                let dir = held(&client, a);
                need(&dir, Rights::CREATE, "create");
                assert!(dir.dir && dir.at.is_none());
                alive(&dir, "create");
                let name = text(0, c as usize);
                let (what, marks) = (d & 0xff, d >> 8 & 0xff);
                assert!(matches!(what, kind::FILE | kind::DIR));
                let object = self.next_object;
                self.next_object += 1;
                let folder = what == kind::DIR;
                changes.push(Change::Create { dir: dir.object, name, object, folder, marks });
                // A parked create does not say its number: the lowest free.
                let number = if reply.is_some() { words[0] } else { (1..).find(|n| !client.handles.contains_key(n)).unwrap() };
                keep(&mut client, number, Held { object, dir: folder, ..dir });
                made = Some(number);
            }
            op::REMOVE | op::RENAME => {
                let dir = held(&client, a);
                need(&dir, Rights::REMOVE, "remove or rename");
                assert!(dir.at.is_none());
                alive(&dir, "remove or rename");
                if op == op::REMOVE {
                    let name = text(0, c as usize);
                    if known {
                        let object = view.child(dir.object, &name).expect("removed a name that is not there");
                        changes.push(Change::Remove { dir: dir.object, name, object });
                    }
                } else {
                    let to = held(&client, c);
                    need(&to, Rights::CREATE, "rename into");
                    assert!(to.at.is_none());
                    alive(&to, "rename into");
                    assert!(to.object == dir.object || dir.rights.has(to.rights), "a rename added rights");
                    let first = (d & 0xffff_ffff) as usize;
                    let (name, new) = (text(0, first), text(first, call.input.len()));
                    if known {
                        let object = view.child(dir.object, &name).expect("renamed a name that is not there");
                        changes.push(Change::Rename { from: dir.object, name, to: to.object, new, object });
                    }
                }
            }
            op::LIST => {
                let dir = held(&client, a);
                need(&dir, Rights::LIST, "list");
                alive(&dir, "list");
                if known {
                    let tree = dir.at.map_or_else(|| view.clone(), |s| self.then(s));
                    let after = text(0, c as usize);
                    let node = tree.get(dir.object).expect("listed a folder that is not there");
                    let expect = node.names.iter().filter(|(n, _)| after.is_empty() || n.as_str() > after.as_str());
                    let mut bytes = Vec::new();
                    let mut count = 0;
                    for (name, &child) in expect {
                        bytes.push(if tree.get(child).unwrap().dir { kind::DIR } else { kind::FILE } as u8);
                        bytes.push(name.len() as u8);
                        bytes.extend_from_slice(name.as_bytes());
                        count += 1;
                    }
                    assert_eq!((words[0], &out), (count, &bytes), "a listing");
                }
            }
            op::LIST_STAT => {
                let dir = held(&client, a);
                need(&dir, Rights::LIST, "list");
                alive(&dir, "list");
                let room = d.min(BUFFER as u64) as usize;
                assert!(room >= proto::ENTRY_ROOM && out.len() <= room, "{} bytes of a list, asked for {d}", out.len());
                assert!(words[0] as usize <= proto::LIST_STAT_BATCH);
                if known {
                    let tree = dir.at.map_or_else(|| view.clone(), |s| self.then(s));
                    let after = text(0, c as usize);
                    let node = tree.get(dir.object).expect("listed a folder that is not there");
                    let mut expect = node.names.iter().filter(|(n, _)| after.is_empty() || n.as_str() > after.as_str());
                    let (mut rest, mut count) = (&out[..], 0);
                    while let Some((entry, next)) = proto::listed(rest) {
                        let (name, &child) = expect.next().expect("a list with more names than there are");
                        let node = tree.get(child).unwrap();
                        assert_eq!((entry.name, u64::from(entry.kind)), (name.as_bytes(), if node.dir { kind::DIR } else { kind::FILE }), "a list");
                        if !dir.rights.has(Rights::LOOKUP) {
                            assert_eq!((entry.state, entry.size, entry.marks, entry.changed, entry.created, entry.links), (status::DENIED, 0, 0, 0, 0, 0), "a list without the right to look up");
                        } else if entry.state == status::OK {
                            assert_eq!((entry.size, u64::from(entry.marks)), (node.size, node.marks), "what a list says of {name}");
                        } else {
                            let unread = entry.state == status::CORRUPT && self.unread() > 0;
                            assert!(unread || DAMAGE && matches!(entry.state, status::CORRUPT | status::NOT_FOUND), "{name}: {} in a list of an undamaged pool", entry.state);
                        }
                        rest = next;
                        count += 1;
                    }
                    assert!(rest.is_empty() && words[0] == count, "a list of {count} whole entries says {}", words[0]);
                    let next = expect.next();
                    if words[2] == 0 {
                        assert!(next.is_none(), "a list ended early");
                    } else {
                        // Cut by the room, the reads of the drive or the batch,
                        // and never with nothing.
                        assert!(count > 0 && next.is_some(), "a list with more to come that is not there, or does not go on");
                    }
                }
            }
            op::STAT => {
                let h = held(&client, a);
                alive(&h, "stat");
                if known {
                    let tree = h.at.map_or_else(|| view.clone(), |s| self.then(s));
                    let node = tree.get(h.object).expect("stat of what was not there then");
                    assert_eq!((words[0], words[1] & 0xff), (node.size, if node.dir { kind::DIR } else { kind::FILE }), "stat");
                }
            }
            op::READ | op::MAP_VERSION => {
                let h = held(&client, a);
                need(&h, if op == op::READ { Rights::READ } else { Rights::MAP }, "read");
                assert!(op == op::READ || h.at.is_some());
                alive(&h, "read");
                if known || h.at.is_some() {
                    let tree = h.at.map_or_else(|| view.clone(), |s| self.then(s));
                    let node = tree.get(h.object).expect("read what was not there then");
                    assert!(!node.dir);
                    assert!(h.at.is_none() || node.marks & mark::NO_HISTORY == 0 || out.is_empty(), "history of a file that keeps none");
                    let length = d.min(BUFFER as u64);
                    assert!(out == node.read(c, length), "read {} bytes at {c} of a file of {}: not what the model holds", out.len(), node.size);
                    assert_eq!(words[0] as usize, out.len());
                }
            }
            op::WRITE | op::APPEND => {
                let h = held(&client, a);
                assert!(!h.dir && h.at.is_none());
                alive(&h, "write");
                assert!(h.rights.has(Rights::WRITE) || h.rights.has(Rights::APPEND), "write: OK without the right");
                let size = view.get(h.object).map_or(0, |n| n.size);
                let offset = match (op, reply) {
                    (op::WRITE, _) => c,
                    (_, Some(_)) => words[0],
                    _ => size,
                };
                if known {
                    assert!(op != op::APPEND || offset == size, "appended at {offset}, the end is {size}");
                    assert!(h.rights.has(Rights::WRITE) || offset == size, "an append-only handle wrote inside the file");
                }
                changes.push(Change::Write { object: h.object, offset, data: call.input[..].into() });
            }
            op::TRUNCATE | op::SET_NEVER_PURGE => {
                let h = held(&client, a);
                assert!(!h.dir && h.at.is_none());
                alive(&h, "truncate or mark");
                if op == op::TRUNCATE {
                    need(&h, Rights::WRITE, "truncate");
                    changes.push(Change::Truncate { object: h.object, size: c });
                } else {
                    assert!(c <= 1);
                    need(&h, if c == 1 { Rights::WRITE } else { Rights::ADMIN }, "the mark");
                    changes.push(Change::NeverPurge { object: h.object, on: c == 1 });
                }
            }
            op::BEGIN => {
                assert!(client.txns.len() < TXNS, "more transactions than a session may have");
                let id = words[0];
                assert!(id != 0 && client.seen_txns.insert(id), "a transaction's number used again");
                client.txns.insert(id, Open { changes: Vec::new(), born: now, began: self.changes, view: self.head.clone() });
            }
            op::COMMIT => {
                let open = client.txns.remove(&a).unwrap_or_else(|| panic!("committed transaction {a}, which this session does not have"));
                changes = open.changes;
            }
            op::ABORT => {
                assert!(client.txns.remove(&a).is_some(), "aborted a transaction this session does not have");
            }
            op::RELEASE => {
                assert!(a != ROOT_HANDLE);
                assert!(client.handles.remove(&a).is_some(), "released a handle this session does not hold");
            }
            op::OPEN_AT => {
                let h = held(&client, a);
                need(&h, Rights::HISTORY, "open at");
                let tree = self.then(b);
                let node = tree.get(h.object).expect("opened at a commit that does not have the object");
                assert!(node.marks & mark::NO_HISTORY == 0, "opened the past of a file that keeps none");
                keep(&mut client, words[0], Held { rights: h.rights.without(Rights::CHANGING), at: Some(b), ..h });
            }
            op::VERSIONS | op::AT_TIME => need(&held(&client, a), Rights::HISTORY, "history"),
            op::PAST | op::GONE => {
                let h = held(&client, a);
                need(&h, Rights::HISTORY, "history");
                assert!(h.at.is_none(), "the past of a past folder");
            }
            op::COMMITS | op::RETAIN => {
                let h = held(&client, a);
                need(&h, Rights::ADMIN, "the whole volume");
                assert!(h.object == ROOT && h.at.is_none(), "the whole volume from below");
            }
            op::WRITER => {
                let h = held(&client, a);
                need(&h, Rights::HISTORY, "who wrote the newest root");
                assert!(h.object == ROOT && h.at.is_none(), "the writer of the pool from below");
                assert!(out.len() == proto::WRITER_BYTES && words[1] & !15 == 0, "the writer of the pool: {} bytes, flags {:#x}", out.len(), words[1]);
            }
            // Looks at two commits of a folder and changes nothing: the answer parses and has no more names than a page of each side. Only where the
            // two sides are one commit, with no ONLY and one path, is more known: every name listed is a folder (a folder is always listed, and
            // nothing else differs), with the same on both sides.
            op::COMPARE => {
                let h = held(&client, a);
                need(&h, Rights::HISTORY.with(Rights::LIST).with(Rights::LOOKUP), "compare");
                assert!(h.at.is_none(), "the changes of a past folder");
                let answer = nacre_files::changes::answer(&out).expect("a COMPARE answer that does not parse");
                let of = |length: u64| if length == nacre_files::changes::NO_PATH { 0 } else { length as usize };
                let (la, lb) = (d & 0xffff, d >> 16 & 0xffff);
                let same_sides = d & nacre_files::changes::ONLY == 0
                    && b == c
                    && b != 0
                    && la == lb
                    && call.input.get(..of(la)) == call.input.get(of(la)..of(la) + of(lb));
                let (mut rest, mut count) = (answer.entries, 0usize);
                while !rest.is_empty() {
                    let (entry, next) = nacre_files::changes::entry(rest).expect("a COMPARE entry that does not parse");
                    assert!(entry.was.is_some() || entry.is.is_some(), "a COMPARE entry with neither side");
                    assert!(!entry.name.is_empty(), "a COMPARE entry with no name");
                    if same_sides {
                        assert!(entry.was == entry.is && entry.was.is_some_and(|side| u64::from(side.kind) == kind::DIR), "a COMPARE of a folder with itself lists {:?}, which is not a folder the same on both sides", entry.name);
                    }
                    rest = next;
                    count += 1;
                }
                assert!(count <= 2 * nacre_files::changes::NAMES, "a COMPARE of {count} names");
                assert!(words[0] as usize == count, "a COMPARE that counts {} of {count}", words[0]);
            }
            // A grant for a program (`a` = 1: a watch); the handles it names were checked by the service, which this model does not follow.
            op::DERIVE => {
                assert!(a <= 1, "a DERIVE with {a} as its kind");
                assert!(!call.input.is_empty() && call.input.len() % 16 == 0, "a DERIVE of {} bytes", call.input.len());
            }
            // Ends a grant: the filter of a watch comes back, whole or not at all.
            op::UNDERIVE => {
                assert!(words[0] == out.len() as u64 && (out.is_empty() || out.len() == nacre_files::changes::FILTER_BYTES), "an UNDERIVE of {} bytes, saying {}", out.len(), words[0]);
            }
            op::SYNC => {
                assert!(a == 0 || a == self.generation, "SYNC of another generation");
                if reply.is_some() {
                    if b == 0 {
                        let last = self.at.keys().next_back().copied().unwrap_or(0);
                        assert!(last <= self.service.pool_sequence(), "SYNC said everything, and {last} is not written");
                        self.durable = self.durable.max(last);
                    }
                    let held = self.service.pool_sequence();
                    self.durable = self.durable.max(b.min(held));
                }
            }
            op::UNMAP_VERSION => {}
            op::MAP => {
                let h = held(&client, a);
                need(&h, Rights::MAP, "map");
                assert!(!h.dir);
                let id = words[0];
                assert!(client.maps.insert(id, Map { held: h, start: c, len: d, dirty: BTreeMap::new() }).is_none());
            }
            op::MAP_PAGE | op::MAP_STORE | op::WRITE_BACK | op::MAP_STAT | op::UNMAP => {
                let head = self.head.clone();
                let map = client.maps.get_mut(&a).unwrap_or_else(|| panic!("{op}: OK on map {a}, which this session does not have"));
                let h = map.held;
                if op != op::UNMAP {
                    assert!(h.at.is_some() || head.get(h.object).is_some(), "a map of a removed file");
                    assert!(c <= map.len && (op == op::MAP_STAT || d <= map.len - c), "outside the map");
                }
                match op {
                    op::MAP_PAGE => {
                        let at = map.start + c;
                        assert_eq!(out.len() as u64, PAGE);
                        if let Some(then) = h.at {
                            let tree = self.then(then);
                            let node = tree.get(h.object).expect("a page of what was not there");
                            assert!(node.marks & mark::NO_HISTORY == 0);
                            let mut expect = node.read(at, PAGE);
                            expect.resize(PAGE as usize, 0);
                            assert!(out == expect, "a page of a fixed map");
                        }
                        for (&p, &byte) in map.dirty.range(at..at + PAGE) {
                            assert_eq!(out[(p - at) as usize], byte, "a stored byte is gone");
                        }
                    }
                    op::MAP_STORE => {
                        assert!(h.at.is_none(), "stored into a fixed map");
                        for (i, &byte) in call.input.iter().enumerate() {
                            map.dirty.insert(map.start + c + i as u64, byte);
                        }
                    }
                    op::WRITE_BACK => {
                        assert!(h.at.is_none());
                        need(&h, Rights::WRITE, "write back");
                        let written = write_back(map, c, d);
                        if reply.is_some() {
                            let count: usize = written.iter().map(|w| if let Change::Write { data, .. } = w { data.len() } else { 0 }).sum();
                            assert_eq!(words[0], count as u64, "written back");
                        }
                        let (from, to) = (map.start + c, map.start + c + d);
                        map.dirty.retain(|&p, _| p < from || p >= to);
                        changes = written;
                    }
                    op::UNMAP => {
                        client.maps.remove(&a);
                    }
                    _ => {}
                }
            }
            _ => panic!("operation {op} answered OK"),
        }

        if txn != 0 || (op == op::WRITE_BACK && changes.is_empty()) {
            if txn != 0 {
                let open = client.txns.get_mut(&txn).unwrap();
                if !known && (matches!(op, op::REMOVE | op::RENAME) || changes.iter().any(Change::may_be_nothing)) {
                    // The model cannot say which object it was, or whether
                    // anything was written at all: forget what the
                    // transaction did, and it may not be committed.
                    client.txns.remove(&txn);
                    let clock = self.clock();
                    self.service.request(slot, op::ABORT, [txn, 0, 0, 0], &mut self.buffer, &clock);
                } else {
                    if known {
                        // A size or a mark it has already is not written.
                        changes.retain(|c| {
                            let before = c.may_be_nothing().then(|| open.view.clone());
                            open.view.apply(c);
                            before.is_none_or(|before| before != open.view)
                        });
                    }
                    open.changes.extend(changes);
                    if op == op::WRITE && d == BUFFER as u64 {
                        assert!(held_bytes(&open.changes) <= TXN_BYTES, "a transaction holds more than it may");
                    }
                }
            }
            self.clients[slot] = Some(client);
            return made;
        }
        self.clients[slot] = Some(client);
        self.land(&changes, sequence);
        made
    }

    fn flush(&mut self) {
        let due = self.service.due();
        if let Some(due) = due {
            self.now = self.now.max(due);
        }
        self.tick();
        if self.service.detached() {
            return;
        }
        let clock = self.clock();
        let faults = self.faults();
        self.asked();
        let answered = self.service.flush(&clock);
        let hit = self.hit(faults);
        self.answered(&answered, hit);
        self.notice_reopen(&[]);
    }

    fn answered(&mut self, answered: &[Flushed], hit: bool) {
        for flushed in answered {
            let parked = self.parked.remove(&flushed.ticket).expect("answered twice, or never asked");
            let client = self.clients[flushed.slot].as_mut().expect("answered a session that is gone");
            assert_eq!(client.waiting.take(), Some(flushed.ticket));
            if flushed.reply.status == status::OK {
                assert!(self.service.pool_sequence() >= parked.target, "OK before the checkpoint");
                assert!(self.service.fs().is_some_and(|fs| !fs.durable_pending()), "OK with something not known to be on the drive");
                // A change that changed nothing may have made no checkpoint.
                self.durable = self.durable.max(parked.target.min(self.service.pool_sequence()));
                if let Some(handle) = parked.handle {
                    assert_eq!(flushed.reply.words[0], handle, "the handle a create gave");
                }
            } else {
                let stale = parked.generation != self.service.generation();
                assert!(hit || stale || flushed.reply.status == status::NO_SPACE, "flush: {}", flushed.reply.status);
                if let Some(handle) = parked.handle {
                    client.handles.remove(&handle);
                }
            }
        }
    }

    /// The driver's replacement: a new one on the same drive. The service may not
    /// have noticed that the old one is gone: one lost while a partition was
    /// prepared to join was not lost under the pool. The program asks it then.
    fn rewire(&mut self, read_only: bool, cut: Option<u8>, lose: Option<u32>) {
        if !self.service.detached() && !self.driver.plan.gone.get() {
            return;
        }
        if !self.service.detached() {
            met("a driver replaced before its loss was noticed");
        }
        if let Some(mask) = cut {
            self.power_cut(mask);
        }
        let mut driver = Driver::on(self.driver.drive.clone(), Rc::default(), read_only);
        let flushed = !read_only;
        if flushed {
            driver.flush().unwrap();
        }
        driver.plan.lose.set(lose);
        self.driver = driver;
        // A root this opening only read may be lost with the power: then the
        // drive holds an older pool than the service had, and is refused.
        let may_be_older = cut.is_some() && self.service.pool_sequence() > self.durable;
        let lies = self.lies();
        let answer = self.service.rewire_parts(self.devices(self.given), flushed);
        let lied = self.lies() != lies;
        match answer {
            Ok(()) => {}
            Err(RewireError::Open(e)) => {
                assert!(lose.is_some() || lied, "the pool did not open on a new driver: {e:?}");
                return;
            }
            Err(RewireError::NotThePool) if may_be_older || lied => {
                self.service.take_alarm();
                return;
            }
            Err(e) => panic!("rewire: {e:?}"),
        }
        assert!(!self.service.take_alarm());
        let kept = self.interrupted.take();
        let doubt = kept.as_ref().map_or_else(Vec::new, |k| k.doubt.clone());
        let landed = self.reopened(&doubt, false);
        self.let_go();
        // As the program does: the group first, then the interrupted request.
        let answered = self.service.resolve_parked();
        self.answered(&answered, true);
        assert!(!self.service.take_alarm(), "a parked request was resolved against an older pool");
        if let Some(kept) = kept {
            self.resolve(kept, landed);
        }
    }

    /// The answer to the request the loss interrupted.
    fn resolve(&mut self, kept: Kept, landed: bool) {
        let slot = kept.call.slot;
        // Its client may have gone while it waited.
        if self.service.session_of(kept.badge).is_none() {
            return;
        }
        if let Some(client) = &mut self.clients[slot] {
            client.waiting = None;
        }
        if self.service.detached() {
            return;
        }
        self.tick();
        if self.service.detached() {
            return;
        }
        self.buffer.fill(0x5a);
        self.buffer[..kept.call.input.len()].copy_from_slice(&kept.call.input);
        let clock = self.clock();
        let ran = kept.request.ran;
        self.asked();
        let reply = self.service.resolve(kept.request, 0, &mut self.buffer, &clock);
        assert!(!self.service.take_alarm(), "the interrupted request was resolved against an older pool");
        if ran && kept.call.label & OP_MASK == op::COMMIT {
            // What a durable commit is told is what the pool holds.
            if reply.status == status::OK {
                assert!(kept.call.label & DURABLE != 0 && (landed || kept.doubt.is_empty()), "a commit that did not land was answered OK");
                self.durable = self.durable.max(reply.words[2]);
            } else {
                assert!(!(reply.status == status::ABORTED && landed), "a commit that landed was answered ABORTED");
            }
            return;
        }
        // Met the loss again: the program answers FAILED and keeps nothing.
        if self.service.detached() {
            let _ = self.service.take_interrupted();
            return;
        }
        self.done(&kept.call, reply, false, true);
    }

    fn power_cut(&mut self, mask: u8) {
        let mut drive = self.driver.drive.borrow_mut();
        drive.given_up.clear();
        let cache = std::mem::take(&mut drive.cache);
        for (n, (at, part)) in cache.into_iter().enumerate() {
            if mask >> (n % 8) & 1 == 1 {
                drive.stable[at as usize * BLOCK..][..BLOCK].copy_from_slice(&part);
            }
        }
    }

    /// A new instance of the service on the same drive.
    fn restart(&mut self, cut: Option<u8>, flush: bool) {
        if let Some(mask) = cut {
            self.power_cut(mask);
        }
        self.driver = Driver::on(self.driver.drive.clone(), Rc::default(), false);
        // A later instance of the program flushes before it opens the pool; the
        // first start of a machine that was reset does not, and the drive may
        // have kept its cache.
        if flush {
            self.driver.flush().unwrap();
        }
        // As a machine does: with leave to format a blank partition.
        let held = DAMAGE.then(|| self.contents());
        let lies = self.lies();
        let from = self.driver.drive.borrow().damage.lied.len();
        // And with every partition of the drive: one that is no part is left out.
        let (fs, opened) = match open_volume(self.devices([true, !DAMAGE]), DAMAGE.then(options)) {
            Ok(opened) => opened,
            Err(e) => {
                assert!(self.lies() != lies, "the pool does not open again: {e}");
                assert!(self.driver.drive.borrow().beyond_one_copy(from), "one copy would have done: {e}");
                assert!(held.is_none_or(|held| held == self.contents()), "a pool that was not opened was written: {e}");
                self.blind = true;
                return;
            }
        };
        // A pool whose every root record reads as nothing is taken for a
        // format that was cut before its first checkpoint, and made again
        // (`files/src/open.rs`, `may_format`).
        if opened == nacre_files::open::Opened::Formatted {
            assert!(self.driver.drive.borrow().every_root_lied(), "a pool was formatted over");
            self.blind = true;
            return;
        }
        self.instance += 1;
        self.given = [0, 1].map(|at| fs.partitions().any(|(_, device, _)| usize::from(device.from != 0) == at));
        self.service = Service::new(fs, Config::F3).with_instance(self.instance).unwrap();
        self.clients.iter_mut().for_each(|c| *c = None);
        self.parked.clear();
        // A request the driver's loss interrupted is never answered, and may
        // have landed all the same.
        let doubt = self.interrupted.take().map_or_else(Vec::new, |k| k.doubt);
        self.reopened(&doubt, true);
        self.let_go();
    }

    /// Every block as it is held.
    fn contents(&self) -> Vec<u8> {
        let drive = self.driver.drive.borrow();
        let mut out = drive.stable.clone();
        for (&at, part) in drive.given_up.iter().chain(&drive.cache) {
            out[at as usize * BLOCK..][..BLOCK].copy_from_slice(part);
        }
        out
    }

    /// The drive opened for reading only, past everything the service holds in
    /// memory: nothing is written, and where the checker and the scrub find
    /// nothing wrong, everything reads and is what the model has.
    fn inspect(&mut self) {
        let held = self.contents();
        let plan = Rc::<Plan>::default();
        plan.quiet.set(true);
        let driver = Driver::on(self.driver.drive.clone(), plan, true);
        let only = OpenOptions { read_only: true, ..OpenOptions::default() };
        if let Ok(mut fs) = Fs::open(driver, only) {
            let report = fs.check().expect("the check runs");
            let scrub = fs.scrub().expect("the scrub runs");
            let info = fs.info();
            // Where the pool can be more than one of the model's histories,
            // there is nothing to hold the content to.
            let judged = !self.blind && self.forks.is_empty();
            if judged && info.sequence >= self.durable {
                let sound = report.ok() && scrub.errors.is_empty() && info.rolled_back_from.is_none();
                // The head, then every kept commit. Past the model's newest
                // change is what a request in doubt made.
                let newest = self.at.keys().next_back().copied().unwrap_or(0);
                let root = fs.root();
                let mut trees = Vec::new();
                if self.interrupted.is_none() && info.sequence >= newest {
                    trees.push((root, self.then(info.sequence), false));
                }
                match fs.commits() {
                    Ok(commits) => {
                        for commit in commits.iter().filter(|c| c.sequence <= newest) {
                            match fs.open_at(&root, commit.sequence) {
                                Ok(old) => trees.push((old, self.then(commit.sequence), true)),
                                Err(e) => assert!(!sound && unreadable(&e), "commit {}: {e:?}", commit.sequence),
                            }
                        }
                    }
                    Err(e) => assert!(!sound && unreadable(&e), "the commits: {e:?}"),
                }
                for (handle, tree, old) in trees {
                    match holds_at(&mut fs, handle, &tree, old) {
                        Ok(all) => assert!(all || !sound, "the checker calls a damaged pool sound"),
                        Err(error) => panic!("read only, at {}: {error}", info.sequence),
                    }
                }
            } else if judged {
                assert!(
                    self.driver.drive.borrow().root_lost(self.durable) || info.rolled_back_from.is_some_and(|n| n >= self.durable),
                    "read only, the pool is at {} and {} was durable",
                    info.sequence,
                    self.durable
                );
            }
        }
        assert!(held == self.contents(), "an opening for reading only wrote");
    }

    /// One thing done to the drive, or to the service on it.
    fn harm(&mut self, input: &mut Input) {
        let what = input.byte() % 16;
        match what {
            // A block that reads wrongly from now on, or once.
            0..=10 => {
                let blocks = self.blocks_to_harm(input);
                let how = input.byte();
                let seed = u32::from_le_bytes(std::array::from_fn(|_| input.byte()));
                let rot = Rot { how, seed, sticky: how >= 0xc0 };
                let after = u32::from(input.byte());
                let drive = &mut *self.driver.drive.borrow_mut();
                if what <= 7 {
                    for at in blocks {
                        drive.damage.bad.insert(at, rot);
                    }
                } else if drive.damage.once.len() < 8 {
                    // Whatever is read then.
                    drive.damage.once.push((after % 96, rot));
                }
            }
            11 => {
                let drive = &mut *self.driver.drive.borrow_mut();
                drive.damage.bad.clear();
                drive.damage.once.clear();
            }
            12 | 13 => {
                let how = input.byte();
                let cut = (how & 1 == 1).then(|| input.byte());
                self.restart(cut, how & 2 == 0);
                if how & 4 == 0 && !self.blind {
                    self.sync();
                }
            }
            14 => self.inspect(),
            // A write that fails: the pool is opened again in place.
            _ => {
                self.driver.plan.fail.set(Some((u32::from(input.byte() % 6), input.byte() & 1 == 1)));
                self.driver.plan.forget.set(input.byte());
            }
        }
    }

    /// Which blocks a fault is to be in.
    fn blocks_to_harm(&mut self, input: &mut Input) -> Vec<u64> {
        let sequence = self.service.pool_sequence();
        let class = input.byte();
        let pick = usize::from(u16::from_le_bytes([input.byte(), input.byte()]));
        let drive = self.driver.drive.borrow();
        let blocks = drive.blocks();
        let data = 1 + SLOTS..blocks - 1 - SLOTS;
        match class % 8 {
            // A label, or both.
            0 => match pick % 3 {
                0 => vec![0],
                1 => vec![blocks - 1],
                _ => vec![0, blocks - 1],
            },
            // The root record of the newest checkpoint, or of one shortly
            // before: one copy or both.
            1 | 2 => {
                let back = if pick & 3 == 0 { (pick >> 2) as u64 % 4 } else { 0 };
                let slot = sequence.wrapping_sub(back) % SLOTS;
                let copies = [1 + slot, blocks - 1 - SLOTS + slot];
                match pick >> 8 & 3 {
                    0 => vec![copies[0]],
                    1 => vec![copies[1]],
                    _ => copies.to_vec(),
                }
            }
            // Something written lately: a tree node, a chunk, a root.
            3..=6 => {
                let lately: Vec<u64> = drive.damage.recent.iter().rev().copied().filter(|b| data.contains(b)).collect();
                if lately.is_empty() {
                    return Vec::new();
                }
                let first = lately[pick % lately.len()];
                // Sometimes all of a node's blocks.
                if class >= 128 { (first..data.end.min(first + 4)).collect() } else { vec![first] }
            }
            // Any block that holds something.
            _ => {
                let used: Vec<u64> = data.filter(|&at| drive.held(at).iter().any(|&b| b != 0)).collect();
                used.get(pick % used.len().max(1)).copied().into_iter().collect()
            }
        }
    }

    /// A new session is told that everything is durable.
    fn sync(&mut self) {
        self.open(Rights::ALL.0, 0);
        let slot = self.clients.iter().flatten().find(|c| c.waiting.is_none()).map(|c| c.slot);
        if let Some(slot) = slot {
            self.request(Call { slot, label: op::SYNC, words: [0; 4], input: Vec::new() }, false);
        }
    }

    /// `times` roots in a row that are never on the medium, each written by a
    /// new instance that read the one before. Then the power goes.
    fn lost_roots(&mut self, times: u8) {
        for round in 0..times {
            self.restart(None, true);
            if self.blind {
                return;
            }
            self.open(Rights::ALL.0, 0);
            let step = |label, words: [u64; 4], input: &[u8]| Call { slot: 0, label, words, input: input.to_vec() };
            self.request(step(op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE], b"f"), false);
            self.request(step(op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"f"), false);
            let Some(file) = self.clients[0].as_ref().and_then(|c| c.handles.keys().next_back().copied()) else { return };
            self.driver.plan.forget.set(0xff);
            self.driver.plan.fail_flush.set(Some(1));
            let data = vec![round; BUFFER];
            self.request(step(op::WRITE | DURABLE, [file, 0, 0, BUFFER as u64], &data), false);
        }
        if !self.blind {
            self.restart(Some(0), true);
        }
    }

    /// A volume with something in it: a file with a past, a folder, and the
    /// second session's handle to the file.
    fn prologue(&mut self, input: &mut Input) {
        let step = |slot, label, words: [u64; 4], input: &[u8]| Call { slot, label, words, input: input.to_vec() };
        let marks = u64::from(input.byte() % 4).saturating_sub(1);
        self.request(step(0, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE | marks << 8 | 12 << 16], b"a"), false);
        let data = vec![input.byte(); 9000];
        self.request(step(0, op::WRITE | DURABLE, [2, 0, 0, 9000], &data), false);
        self.request(step(0, op::WRITE | DURABLE, [2, 0, 100, 3], b"new"), false);
        self.request(step(0, op::CREATE, [ROOT_HANDLE, 0, 1, kind::DIR], b"d"), false);
        self.request(step(1, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"a"), false);
        // Sometimes the first has it mapped: privately, and as it was.
        if input.byte() & 1 == 0 {
            self.request(step(0, op::MAP, [2, 1, 0, 3 * PAGE], b""), false);
            let then = self.service.pool_sequence();
            self.request(step(0, op::OPEN_AT, [2, then, 0, 0], b""), false);
            self.request(step(0, op::MAP, [4, 0, 0, 3 * PAGE], b""), false);
        }
    }

    /// The pool is what the model says, and it passes the engine's check.
    fn verify(&mut self) {
        if self.lies() > 0 {
            self.inspect();
        }
        let head = self.head.clone();
        if let Some(Err(error)) = self.look(|fs| holds(fs, &head)) {
            panic!("the head is not as the model has it: {error}");
        }
        let report = self.look(|fs| {
            if fs.info().failed {
                return None;
            }
            if fs.unsaved() {
                let _ = fs.checkpoint();
            }
            fs.check().ok()
        });
        // A damaged pool is for `inspect`: this one's nodes are in memory.
        if let Some(Some(report)) = report
            && self.lies() == 0
        {
            assert!(report.ok(), "{:#?}", report.errors);
        }
    }
}

/// Says in the log, when it is the first and then at each power of two, how often
/// a run came by `what`: a green run that never met a case shows nothing of it.
fn met(what: &'static str) {
    static MET: Mutex<BTreeMap<&str, u64>> = Mutex::new(BTreeMap::new());
    let mut met = MET.lock().unwrap();
    let count = met.entry(what).or_default();
    *count += 1;
    if count.is_power_of_two() {
        eprintln!("met: {what}: {count}");
    }
}

fn write_back(map: &Map, offset: u64, length: u64) -> Vec<Change> {
    let mut out: Vec<(u64, Vec<u8>)> = Vec::new();
    let from = map.start.saturating_add(offset);
    for (&p, &byte) in map.dirty.range(from..from.saturating_add(length)) {
        match out.last_mut() {
            Some((start, data)) if *start + data.len() as u64 == p => data.push(byte),
            _ => out.push((p, vec![byte])),
        }
    }
    out.into_iter().map(|(offset, data)| Change::Write { object: map.held.object, offset, data: data.into() }).collect()
}

/// Bytes a transaction must hold at the least: what its writes cover, where
/// nothing it did gave any of them up.
fn held_bytes(changes: &[Change]) -> u64 {
    let mut ranges = Vec::new();
    for change in changes {
        match change {
            Change::Write { object, offset, data } => ranges.push((*object, *offset, offset + data.len() as u64)),
            Change::Truncate { .. } | Change::Remove { .. } => return 0,
            _ => {}
        }
    }
    ranges.sort_unstable();
    let (mut total, mut of, mut end) = (0, 0, 0);
    for (object, from, to) in ranges {
        if object != of {
            (of, end) = (object, 0);
        }
        total += to.saturating_sub(from.max(end));
        end = end.max(to);
    }
    total
}

// ---------------------------------------------------------------- the input

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        match self.0.split_first() {
            Some((&b, rest)) => {
                self.0 = rest;
                b
            }
            None => 0,
        }
    }

    fn below(&mut self, n: usize) -> usize {
        usize::from(self.byte()) % n.max(1)
    }

    fn word(&mut self) -> u64 {
        u64::from_le_bytes(std::array::from_fn(|_| self.byte()))
    }

    fn name(&mut self) -> Vec<u8> {
        match self.byte() {
            0..=199 => [b"a", b"b", b"c", b"d"][self.below(4)].to_vec(),
            200..=209 => b"".to_vec(),
            210..=214 => b".".to_vec(),
            215..=219 => b"..".to_vec(),
            220..=229 => b"a/b".to_vec(),
            230..=234 => b"a\0".to_vec(),
            235..=239 => vec![0xff, 0xfe],
            240..=244 => vec![b'n'; 255],
            245..=247 => vec![b'n'; 256],
            248..=251 => b"/a".to_vec(),
            _ => b"a/b/c/d".to_vec(),
        }
    }

    fn offset(&mut self, size: u64) -> u64 {
        match self.byte() {
            0..=79 => 0,
            80..=139 => size,
            140..=169 => u64::from(self.byte()) * 17,
            170..=199 => u64::from(self.byte()) * 1024,
            200..=214 => (131_072 + u64::from(self.byte())).wrapping_sub(128),
            215..=224 => size.wrapping_add(u64::from(self.byte())),
            225..=234 => u64::MAX - u64::from(self.byte()),
            235..=244 => (1 << 62) - u64::from(self.byte()),
            245..=250 => 1 << 40,
            _ => self.word(),
        }
    }

    fn length(&mut self) -> usize {
        match self.byte() {
            0..=19 => 0,
            20..=159 => usize::from(self.byte()),
            160..=199 => usize::from(self.byte()) * 17,
            200..=229 => usize::from(self.byte()) * 257,
            _ => BUFFER - usize::from(self.byte() % 3),
        }
    }
}

/// A handle of the session, mostly; else one of another session, or one that
/// may be nobody's.
fn handle(input: &mut Input, rig: &Rig, slot: usize, want_dir: Option<bool>) -> u64 {
    let choice = input.byte();
    let Some(client) = &rig.clients[slot] else { return u64::from(choice % 40) };
    let fitting: Vec<u64> = client.handles.iter().filter(|(_, h)| want_dir.is_none_or(|d| d == h.dir)).map(|(&n, _)| n).collect();
    match choice {
        0..=209 if !fitting.is_empty() => fitting[usize::from(choice) % fitting.len()],
        210..=234 => {
            let others = rig.clients.iter().flatten().flat_map(|c| c.handles.keys().copied());
            let others: Vec<u64> = others.filter(|n| !client.handles.contains_key(n)).collect();
            others.get(usize::from(choice) % others.len().max(1)).copied().unwrap_or(u64::from(choice % 40))
        }
        235..=244 => u64::from(input.byte() % 40),
        245..=250 => u64::MAX - u64::from(choice % 2),
        _ => ROOT_HANDLE,
    }
}

/// The rights of a new session: all, all but one, or any.
fn rights(input: &mut Input) -> u16 {
    match input.byte() {
        0..=79 => Rights::ALL.0,
        80..=179 => Rights::ALL.0 & !(1 << (input.byte() % 11)),
        _ => u16::from(input.byte()) | u16::from(input.byte() & 7) << 8,
    }
}

fn txn(input: &mut Input, client: Option<&Client>) -> u64 {
    let choice = input.byte();
    let open: Vec<u64> = client.map_or_else(Vec::new, |c| c.txns.keys().copied().collect());
    match choice {
        0..=139 => 0,
        140..=239 if !open.is_empty() => open[usize::from(choice) % open.len()],
        240..=249 => u64::from(input.byte() % 8),
        250.. => u64::MAX,
        _ => 0,
    }
}

/// One request of the client in `slot`.
fn call(rig: &Rig, input: &mut Input, slot: usize) -> Call {
    let client = rig.clients[slot].as_ref();
    let pick = input.byte();
    let mut bytes = Vec::new();
    let size_of = |h: u64| client.and_then(|c| c.handles.get(&h)).and_then(|h| rig.head.get(h.object)).map_or(0, |n| n.size);
    let data = |input: &mut Input, n: usize| {
        let seed = input.byte();
        (0..n).map(|i| seed.wrapping_add((i % 251) as u8)).collect::<Vec<u8>>()
    };
    let (mut label, words) = match pick {
        0..=29 => {
            let dir = handle(input, rig, slot, Some(true));
            let t = txn(input, client);
            bytes = input.name();
            let d = match input.byte() {
                0..=129 => kind::FILE | u64::from(input.byte() % 4) << 8 | [0, 12, 12, 13, 20][input.below(5)] << 16,
                130..=199 => kind::FILE,
                200..=249 => kind::DIR,
                _ => input.word(),
            };
            (op::CREATE, [dir, t, bytes.len() as u64, d])
        }
        30..=49 => {
            let dir = handle(input, rig, slot, Some(true));
            let t = txn(input, client);
            bytes = input.name();
            (op::LOOKUP, [dir, t, bytes.len() as u64, 0])
        }
        50..=64 => {
            let dir = handle(input, rig, slot, Some(true));
            let t = txn(input, client);
            bytes = input.name();
            (op::REMOVE, [dir, t, bytes.len() as u64, 0])
        }
        65..=79 => {
            let from = handle(input, rig, slot, Some(true));
            let t = txn(input, client);
            let to = handle(input, rig, slot, Some(true));
            bytes = input.name();
            let first = bytes.len() as u64;
            let second = input.name();
            bytes.extend_from_slice(&second);
            (op::RENAME, [from, t, to, first | (second.len() as u64) << 32])
        }
        80..=109 => {
            let file = handle(input, rig, slot, Some(false));
            let t = txn(input, client);
            let offset = input.offset(size_of(file));
            let n = input.length();
            bytes = data(input, n);
            let label = if pick < 98 { op::WRITE } else { op::APPEND };
            (label, [file, t, offset, n as u64])
        }
        110..=139 => {
            let file = handle(input, rig, slot, Some(false));
            let t = txn(input, client);
            let offset = input.offset(size_of(file));
            let n = if pick < 130 { BUFFER as u64 } else { input.length() as u64 };
            (op::READ, [file, t, offset, n])
        }
        140..=147 => {
            let file = handle(input, rig, slot, Some(false));
            let t = txn(input, client);
            (op::TRUNCATE, [file, t, input.offset(size_of(file)), 0])
        }
        148..=151 => (op::SET_NEVER_PURGE, [handle(input, rig, slot, Some(false)), txn(input, client), u64::from(input.byte() % 3), 0]),
        152..=159 => (op::STAT, [handle(input, rig, slot, None), txn(input, client), 0, 0]),
        160..=167 => {
            let dir = handle(input, rig, slot, Some(true));
            let t = txn(input, client);
            if input.byte() & 1 == 1 {
                bytes = input.name();
            }
            if input.byte() & 1 == 1 {
                let room = match input.byte() {
                    0..=99 => BUFFER as u64,
                    100..=179 => (proto::ENTRY_ROOM + usize::from(input.byte())) as u64,
                    180..=229 => u64::from(input.byte()),
                    _ => input.word(),
                };
                (op::LIST_STAT, [dir, t, bytes.len() as u64, room])
            } else {
                (op::LIST, [dir, t, bytes.len() as u64, 0])
            }
        }
        168..=177 => (op::BEGIN, [0; 4]),
        178..=191 => (op::COMMIT, [txn(input, client).max(client.and_then(|c| c.txns.keys().next().copied()).unwrap_or(0)), 0, 0, 0]),
        192..=193 => (op::ABORT, [txn(input, client), 0, 0, 0]),
        194..=199 => (op::RELEASE, [handle(input, rig, slot, None), 0, 0, 0]),
        200..=209 => {
            let h = handle(input, rig, slot, None);
            let newest = rig.service.pool_sequence();
            let commit = match input.byte() {
                0..=199 => newest.saturating_sub(u64::from(input.byte() % 8)),
                200..=239 => u64::from(input.byte()),
                _ => input.word(),
            };
            (op::OPEN_AT, [h, commit, 0, 0])
        }
        210..=213 => (op::VERSIONS, [handle(input, rig, slot, None), 0, 0, 0]),
        214 => (op::AT_TIME, [handle(input, rig, slot, None), 1_800_000_000 + u64::from(input.byte()), 0, 0]),
        // A path or a name of the input's, asked about before.
        215 => {
            let h = handle(input, rig, slot, None);
            let commit = if input.byte() < 160 { 0 } else { rig.service.pool_sequence().saturating_sub(u64::from(input.byte() % 8)) };
            bytes = input.name();
            let label = if input.byte() & 1 == 0 { op::PAST } else { op::GONE };
            (label, [h, commit, bytes.len() as u64, 0])
        }
        216..=219 => (if pick < 218 { op::COMMITS } else { op::RETAIN }, [handle(input, rig, slot, Some(true)), u64::from(input.byte() % 110), 0, 0]),
        220..=223 => {
            let generation = match input.byte() {
                0..=99 => 0,
                100..=229 => rig.service.generation(),
                _ => input.word(),
            };
            let commit = if input.byte() & 1 == 0 { 0 } else { rig.service.pool_sequence() + u64::from(input.byte() % 3) };
            (op::SYNC, [generation, commit, 0, 0])
        }
        224..=235 => {
            let file = handle(input, rig, slot, Some(false));
            let fixed = client.and_then(|c| c.handles.get(&file)).is_some_and(|h| h.at.is_some());
            let mode = if input.byte() < 240 { u64::from(!fixed) } else { u64::from(input.byte()) };
            (op::MAP, [file, mode, u64::from(input.byte() % 4) * PAGE, u64::from(1 + input.byte() % 40) * PAGE])
        }
        236..=245 => {
            let maps: Vec<u64> = client.map_or_else(Vec::new, |c| c.maps.keys().copied().collect());
            let map = if maps.is_empty() || input.byte() > 240 { u64::from(input.byte() % 4) } else { maps[input.below(maps.len())] };
            let page = u64::from(input.byte() % 4) * PAGE;
            match input.byte() % 8 {
                0..=2 => (op::MAP_PAGE, [map, 0, page, 0]),
                3..=4 => {
                    let n = 1 + usize::from(input.byte());
                    bytes = data(input, n);
                    (op::MAP_STORE, [map, 0, page + u64::from(input.byte()), n as u64])
                }
                5..=6 => (op::WRITE_BACK, [map, 0, 0, client.and_then(|c| c.maps.get(&map)).map_or(PAGE, |m| m.len)]),
                _ => (if input.byte() & 1 == 0 { op::MAP_STAT } else { op::UNMAP }, [map, 0, 0, 0]),
            }
        }
        246..=247 => (if pick == 246 { op::MAP_VERSION } else { op::UNMAP_VERSION }, {
            if pick == 246 {
                [handle(input, rig, slot, Some(false)), 0, input.offset(0), input.length() as u64]
            } else {
                [0; 4]
            }
        }),
        248 => (op::INFO, [0; 4]),
        249 => (op::CLOSE, [0; 4]),
        _ if input.byte() % 6 == 0 => {
            // `COMPARE` of any two commits and paths (with or without the side, only one name, or in a transaction), `WRITER`, and `QUIESCE`
            // on a session's badge, which is `UNSUPPORTED`.
            let h = handle(input, rig, slot, Some(true));
            match input.byte() % 6 {
                0 => (op::WRITER, [h, 0, 0, 0]),
                1 => (op::QUIESCE, [u64::from(input.byte() % 3), 0, 0, 0]),
                _ => {
                    let side = |input: &mut Input<'_>| if input.byte() < 60 { None } else { Some(String::from_utf8_lossy(&input.name()).into_owned()) };
                    let (first, second) = (side(input), side(input));
                    let name = if input.byte() < 128 { String::new() } else { String::from_utf8_lossy(&input.name()).into_owned() };
                    let mut last = nacre_files::changes::lengths(first.as_deref(), second.as_deref(), &name);
                    if input.byte() < 90 {
                        last |= nacre_files::changes::ONLY;
                    }
                    let tip = rig.service.pool_sequence();
                    let commit = |input: &mut Input<'_>| if input.byte() < 50 { 0 } else { tip.saturating_sub(u64::from(input.byte() % 8)) };
                    let (x, y) = (commit(input), if input.byte() < 40 { 0 } else { tip });
                    bytes = [first.unwrap_or_default().into_bytes(), second.unwrap_or_default().into_bytes(), name.into_bytes()].concat();
                    (op::COMPARE, [h, x, y, last])
                }
            }
        }
        _ => {
            // Anything at all.
            let label = u32::from(input.byte()) | u32::from(input.byte() % 4) << 8;
            let words = std::array::from_fn(|_| match input.byte() {
                0..=199 => u64::from(input.byte() % 40),
                _ => input.word(),
            });
            let n = proto::input_len(label, words).unwrap_or(0);
            bytes = data(input, n);
            (label, words)
        }
    };
    if pick < 250 && input.byte() < 60 {
        label |= DURABLE;
    }
    // The bytes are those the words say: what the program copies in.
    bytes.resize(proto::input_len(label, words).unwrap_or(0), 0x5a);
    Call { slot, label, words, input: bytes }
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input(data);
    let mut rig = Rig::new(input.below(3));
    let first = input.byte();
    rig.open(Rights::ALL.0, 0);
    let second = if first & 1 == 0 { Rights::ALL.0 } else { rights(&mut input) };
    rig.open(second, 0);
    if first & 2 == 0 {
        rig.prologue(&mut input);
    }
    // Early in every other run, or a short input would hardly ever have one.
    if !DAMAGE && first & 4 == 0 {
        rig.join(&mut input);
        // And one of them leaves again, in every fourth.
        if first & 8 == 0 {
            rig.separate(&mut input);
            rig.moves(&mut input);
        }
    }
    let mut steps = 0;
    while !input.0.is_empty() && steps < STEPS && !rig.blind {
        steps += 1;
        if DAMAGE && input.byte() < 90 {
            rig.harm(&mut input);
            if rig.blind {
                break;
            }
        }
        // With the driver gone nothing else gets far: a new one comes soon.
        if rig.service.detached() && input.byte() < 100 {
            rig.rewire(false, None, None);
        }
        match input.byte() {
            0..=184 => {
                let slot = input.below(SESSIONS + 1) % SESSIONS;
                // Mostly a place that has a session.
                let slot = if rig.clients[slot].is_none() && input.byte() < 230 { slot % 2 } else { slot };
                let call = call(&rig, &mut input, slot);
                let grouped = input.byte() < 80;
                rig.request(call, grouped);
            }
            185..=194 => {
                let rights = rights(&mut input);
                let cap = if input.byte() < 230 { 0 } else { 1 + u32::from(input.byte() % 3) };
                rig.open(rights, cap);
            }
            195..=198 => {
                let slot = input.below(SESSIONS);
                rig.close(slot);
            }
            199..=214 => rig.flush(),
            215..=228 => {
                rig.now += match input.byte() {
                    0..=99 => 21_000_000,
                    100..=159 => 6 * SECOND,
                    160..=199 => 31 * SECOND,
                    200..=239 => 61 * SECOND,
                    _ => u64::from(input.byte()) * SECOND / 8,
                };
                rig.confirmed = input.byte() > 240;
                rig.tick();
            }
            229..=234 => {
                rig.driver.plan.apply.set(input.byte() & 1 == 1);
                rig.driver.plan.lose.set(Some(u32::from(input.byte() % 10)));
                rig.driver.plan.forget.set(input.byte());
            }
            235..=240 => {
                rig.driver.plan.fail.set(Some((u32::from(input.byte() % 10), input.byte() & 1 == 1)));
                rig.driver.plan.apply.set(input.byte() & 1 == 1);
                rig.driver.plan.forget.set(input.byte());
            }
            241..=248 => {
                let how = input.byte();
                let cut = (how & 1 == 1).then(|| input.byte());
                let lose = (how & 6 == 6).then(|| u32::from(input.byte() % 8));
                rig.rewire(how > 235, cut, lose);
            }
            // A transaction that grows until it is refused.
            249 => {
                let slot = input.below(2);
                let times = u64::from(input.byte() % 48);
                let step = |label, words: [u64; 4], input: &[u8]| Call { slot, label, words, input: input.to_vec() };
                rig.request(step(op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE], b"f"), false);
                rig.request(step(op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"f"), false);
                rig.request(step(op::BEGIN, [0; 4], b""), false);
                let found = rig.clients[slot].as_ref().and_then(|c| Some((*c.handles.keys().next_back()?, *c.txns.keys().next_back()?)));
                if let Some((file, txn)) = found {
                    let data = vec![7; BUFFER];
                    for n in 0..times {
                        rig.request(step(op::WRITE, [file, txn, n * BUFFER as u64, BUFFER as u64], &data), false);
                    }
                    rig.request(step(op::COMMIT, [txn, 0, 0, 0], b""), false);
                }
            }
            250..=252 => {
                let how = input.byte();
                let cut = (how & 1 == 1).then(|| input.byte());
                rig.restart(cut, how & 2 == 0);
                if how & 4 == 0 && !rig.blind {
                    rig.sync();
                }
            }
            255 => rig.lost_roots(3 + input.byte() % 6),
            253 if !DAMAGE => {
                if input.byte() < 90 {
                    rig.join(&mut input);
                } else {
                    rig.separation(&mut input);
                }
                if let Some(ask) = [op::PARTS, op::UNREAD].get(usize::from(input.byte() % 4)) {
                    rig.request(Call { slot: 0, label: *ask, words: [u64::from(input.byte() % 3), 0, 0, 0], input: Vec::new() }, false);
                }
            }
            _ => rig.verify(),
        }
    }
    // The end: the driver back, what waits answered, everything checked, and
    // then a power cut and a new instance.
    rig.driver.plan.lose.set(None);
    rig.driver.plan.fail.set(None);
    rig.driver.drive.borrow_mut().damage.once.clear();
    if rig.blind {
        return rig.inspect();
    }
    rig.rewire(false, None, None);
    rig.flush();
    // A drive that would not open leaves what waits for it.
    assert!(rig.parked.is_empty() || (rig.service.detached() && rig.lies() > 0), "a request was never answered");
    // What `SYNC` then says is durable survives the power.
    if !rig.service.detached() {
        rig.sync();
    }
    rig.verify();
    rig.restart(Some(0), true);
    if !rig.blind {
        rig.verify();
    }
});
