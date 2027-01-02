//! The pool put on a new device after its driver was replaced
//! (`docs/restart-w2.md`): the pool opens again in place, sessions and handles
//! stay, a request the loss interrupted is answered once and never run again
//! if it changed anything, and nothing touches the device while it is lost.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use nacre_files::attach::{self, Attachment, Caller, Facts, Verdict};
use nacre_files::proto::{self, BUFFER, DURABLE, PartLine, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{AFTER_OPEN_NS, AT_WORK_NS, BETWEEN_NS, Clock, Config, Joined, RewireError, Separated, Service};
use nacre_fs::format::{Geometry, Label};
use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, FormatOptions, Fs, MemDevice, Moving, OpenOptions, Retention, Rights, Stamp, WallClock};

const BLOCK: usize = 4096;

/// How many times a driver was lost in the middle of a batch (the sweep must reach it).
static LOST_IN_BATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The drive behind the drivers: what it holds, and what it has only in its
/// volatile cache, which a power cut takes away. A driver's end does not touch
/// either (the cache is the drive's, not the driver's); a flush moves the
/// cache to the platter.
struct Drive {
    stable: MemDevice,
    cache: BTreeMap<u64, Vec<u8>>,
    /// Writes a failed flush gave up: readable until the power goes, and no
    /// later flush puts them on the platter.
    given_up: BTreeMap<u64, Vec<u8>>,
}

impl Drive {
    fn new(blocks: u64) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self { stable: MemDevice::new(blocks), cache: BTreeMap::new(), given_up: BTreeMap::new() }))
    }

    /// A copy of the platter as it is, on a drive of its own: another disk
    /// that holds this one's pool as it was.
    fn copy(&mut self) -> Rc<RefCell<Self>> {
        let blocks = self.stable.info().blocks;
        let mut other = MemDevice::new(blocks);
        let mut block = vec![0u8; BLOCK];
        for at in 0..blocks {
            self.stable.read(at, &mut block).unwrap();
            other.write(at, &block, true).unwrap();
        }
        Rc::new(RefCell::new(Self { stable: other, cache: BTreeMap::new(), given_up: BTreeMap::new() }))
    }

    /// The power goes: only what was flushed (or written through) is left.
    fn power_cut(&mut self) {
        self.cache.clear();
        self.given_up.clear();
    }
}

/// A disk whose driver can go: every clone shares the drive and the
/// state. Once `lost` the calls fail and are counted.
#[derive(Clone)]
struct Driver {
    disk: Rc<RefCell<Drive>>,
    lost: Rc<Cell<bool>>,
    /// Device calls that may still be made before the driver goes.
    budget: Rc<Cell<Option<usize>>>,
    /// Calls made after the loss.
    after: Rc<Cell<usize>>,
    /// A call that fails because the driver went is applied first (its
    /// answer was lost, the write was not).
    apply: bool,
    read_only: bool,
    /// The next writes fail with a medium error: the pool's fault, not the driver's.
    fail_writes: Rc<Cell<usize>>,
    /// The next call times out, and the one after finds the driver gone.
    timeout_then_lost: Rc<Cell<bool>>,
    gone_next: Rc<Cell<bool>>,
    /// A batch is one request that the driver completes in any order: the
    /// extents whose bit is set had landed in the drive's cache when the driver
    /// went in the middle of it (`BlockDevice::write_many`).
    subset: Option<u64>,
    /// Reads that the drive does not answer in time.
    fail_reads: Rc<Cell<usize>>,
    /// Blocks that do not read until they are written again: a medium error each.
    bad_reads: Rc<RefCell<BTreeSet<u64>>>,
    /// Reads that succeed before one that meets such a block.
    bad_read_after: Rc<Cell<Option<u32>>>,
    /// Every write to the data area fails with a medium error; the labels and
    /// the root slots take theirs.
    bad_data: Rc<Cell<bool>>,
    /// Blocks no write reaches: a medium error each.
    bad_blocks: Rc<RefCell<BTreeSet<u64>>>,
    /// Flushes that succeed before one that gives the cached writes up, and
    /// takes the driver with it.
    forget_after: Rc<Cell<Option<usize>>>,
}

impl Driver {
    fn on(disk: Rc<RefCell<Drive>>) -> Self {
        Self {
            disk,
            lost: Rc::default(),
            budget: Rc::default(),
            after: Rc::default(),
            apply: false,
            read_only: false,
            fail_writes: Rc::default(),
            timeout_then_lost: Rc::default(),
            gone_next: Rc::default(),
            subset: None,
            forget_after: Rc::default(),
            fail_reads: Rc::default(),
            bad_reads: Rc::default(),
            bad_read_after: Rc::default(),
            bad_data: Rc::default(),
            bad_blocks: Rc::default(),
        }
    }

    /// The same disk, a new driver.
    fn replaced(&self) -> Self {
        Self::on(self.disk.clone())
    }

    fn step(&self) -> Result<(), DeviceError> {
        if self.lost.get() {
            self.after.set(self.after.get() + 1);
            return Err(DeviceError::Gone);
        }
        if self.gone_next.get() {
            self.lost.set(true);
            return Err(DeviceError::Gone);
        }
        if self.timeout_then_lost.replace(false) {
            self.gone_next.set(true);
            return Err(DeviceError::Timeout);
        }
        if let Some(n) = self.budget.get() {
            if n == 0 {
                self.lost.set(true);
                return Err(DeviceError::Gone);
            }
            self.budget.set(Some(n - 1));
        }
        Ok(())
    }
}

impl BlockDevice for Driver {
    fn info(&self) -> DeviceInfo {
        // A volatile cache that a flush empties, and no write through it.
        DeviceInfo { read_only: self.read_only, fua: false, volatile_cache: true, flush: true, ..self.disk.borrow().stable.info() }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        if self.fail_reads.get() > 0 && !self.lost.get() {
            self.fail_reads.set(self.fail_reads.get() - 1);
            return Err(DeviceError::Timeout);
        }
        self.step()?;
        let end = block + buffer.len().div_ceil(BLOCK) as u64;
        if let Some(&bad) = self.bad_reads.borrow().range(block..end).next() {
            return Err(DeviceError::Medium(bad));
        }
        if let Some(n) = self.bad_read_after.get() {
            self.bad_read_after.set(n.checked_sub(1));
            if n == 0 {
                return Err(DeviceError::Medium(block));
            }
        }
        let mut drive = self.disk.borrow_mut();
        for (n, part) in buffer.chunks_mut(BLOCK).enumerate() {
            let at = block + n as u64;
            let held = drive.cache.get(&at).or_else(|| drive.given_up.get(&at)).cloned();
            match held {
                Some(held) => part.copy_from_slice(&held),
                None => drive.stable.read(at, part)?,
            }
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        if self.fail_writes.get() > 0 && !self.lost.get() {
            self.fail_writes.set(self.fail_writes.get() - 1);
            return Err(DeviceError::Medium(block));
        }
        let data_first = nacre_fs::format::DATA_FIRST;
        if self.bad_data.get() && (data_first..self.info().blocks - data_first).contains(&block) {
            return Err(DeviceError::Medium(block));
        }
        let end = block + data.len().div_ceil(BLOCK) as u64;
        if let Some(&bad) = self.bad_blocks.borrow().range(block..end).next() {
            return Err(DeviceError::Medium(bad));
        }
        let apply = self.apply && self.budget.get() == Some(0) && !self.lost.get();
        if !apply {
            self.step()?;
        }
        {
            let mut drive = self.disk.borrow_mut();
            for (n, part) in data.chunks(BLOCK).enumerate() {
                self.bad_reads.borrow_mut().remove(&(block + n as u64));
                drive.given_up.remove(&(block + n as u64));
                drive.cache.insert(block + n as u64, part.to_vec());
            }
        }
        if apply {
            // Applied, and the answer lost.
            self.step()?;
        }
        Ok(())
    }

    fn write_many(&mut self, extents: &[(u64, &[u8])], fua: bool) -> Result<(), DeviceError> {
        let Some(mask) = self.subset else {
            for (block, data) in extents {
                self.write(*block, data, fua)?;
            }
            return Ok(());
        };
        // One request: it is lost whole or completes whole, and a loss in the
        // middle leaves the extents of the mask.
        let going = !self.lost.get() && self.budget.get() == Some(0);
        if going {
            LOST_IN_BATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut drive = self.disk.borrow_mut();
            for (at, (block, data)) in extents.iter().enumerate() {
                if mask >> (at % 64) & 1 == 1 {
                    for (n, part) in data.chunks(BLOCK).enumerate() {
                        drive.given_up.remove(&(block + n as u64));
                drive.cache.insert(block + n as u64, part.to_vec());
                    }
                }
            }
        }
        self.step()?;
        let mut drive = self.disk.borrow_mut();
        for (block, data) in extents {
            for (n, part) in data.chunks(BLOCK).enumerate() {
                drive.given_up.remove(&(block + n as u64));
                drive.cache.insert(block + n as u64, part.to_vec());
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.step()?;
        if let Some(n) = self.forget_after.get() {
            if n == 0 {
                let drive = &mut *self.disk.borrow_mut();
                drive.given_up.append(&mut drive.cache);
                self.lost.set(true);
                return Err(DeviceError::Gone);
            }
            self.forget_after.set(Some(n - 1));
        }
        let mut drive = self.disk.borrow_mut();
        let held = std::mem::take(&mut drive.cache);
        for (at, part) in held {
            drive.stable.write(at, &part, true)?;
        }
        Ok(())
    }

    fn lost(&self) -> bool {
        self.lost.get()
    }

    /// Another number for each partition.
    fn place(&self) -> Option<u64> {
        Some(Rc::as_ptr(&self.disk) as usize as u64)
    }
}

/// What the file `name` of the root folder holds after a power cut (what the
/// drive's cache held is gone), or `None` if it is not there.
fn after_power_cut(driver: &Driver, name: &str) -> Option<Vec<u8>> {
    driver.disk.borrow_mut().power_cut();
    let mut fs = Fs::open(driver.replaced(), Default::default()).ok()?;
    let root = fs.root();
    let file = fs.lookup(None, &root, name).ok()?;
    fs.read(None, &file, 0, 1 << 20).ok()
}

struct Rig {
    service: Service<Driver>,
    driver: Driver,
    buffer: Vec<u8>,
    now: u64,
}

const SECOND: u64 = 1_000_000_000;

impl Rig {
    fn new() -> Self {
        Self::of(1024)
    }

    /// The same on a pool of `blocks`.
    fn of(blocks: u64) -> Self {
        let disk = Drive::new(blocks);
        let driver = Driver::on(disk);
        let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
        let fs = Fs::format(driver.clone(), options).unwrap();
        Self { service: Service::new(fs, Config::F3).with_instance(2).unwrap(), driver, buffer: vec![0; BUFFER], now: SECOND }
    }

    fn clock(&self) -> Clock {
        Clock { time: Default::default(), monotonic: self.now, wall: WallClock::Unconfirmed, stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: None } }
    }

    fn open(&mut self) -> usize {
        self.service.open(0x1_0000 | u64::from(Rights::ALL.0), proto::VERSION, self.now).unwrap().slot
    }

    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], Vec<u8>) {
        self.now += SECOND;
        self.buffer.fill(0xee);
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = self.clock();
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, self.buffer[..reply.out].to_vec())
    }

    fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> ([u64; 4], Vec<u8>) {
        let (s, w, out) = self.call(slot, label, words, input);
        assert_eq!(s, status::OK, "operation {label:#x}");
        (w, out)
    }

    /// A file made and written in a durable transaction.
    fn file(&mut self, slot: usize, name: &str, value: &[u8]) -> u64 {
        let txn = self.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        let handle = self.ok(slot, op::CREATE, [ROOT_HANDLE, txn, name.len() as u64, kind::FILE], name.as_bytes()).0[0];
        self.ok(slot, op::WRITE, [handle, txn, 0, value.len() as u64], value);
        self.ok(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
        handle
    }

    fn read(&mut self, slot: usize, handle: u64, length: u64) -> Result<Vec<u8>, u32> {
        match self.call(slot, op::READ, [handle, 0, 0, length], &[]) {
            (status::OK, _, out) => Ok(out),
            (s, ..) => Err(s),
        }
    }

    /// The driver goes after `n` more calls; the service learns by the next
    /// request that needs the device.
    fn lose_after(&mut self, n: usize) {
        self.driver.budget.set(Some(n));
    }

    /// A new driver on the same disk, flushed first as the program does
    /// unless it takes no writes; the service is put on it.
    fn rewire(&mut self) -> Result<(), RewireError> {
        self.driver = self.driver.replaced();
        let flushed = !self.driver.read_only;
        if flushed {
            self.driver.flush().unwrap();
        }
        self.service.rewire(self.driver.clone(), flushed)
    }
}

/// A durable commit with the driver lost at every device call it makes, then
/// the pool put on a new driver and the commit resolved: `OK` only if it landed,
/// and never twice. `apply`: the write the loss interrupted was applied and
/// not answered; `subset`: a batch is lost whole and the extents of the mask
/// landed. Returns how many commits were answered `OK` and `ABORTED`.
fn commit_sweep(apply: bool, subset: Option<u64>) -> (usize, usize) {
    let mut landed = 0;
    let mut aborted = 0;
    {
        for k in 0..60 {
            let mut rig = Rig::new();
            rig.driver.apply = apply;
            rig.driver.subset = subset;
            let slot = rig.open();
            let old = rig.file(slot, "old", b"before");
            let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
            let made = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 3, kind::FILE], b"new").0[0];
            rig.ok(slot, op::WRITE, [made, txn, 0, 5], b"value");
            let generation = rig.service.generation();
            rig.lose_after(k);
            let (s, _, _) = rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
            if s == status::OK {
                // The commit finished before the driver went.
                continue;
            }
            assert_eq!(s, status::FAILED);
            assert!(rig.service.detached(), "k {k}");
            let interrupted = rig.service.take_interrupted().expect("the request is kept");
            assert_eq!(interrupted.label, op::COMMIT | DURABLE);
            // Nothing is asked of the lost driver, by a tick or a request.
            let calls = rig.driver.after.get();
            let clock = rig.clock();
            rig.service.tick(&Clock { monotonic: rig.now + 100 * SECOND, ..clock });
            assert_eq!(rig.driver.after.get(), calls, "k {k}: the lost device was used");
            rig.rewire().unwrap();
            assert_eq!(rig.service.generation(), generation + 1);
            let mut buffer = vec![0; BUFFER];
            let clock = rig.clock();
            let answer = rig.service.resolve(interrupted, 0, &mut buffer, &clock);
            // The session and the handle of before the loss are still good.
            assert_eq!(rig.read(slot, old, 6).unwrap(), b"before", "k {k}");
            let present = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 3, 0], b"new").0 == status::OK;
            match answer.status {
                status::OK => {
                    assert!(present, "k {k}: answered OK and it is not there");
                    assert_eq!(answer.out, proto::ID_BYTES);
                    assert_eq!(answer.words[3], rig.service.generation());
                    landed += 1;
                }
                status::ABORTED => {
                    assert!(!present, "k {k}: answered ABORTED and it is there");
                    aborted += 1;
                }
                other => panic!("k {k}: a commit was answered {other}"),
            }
            // What was answered OK survives the power: it was flushed first.
            if answer.status == status::OK {
                rig.driver.disk.borrow_mut().power_cut();
                let mut check = Fs::open(rig.driver.replaced(), Default::default()).unwrap();
                assert_eq!(after_power_cut(&rig.driver, "new"), Some(b"value".to_vec()), "k {k}: answered OK, and a power cut took it");
            }
            // The transaction went with the reopen: it is not run again.
            let (again, ..) = rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
            assert_ne!(again, status::OK, "k {k}: the transaction was committed twice");
            // The pool is sound on the disk as the new driver sees it.
            let mut check = Fs::open(rig.driver.clone(), Default::default()).unwrap();
            assert!(check.check().is_ok());
        }
    }
    (landed, aborted)
}

#[test]
fn a_loss_under_a_durable_commit_is_answered_ok_only_if_it_landed_and_never_twice() {
    let (mut landed, mut aborted) = (0, 0);
    // Every call the commit makes is where the driver may go; also with the
    // write that was applied and not answered.
    for apply in [false, true] {
        let (l, a) = commit_sweep(apply, None);
        landed += l;
        aborted += a;
    }
    assert!(landed > 0 && aborted > 0, "the sweep saw {landed} landed and {aborted} aborted: it must see both");
}

/// The batch is one request (`docs/design-storage-perf.md` section 9): a driver
/// that goes in the middle of one leaves any subset of its extents in the
/// drive's cache. The commit is `OK` only if the pool the new driver sees holds
/// it, however the extents fell; an interrupted batch is never an `OK` for data
/// it did not write.
#[test]
fn a_loss_in_the_middle_of_a_batch_leaves_any_subset_and_is_never_an_ok_for_what_did_not_land() {
    let (mut landed, mut aborted) = (0, 0);
    for mask in [0u64, 1, 2, 3, 5, 6, 0b1010, 0b0101, 0b1111, 0b10000, 0b11111, u64::MAX, u64::MAX - 1, 0xaaaa_aaaa, 0x5555_5555] {
        let (l, a) = commit_sweep(false, Some(mask));
        landed += l;
        aborted += a;
    }
    assert!(landed > 0 && aborted > 0, "the sweep saw {landed} landed and {aborted} aborted: it must see both");
}


#[test]
fn a_read_is_run_again_once_and_a_second_loss_answers_failed() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let big = vec![b'h'; 40_000];
    let file = rig.file(slot, "f", &big);
    // The driver goes under the read (a new pool open first: nothing cached).
    rig.rewire().unwrap();
    rig.lose_after(0);
    let (s, ..) = rig.call(slot, op::READ, [file, 0, 30_000, 5], &[]);
    assert_eq!(s, status::FAILED);
    assert!(rig.service.detached());
    let interrupted = rig.service.take_interrupted().unwrap();
    rig.rewire().unwrap();
    let mut buffer = vec![0; BUFFER];
    let clock = rig.clock();
    let answer = rig.service.resolve(interrupted, 0, &mut buffer, &clock);
    assert_eq!(answer.status, status::OK);
    assert_eq!(&buffer[..answer.out], b"hhhhh");
    // The same request meeting a loss again is not run a third time.
    rig.lose_after(0);
    let clock = rig.clock();
    let again = rig.service.resolve(interrupted, 1, &mut buffer, &clock);
    assert_eq!(again.status, status::FAILED);
}

#[test]
fn a_change_the_loss_interrupted_is_never_run_again() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "keep", b"x");
    rig.rewire().unwrap();
    // CREATE in a durable transaction of its own: it may land, and the
    // answer (the handle) cannot be made again.
    for k in 0..40 {
        let mut rig = Rig::new();
        let slot = rig.open();
        rig.file(slot, "keep", b"x");
        rig.lose_after(k);
        let (s, ..) = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 4, kind::FILE], b"once");
        if s == status::OK {
            continue;
        }
        assert_eq!(s, status::FAILED);
        let interrupted = rig.service.take_interrupted().unwrap();
        rig.rewire().unwrap();
        let mut buffer = vec![0; BUFFER];
        let clock = rig.clock();
        assert_eq!(rig.service.resolve(interrupted, 0, &mut buffer, &clock).status, status::FAILED, "k {k}");
        // At most once: present or absent, never a second.
        let (found, ..) = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 4, 0], b"once");
        assert!(found == status::OK || found == status::NOT_FOUND);
    }
}

#[test]
fn a_loss_is_not_the_pools_fault_and_two_in_a_row_leave_it_writable() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"1");
    for round in 0..3 {
        rig.lose_after(0);
        // A request that needs the device.
        let (s, ..) = rig.call(slot, op::COMMIT | DURABLE, [0, 0, 0, 0], &[]);
        let _ = s;
        let (s, ..) = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"a");
        let _ = s;
        // Whether or not either touched the device, the supervisor's call
        // puts the pool on the new one.
        rig.service.take_interrupted();
        rig.rewire().unwrap();
        let name = format!("r{round}");
        rig.file(slot, &name, b"w");
        let (info, ..) = rig.call(slot, op::INFO, [0; 4], &[]);
        assert_eq!(info, status::OK);
    }
    // Writable after all of it.
    let flags = rig.ok(slot, op::INFO, [0; 4], &[]).0[3];
    assert_eq!(flags & proto::flag::READ_ONLY, 0);
}

#[test]
fn a_new_driver_that_takes_no_writes_gives_a_read_only_pool() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let file = rig.file(slot, "a", b"data");
    rig.driver = rig.driver.replaced();
    rig.driver.read_only = true;
    rig.service.rewire(rig.driver.clone(), false).unwrap();
    assert_eq!(rig.read(slot, file, 4).unwrap(), b"data");
    let flags = rig.ok(slot, op::INFO, [0; 4], &[]).0[3];
    assert_ne!(flags & proto::flag::READ_ONLY, 0);
    let (s, ..) = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"z");
    assert_eq!(s, status::READ_ONLY);
}

#[test]
fn a_pool_that_does_not_open_on_the_new_device_answers_failed() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"data");
    // A blank disk: no root record.
    let blank = Driver::on(Drive::new(1024));
    assert!(matches!(rig.service.rewire(blank, true), Err(RewireError::Open(_))));
    assert_eq!(rig.call(slot, op::INFO, [0; 4], &[]).0, status::FAILED);
}

#[test]
fn an_open_while_detached_waits_for_nobody() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"data");
    rig.lose_after(0);
    let _ = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"zzz");
    let _ = rig.call(slot, op::COMMIT | DURABLE, [0; 4], &[]);
    if rig.service.detached() {
        assert_eq!(rig.service.open(0x1_0000, proto::VERSION, rig.now), Err(status::FULL));
    }
}

#[test]
fn the_rewire_badge_is_no_grant_and_no_session() {
    let mut rig = Rig::new();
    assert_eq!(rig.service.open(proto::REWIRE_BADGE, proto::VERSION, 1), Err(status::DENIED));
    let slot = rig.open();
    // A session that sends the supervisor's call gets UNSUPPORTED.
    assert_eq!(rig.call(slot, op::REWIRE, [0; 4], &[]).0, status::UNSUPPORTED);
}

/// The attachment against a model: calls arrive at random, the driver is lost
/// and replaced at random; every call is answered at most once, in order, and
/// nothing is answered while detached except what the machine says.
mod model {
    use super::*;
    use proptest::prelude::*;

    #[derive(Clone, Copy, Debug)]
    enum Event {
        Call(usize),
        Open,
        Lost,
        Rewire,
    }

    fn event() -> impl Strategy<Value = Event> {
        prop_oneof![
            (0..proto::SESSIONS).prop_map(Event::Call),
            Just(Event::Open),
            Just(Event::Lost),
            Just(Event::Rewire),
        ]
    }

    proptest! {
        #[test]
        fn calls_are_answered_once_in_order(events in proptest::collection::vec(event(), 0..200)) {
            let mut machine: Attachment<u32> = Attachment::new();
            let (mut next, mut now) = (0u32, 0u64);
            let mut answered: Vec<u32> = Vec::new();
            let mut kept: Vec<u32> = Vec::new();
            let mut busy = [false; proto::SESSIONS];
            for e in events {
                now += 1;
                match e {
                    Event::Call(slot) => {
                        // A session has one call at a time unless parked.
                        match machine.call(Caller::Session(slot), false) {
                            Verdict::Serve => { prop_assert!(!machine.detached()); answered.push(next); }
                            Verdict::Park => {
                                prop_assert!(machine.detached());
                                prop_assert!(!busy[slot]);
                                busy[slot] = true;
                                machine.park(slot, next);
                                kept.push(next);
                            }
                            Verdict::Full => { prop_assert!(machine.detached()); }
                            other => prop_assert!(false, "{:?}", other),
                        }
                        next += 1;
                    }
                    Event::Open => {
                        let v = machine.call(Caller::Grant, false);
                        prop_assert_eq!(v, if machine.detached() { Verdict::Full } else { Verdict::Serve });
                    }
                    Event::Lost => machine.lost(now),
                    Event::Rewire => {
                        prop_assert_eq!(machine.call(Caller::Supervisor, true), Verdict::Rewire);
                        machine.rewired();
                        while let Some(p) = machine.next() {
                            busy[p.slot] = false;
                            answered.push(p.what);
                        }
                    }
                }
            }
            // Every parked call was answered once, in the order it was kept, and
            // exactly those still parked are the rest.
            let parked_answered: Vec<u32> = answered.iter().copied().filter(|a| kept.contains(a)).collect();
            prop_assert_eq!(&parked_answered[..], &kept[..parked_answered.len()]);
            let mut sorted = answered.clone();
            sorted.sort_unstable();
            sorted.dedup();
            prop_assert_eq!(sorted.len(), answered.len());
            prop_assert_eq!(kept.len() - parked_answered.len(), machine.parked());
        }
    }
}

#[test]
fn resolution_of_the_unrelated_ops_is_never_ok() {
    for label in 0..64u32 {
        let r = attach::resolve(label | DURABLE, 0, Facts { before: 1, after: 2, target: Some(2), flushed: true });
        if attach::class(label) != attach::Class::Commit {
            assert_ne!(r, attach::Resolution::Landed);
        }
    }
}

/// A pool nearly full of history, so that a durable commit first makes space
/// with a checkpoint of its own (`Fs::commit`, reclaim): the commit's own
/// checkpoint is then the second.
fn crowded() -> (Rig, usize, u64) {
    let mut rig = Rig::new();
    let slot = rig.open();
    let file = rig.file(slot, "f", &[0u8; 1000]);
    (rig, slot, file)
}

/// One round of a writer that overwrites `f` in a durable transaction, with
/// another session's change not yet durable beside it.
fn round(rig: &mut Rig, slot: usize, other: usize, file: u64, n: u8) -> (u32, u64) {
    macro_rules! step {
        ($session:expr, $label:expr, $words:expr, $input:expr) => {{
            let (s, w, _) = rig.call($session, $label, $words, $input);
            if s != status::OK {
                return (s, 0);
            }
            w
        }};
    }
    let name = [b'a', b'0' + (n % 10), b'0' + (n / 10 % 10)];
    let txn = step!(other, op::BEGIN, [0; 4], &[])[0];
    step!(other, op::CREATE, [ROOT_HANDLE, txn, 3, kind::FILE], &name);
    step!(other, op::COMMIT, [txn, 0, 0, 0], &[]);
    let txn = step!(slot, op::BEGIN, [0; 4], &[])[0];
    for part in 0..4u64 {
        step!(slot, op::WRITE, [file, txn, part * 15_000, 15_000], &vec![n; 15_000]);
    }
    // A call that ticks, so that the commit's own tick makes no checkpoint.
    step!(slot, op::INFO, [0; 4], &[]);
    let before = rig.service.pool_sequence();
    let (s, ..) = rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
    (s, rig.service.pool_sequence().saturating_sub(before))
}

#[test]
fn a_commit_that_made_space_first_is_not_landed_by_the_space_checkpoint() {
    // Find a round in which a durable commit makes more than one checkpoint.
    let mut found = None;
    {
        let (mut rig, slot, file) = crowded();
        let other = rig.open();
        for n in 1..=250u8 {
            let (s, made) = round(&mut rig, slot, other, file, n);
            if s != status::OK {
                break;
            }
            if made >= 2 {
                found = Some(n);
                break;
            }
        }
    }
    let n = found.expect("the pool never made space for a commit: the test does not reach the case");
    let (mut landed, mut aborted, mut space_only) = (0, 0, 0);
    for apply in [false, true] {
        // More than the calls of the whole commit, which makes several
        // checkpoints to make its space.
        for k in 0..300 {
            let (mut rig, slot, file) = crowded();
            let other = rig.open();
            for m in 1..n {
                assert_eq!(round(&mut rig, slot, other, file, m).0, status::OK);
            }
            rig.driver.apply = apply;
            rig.lose_after(k);
            let (s, _) = round(&mut rig, slot, other, file, n);
            if s == status::OK {
                continue;
            }
            assert_eq!(s, status::FAILED, "k {k}");
            let Some(interrupted) = rig.service.take_interrupted() else {
                // Lost in the atomic commit that came first: nothing to resolve.
                continue;
            };
            if interrupted.label != op::COMMIT | DURABLE {
                continue;
            }
            let reached = interrupted.target;
            rig.rewire().unwrap();
            let mut buffer = vec![0; BUFFER];
            let clock = rig.clock();
            let answer = rig.service.resolve(interrupted, 0, &mut buffer, &clock);
            let held = after_power_cut(&rig.driver, "f");
            let mine = held.as_ref().is_some_and(|bytes| bytes.len() >= 60_000 && bytes[..60_000].iter().all(|&b| b == n));
            match answer.status {
                status::OK => {
                    assert!(mine, "k {k}: answered OK, and the pool does not hold its transaction");
                    landed += 1;
                }
                status::ABORTED => {
                    assert!(!mine, "k {k}: answered ABORTED, and the pool holds it");
                    aborted += 1;
                    if reached.is_some_and(|t| t > interrupted.before + 1) {
                        space_only += 1;
                    }
                }
                other => panic!("k {k}: a commit was answered {other}"),
            }
        }
    }
    assert!(landed > 0 && aborted > 0, "the sweep saw {landed} landed and {aborted} aborted");
    assert!(space_only > 0, "no kill landed between the checkpoint that made space and the commit's own");
}

#[test]
fn a_durable_commit_is_not_landed_from_a_cache_nothing_flushed() {
    // The old driver wrote the commit's root into the drive's cache and went
    // before its flush; the new driver takes no writes, so it is not flushed.
    // The pool reads the root from the cache and holds the commit, which a
    // power cut takes away: it must not be answered OK.
    let mut seen = 0;
    for k in 0..60 {
        let mut rig = Rig::new();
        let slot = rig.open();
        rig.file(slot, "old", b"before");
        let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        let made = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 3, kind::FILE], b"new").0[0];
        rig.ok(slot, op::WRITE, [made, txn, 0, 5], b"value");
        rig.lose_after(k);
        let (s, ..) = rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
        if s == status::OK {
            continue;
        }
        let interrupted = rig.service.take_interrupted().unwrap();
        rig.driver = rig.driver.replaced();
        rig.driver.read_only = true;
        rig.service.rewire(rig.driver.clone(), false).unwrap();
        let mut buffer = vec![0; BUFFER];
        let clock = rig.clock();
        let answer = rig.service.resolve(interrupted, 0, &mut buffer, &clock);
        let present = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 3, 0], b"new").0 == status::OK;
        assert_ne!(answer.status, status::OK, "k {k}: OK from a pool read out of a cache nothing flushed");
        if present {
            // It is in the pool as read, and still not promised.
            assert_eq!(answer.status, status::FAILED, "k {k}");
            seen += 1;
        }
        // And the power cut says why.
        assert_eq!(after_power_cut(&rig.driver, "new").is_some(), false, "k {k}: it survived after all");
    }
    assert!(seen > 0, "no kill left the root in the cache: the test does not reach the case");
}

#[test]
fn a_pool_made_read_only_by_recovery_stays_read_only_across_a_rewire() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"data");
    // A failure the driver does not own (a medium error): the pool is opened
    // again, and a second one before a checkpoint makes it read-only.
    for round in 0..2 {
        rig.driver.fail_writes.set(1);
        let name = [b'x', b'0' + round];
        let (s, ..) = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 2, kind::FILE], &name);
        assert_eq!(s, status::FAILED);
        assert!(!rig.service.detached(), "a medium error is the pool's");
    }
    let flags = rig.ok(slot, op::INFO, [0; 4], &[]).0[3];
    assert_ne!(flags & proto::flag::READ_ONLY, 0, "recovery left it writable: the test does not reach the case");
    rig.rewire().unwrap();
    let flags = rig.ok(slot, op::INFO, [0; 4], &[]).0[3];
    assert_ne!(flags & proto::flag::READ_ONLY, 0, "a rewire made a read-only pool writable");
    assert_eq!(rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"z").0, status::READ_ONLY);
}

#[test]
fn a_pool_older_than_the_request_began_on_is_failed_and_says_so() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"1");
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 1, kind::FILE], b"b");
    let before = rig.service.pool_sequence();
    // The request began on a pool that is further on than the one reopened.
    let interrupted = nacre_files::service::Interrupted {
        slot,
        label: op::COMMIT | DURABLE,
        words: [txn, 0, 0, 0],
        before: before + 3,
        target: Some(before + 4),
        ran: true,
    };
    rig.rewire().unwrap();
    let mut buffer = vec![0; BUFFER];
    let clock = rig.clock();
    assert_eq!(rig.service.resolve(interrupted, 0, &mut buffer, &clock).status, status::FAILED);
    assert!(rig.service.take_alarm(), "no alarm");
    assert!(!rig.service.take_alarm(), "once");
}

#[test]
fn a_loss_found_in_front_of_a_request_keeps_the_request_to_run() {
    // The periodic work finds the driver gone; the request that came with it
    // has not begun, and runs after the rewire, a change included, once.
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"1");
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 1, kind::FILE], b"b");
    rig.ok(slot, op::COMMIT, [txn, 0, 0, 0], &[]);
    // An unsaved change makes the next tick checkpoint, which meets the loss.
    rig.lose_after(0);
    rig.now += 1000 * SECOND;
    let clock = rig.clock();
    let reply = rig.service.request(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], &mut {
        let mut b = vec![0; BUFFER];
        b[0] = b'c';
        b
    }, &clock);
    assert_eq!(reply.status, status::FAILED);
    assert!(rig.service.detached());
    let interrupted = rig.service.take_interrupted().expect("the request is kept, not answered");
    assert!(!interrupted.ran);
    rig.rewire().unwrap();
    let mut buffer = vec![0; BUFFER];
    buffer[0] = b'c';
    let clock = rig.clock();
    let answer = rig.service.resolve(interrupted, 0, &mut buffer, &clock);
    assert_eq!(answer.status, status::OK, "the request that never began is run");
}

#[test]
fn a_timeout_then_a_new_driver_that_answers_invalid_is_a_detach_not_a_recovery() {
    // The first failure is a time-out (not the driver's loss); the reads that
    // open the pool again on the same device find a new driver that knows
    // nothing of the session. The pool is then waiting for its rewire, as
    // before, not reopened, not unproven, and the generation is unchanged.
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"data");
    let generation = rig.service.generation();
    rig.driver.timeout_then_lost.set(true);
    let (s, ..) = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x");
    assert_eq!(s, status::FAILED);
    assert!(rig.service.detached(), "not detached");
    assert_eq!(rig.service.generation(), generation, "the generation was bumped by a recovery that did not happen");
    rig.service.take_interrupted();
    rig.rewire().unwrap();
    assert_eq!(rig.service.generation(), generation + 1);
    rig.file(slot, "b", b"after");
}


#[test]
fn a_driver_on_another_disk_is_not_the_pool() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let file = rig.file(slot, "a", b"data");
    let generation = rig.service.generation();
    rig.lose_after(0);
    let _ = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x");
    assert!(rig.service.detached());
    rig.service.take_interrupted();
    // Same size, another pool: formatted with another identity.
    let other = Driver::on(Drive::new(1024));
    let options = FormatOptions { pool: *b"another pool 123", retention: Retention::DEFAULT, ..FormatOptions::default() };
    drop(Fs::format(other.clone(), options).unwrap());
    assert!(matches!(rig.service.rewire(other.replaced(), true), Err(RewireError::NotThePool)));
    assert!(rig.service.take_alarm());
    assert_eq!(rig.call(slot, op::INFO, [0; 4], &[]).0, status::FAILED, "another pool is served");
    // The expectation is kept: a second attempt on the wrong disk fails too,
    // and one on the right one works, the sessions and handles as they were.
    let other = Driver::on(Drive::new(1024));
    drop(Fs::format(other.clone(), FormatOptions { pool: *b"another pool 456", retention: Retention::DEFAULT, ..FormatOptions::default() }).unwrap());
    assert!(matches!(rig.service.rewire(other, true), Err(RewireError::NotThePool)));
    rig.rewire().unwrap();
    assert_eq!(rig.read(slot, file, 4).unwrap(), b"data");
    assert!(rig.service.generation() > generation);
}

#[test]
fn a_pool_rolled_back_is_not_taken_back() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "a", b"1");
    // A copy of the disk as it is now, then the pool goes on.
    let old = rig.driver.disk.borrow_mut().copy();
    rig.file(slot, "b", b"2");
    rig.file(slot, "c", b"3");
    rig.lose_after(0);
    let _ = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x");
    assert!(rig.service.detached());
    rig.service.take_interrupted();
    // A driver that serves the older copy, writable or not, is refused.
    for read_only in [false, true] {
        let mut driver = Driver::on(old.clone());
        driver.read_only = read_only;
        assert!(matches!(rig.service.rewire(driver, true), Err(RewireError::NotThePool)), "read_only {read_only}");
        assert!(rig.service.take_alarm());
    }
    // The same pool, as it was left, is taken.
    rig.rewire().unwrap();
    assert_eq!(rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"c").0, status::OK);
}

#[test]
fn a_version_mapping_is_answered_the_same_when_it_is_run_after_a_rewire() {
    // MAP_VERSION's answer is its bytes: the program hands them to the client as
    // a snapshot. A request run after the rewire (it never began, or it was a
    // read run again) brings them in the buffer as a request run at once does.
    let mut rig = Rig::new();
    let slot = rig.open();
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    let file = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 1, kind::FILE], b"d").0[0];
    rig.ok(slot, op::WRITE, [file, txn, 0, 11], b"first words");
    let first = rig.ok(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0[2];
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    rig.ok(slot, op::WRITE, [file, txn, 0, 11], b"second text");
    rig.ok(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
    let historical = rig.ok(slot, op::OPEN_AT, [file, first, 0, 0], &[]).0[0];
    let words = [historical, 0, 6, 64];
    rig.rewire().unwrap();
    for ran in [true, false] {
        let interrupted = nacre_files::service::Interrupted { slot, label: op::MAP_VERSION, words, before: 0, target: None, ran };
        let mut buffer = vec![0; BUFFER];
        let clock = rig.clock();
        let answer = rig.service.resolve(interrupted, 0, &mut buffer, &clock);
        assert_eq!(answer.status, status::OK, "ran {ran}");
        assert_eq!(&buffer[..answer.out], b"words", "ran {ran}");
    }
    // UNMAP_VERSION never run is run, and says OK; run and interrupted, FAILED
    // (a change is not run again).
    let unmap = |ran| nacre_files::service::Interrupted { slot, label: op::UNMAP_VERSION, words: [0; 4], before: 0, target: None, ran };
    let mut buffer = vec![0; BUFFER];
    let clock = rig.clock();
    assert_eq!(rig.service.resolve(unmap(false), 0, &mut buffer, &clock).status, status::OK);
    assert_eq!(rig.service.resolve(unmap(true), 0, &mut buffer, &clock).status, status::FAILED);
}

/// The root record of a commit is given up by a flush that fails as the driver
/// goes: the new driver reads it from the drive's cache and its flush succeeds.
/// Neither the interrupted commit nor `SYNC` is `OK` from that.
#[test]
fn a_root_the_drive_gave_up_is_written_anew_before_a_rewired_pool_says_durable() {
    for interrupted_is_resolved in [true, false] {
        let mut rig = Rig::new();
        let slot = rig.open();
        let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        let made = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 3, kind::FILE], b"new").0[0];
        rig.ok(slot, op::WRITE, [made, txn, 0, 5], b"value");
        rig.driver.forget_after.set(Some(1));
        assert_eq!(rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0, status::FAILED);
        let interrupted = rig.service.take_interrupted().expect("the request is kept");
        rig.rewire().unwrap();
        if interrupted_is_resolved {
            let mut buffer = vec![0; BUFFER];
            let clock = rig.clock();
            assert_eq!(rig.service.resolve(interrupted, 0, &mut buffer, &clock).status, status::OK);
        } else {
            rig.ok(slot, op::SYNC, [0; 4], &[]);
        }
        assert_eq!(after_power_cut(&rig.driver, "new"), Some(b"value".to_vec()));
    }
}

/// A file made in a transaction that was open when the driver went has a number
/// the pool gives again: the handle to it names nothing after the rewire.
#[test]
fn a_handle_to_a_file_lost_with_the_driver_never_names_the_next_one() {
    let mut rig = Rig::new();
    let (slot, other) = (rig.open(), rig.open());
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    let mine = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 4, kind::FILE], b"mine").0[0];
    rig.lose_after(0);
    assert_eq!(rig.call(other, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x").0, status::FAILED);
    rig.service.take_interrupted();
    rig.rewire().unwrap();
    let theirs = rig.file(other, "theirs", b"theirs alone");
    assert_eq!(rig.read(slot, mine, 64), Err(status::REMOVED));
    assert_eq!(rig.read(other, theirs, 64).unwrap(), b"theirs alone");
}

/// The driver goes and the pool is put on a new one, which takes writes or not.
fn replace(rig: &mut Rig, slot: usize, big: u64, read_only: bool) {
    rig.lose_after(0);
    assert_eq!(rig.read(slot, big, 4096), Err(status::FAILED));
    rig.service.take_interrupted();
    rig.driver = rig.driver.replaced();
    rig.driver.read_only = read_only;
    if !read_only {
        rig.driver.flush().unwrap();
    }
    rig.service.rewire(rig.driver.clone(), !read_only).unwrap();
}

/// A pool that became read-only on a new device stays so on the next, which
/// takes writes, and through a failure there that the pool is opened again for.
#[test]
fn a_read_only_pool_stays_read_only_through_recovery() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let big = rig.file(slot, "big", &[5; 40_000]);
    replace(&mut rig, slot, big, true);
    replace(&mut rig, slot, big, false);
    let create = |rig: &mut Rig| rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x").0;
    assert_eq!(create(&mut rig), status::READ_ONLY);
    let generation = rig.service.generation();
    rig.driver.fail_reads.set(1);
    assert_eq!(rig.read(slot, big, 4096), Err(status::FAILED));
    assert_eq!(rig.service.generation(), generation + 1, "the pool was opened again");
    assert_eq!(create(&mut rig), status::READ_ONLY);
    assert_eq!(rig.read(slot, big, 4).unwrap(), [5; 4]);
}

/// A handle to a file that was never written, where the pool opened again is
/// read-only: its number is not taken back (nothing can be given it), and it
/// names nothing on this device or the next. No pool of this instance is
/// writable again, so no new file can come to have the number.
#[test]
fn a_handle_to_a_lost_file_names_nothing_while_the_pool_is_read_only() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let big = rig.file(slot, "big", &[5; 40_000]);
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    let mine = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 4, kind::FILE], b"mine").0[0];
    for read_only in [true, false] {
        replace(&mut rig, slot, big, read_only);
        assert_eq!(rig.read(slot, mine, 64), Err(status::REMOVED), "read-only device {read_only}");
        let made = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x").0;
        assert_eq!(made, status::READ_ONLY);
    }
    rig.driver.fail_reads.set(1);
    assert_eq!(rig.read(slot, big, 4096), Err(status::FAILED));
    assert_eq!(rig.read(slot, mine, 64), Err(status::REMOVED));
}

/// M1: each opening at a root frees what was waiting three roots back, whether
/// or not that root is on the medium.
#[test]
fn roots_lost_in_a_row_under_rewires_leave_the_durable_one_whole() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let file = rig.file(slot, "f", &[1; 40_000]);
    for round in 2..10u8 {
        let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        rig.ok(slot, op::WRITE, [file, txn, 0, 40_000], &[round; 40_000]);
        rig.driver.forget_after.set(Some(1));
        assert_eq!(rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0, status::FAILED);
        rig.service.take_interrupted();
        rig.rewire().unwrap();
    }
    assert_eq!(after_power_cut(&rig.driver, "f"), Some(vec![1; 40_000]));
}

/// A recovery that could open nothing leaves no pool to ask what it was: the
/// new device of a rewire gets it read-only all the same.
#[test]
fn a_recovery_that_opens_nothing_is_still_read_only_after_a_rewire() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let big = rig.file(slot, "big", &[5; 40_000]);
    rig.driver.fail_reads.set(1);
    assert_eq!(rig.read(slot, big, 4096), Err(status::FAILED));
    // The pool opened again fails in its turn, and nothing reads.
    rig.driver.fail_reads.set(1000);
    assert_eq!(rig.read(slot, big, 4096), Err(status::FAILED));
    assert!(rig.service.fs().is_none());
    rig.driver.fail_reads.set(0);
    replace(&mut rig, slot, big, false);
    let made = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x").0;
    assert_eq!(made, status::READ_ONLY);
}

/// A drive whose data area takes nothing and whose root slots work: the pool
/// is opened again once and then read-only, whatever asked for the checkpoint.
#[test]
fn a_drive_that_takes_no_data_leaves_the_pool_read_only() {
    for durable in [DURABLE, 0] {
        let mut rig = Rig::new();
        let slot = rig.open();
        rig.file(slot, "a", b"data");
        rig.driver.bad_data.set(true);
        let mut statuses = Vec::new();
        for n in 0..79u8 {
            let name = [b'x', b'A' + n % 26, b'A' + n / 26];
            let made = rig.call(slot, op::CREATE | durable, [ROOT_HANDLE, 0, 3, kind::FILE], &name).0;
            statuses.push(match made {
                status::OK => rig.call(slot, op::SYNC, [0; 4], &[]).0,
                made => made,
            });
        }
        assert_eq!(statuses[..2], [status::FAILED; 2], "durable {durable}");
        assert!(statuses[2..].iter().all(|&s| s == status::READ_ONLY), "durable {durable}: {statuses:?}");
    }
}

/// A nearly full pool on a drive with a few bad blocks. Making room writes
/// checkpoints of its own inside a request, and one that lands says nothing of
/// the commit that fails after it: the pool must not be opened for writing
/// again for that, request after request.
#[test]
fn a_nearly_full_pool_with_bad_blocks_does_not_fail_for_ever() {
    let (mut full, mut failed, mut read_only) = (0, 0, 0);
    for seed in 1..=120u64 {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };
        let blocks = 420 + 92 * (seed % 2);
        let mut rig = Rig::of(blocks);
        let slot = rig.open();
        let (count, from) = (3 + next(18), 60 + next(60));
        let first = nacre_fs::format::DATA_FIRST;
        let mut in_a_row = 0;
        for n in 0..400u64 {
            if n == from {
                let bad = (0..count).map(|_| first + next(blocks - 2 * first)).collect();
                *rig.driver.bad_blocks.borrow_mut() = bad;
            }
            let name = [b'x', b'A' + (n % 26) as u8, b'A' + (n / 26 % 26) as u8];
            let (made, words, _) = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 3, kind::FILE], &name);
            let answer = if made == status::OK {
                let value = [n as u8; 5000];
                let written = rig.call(slot, op::WRITE | DURABLE, [words[0], 0, 0, value.len() as u64], &value).0;
                rig.call(slot, op::RELEASE, [words[0], 0, 0, 0], &[]);
                in_a_row = 0;
                written
            } else {
                made
            };
            match answer {
                status::OK => in_a_row = 0,
                status::FAILED => {
                    in_a_row += 1;
                    failed += 1;
                }
                // Refused after the pool wrote what it had, to make room: a
                // checkpoint on its own, which does prove something.
                status::NO_SPACE => {
                    in_a_row = 0;
                    full += 1;
                }
                status::READ_ONLY => {
                    read_only += 1;
                    break;
                }
                other => panic!("seed {seed}, request {n}: status {other}"),
            }
            assert!(in_a_row <= 2, "seed {seed}: {in_a_row} requests in a row failed by request {n}");
        }
    }
    assert!(full > 0 && failed > 0 && read_only > 0, "full {full}, failed {failed}, read-only {read_only}");
}

/// The pool fails and is opened again in place, and the drive reads the newest
/// root wrongly from both rings: the older pool it shows is not served and not
/// written to. It would be written over what was answered as durable.
#[test]
fn a_reopening_in_place_never_goes_on_from_an_older_pool() {
    for read_back in [false, true] {
        let mut rig = Rig::new();
        let slot = rig.open();
        let file = rig.file(slot, "f", b"first");
        rig.ok(slot, op::WRITE | DURABLE, [file, 0, 0, 6], b"second");
        let sequence = rig.service.pool_sequence();
        let geo = nacre_fs::format::Geometry::new(1024).unwrap();
        let saved = rig.driver.disk.borrow_mut().copy();
        // Both copies of the newest root read as zeros from here on.
        for ring in 0..2 {
            let block = geo.slot(ring, sequence % nacre_fs::format::SLOTS);
            let mut drive = rig.driver.disk.borrow_mut();
            drive.cache.remove(&block);
            drive.stable.write(block, &[0; BLOCK], true).unwrap();
        }
        // A write fails: the pool is failed, and opened again in place.
        rig.driver.fail_writes.set(1);
        let (s, ..) = rig.call(slot, op::WRITE | DURABLE, [file, 0, 0, 5], b"third");
        assert_eq!(s, status::FAILED);
        if read_back {
            // Nothing was written over the older root's future.
            for ring in 0..2 {
                let block = geo.slot(ring, sequence % nacre_fs::format::SLOTS);
                let mut held = vec![0; BLOCK];
                saved.borrow_mut().stable.read(block, &mut held).unwrap();
                rig.driver.disk.borrow_mut().stable.write(block, &held, true).unwrap();
            }
            let mut fs = Fs::open(rig.driver.replaced(), Default::default()).unwrap();
            assert_eq!(fs.info().sequence, sequence, "the pool that was durable is gone");
            let root = fs.root();
            let file = fs.lookup(None, &root, "f").unwrap();
            assert_eq!(fs.read(None, &file, 0, 100).unwrap(), b"second");
        } else {
            assert_eq!(rig.read(slot, file, 100), Err(status::FAILED), "an older pool is served");
            let (s, ..) = rig.call(slot, op::WRITE | DURABLE, [file, 0, 0, 5], b"third");
            assert_eq!(s, status::FAILED);
        }
    }
}

/// A volume of two partitions whose driver goes: it waits for a new one, and is
/// put on both of its ranges at once. With one of them missing it is not served.
#[test]
fn a_volume_of_two_partitions_is_put_on_a_new_driver_with_both() {
    // The first is too small for what is written.
    let (one, two) = (Drive::new(300), Drive::new(1024));
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let first = Driver::on(one.clone());
    let second = Driver { lost: first.lost.clone(), budget: first.budget.clone(), ..Driver::on(two.clone()) };
    let mut fs = Fs::format(first.clone(), options).unwrap();
    fs.set_smallest_part(256);
    fs.join(second, [9; 16]).unwrap();
    let service = Service::new(fs, Config::F3).with_instance(2).unwrap();
    let mut rig = Rig { service, driver: first, buffer: vec![0; BUFFER], now: SECOND };
    let slot = rig.open();
    for round in 0..4u8 {
        // Long enough to lie on both.
        for n in 0..3 {
            rig.file(slot, &format!("r{round}-{n}"), &vec![round; 60_000]);
        }
        rig.lose_after(0);
        let _ = rig.call(slot, op::COMMIT | DURABLE, [0; 4], &[]);
        let _ = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 4, 0], b"r0-0");
        rig.service.take_interrupted();
        let first = Driver::on(one.clone());
        let second = Driver { lost: first.lost.clone(), budget: first.budget.clone(), ..Driver::on(two.clone()) };
        // The last, since a pool that once did not open takes no writes again.
        if round == 3 {
            assert!(matches!(rig.service.rewire_parts(vec![first.clone()], true), Err(RewireError::Open(_))));
            assert!(rig.service.detached());
        }
        rig.service.rewire_parts(vec![second, first.clone()], true).unwrap();
        rig.driver = first;
        assert_eq!(rig.service.fs().unwrap().parts().len(), 2);
        for earlier in 0..=round {
            let name = format!("r{earlier}-2");
            let file = rig.ok(slot, op::LOOKUP, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes()).0[0];
            let (_, data) = rig.ok(slot, op::READ, [file, 0, 0, 60_000], &[]);
            assert!(!data.is_empty() && data.iter().all(|&byte| byte == earlier));
        }
    }
    let fs = rig.service.fs().unwrap();
    let second = fs.parts()[1].first;
    let report = fs.check().unwrap();
    assert!(report.ok(), "{:?}", report.errors);
    let on_second = fs.live_runs().unwrap().iter().filter(|run| run.address >= second).count();
    assert!(on_second > 0, "nothing lies on the second");
}

/// Another partition of the drive that `driver` drives.
fn beside(driver: &Driver, partition: &Rc<RefCell<Drive>>) -> Driver {
    Driver { lost: driver.lost.clone(), budget: driver.budget.clone(), ..Driver::on(partition.clone()) }
}

/// A service on a pool that takes small partitions, with a session.
fn to_be_joined() -> (Rig, usize) {
    let driver = Driver::on(Drive::new(1024));
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let mut fs = Fs::format(driver.clone(), options).unwrap();
    fs.set_smallest_part(256);
    let service = Service::new(fs, Config::F3).with_instance(2).unwrap();
    let mut rig = Rig { service, driver, buffer: vec![0; BUFFER], now: SECOND };
    let slot = rig.open();
    (rig, slot)
}

/// A partition joins while a session is open: its handles, an open transaction
/// and the generation stay, and there is more room. With the driver lost at
/// every one of the calls that the joining makes, the pool has the part or has
/// it not, as the service says or finds out; every file that was confirmed is
/// whole, before and after a power cut.
#[test]
fn a_partition_joins_while_sessions_are_open_and_the_driver_is_lost_at_every_call() {
    let (mut failed, mut unknown, mut unknown_joined, mut again) = (0, 0, 0, 0);
    for n in 0.. {
        let (mut rig, slot) = to_be_joined();
        let kept = rig.file(slot, "kept", &[1; 50_000]);
        // Acknowledged, and in no checkpoint.
        let late = rig.ok(slot, op::CREATE, [ROOT_HANDLE, 0, 4, kind::FILE], b"late").0[0];
        rig.ok(slot, op::WRITE, [late, 0, 0, 5], b"later");
        let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        let generation = rig.ok(slot, op::INFO, [0; 4], &[]).0[0];
        let free = rig.service.fs().unwrap().info().free_blocks;
        let two = Drive::new(1024);
        rig.lose_after(n);
        let said = rig.service.join(beside(&rig.driver, &two), [9; 16]);
        rig.driver.budget.set(None);
        if !rig.driver.lost.get() {
            assert_eq!(said, Joined::Done);
            assert_eq!(rig.ok(slot, op::INFO, [0; 4], &[]).0[0], generation);
            assert!(rig.service.fs().unwrap().info().free_blocks > free + 500);
            assert_eq!(rig.read(slot, kept, 50_000).unwrap(), [1; 50_000]);
            assert_eq!(rig.read(slot, late, 5).unwrap(), b"later");
            // The transaction that was open goes on.
            let made = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 2, kind::FILE], b"in").0[0];
            rig.ok(slot, op::WRITE, [made, txn, 0, 3], b"txn");
            rig.ok(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
            assert!(n > 10, "only {n} calls");
            break;
        }
        // The root task gives the partition back only where it is told that
        // nothing holds it.
        let noted = match said {
            Joined::Failed => false,
            Joined::Unknown => true,
            said => panic!("{n}: {said:?}"),
        };
        rig.service.take_interrupted();
        rig.driver = rig.driver.replaced();
        let mut devices = vec![rig.driver.clone()];
        if noted {
            devices.push(beside(&rig.driver, &two));
        }
        for device in &mut devices {
            device.flush().unwrap();
        }
        rig.service.rewire_parts(devices.clone(), true).unwrap_or_else(|why| panic!("{n}: {said:?}: {why:?}"));
        let mut parts = rig.service.fs().unwrap().parts().len();
        if noted {
            unknown += 1;
            unknown_joined += usize::from(parts == 2);
        } else {
            failed += 1;
            assert_eq!(parts, 1, "{n}");
        }
        assert!(!rig.service.fs().unwrap().info().read_only);
        assert_eq!(rig.read(slot, kept, 50_000).unwrap(), [1; 50_000], "{n}");
        // What was written before is durable before the partition is a part.
        if parts == 2 {
            assert_eq!(rig.read(slot, late, 5).unwrap(), b"later", "{n}");
        }
        // One that did not join is let go of, whatever was written to it, and can
        // be tried again at once. Not each time, so that both ends are seen.
        assert_eq!(rig.service.not_held(&devices), (noted && parts == 1).then_some(1), "{n}");
        if parts == 1 && n % 2 == 0 {
            rig.service.fs().unwrap().set_smallest_part(256);
            assert_eq!(rig.service.join(beside(&rig.driver, &two), [8; 16]), Joined::Done, "{n}");
            (parts, again) = (2, again + 1);
        }
        rig.file(slot, "after", &[2; 50_000]);
        assert!(rig.service.fs().unwrap().check().unwrap().ok(), "{n}");
        // The power goes, and all partitions are given, as at a start.
        let one = rig.driver.disk.clone();
        for drive in [&one, &two] {
            drive.borrow_mut().power_cut();
        }
        let first = Driver::on(one);
        let second = beside(&first, &two);
        // One without a label is not given at a start: here it is left out.
        let options = OpenOptions { leave_out_strangers: true, ..OpenOptions::default() };
        let mut fs = Fs::open_parts(vec![first, second], options).unwrap();
        assert_eq!(fs.parts().len(), parts, "{n}");
        let root = fs.root();
        for (name, byte) in [("kept", 1), ("after", 2)] {
            let file = fs.lookup(None, &root, name).unwrap();
            assert_eq!(fs.read(None, &file, 0, 60_000).unwrap(), [byte; 50_000], "{n}: {name}");
        }
    }
    assert!(failed > 0 && unknown > unknown_joined && unknown_joined > 0 && again > 2, "{failed} {unknown} {unknown_joined} {again}");
}

/// What the file system refuses is said as its reason; a pool that takes no
/// writes says so; and neither holds anything of the partition or changes it.
#[test]
fn a_partition_that_is_refused_is_not_held() {
    let (mut rig, slot) = to_be_joined();
    rig.file(slot, "kept", b"one");
    let small = Drive::new(200);
    let said = rig.service.join(beside(&rig.driver, &small), [9; 16]);
    let Joined::Refused(why) = said else { panic!("{said:?}") };
    assert!(nacre_fs::join::REASONS[why].contains("small"), "{}", nacre_fs::join::REASONS[why]);
    assert_eq!(Rc::strong_count(&small), 1);
    assert!(small.borrow().cache.is_empty());
    let mut rig = takes_no_writes();
    let blank = Drive::new(1024);
    assert_eq!(rig.service.join(beside(&rig.driver, &blank), [9; 16]), Joined::ReadOnly);
    assert_eq!(Rc::strong_count(&blank), 1);
    assert!(blank.borrow().cache.is_empty());
}

/// A service whose pool takes no writes.
fn takes_no_writes() -> Rig {
    let mut rig = Rig::new();
    rig.driver = Driver { read_only: true, ..rig.driver.replaced() };
    rig.service.rewire(rig.driver.clone(), false).unwrap();
    rig
}

/// The files of [`to_be_separated`], of 50 000 bytes each.
const OLD: u8 = 18;

/// A service on a volume of two partitions, the first with files, and its devices.
fn to_be_separated() -> (Rig, usize, [Rc<RefCell<Drive>>; 2]) {
    let (mut rig, slot) = to_be_joined();
    for n in 0..OLD {
        rig.file(slot, &format!("old{n}"), &vec![n + 1; 50_000]);
    }
    let two = Drive::new(1400);
    assert_eq!(rig.service.join(beside(&rig.driver, &two), [9; 16]), Joined::Done);
    let one = rig.driver.disk.clone();
    (rig, slot, [one, two])
}

/// What the program does in a turn of its loop: the step that is due.
fn turn(rig: &mut Rig) -> Option<Moving> {
    let due = rig.service.move_due(rig.now)?;
    if due > rig.now {
        return None;
    }
    let clock = rig.clock();
    rig.service.tick(&clock);
    rig.service.move_on(&clock)
}

/// A part leaves while a session is open: files are written and read all
/// through it, its handles, an open transaction and the generation stay. While the
/// session asks, a step is made once in a while, and else one after another. What
/// is left opens with the other partition alone.
#[test]
fn a_part_leaves_while_sessions_are_open() {
    let (mut rig, slot, [one, two]) = to_be_separated();
    let given = [rig.driver.clone(), beside(&rig.driver, &two)];
    let place = given[0].place().unwrap();
    let old = rig.ok(slot, op::LOOKUP, [ROOT_HANDLE, 0, 4, 0], b"old3").0[0];
    let mut txn = 0;
    let generation = rig.ok(slot, op::INFO, [0; 4], &[]).0[0];
    let room = rig.service.room_to_separate(place).unwrap();
    assert!(room.missing == 0 && room.holds > 200 && room.for_programs > 0, "{room:?}");
    assert_eq!(rig.service.room_to_separate(place + 1), None);
    assert_eq!((rig.service.separate(place + 1), rig.service.stop_separating()), (Separated::NotFound, Separated::NotFound));
    assert_eq!(rig.service.move_due(rig.now), None);
    assert_eq!(rig.service.separate(place), Separated::Done);
    // Once more, and the other.
    for place in [place, given[1].place().unwrap()] {
        assert!(matches!(rig.service.separate(place), Separated::Refused(0)));
    }
    // It can stay, and leave after all.
    assert_eq!(turn(&mut rig), Some(Moving::More));
    assert_eq!(rig.service.stop_separating(), Separated::Done);
    assert_eq!(rig.service.move_due(rig.now), None);
    assert_eq!(rig.service.separate(place), Separated::Done);

    let (mut at_work, mut alone, mut writes) = (0, 0, 0u8);
    let mut estimated = false;
    loop {
        assert!(at_work + alone < 20_000, "it does not end");
        if at_work < 6 {
            // The session asks: then the next step is not at once.
            let name = format!("new{}", writes % 4);
            rig.file(slot, &format!("{name}-{writes}"), &vec![writes; 9000]);
            assert_eq!(rig.read(slot, old, 50_000).unwrap(), [4; 50_000]);
            writes += 1;
            let moved = turn(&mut rig);
            assert_eq!(moved, Some(Moving::More));
            assert_eq!(rig.service.move_due(rig.now), Some(rig.now + BETWEEN_NS));
            assert_eq!(turn(&mut rig), None);
            at_work += 1;
            let (words, lines) = rig.ok(slot, op::PARTS, [0; 4], &[]);
            let line = PartLine::decode(lines[..words[0] as usize].as_chunks().0.iter().find(|line| PartLine::decode(line).state == 2).unwrap());
            assert!(line.left <= room.holds && line.place == Some(place) && !line.progress.no_room);
            estimated |= line.progress.seconds.is_some();
            continue;
        }
        if alone == 0 {
            txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        }
        rig.now += if alone == 0 { AT_WORK_NS } else { 1_000_000 };
        alone += 1;
        match turn(&mut rig) {
            Some(Moving::More) => assert_eq!(rig.service.move_due(rig.now), Some(rig.now)),
            Some(Moving::Done) => break,
            other => panic!("{other:?} after {alone}"),
        }
        assert_eq!(rig.service.not_held(&given), None);
    }
    assert!(estimated && alone > 3, "{alone}");
    assert_eq!(rig.service.move_due(rig.now), None);
    assert_eq!(rig.service.not_held(&given), Some(0));
    assert_eq!(rig.service.fs().unwrap().parts().len(), 1);
    assert_eq!(rig.ok(slot, op::INFO, [0; 4], &[]).0[0], generation);
    assert_eq!(rig.read(slot, old, 50_000).unwrap(), [4; 50_000]);
    let made = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 2, kind::FILE], b"in").1;
    assert!(made.is_empty());
    rig.ok(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
    assert!(rig.service.fs().unwrap().check().unwrap().ok());
    // The partition is blank to whoever looks, and the volume whole without it.
    for drive in [&one, &two] {
        drive.borrow_mut().power_cut();
    }
    assert!(Fs::open(Driver::on(one), Default::default()).is_err());
    let mut fs = Fs::open(Driver::on(two), Default::default()).unwrap();
    let root = fs.root();
    for (name, byte, size) in (0..OLD).map(|n| (format!("old{n}"), n + 1, 50_000)).chain((0..writes).map(|n| (format!("new{}-{n}", n % 4), n, 9000))) {
        let file = fs.lookup(None, &root, &name).unwrap();
        assert_eq!(fs.read(None, &file, 0, 200_000).unwrap(), vec![byte; size], "{name}");
    }
}

/// All that is lost with the blocks that do not read, as the shell asks for it:
/// the paths, `None` for a name that is lost too, whether each is there today, and
/// the mark.
fn names_of_the_lost(rig: &mut Rig, slot: usize) -> (Vec<(Option<String>, bool)>, u64, usize) {
    use proto::unread;
    let (mut what, mut names, mut pages, mut listed) = (unread::BEGIN, Vec::new(), 0, None);
    for _ in 0..100_000 {
        let ([bytes, state, mark, _], page) = rig.ok(slot, op::UNREAD, [what, 0, 0, 0], &[]);
        assert_eq!(*listed.get_or_insert(mark), mark);
        what = unread::ON;
        if state == unread::LOOKING {
            assert_eq!(bytes, 0);
            continue;
        }
        pages += 1;
        let mut left = &page[..bytes as usize];
        while !left.is_empty() {
            let (lost, rest) = proto::take_lost(left).unwrap();
            names.push((lost.path, lost.now));
            left = rest;
        }
        if state == unread::LAST {
            return (names, mark, pages);
        }
        what = unread::NEXT;
    }
    panic!("it does not end");
}

/// Blocks of the leaving part do not read. What is lost with them is said, over
/// several pages, before they can be given up; and not if others do not read by
/// then. Then the part leaves, and only those files give an error.
#[test]
fn what_does_not_read_is_named_before_it_is_given_up() {
    let (mut rig, slot, [one, two]) = to_be_separated();
    let given = [rig.driver.clone(), beside(&rig.driver, &two)];
    let place = given[0].place().unwrap();
    assert_eq!(rig.service.separate(place), Separated::Done);
    // The first block of each of the files but one.
    let fs = rig.service.fs().unwrap();
    let chunks: Vec<_> = fs.live_runs().unwrap().into_iter().filter(|run| run.what == "chunk").collect();
    let mut bad: Vec<u64> = chunks.iter().filter_map(|run| fs.places(run.address, run.blocks).unwrap().first().filter(|at| at.0 == 0).map(|at| at.1)).collect();
    assert!(bad.len() >= usize::from(OLD), "{}", bad.len());
    bad.pop();
    rig.driver.bad_reads.borrow_mut().extend(&bad);
    assert_eq!(names_of_the_lost(&mut rig, slot).0, []);
    let unread = |rig: &mut Rig| rig.service.fs().unwrap().separation().unwrap().unread;
    // What the list is when a few are found, and when all are.
    let mut early = None;
    for turns in 0.. {
        assert!(turns < 20_000, "it does not come to them");
        rig.now += SECOND;
        if turn(&mut rig) == Some(Moving::Unread) {
            break;
        }
        if early.is_none() && unread(&mut rig) >= 3 {
            early = Some(names_of_the_lost(&mut rig, slot));
        }
    }
    assert_eq!(unread(&mut rig), bad.len() as u64);
    let (names, mark, pages) = names_of_the_lost(&mut rig, slot);
    let lost: BTreeSet<String> = names.iter().map(|(path, now)| path.clone().filter(|_| *now).unwrap()).collect();
    assert!(pages > 1 && lost.len() + 1 >= usize::from(OLD), "{pages}: {names:?}");
    assert_eq!(names_of_the_lost(&mut rig, slot).0, names);

    // Who was shown fewer has not given up the others.
    let (fewer, old_mark, _) = early.unwrap();
    assert!(fewer.len() < names.len(), "{fewer:?}");
    for shown in [0, old_mark] {
        assert_eq!(rig.service.give_up_unread(shown), Separated::Refused(3));
        assert_eq!(unread(&mut rig), bad.len() as u64);
    }
    assert!(nacre_fs::separate::REASONS[3].contains("shown"));

    assert_eq!(rig.service.give_up_unread(mark), Separated::Done);
    assert_eq!(names_of_the_lost(&mut rig, slot).0, []);
    for turns in 0.. {
        assert!(turns < 20_000, "it does not end");
        rig.now += SECOND;
        if turn(&mut rig) == Some(Moving::Done) {
            break;
        }
    }
    assert_eq!(rig.service.not_held(&given), Some(0));
    for drive in [&one, &two] {
        drive.borrow_mut().power_cut();
    }
    let mut fs = Fs::open(Driver::on(two), Default::default()).unwrap();
    let root = fs.root();
    for (name, byte) in (0..OLD).map(|n| (format!("old{n}"), n + 1)) {
        let file = fs.lookup(None, &root, &name).unwrap();
        match fs.read(None, &file, 0, 200_000) {
            Ok(read) => assert!(!lost.contains(&name) && read == [byte; 50_000], "{name}"),
            Err(_) => assert!(lost.contains(&name), "{name}"),
        }
    }
}

/// The driver is lost at calls all through a move, again and again, with a session
/// that writes. The move goes on by itself once the pool is on a new driver, a
/// while after; what was confirmed is there, before and after a power cut; and
/// where the part had left already, the pool opens without it although it is
/// given.
#[test]
fn a_move_goes_on_after_every_loss_of_the_driver() {
    let (mut losses, mut after_it_left) = (0, 0);
    // Another number of calls from one loss to the next.
    for calls in [3, 7, 12, 19, 31, 53, 90] {
        let (mut rig, slot, [one, two]) = to_be_separated();
        let place = rig.driver.place().unwrap();
        assert_eq!(rig.service.separate(place), Separated::Done);
        let mut confirmed = BTreeMap::new();
        let mut more = calls;
        let mut turns: BTreeMap<String, u32> = BTreeMap::new();
        rig.lose_after(more);
        for n in 0u32.. {
            assert!(n < 30_000, "{calls}: it does not end: {losses} losses, {more}, {turns:?}, {:?}", rig.service.fs().map(|fs| (fs.separation(), fs.info())));
            rig.now += SECOND;
            let moved = turn(&mut rig);
            *turns.entry(format!("{moved:?}")).or_default() += 1;
            let done = moved == Some(Moving::Done);
            let (name, value) = (format!("w{}", n % 5), vec![n as u8; 5000]);
            if n % 3 == 0 && !rig.service.detached() && !done {
                let made = rig.call(slot, op::CREATE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name.as_bytes());
                let file = match made.0 {
                    status::OK => made.1[0],
                    _ => rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes()).1[0],
                };
                confirmed.remove(&name);
                if file != 0 && rig.call(slot, op::WRITE | DURABLE, [file, 0, 0, 5000], &value).0 == status::OK {
                    confirmed.insert(name, value);
                }
                if file != 0 {
                    rig.call(slot, op::RELEASE, [file, 0, 0, 0], &[]);
                }
            }
            if rig.service.detached() {
                losses += 1;
                rig.service.take_interrupted();
                rig.driver = Driver::on(one.clone());
                let devices = vec![rig.driver.clone(), beside(&rig.driver, &two)];
                devices.iter().for_each(|device| device.clone().flush().unwrap());
                rig.service.rewire_parts(devices.clone(), true).unwrap_or_else(|why| panic!("{calls}, {n}: {why:?}"));
                // Every time a little further, or the same step is lost for ever.
                more += 2;
                rig.lose_after(more);
                if rig.service.not_held(&devices) == Some(0) {
                    after_it_left += 1;
                    break;
                }
                let due = rig.service.move_due(rig.now);
                assert!(due.is_none_or(|due| due <= rig.now + AFTER_OPEN_NS), "{due:?}");
                rig.now += AFTER_OPEN_NS;
            } else if done {
                break;
            }
        }
        rig.driver.budget.set(None);
        assert_eq!(rig.service.fs().unwrap().parts().len(), 1, "{calls}");
        assert!(rig.service.fs().unwrap().check().unwrap().ok(), "{calls}");
        for drive in [&one, &two] {
            drive.borrow_mut().power_cut();
        }
        let mut fs = Fs::open(Driver::on(two), Default::default()).unwrap();
        let root = fs.root();
        let old = (0..OLD).map(|n| (format!("old{n}"), vec![n + 1; 50_000]));
        for (name, value) in old.chain(confirmed) {
            let file = fs.lookup(None, &root, &name).unwrap();
            assert!(fs.read(None, &file, 0, 200_000).unwrap() == value, "{calls}: {name}");
        }
    }
    println!("{losses} losses, {after_it_left} after the part had left");
    assert!(losses > 50, "{losses}");
}

/// A partition that has the volume's label and is no part of it (a joining that
/// was cut) keeps the volume from no writes after a driver's restart, as it does
/// not at the start, even if it takes none itself. A part that takes none does.
#[test]
fn a_partition_left_over_judges_nothing_when_the_driver_is_replaced() {
    let mut rig = Rig::new();
    let slot = rig.open();
    rig.file(slot, "before", b"one");
    let mut block = vec![0u8; BLOCK];
    rig.driver.read(0, &mut block).unwrap();
    let mut label = Label::decode(&block).unwrap();
    (label.part, label.blocks) = ([8; 16], 300);
    let left = Drive::new(300);
    for at in Geometry::new(300).unwrap().labels() {
        left.borrow_mut().stable.write(at, &label.encode(), true).unwrap();
    }
    let mut round = |rig: &mut Rig, part_reads_only: bool| {
        // Found by a change, which goes to the drive.
        rig.lose_after(0);
        let _ = rig.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 4, kind::FILE], b"lost");
        rig.service.take_interrupted();
        assert!(rig.service.detached());
        rig.driver = Driver { read_only: part_reads_only, ..rig.driver.replaced() };
        let beside = Driver { read_only: true, lost: rig.driver.lost.clone(), budget: rig.driver.budget.clone(), ..Driver::on(left.clone()) };
        rig.service.rewire_parts(vec![rig.driver.clone(), beside], true).unwrap();
        let fs = rig.service.fs().unwrap();
        assert_eq!((fs.parts().len(), fs.aside()), (1, vec![[8; 16]]));
        fs.info().read_only
    };
    for n in 0..2 {
        assert!(!round(&mut rig, false), "{n}");
        rig.file(slot, &format!("after{n}"), b"two");
    }
    assert!(round(&mut rig, true));
    // And it stays so on a driver that takes writes again.
    assert!(round(&mut rig, false));
}

/// The blocks of the drive that hold nothing but `byte`, as the drive shows
/// them: they do not read from now on.
fn spoil(driver: &Driver, byte: u8) {
    let mut drive = driver.disk.borrow_mut();
    let mut block = vec![0u8; BLOCK];
    for at in 0..drive.stable.info().blocks {
        match drive.cache.get(&at) {
            Some(held) => block.copy_from_slice(held),
            None => drive.stable.read(at, &mut block).unwrap(),
        }
        if block.iter().all(|&b| b == byte) {
            driver.bad_reads.borrow_mut().insert(at);
        }
    }
    assert!(!driver.bad_reads.borrow().is_empty(), "no block of {byte:#x}");
}

/// A block that does not read is that file's damage, as one that reads wrong
/// is: whoever asks for it is told so, as often as they ask, and nobody else
/// loses anything by it. The pool is not opened again and takes changes.
#[test]
fn a_block_that_does_not_read_costs_that_read_alone() {
    for times in [1, 5] {
        let mut rig = Rig::new();
        let (slot, other) = (rig.open(), rig.open());
        let bad = rig.file(slot, "bad", &[0xb5; 40_000]);
        rig.file(slot, "good", &[6; 40_000]);
        // Another client's: a transaction that is open, and a change that is
        // answered and not durable.
        let txn = rig.ok(other, op::BEGIN, [0; 4], &[]).0[0];
        rig.ok(other, op::CREATE, [ROOT_HANDLE, txn, 6, kind::FILE], b"theirs");
        let good = rig.ok(other, op::LOOKUP, [ROOT_HANDLE, 0, 4, 0], b"good").0[0];
        spoil(&rig.driver, 0xb5);
        let generation = rig.service.generation();
        let place = rig.ok(other, op::WRITE, [good, 0, 0, 40_000], &[7; 40_000]).0;
        for _ in 0..times {
            assert_eq!(rig.read(slot, bad, 4096), Err(status::CORRUPT));
        }
        assert_eq!(rig.service.generation(), generation, "the pool was opened again");
        rig.ok(other, op::SYNC, [generation, place[2], 0, 0], &[]);
        rig.ok(other, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
        assert_eq!(rig.read(other, good, 4).unwrap(), [7; 4]);
        // A write over a part of a chunk needs the rest of it, and is refused.
        // Cut to nothing first, the file takes other blocks, and reads.
        assert_eq!(rig.call(slot, op::WRITE | DURABLE, [bad, 0, 0, 40_000], &[8; 40_000]).0, status::CORRUPT);
        rig.ok(slot, op::TRUNCATE, [bad, 0, 0, 0], &[]);
        rig.ok(slot, op::WRITE | DURABLE, [bad, 0, 0, 40_000], &[8; 40_000]);
        assert_eq!(rig.read(slot, bad, 4).unwrap(), [8; 4]);
        assert_eq!(after_power_cut(&rig.driver, "good"), Some(vec![7; 40_000]));
        assert_eq!(after_power_cut(&rig.driver, "bad"), Some(vec![8; 40_000]));
        assert_eq!(after_power_cut(&rig.driver, "theirs"), Some(vec![]));
    }
}

/// A change that needs what does not read is refused, and its transaction
/// given up, as for damage; the pool goes on.
#[test]
fn a_change_over_a_block_that_does_not_read_is_refused_alone() {
    let mut rig = Rig::new();
    let slot = rig.open();
    let bad = rig.file(slot, "bad", &[0xb5; 40_000]);
    let good = rig.file(slot, "good", &[6; 40_000]);
    spoil(&rig.driver, 0xb5);
    let generation = rig.service.generation();
    let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
    assert_eq!(rig.call(slot, op::WRITE, [bad, txn, 10, 4], b"part").0, status::CORRUPT);
    assert_eq!(rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0, status::ABORTED);
    assert_eq!(rig.call(slot, op::WRITE | DURABLE, [bad, 0, 10, 4], b"part").0, status::CORRUPT);
    assert_eq!(rig.service.generation(), generation, "the pool was opened again");
    rig.ok(slot, op::WRITE | DURABLE, [good, 0, 0, 4], b"more");
    assert_eq!(after_power_cut(&rig.driver, "good").unwrap()[..5], *b"more\x06");
}

/// A read may first hand the drive writes that wait for it. If the drive does
/// not take those, it is a failed write, whatever asked for it: the pool is
/// failed, and what was not durable is never said to be.
#[test]
fn a_write_that_a_read_hands_over_and_fails_is_no_block_that_does_not_read() {
    let mut rig = Rig::of(4096);
    let slot = rig.open();
    let file = rig.file(slot, "f", b"");
    let generation = rig.service.generation();
    let now = rig.now;
    let (mut at, mut held, mut place) = (0, 0, [0; 4]);
    // Until the content is handed on, ahead of a checkpoint: the last of it
    // waits to fill a request to the drive.
    loop {
        rig.now = now;
        place = rig.ok(slot, op::WRITE, [file, 0, at, BUFFER as u64], &[9; BUFFER]).0;
        at += BUFFER as u64;
        let holds = rig.service.fs().unwrap().dirty_held();
        if holds < held {
            break;
        }
        held = holds;
    }
    rig.driver.bad_data.set(true);
    let mut failed = false;
    for offset in (0..at).step_by(BUFFER) {
        rig.now = now;
        let read = rig.call(slot, op::READ, [file, 0, offset, BUFFER as u64], &[]).0;
        if read != status::OK {
            assert_eq!(read, status::FAILED, "at {offset}");
            failed = true;
            break;
        }
    }
    assert!(failed, "no write waited for the drive");
    assert_eq!(rig.service.generation(), generation + 1);
    rig.driver.bad_data.set(false);
    assert_eq!(rig.call(slot, op::SYNC, [generation, place[2], 0, 0], &[]).0, status::LOST);
}

/// A checkpoint that does not read a block it needs fails the pool, as any
/// failed checkpoint does: what was durable is whole, and nothing that waited
/// for it is answered `OK`.
#[test]
fn a_checkpoint_that_meets_a_block_that_does_not_read_is_answered_failed() {
    let mut met = 0;
    for skip in 0..40 {
        let mut rig = Rig::new();
        let slot = rig.open();
        let file = rig.file(slot, "f", &[1; 40_000]);
        // A pool that has nothing of its trees in memory yet.
        rig.rewire().unwrap();
        rig.driver.bad_read_after.set(Some(skip));
        let answer = rig.call(slot, op::WRITE | DURABLE, [file, 0, 0, 40_000], &[2; 40_000]).0;
        let hit = rig.driver.bad_read_after.replace(None).is_none();
        let after = after_power_cut(&rig.driver, "f").unwrap();
        assert!(after == [1; 40_000] || after == [2; 40_000], "read {skip}");
        if answer == status::OK {
            assert_eq!(after, [2; 40_000], "read {skip}");
        } else {
            assert!(hit && matches!(answer, status::FAILED | status::CORRUPT), "read {skip}: {answer}");
        }
        met += u32::from(hit);
        if !hit {
            break;
        }
    }
    assert!(met > 2, "{met} reads");
}
