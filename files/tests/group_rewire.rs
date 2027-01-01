//! Group commit across a rewire (`docs/design-storage-perf.md` 4.13,
//! `docs/restart-w2.md`): a group interrupted by the driver's end is resolved,
//! every member, by what the reopened pool holds, and nothing is applied twice.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, kind, op, status};
use nacre_files::service::group::Submitted;
use nacre_files::service::{Clock, Config, RewireError, Service};
use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, FormatOptions, Fs, MemDevice, Retention, Rights, Stamp, WallClock};

const BLOCK: usize = 4096;

/// The drive behind the drivers: what it holds, and what it has only in its
/// volatile cache, which a power cut takes away. A driver's end does not touch
/// either (the cache is the drive's, not the driver's); a flush moves the
/// cache to the platter.
struct Drive {
    stable: MemDevice,
    cache: BTreeMap<u64, Vec<u8>>,
}

impl Drive {
    fn new(blocks: u64) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self { stable: MemDevice::new(blocks), cache: BTreeMap::new() }))
    }

    /// A copy of the platter as it is, on a drive of its own: another disk
    /// that holds this one's pool as it was.
    #[allow(dead_code)]
    fn copy(&mut self) -> Rc<RefCell<Self>> {
        let blocks = self.stable.info().blocks;
        let mut other = MemDevice::new(blocks);
        let mut block = vec![0u8; BLOCK];
        for at in 0..blocks {
            self.stable.read(at, &mut block).unwrap();
            other.write(at, &block, true).unwrap();
        }
        Rc::new(RefCell::new(Self { stable: other, cache: BTreeMap::new() }))
    }

    /// The power goes: only what was flushed (or written through) is left.
    fn power_cut(&mut self) {
        self.cache.clear();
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
        self.step()?;
        let mut drive = self.disk.borrow_mut();
        for (n, part) in buffer.chunks_mut(BLOCK).enumerate() {
            let at = block + n as u64;
            match drive.cache.get(&at) {
                Some(held) => part.copy_from_slice(held),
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
        let apply = self.apply && self.budget.get() == Some(0) && !self.lost.get();
        if !apply {
            self.step()?;
        }
        {
            let mut drive = self.disk.borrow_mut();
            for (n, part) in data.chunks(BLOCK).enumerate() {
                drive.cache.insert(block + n as u64, part.to_vec());
            }
        }
        if apply {
            // Applied, and the answer lost.
            self.step()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.step()?;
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
        let disk = Drive::new(1024);
        let driver = Driver::on(disk);
        let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
        let fs = Fs::format(driver.clone(), options).unwrap();
        Self { service: Service::new(fs, Config::F3).with_instance(2).unwrap(), driver, buffer: vec![0; BUFFER], now: SECOND }
    }

    fn clock(&self) -> Clock {
        Clock { time: nacre_fs::format::TimeKind::Unknown, monotonic: self.now, wall: WallClock::Unconfirmed, stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: None } }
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


const K: usize = 3;

impl Rig {
    fn grouped(&mut self, slot: usize, ticket: u64, label: u32, words: [u64; 4], input: &[u8]) -> Submitted {
        self.buffer.fill(0xee);
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = self.clock();
        self.service.request_grouped(slot, ticket, label, words, &mut self.buffer, &clock)
    }

    /// K sessions with a file each, made durable, and the group's commits
    /// applied and parked: `value{i}` into file `i`.
    fn group(&mut self) -> (Vec<usize>, Vec<u64>) {
        let slots: Vec<usize> = (0..K).map(|_| self.open()).collect();
        let files: Vec<u64> = (0..K).map(|i| self.file(slots[i], &format!("f{i}"), b"old")).collect();
        self.now += SECOND;
        for i in 0..K {
            let data = format!("value{i}");
            assert_eq!(
                self.grouped(slots[i], 10 + i as u64, op::WRITE | DURABLE, [files[i], 0, 0, data.len() as u64], data.as_bytes()),
                Submitted::Parked
            );
        }
        (slots, files)
    }
}

/// What file `name` holds after a power cut, as a new driver finds it.
fn held(driver: &Driver, name: &str) -> Option<Vec<u8>> {
    after_power_cut(driver, name)
}

/// The driver goes at every device call of a grouped checkpoint with K
/// sessions waiting, with the write applied or not, and the new device
/// flushed or not: every member is answered by the pool after the rewire,
/// together (all landed or none), `OK` only if a power cut keeps it, and
/// no member is applied twice.
#[test]
fn a_group_interrupted_by_the_drivers_end_is_resolved_by_the_pool_every_member() {
    let (mut saw_ok, mut saw_aborted, mut saw_done) = (0, 0, 0);
    for apply in [false, true] {
        for flushed in [true, false] {
            for k in 0..80 {
                let mut rig = Rig::new();
                rig.driver.apply = apply;
                let (slots, files) = rig.group();
                let generation = rig.service.generation();
                rig.lose_after(k);
                let clock = rig.clock();
                let answers = rig.service.flush(&clock);
                if !rig.service.detached() {
                    // The checkpoint finished before the driver went.
                    assert_eq!(answers.len(), K);
                    assert!(answers.iter().all(|f| f.reply.status == status::OK), "k {k}");
                    saw_done += 1;
                    continue;
                }
                // Nothing is answered, and the group waits, whole.
                assert!(answers.is_empty(), "k {k}");
                assert_eq!(rig.service.parked(), K);
                assert_eq!(rig.service.due(), None, "no checkpoint is due while the driver is gone");
                // Nothing touches the lost device: another flush, a tick.
                let calls = rig.driver.after.get();
                assert!(rig.service.flush(&clock).is_empty());
                assert_eq!(rig.service.parked(), K, "k {k}: a flush while detached keeps the group");
                let later = Clock { monotonic: rig.now + 100 * SECOND, ..clock };
                rig.service.tick(&later);
                assert_eq!(rig.driver.after.get(), calls, "k {k}: the lost device was used");
                // The new driver, flushed as the program does unless it takes no writes.
                rig.driver = rig.driver.replaced();
                if flushed {
                    rig.driver.flush().unwrap();
                }
                rig.service.rewire(rig.driver.clone(), flushed).unwrap();
                assert_eq!(rig.service.generation(), generation + 1);
                let answers = rig.service.resolve_parked();
                assert_eq!(answers.len(), K, "k {k}: every member is answered");
                assert_eq!(rig.service.parked(), 0);
                let tickets: Vec<u64> = answers.iter().map(|f| f.ticket).collect();
                assert_eq!(tickets, [10, 11, 12]);
                // Together: the one checkpoint holds all of them or none.
                let statuses: Vec<u32> = answers.iter().map(|f| f.reply.status).collect();
                assert!(statuses.iter().all(|&s| s == statuses[0]), "k {k}: {statuses:?}");
                match statuses[0] {
                    status::OK => {
                        assert!(flushed, "k {k}: OK from a pool nothing flushed");
                        saw_ok += 1;
                        for (i, f) in answers.iter().enumerate() {
                            assert_eq!(f.reply.words[3], rig.service.generation());
                            assert_eq!(f.reply.words[2], rig.service.fs().unwrap().head());
                            let _ = (slots[i], files[i]);
                        }
                        // OK survives the power.
                        for i in 0..K {
                            assert_eq!(held(&rig.driver, &format!("f{i}")), Some(format!("value{i}").into_bytes()), "k {k}: OK, and a power cut took it");
                        }
                    }
                    status::ABORTED | status::FAILED => {
                        if statuses[0] == status::ABORTED {
                            saw_aborted += 1;
                        }
                        // Not in the pool as it is read now.
                        for i in 0..K {
                            let now = rig.read(slots[i], files[i], 16).unwrap();
                            if statuses[0] == status::ABORTED {
                                assert_eq!(now, b"old", "k {k}: ABORTED and it is there");
                            }
                        }
                    }
                    other => panic!("k {k}: answered {other}"),
                }
                // Never applied twice: nothing is parked, a flush has nothing.
                let clock = rig.clock();
                assert!(rig.service.flush(&clock).is_empty());
                let mut check = Fs::open(rig.driver.clone(), Default::default()).unwrap();
                assert!(check.check().is_ok(), "k {k}");
            }
        }
    }
    assert!(saw_ok > 0 && saw_aborted > 0 && saw_done > 0, "the sweep saw {saw_ok} OK, {saw_aborted} aborted, {saw_done} finished: it must see all");
}

/// A group whose members have different targets (a checkpoint came between
/// two of them): the strict rule answers `OK` only to a member whose own
/// checkpoint is the pool's head; the one before it is in doubt, `FAILED`,
/// never `OK` for what the pool is not known to hold.
#[test]
fn members_with_different_targets_are_answered_ok_only_for_the_head() {
    let mut found = false;
    for k in 0..40 {
        let mut again = Rig::new();
        again.driver.apply = true;
        let slots: Vec<usize> = (0..3).map(|_| again.open()).collect();
        let files: Vec<u64> = (0..3).map(|i| again.file(slots[i], &format!("f{i}"), b"old")).collect();
        again.now += SECOND;
        again.grouped(slots[0], 1, op::WRITE | DURABLE, [files[0], 0, 0, 1], b"a");
        again.ok(slots[1], op::WRITE | DURABLE, [files[1], 0, 0, 1], b"b");
        again.grouped(slots[2], 2, op::WRITE | DURABLE, [files[2], 0, 0, 1], b"c");
        again.lose_after(k);
        let clock = again.clock();
        let early = again.service.flush(&clock);
        if !again.service.detached() {
            assert!(early.iter().all(|f| f.reply.status == status::OK));
            continue;
        }
        again.rewire().unwrap();
        let answers = again.service.resolve_parked();
        assert_eq!(answers.len(), 2);
        let head = again.service.fs().unwrap().head();
        // The first member's target is one checkpoint before the second's.
        match (answers[0].reply.status, answers[1].reply.status) {
            (status::FAILED, status::OK) => {
                found = true;
                assert_eq!(answers[1].reply.words[2], head);
            }
            (_, second) => assert_ne!(second, status::OK, "k {k}: the second landed with the pool at {head}"),
        }
        if answers[0].reply.status == status::OK {
            // Whatever is OK is in the pool after a power cut.
            assert_eq!(after_power_cut(&again.driver, "f0"), Some(b"ald".to_vec()));
        }
    }
    assert!(found, "a sweep must meet the member that is in doubt while the later one landed");
}

/// A flush with nothing lost is as before: one checkpoint, every member OK.
#[test]
fn without_a_loss_the_group_is_answered_by_the_checkpoint() {
    let mut rig = Rig::new();
    let (slots, files) = rig.group();
    let clock = rig.clock();
    let answers = rig.service.flush(&clock);
    assert_eq!(answers.len(), K);
    assert!(answers.iter().all(|f| f.reply.status == status::OK));
    for i in 0..K {
        assert_eq!(rig.read(slots[i], files[i], 16).unwrap(), format!("value{i}").as_bytes());
    }
    let _ = (ROOT_HANDLE, kind::FILE, Cell::new(0), proto::VERSION, Rights::ALL, BUFFER);
}

/// A commit parked, the pool opened again under it (another session's
/// checkpoint failed), a new member parked whose target is the number the
/// first one waited for, the checkpoint lands and the driver goes under it:
/// the first is never `OK` (its change is not in the pool); the second is
/// answered by the pool as usual.
#[test]
fn reopen_new_member_checkpoint_lands_loss() {
    let mut saw_second_ok = 0;
    for k in 0..60 {
        let mut rig = Rig::new();
        rig.driver.apply = true;
        let a = rig.open();
        let b = rig.open();
        let c = rig.open();
        let fa = rig.file(a, "fa", b"old");
        let fb = rig.file(b, "fb", b"old");
        let fc = rig.file(c, "fc", b"old");
        rig.now += SECOND;
        assert_eq!(rig.grouped(a, 1, op::WRITE | DURABLE, [fa, 0, 0, 1], b"A"), Submitted::Parked);
        // Another session's durable commit, not grouped: its checkpoint fails
        // and the pool is opened again.
        rig.driver.fail_writes.set(1);
        let generation = rig.service.generation();
        let reply = rig.call(c, op::WRITE | DURABLE, [fc, 0, 0, 1], b"C");
        assert_ne!(reply.0, status::OK);
        if rig.service.generation() == generation || rig.service.detached() {
            continue;
        }
        rig.driver.fail_writes.set(0);
        assert_eq!(rig.grouped(b, 2, op::WRITE | DURABLE, [fb, 0, 0, 1], b"B"), Submitted::Parked);
        rig.lose_after(k);
        let clock = rig.clock();
        let mut answers = rig.service.flush(&clock);
        if rig.service.detached() {
            rig.rewire().unwrap();
            answers.extend(rig.service.resolve_parked());
        }
        assert_eq!(answers.len(), 2, "k {k}");
        let first = answers.iter().find(|f| f.ticket == 1).unwrap();
        assert_ne!(first.reply.status, status::OK, "k {k}: A is not in the pool and was answered OK");
        let second = answers.iter().find(|f| f.ticket == 2).unwrap();
        if second.reply.status == status::OK {
            saw_second_ok += 1;
            assert_eq!(after_power_cut(&rig.driver, "fb"), Some(b"Bld".to_vec()), "k {k}");
        }
        assert_eq!(after_power_cut(&rig.driver, "fa"), Some(b"old".to_vec()), "k {k}");
        assert_eq!(rig.service.parked(), 0);
    }
    assert!(saw_second_ok > 0, "the sweep must meet a landed second member");
}

/// A parked `SYNC` whose checkpoint did not land is `LOST`, not `ABORTED`.
#[test]
fn a_parked_sync_that_did_not_land_is_lost() {
    let mut saw = 0;
    for k in 0..60 {
        let mut rig = Rig::new();
        let a = rig.open();
        let f = rig.file(a, "f", b"old");
        rig.now += SECOND;
        assert_eq!(rig.grouped(a, 1, op::WRITE, [f, 0, 0, 1], b"A") != Submitted::Parked, true);
        assert_eq!(rig.grouped(a, 1, op::SYNC, [0; 4], b""), Submitted::Parked);
        rig.lose_after(k);
        let clock = rig.clock();
        let mut answers = rig.service.flush(&clock);
        if !rig.service.detached() {
            continue;
        }
        rig.rewire().unwrap();
        answers.extend(rig.service.resolve_parked());
        let s = answers[0].reply.status;
        assert_ne!(s, status::ABORTED);
        if s == status::LOST {
            saw += 1;
        }
    }
    assert!(saw > 0);
}

/// As above, but the loss is met by another session's own checkpoint (not
/// the group's), which lands at the number the parked commit waited for:
/// after the rewire the first member is not `OK` either (its opening is gone
/// even though the pool's head is its target).
#[test]
fn a_member_of_a_reopened_pool_is_not_ok_by_another_requests_checkpoint() {
    let mut met = 0;
    for k in 0..60 {
        let mut rig = Rig::new();
        rig.driver.apply = true;
        let a = rig.open();
        let c = rig.open();
        let fa = rig.file(a, "fa", b"old");
        let fc = rig.file(c, "fc", b"old");
        rig.now += SECOND;
        assert_eq!(rig.grouped(a, 1, op::WRITE | DURABLE, [fa, 0, 0, 1], b"A"), Submitted::Parked);
        rig.driver.fail_writes.set(1);
        let generation = rig.service.generation();
        let _ = rig.call(c, op::WRITE | DURABLE, [fc, 0, 0, 1], b"C");
        if rig.service.generation() == generation || rig.service.detached() {
            continue;
        }
        rig.driver.fail_writes.set(0);
        rig.lose_after(k);
        rig.now += SECOND;
        let _ = rig.call(c, op::WRITE | DURABLE, [fc, 0, 0, 1], b"D");
        if !rig.service.detached() {
            continue;
        }
        rig.rewire().unwrap();
        let answers = rig.service.resolve_parked();
        assert_eq!(answers.len(), 1);
        assert_ne!(answers[0].reply.status, status::OK, "k {k}");
        met += 1;
    }
    assert!(met > 0);
}

/// A pool opened again under a parked commit, then a flush with nothing lost:
/// the commit is not answered `OK`, by the partition of `flush` or, failing
/// that, by the check in `answer`. (Each guard alone catches it; the
/// mutation check removes both.)
#[test]
fn reopen_then_flush_answers_the_old_member_not_ok() {
    let mut rig = Rig::new();
    let a = rig.open();
    let c = rig.open();
    let fa = rig.file(a, "fa", b"old");
    let fc = rig.file(c, "fc", b"old");
    rig.now += SECOND;
    assert_eq!(rig.grouped(a, 1, op::WRITE | DURABLE, [fa, 0, 0, 1], b"A"), Submitted::Parked);
    rig.driver.fail_writes.set(1);
    let generation = rig.service.generation();
    let _ = rig.call(c, op::WRITE | DURABLE, [fc, 0, 0, 1], b"C");
    assert_ne!(rig.service.generation(), generation, "the pool was opened again");
    rig.driver.fail_writes.set(0);
    let clock = rig.clock();
    let answers = rig.service.flush(&clock);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].reply.status, status::FAILED);
    assert_eq!(rig.service.parked(), 0);
}

/// The same for a parked `SYNC`: what the reopen dropped was acknowledged and
/// not durable, which `SYNC` says as `LOST`.
#[test]
fn a_stale_parked_sync_is_lost_not_failed() {
    let mut rig = Rig::new();
    let a = rig.open();
    let c = rig.open();
    let fa = rig.file(a, "fa", b"old");
    let fc = rig.file(c, "fc", b"old");
    rig.now += SECOND;
    assert_ne!(rig.grouped(a, 1, op::WRITE, [fa, 0, 0, 1], b"A"), Submitted::Parked);
    assert_eq!(rig.grouped(a, 1, op::SYNC, [0; 4], b""), Submitted::Parked);
    rig.driver.fail_writes.set(1);
    let generation = rig.service.generation();
    let _ = rig.call(c, op::WRITE | DURABLE, [fc, 0, 0, 1], b"C");
    assert_ne!(rig.service.generation(), generation);
    rig.driver.fail_writes.set(0);
    let clock = rig.clock();
    let answers = rig.service.flush(&clock);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].reply.status, status::LOST);
}

/// A rewire that fails (a blank disk, not the pool) still moves the group on
/// to the new generation and leaves the service waiting for a driver, so a
/// second `REWIRE` is not probed against the one that failed; the later
/// rewire resolves every member against the pool. The pool is read-only from
/// the failed rewire on, so no root of this opening can be written, and a
/// member that landed is `FAILED`: never `OK` from a root only read back.
#[test]
fn a_failed_rewire_keeps_the_group_for_the_next() {
    let mut met = 0;
    for k in 0..60 {
        let mut rig = Rig::new();
        rig.driver.apply = true;
        let (_slots, _files) = rig.group();
        rig.lose_after(k);
        let clock = rig.clock();
        let early = rig.service.flush(&clock);
        if !rig.service.detached() {
            assert!(early.iter().all(|f| f.reply.status == status::OK));
            continue;
        }
        let before = rig.service.generation();
        // A disk that holds no pool.
        let blank = Driver::on(Drive::new(rig.driver.disk.borrow().stable.info().blocks));
        assert!(rig.service.rewire(blank, true).is_err());
        assert_eq!(rig.service.generation(), before + 1);
        assert!(rig.service.detached(), "after a failed rewire the service waits for a driver again");
        assert_eq!(rig.service.parked(), K);
        assert_eq!(rig.service.due(), None);
        assert!(rig.service.flush(&clock).is_empty());
        // The second, good one.
        rig.rewire().unwrap();
        assert_eq!(rig.service.generation(), before + 2);
        let answers = rig.service.resolve_parked();
        assert_eq!(answers.len(), K, "k {k}");
        let statuses: Vec<u32> = answers.iter().map(|f| f.reply.status).collect();
        assert!(statuses.iter().all(|&s| s == statuses[0]), "k {k}: {statuses:?}");
        assert_ne!(statuses[0], status::OK, "k {k}");
        if statuses[0] == status::FAILED && after_power_cut(&rig.driver, "f0") == Some(b"value0".to_vec()) {
            met += 1;
        }
    }
    assert!(met > 0, "a landed group must be met");
}
