//! The pool on a drive it shares: another client's write fails between the
//! pool's write and its flush (`docs/filesystem.md` 4.3, rule 7). The block
//! service's own record decides how the pool's flush is answered.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use nacre_blk::Unflushed;
use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{BlockDevice, DeviceError, DeviceInfo, FormatOptions, Fs, MemDevice, Retention, Rights, Stamp, WallClock};

const BLOCK: usize = 4096;
const POOL: u64 = 1;
const OTHER: u64 = 2;

struct Drive {
    stable: MemDevice,
    /// What reads show and the platter does not hold yet, and whether the
    /// drive has given it up: then no flush takes it there.
    cache: BTreeMap<u64, (Vec<u8>, bool)>,
    unflushed: Unflushed,
    /// The other client's write fails as the pool asks for this flush,
    /// counted from 1 (0: never).
    strike: Rc<Cell<usize>>,
}

#[derive(Clone)]
struct Pool(Rc<RefCell<Drive>>);

impl BlockDevice for Pool {
    fn info(&self) -> DeviceInfo {
        DeviceInfo { fua: false, volatile_cache: true, flush: true, ..self.0.borrow().stable.info() }
    }

    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let mut drive = self.0.borrow_mut();
        for (n, part) in buffer.chunks_mut(BLOCK).enumerate() {
            let at = block + n as u64;
            match drive.cache.get(&at) {
                Some((held, _)) => part.copy_from_slice(held),
                None => drive.stable.read(at, part)?,
            }
        }
        Ok(())
    }

    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        let mut drive = self.0.borrow_mut();
        for (n, part) in data.chunks(BLOCK).enumerate() {
            drive.cache.insert(block + n as u64, (part.to_vec(), false));
        }
        drive.unflushed.wrote(POOL);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        let mut drive = self.0.borrow_mut();
        let strike = drive.strike.get();
        drive.strike.set(strike.saturating_sub(1));
        if strike == 1 {
            drive.cache.values_mut().for_each(|held| held.1 = true);
            drive.unflushed.write_failed(OTHER);
        }
        if drive.unflushed.take_failure(POOL) {
            return Err(DeviceError::Medium(0));
        }
        let kept: Vec<u64> = drive.cache.iter().filter(|(_, held)| !held.1).map(|(&at, _)| at).collect();
        for at in kept {
            let (held, _) = drive.cache.remove(&at).unwrap();
            drive.stable.write(at, &held, true)?;
        }
        drive.unflushed.flushed();
        Ok(())
    }
}

struct Rig {
    service: Service<Pool>,
    pool: Pool,
    buffer: Vec<u8>,
    now: u64,
}

impl Rig {
    fn new() -> Self {
        let pool = Pool(Rc::new(RefCell::new(Drive {
            stable: MemDevice::new(1024),
            cache: BTreeMap::new(),
            unflushed: Unflushed::new(),
            strike: Rc::default(),
        })));
        let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
        let fs = Fs::format(pool.clone(), options).unwrap();
        Self { service: Service::new(fs, Config::F3), pool, buffer: vec![0; BUFFER], now: 1_000_000_000 }
    }

    fn open(&mut self) -> usize {
        self.service.open(0x1_0000 | u64::from(Rights::ALL.0), proto::VERSION, self.now).unwrap().slot
    }

    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], Vec<u8>) {
        self.now += 1_000_000_000;
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = Clock {
            monotonic: self.now,
            wall: WallClock::Unconfirmed,
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: None },
        };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, self.buffer[..reply.out].to_vec())
    }

    fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> [u64; 4] {
        let (s, w, _) = self.call(slot, label, words, input);
        assert_eq!(s, status::OK, "operation {label:#x}");
        w
    }

    /// The other client's write fails at flush `strike` of the `SYNC` after a
    /// write of `new` over `old`. `SYNC` must not say `OK` then; and what the
    /// pool shows when a later `SYNC` does say so must survive a power cut.
    fn run(strike: usize) {
        let mut rig = Self::new();
        let slot = rig.open();
        let txn = rig.ok(slot, op::BEGIN, [0; 4], &[])[0];
        let file = rig.ok(slot, op::CREATE, [ROOT_HANDLE, txn, 1, kind::FILE], b"f")[0];
        rig.ok(slot, op::WRITE, [file, txn, 0, 3], b"old");
        rig.ok(slot, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
        rig.ok(slot, op::WRITE, [file, 0, 0, 3], b"new");
        rig.pool.0.borrow().strike.set(strike);
        assert_ne!(rig.call(slot, op::SYNC, [0; 4], &[]).0, status::OK, "SYNC said OK over a failed flush");
        assert_eq!(rig.pool.0.borrow().strike.get(), 0, "the fault was not reached");
        let slot = rig.open();
        let file = rig.ok(slot, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"f")[0];
        let shown = rig.call(slot, op::READ, [file, 0, 0, 3], &[]).2;
        let sync = rig.call(slot, op::SYNC, [0; 4], &[]).0;
        assert_eq!(sync, status::OK, "the pool did not serve on");
        rig.pool.0.borrow_mut().cache.clear();
        let mut fs = Fs::open(rig.pool.clone(), Default::default()).unwrap();
        let root = fs.root();
        let held = fs.lookup(None, &root, "f").unwrap();
        assert_eq!(fs.read(None, &held, 0, 16).unwrap(), shown, "SYNC said OK, and a power cut took it");
    }
}

/// The failure is met by the flush that covers the trees: no root names them.
#[test]
fn a_failure_before_the_trees_are_flushed_is_never_answered_as_durable() {
    Rig::run(1);
}

/// The failure is met by the flush after the root records. The pool opened
/// again reads that root from the drive's cache.
#[test]
#[ignore = "needs the rule of PR #153: an opening trusts no root it read until it has written and flushed one; switch on after the merge"]
fn a_root_lost_with_the_failure_is_not_answered_as_durable_after_the_reopening() {
    Rig::run(2);
}
