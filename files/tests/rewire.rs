//! The pool put on a new device after its driver was replaced
//! (`docs/restart-w2.md`): the pool opens again in place, sessions and handles
//! stay, a request the loss interrupted is answered once and never run again
//! if it changed anything, and nothing touches the device while it is lost.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use nacre_files::attach::{self, Attachment, Caller, Verdict};
use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, RewireError, Service};
use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, FormatOptions, Fs, MemDevice, Retention, Rights, Stamp, WallClock};

/// A disk whose driver can go: every clone shares the storage and the
/// state. Once `lost` the calls fail and are counted.
#[derive(Clone)]
struct Driver {
    disk: Rc<RefCell<MemDevice>>,
    lost: Rc<Cell<bool>>,
    /// Device calls that may still be made before the driver goes.
    budget: Rc<Cell<Option<usize>>>,
    /// Calls made after the loss.
    after: Rc<Cell<usize>>,
    /// A call that fails because the driver went is applied first (its
    /// answer was lost, the write was not).
    apply: bool,
    read_only: bool,
}

impl Driver {
    fn on(disk: Rc<RefCell<MemDevice>>) -> Self {
        Self { disk, lost: Rc::default(), budget: Rc::default(), after: Rc::default(), apply: false, read_only: false }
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
        DeviceInfo { read_only: self.read_only, ..self.disk.borrow().info() }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.step()?;
        self.disk.borrow_mut().read(block, buffer)
    }

    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        if self.apply && self.budget.get() == Some(0) && !self.lost.get() {
            let _ = self.disk.borrow_mut().write(block, data, fua);
        }
        self.step()?;
        self.disk.borrow_mut().write(block, data, fua)
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.step()?;
        self.disk.borrow_mut().flush()
    }

    fn lost(&self) -> bool {
        self.lost.get()
    }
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
        let disk = Rc::new(RefCell::new(MemDevice::new(1024)));
        let driver = Driver::on(disk);
        let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
        let fs = Fs::format(driver.clone(), options).unwrap();
        Self { service: Service::new(fs, Config::F3).with_instance(2).unwrap(), driver, buffer: vec![0; BUFFER], now: SECOND }
    }

    fn clock(&self) -> Clock {
        Clock { monotonic: self.now, wall: WallClock::Unconfirmed, stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: None } }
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

    /// A new driver on the same disk; the service is put on it.
    fn rewire(&mut self) -> Result<(), RewireError> {
        self.driver = self.driver.replaced();
        self.service.rewire(self.driver.clone())
    }
}

#[test]
fn a_loss_under_a_durable_commit_is_answered_ok_only_if_it_landed_and_never_twice() {
    let mut landed = 0;
    let mut aborted = 0;
    // Every call the commit makes is where the driver may go; also with the
    // write that was applied and not answered.
    for apply in [false, true] {
        for k in 0..60 {
            let mut rig = Rig::new();
            rig.driver.apply = apply;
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
            // The transaction went with the reopen: it is not run again.
            let (again, ..) = rig.call(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
            assert_ne!(again, status::OK, "k {k}: the transaction was committed twice");
            // The pool is sound on the disk as the new driver sees it.
            let mut check = Fs::open(rig.driver.clone(), Default::default()).unwrap();
            assert!(check.check().is_ok());
        }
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
    rig.service.rewire(rig.driver.clone()).unwrap();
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
    let blank = Driver::on(Rc::new(RefCell::new(MemDevice::new(1024))));
    assert!(matches!(rig.service.rewire(blank), Err(RewireError::Open(_))));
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
        let r = attach::resolve(label | DURABLE, 0, 1, 2);
        if attach::class(label) != attach::Class::Commit {
            assert_ne!(r, attach::Resolution::Landed);
        }
    }
}
