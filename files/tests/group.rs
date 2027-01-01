//! Group commit (`docs/design-storage-perf.md` 4.13): durable commits that
//! arrive within one gap share one checkpoint, and every answer is durable
//! or none is.

use nacre_fs::device::{Fate, crash_image};
use nacre_fs::{BlockDevice, FaultDevice, FormatOptions, Fs, MemDevice, OpenOptions, Retention, Rights, Stamp, WallClock};
use nacre_files::proto::{self, BUFFER, DURABLE, ID_BYTES, ROOT_HANDLE, kind, op, status};
use nacre_files::service::group::{CHECKPOINT_GAP_NS, Flushed, Submitted};
use nacre_files::service::{Clock, Config, Reply, Service};

const SECOND: u64 = 1_000_000_000;
const EPOCH: i64 = 1_800_000_000;
const K: usize = 4;

struct Rig<D: BlockDevice + Clone> {
    service: Service<D>,
    buffer: Vec<u8>,
    now: u64,
}

fn clock(now: u64) -> Clock {
    let wall = EPOCH + (now / SECOND) as i64;
    Clock { time: nacre_fs::format::TimeKind::Unknown, monotonic: now, wall: WallClock::Confirmed(wall), stamp: Stamp { boot: [7; 16], monotonic: now, wall: Some(wall) } }
}

impl<D: BlockDevice + Clone> Rig<D> {
    fn over(fs: Fs<D>) -> Self {
        Self { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: SECOND }
    }

    fn new(device: D) -> Self {
        let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
        Self::over(Fs::format(device, options).unwrap())
    }

    fn open(&mut self) -> usize {
        self.service.open(0x1_0000 | u64::from(Rights::ALL.0), proto::VERSION, self.now).unwrap().slot
    }

    fn input(&mut self, input: &[u8]) {
        self.buffer.fill(0xee);
        self.buffer[..input.len()].copy_from_slice(input);
    }

    /// An ungrouped request: durable when it returns.
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (Reply, Vec<u8>) {
        self.input(input);
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock(self.now));
        (reply, self.buffer[..reply.out].to_vec())
    }

    fn create(&mut self, slot: usize, name: &str) -> u64 {
        let (reply, _) = self.call(slot, op::CREATE | DURABLE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name.as_bytes());
        assert_eq!(reply.status, status::OK);
        reply.words[0]
    }

    fn grouped(&mut self, slot: usize, ticket: u64, label: u32, words: [u64; 4], input: &[u8]) -> Submitted {
        self.input(input);
        self.service.request_grouped(slot, ticket, label, words, &mut self.buffer, &clock(self.now))
    }

    fn flush(&mut self) -> Vec<Flushed> {
        self.service.flush(&clock(self.now))
    }

    fn read(&mut self, slot: usize, file: u64) -> Vec<u8> {
        let (reply, bytes) = self.call(slot, op::READ, [file, 0, 0, 64], &[]);
        assert_eq!(reply.status, status::OK);
        bytes
    }
}

fn pool_with_files() -> (Rig<FaultDevice>, Vec<usize>, Vec<u64>) {
    let mut rig = Rig::new(FaultDevice::new(1024));
    let slots: Vec<usize> = (0..K).map(|_| rig.open()).collect();
    for i in 0..K {
        rig.create(slots[0], &format!("f{i}"));
    }
    // Every session needs its own handle: look the files up.
    let mut handles = Vec::new();
    for (s, &slot) in slots.iter().enumerate() {
        let name = format!("f{s}");
        let (reply, _) = rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
        assert_eq!(reply.status, status::OK);
        handles.push(reply.words[0]);
    }
    // The last checkpoint is old: the next is not held.
    rig.now += SECOND;
    (rig, slots, handles)
}

fn write_label() -> u32 {
    op::WRITE | DURABLE
}

#[test]
fn k_sessions_share_one_checkpoint_and_every_answer_is_durable() {
    let (mut rig, slots, files) = pool_with_files();
    // What one checkpoint costs the device, from an ordinary durable commit.
    let before = rig.service.fs().unwrap().device_mut().counts.flushes;
    rig.call(slots[0], write_label(), [files[0], 0, 0, 1], b"z");
    let per_checkpoint = rig.service.fs().unwrap().device_mut().counts.flushes - before;
    rig.now += SECOND;
    let flushes = rig.service.fs().unwrap().device_mut().counts.flushes;
    let sequence = rig.service.fs().unwrap().info().sequence;
    for i in 0..K {
        let data = format!("value{i}");
        let submitted = rig.grouped(slots[i], 100 + i as u64, write_label(), [files[i], 0, 0, data.len() as u64], data.as_bytes());
        assert_eq!(submitted, Submitted::Parked, "session {i} waits for the checkpoint");
    }
    // Nothing was made durable yet, and nothing is answered.
    assert_eq!(rig.service.parked(), K);
    assert_eq!(rig.service.fs().unwrap().info().sequence, sequence);
    assert_eq!(rig.service.fs().unwrap().device_mut().counts.flushes, flushes);
    let flushed = rig.flush();
    assert_eq!(rig.service.parked(), 0);
    // One checkpoint: one new commit, and the flushes of one.
    assert_eq!(rig.service.fs().unwrap().info().sequence, sequence + 1);
    assert_eq!(rig.service.fs().unwrap().device_mut().counts.flushes, flushes + per_checkpoint);
    assert_eq!(flushed.len(), K);
    for (i, f) in flushed.iter().enumerate() {
        assert_eq!((f.ticket, f.slot, f.reply.status), (100 + i as u64, slots[i], status::OK));
        assert_eq!(f.reply.words[2], sequence + 1);
        assert!(!rig.service.fs().unwrap().unsaved());
        assert_eq!(rig.read(slots[i], files[i]), format!("value{i}").as_bytes());
    }
}

#[test]
fn a_grouped_commit_answers_the_head_and_its_id() {
    let (mut rig, slots, files) = pool_with_files();
    let mut ids = Vec::new();
    for i in 0..2 {
        let (reply, _) = rig.call(slots[i], op::BEGIN, [0; 4], &[]);
        let txn = reply.words[0];
        rig.input(b"abc");
        let (r, _) = rig.call(slots[i], op::WRITE, [files[i], txn, 0, 3], b"abc");
        assert_eq!(r.status, status::OK);
        let submitted = rig.grouped(slots[i], i as u64, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
        assert_eq!(submitted, Submitted::Parked);
    }
    let flushed = rig.flush();
    for f in &flushed {
        assert_eq!((f.reply.status, f.reply.out), (status::OK, ID_BYTES));
        ids.push((f.reply.words[2], f.bytes));
    }
    // One commit holds both.
    assert_eq!(ids[0], ids[1]);
    let head = rig.service.fs().unwrap().head();
    assert_eq!(ids[0].0, head);
    assert_eq!(&ids[0].1[..], &rig.service.fs().unwrap().commit_info(head).unwrap().id[..ID_BYTES]);
}

#[test]
fn sync_waits_for_the_group_and_a_clean_pool_answers_at_once() {
    let (mut rig, slots, files) = pool_with_files();
    // Nothing unsaved: SYNC has nothing to wait for.
    let Submitted::Done(reply) = rig.grouped(slots[0], 1, op::SYNC, [0; 4], &[]) else { panic!("held") };
    assert_eq!(reply.status, status::OK);
    assert_eq!(rig.service.parked(), 0);
    // With a commit parked, SYNC joins it.
    assert_eq!(rig.grouped(slots[1], 2, write_label(), [files[1], 0, 0, 1], b"x"), Submitted::Parked);
    assert_eq!(rig.grouped(slots[2], 3, op::SYNC, [0; 4], &[]), Submitted::Parked);
    let flushed = rig.flush();
    assert_eq!(flushed.iter().map(|f| (f.ticket, f.reply.status)).collect::<Vec<_>>(), [(2, status::OK), (3, status::OK)]);
    assert_eq!(flushed[1].reply.words[2], rig.service.fs().unwrap().head());
}

#[test]
fn a_failed_checkpoint_fails_every_commit_of_the_group() {
    let (mut rig, slots, files) = pool_with_files();
    let generation = rig.service.generation();
    for i in 0..K {
        assert_eq!(rig.grouped(slots[i], i as u64, write_label(), [files[i], 0, 0, 3], b"new"), Submitted::Parked);
    }
    rig.service.fs().unwrap().device_mut().fail_writes_after = Some(0);
    let flushed = rig.flush();
    rig.service.fs().unwrap().device_mut().fail_writes_after = None;
    assert_eq!(flushed.len(), K);
    assert!(flushed.iter().all(|f| f.reply.status == status::FAILED && f.reply.out == 0), "{flushed:?}");
    // The pool was opened again, and none of the commits is in it.
    assert!(rig.service.generation() > generation);
    for i in 0..K {
        assert_eq!(rig.read(slots[i], files[i]), b"");
    }
    assert_eq!(rig.service.parked(), 0);
}

#[test]
fn a_failed_flush_fails_every_commit_of_the_group() {
    let (mut rig, slots, files) = pool_with_files();
    for i in 0..K {
        assert_eq!(rig.grouped(slots[i], i as u64, write_label(), [files[i], 0, 0, 3], b"new"), Submitted::Parked);
    }
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    let flushed = rig.flush();
    rig.service.fs().unwrap().device_mut().fail_flushes_after = None;
    assert!(flushed.iter().all(|f| f.reply.status == status::FAILED), "{flushed:?}");
}

#[test]
fn a_pool_opened_again_while_commits_wait_answers_them_failed() {
    let (mut rig, slots, files) = pool_with_files();
    // Larger than inline, so a read goes to the device.
    let big = vec![b'a'; 4096];
    rig.call(slots[1], write_label(), [files[1], 0, 0, big.len() as u64], &big);
    rig.now += SECOND;
    assert_eq!(rig.grouped(slots[0], 7, write_label(), [files[0], 0, 0, 3], b"new"), Submitted::Parked);
    // Another session's read meets a failed device: the pool is opened again
    // and what was waiting for its checkpoint is gone.
    let generation = rig.service.generation();
    rig.service.fs().unwrap().device_mut().fail_reads = 1;
    assert_eq!(rig.call(slots[1], op::READ, [files[1], 0, 0, 4], &[]).0.status, status::FAILED);
    assert!(rig.service.generation() > generation);
    let flushed = rig.flush();
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0].reply.status, status::FAILED);
    assert_eq!(rig.read(slots[0], files[0]), b"");
}

#[test]
fn the_gap_policy_a_lone_commit_after_idle_is_not_held() {
    let (mut rig, slots, files) = pool_with_files();
    assert_eq!(rig.service.due(), None);
    assert_eq!(rig.grouped(slots[0], 1, write_label(), [files[0], 0, 0, 1], b"a"), Submitted::Parked);
    // The last checkpoint is more than a gap old: due already.
    let due = rig.service.due().unwrap();
    assert!(due <= rig.now, "{due} {}", rig.now);
    rig.flush();
    // A commit within the gap of that checkpoint waits for the gap's end,
    // measured from that checkpoint.
    rig.now += 1_000_000;
    assert_eq!(rig.grouped(slots[1], 2, write_label(), [files[1], 0, 0, 1], b"b"), Submitted::Parked);
    assert_eq!(rig.service.due().unwrap(), rig.now - 1_000_000 + CHECKPOINT_GAP_NS);
    assert_eq!(rig.grouped(slots[2], 3, write_label(), [files[2], 0, 0, 1], b"c"), Submitted::Parked);
    // The same due time for both: they share one checkpoint.
    assert_eq!(rig.service.due().unwrap(), rig.now - 1_000_000 + CHECKPOINT_GAP_NS);
    let sequence = rig.service.fs().unwrap().info().sequence;
    let flushed = rig.flush();
    assert_eq!(flushed.len(), 2);
    assert_eq!(rig.service.fs().unwrap().info().sequence, sequence + 1);
}

#[test]
fn a_closed_session_leaves_its_ticket_to_be_taken_back() {
    let (mut rig, slots, files) = pool_with_files();
    assert_eq!(rig.grouped(slots[0], 11, write_label(), [files[0], 0, 0, 1], b"a"), Submitted::Parked);
    assert_eq!(rig.grouped(slots[1], 12, write_label(), [files[1], 0, 0, 1], b"b"), Submitted::Parked);
    rig.service.close(slots[0]);
    assert_eq!(rig.service.take_orphans(), [11]);
    let flushed = rig.flush();
    assert_eq!(flushed.iter().map(|f| f.ticket).collect::<Vec<_>>(), [12]);
}

#[test]
fn a_create_whose_checkpoint_fails_gives_its_handle_back() {
    let (mut rig, slots, _) = pool_with_files();
    let name = "made";
    assert_eq!(rig.grouped(slots[0], 1, op::CREATE | DURABLE, [ROOT_HANDLE, 0, name.len() as u64, kind::FILE], name.as_bytes()), Submitted::Parked);
    rig.service.fs().unwrap().device_mut().fail_writes_after = Some(0);
    let flushed = rig.flush();
    rig.service.fs().unwrap().device_mut().fail_writes_after = None;
    assert_eq!(flushed[0].reply.status, status::FAILED);
    // The handle the failed create was given is free: the next one gets it.
    let first = rig.call(slots[0], op::LOOKUP, [ROOT_HANDLE, 0, 2, 0], b"f0").0.words[0];
    let (reply, _) = rig.call(slots[0], op::CREATE | DURABLE, [ROOT_HANDLE, 0, 5, kind::FILE], b"again");
    assert_eq!(reply.status, status::OK);
    assert_eq!(reply.words[0], first + 1);
}

#[test]
fn an_evicted_session_leaves_its_parked_call_to_be_answered() {
    let mut rig = Rig::new(MemDevice::new(1024));
    let slots: Vec<usize> = (0..proto::SESSIONS).map(|_| rig.open()).collect();
    let (reply, _) = rig.call(slots[0], op::CREATE | DURABLE, [ROOT_HANDLE, 0, 1, kind::FILE], b"f");
    let file = reply.words[0];
    // The others are used after slot 0, which is then the idlest.
    for &slot in &slots[1..] {
        rig.now += 1;
        rig.call(slot, op::INFO, [0; 4], &[]);
    }
    rig.now += SECOND;
    rig.now += 1;
    assert_eq!(rig.grouped(slots[0], 77, write_label(), [file, 0, 0, 1], b"x"), Submitted::Parked);
    for &slot in &slots[1..] {
        rig.now += 1;
        rig.call(slot, op::INFO, [0; 4], &[]);
    }
    rig.now += 100 * SECOND;
    let opened = rig.service.open(0x1_0000 | u64::from(Rights::ALL.0), proto::VERSION, rig.now).unwrap();
    assert_eq!(opened.slot, slots[0]);
    assert_eq!(rig.service.take_orphans(), [77]);
    assert_eq!(rig.service.parked(), 0);
}

#[test]
fn a_conflict_between_two_sessions_of_one_group() {
    let (mut rig, slots, files) = pool_with_files();
    let mut shared = Vec::new();
    for &slot in &slots {
        shared.push(rig.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, 2, 0], b"f0").0.words[0]);
    }
    let _ = files;
    let (reply, _) = rig.call(slots[0], op::BEGIN, [0; 4], &[]);
    let txn = reply.words[0];
    assert_eq!(rig.call(slots[0], op::WRITE, [shared[0], txn, 0, 1], b"a").0.status, status::OK);
    // The other session's commit of the same file is applied, parked.
    assert_eq!(rig.grouped(slots[1], 1, write_label(), [shared[1], 0, 0, 1], b"b"), Submitted::Parked);
    // Its data is seen before it is durable, and the first transaction conflicts with it.
    assert_eq!(rig.read(slots[2], shared[2]), b"b");
    let Submitted::Done(done) = rig.grouped(slots[0], 2, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]) else { panic!("parked") };
    assert_eq!(done.status, status::CONFLICT);
    assert_eq!(rig.service.parked(), 1);
    let flushed = rig.flush();
    assert_eq!((flushed[0].ticket, flushed[0].reply.status), (1, status::OK));
}

#[test]
fn sync_of_a_pending_commit_under_grouping() {
    let (mut rig, slots, files) = pool_with_files();
    let generation = rig.service.generation();
    assert_eq!(rig.grouped(slots[0], 1, write_label(), [files[0], 0, 0, 1], b"a"), Submitted::Parked);
    let pending = rig.service.fs().unwrap().info().sequence + 1;
    // The commit the checkpoint will write: SYNC waits with it.
    assert_eq!(rig.grouped(slots[1], 2, op::SYNC, [generation, pending, 0, 0], &[]), Submitted::Parked);
    // One that never was: LOST at once.
    let Submitted::Done(lost) = rig.grouped(slots[2], 3, op::SYNC, [generation, pending + 5, 0, 0], &[]) else { panic!("parked") };
    assert_eq!(lost.status, status::LOST);
    let flushed = rig.flush();
    assert_eq!(flushed.len(), 2);
    assert!(flushed.iter().all(|f| f.reply.status == status::OK));
    assert_eq!(flushed[1].reply.words[2], pending);
}

#[test]
fn replies_steps_and_the_gap_are_pure() {
    use nacre_files::service::group::{DRAIN_MAX, REPLY_OBJECTS, Replies, Step, remaining, step};
    let mut pool = Replies::new((1..REPLY_OBJECTS as u64).collect());
    assert!(!pool.exhausted());
    let taken: Vec<u64> = std::iter::from_fn(|| pool.take()).collect();
    assert_eq!(taken.len(), REPLY_OBJECTS - 1);
    assert!(pool.exhausted() && pool.take().is_none());
    pool.give(9);
    assert_eq!(pool.idle(), 1);
    // Nothing parked: receive until the service's own deadline.
    assert_eq!(step(None, 100, 500, 0), Step::Receive { deadline: 500, due: false });
    // Parked, the gap not over: receive until it is.
    assert_eq!(step(Some(300), 100, 500, 0), Step::Receive { deadline: 300, due: false });
    assert_eq!(step(Some(600), 100, 500, 0), Step::Receive { deadline: 500, due: false });
    // Due: take what is queued (do not block), at most DRAIN_MAX, then flush.
    assert_eq!(step(Some(100), 100, 500, 0), Step::Receive { deadline: 0, due: true });
    assert_eq!(step(Some(100), 100, 500, DRAIN_MAX - 1), Step::Receive { deadline: 0, due: true });
    assert_eq!(step(Some(100), 100, 500, DRAIN_MAX), Step::Flush);
    assert_eq!(remaining(100, 300), 200);
    assert_eq!(remaining(300, 300), 0);
    assert_eq!(remaining(400, 300), 0);
}

/// A power cut anywhere in two grouped checkpoints, with every kind of fate
/// for the writes no flush covered: each group is all or none, and the
/// second is never there without the first.
#[test]
fn a_power_cut_in_grouped_checkpoints_leaves_all_or_none() {
    use nacre_fs::device::Fate;
    let (mut rig, slots, files) = pool_with_files();
    let from = rig.service.fs().unwrap().device_mut().log().len();
    for round in 1..=2 {
        for i in 0..K {
            let data = format!("v{round}-{i}");
            assert_eq!(rig.grouped(slots[i], i as u64, write_label(), [files[i], 0, 0, data.len() as u64], data.as_bytes()), Submitted::Parked);
        }
        assert_eq!(rig.flush().len(), K);
        rig.now += SECOND;
    }
    let device = rig.service.fs().unwrap().device_mut().clone();
    let log = device.log();
    let fates = [Fate::Lost, Fate::Kept, Fate::Prefix(1), Fate::Suffix(1), Fate::Mixed(1), Fate::Mixed(2), Fate::Mixed(3), Fate::Mixed(4)];
    let mut seen = [false; 3];
    for upto in from..=log.len() {
        for fate in fates {
            let image = crash_image(device.base(), log, upto, &mut |_| fate);
            let Ok(opened) = Fs::open(MemDevice::from_image(image), OpenOptions::default()) else { panic!("cut {upto} {fate:?} does not open") };
            let mut after = Rig::over(opened);
            let slot = after.open();
            let mut levels = Vec::new();
            for i in 0..K {
                let name = format!("f{i}");
                let (reply, _) = after.call(slot, op::LOOKUP, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
                assert_eq!(reply.status, status::OK);
                let value = after.read(slot, reply.words[0]);
                levels.push(if value == format!("v2-{i}").as_bytes() {
                    2
                } else if value == format!("v1-{i}").as_bytes() {
                    1
                } else {
                    assert_eq!(value, b"", "cut {upto} {fate:?}");
                    0
                });
            }
            assert!(levels.iter().all(|&l| l == levels[0]), "cut {upto} {fate:?}: {levels:?}");
            seen[levels[0]] = true;
            if upto == log.len() && matches!(fate, Fate::Kept | Fate::Lost) {
                assert_eq!(levels[0], 2);
            }
        }
    }
    assert!(seen.iter().all(|&x| x), "the cuts reached every level: {seen:?}");
}

/// A call that is not kept takes no reply object: any number of them leave
/// the pool whole (a taken object that nothing is bound to is lost for good).
#[test]
fn calls_that_are_not_kept_take_no_reply_object() {
    use nacre_files::service::group::{REPLY_OBJECTS, Replies};
    let mut pool = Replies::new((1..REPLY_OBJECTS as u64).collect());
    for _ in 0..3 * REPLY_OBJECTS {
        assert_eq!(pool.take_if(false), None);
    }
    assert_eq!(pool.idle(), REPLY_OBJECTS - 1);
    assert!(pool.take_if(true).is_some());
}

/// Reply objects are made while slots are free beyond what a full set of
/// sessions needs, and given up when the slots run short.
#[test]
fn the_pool_grows_and_shrinks_with_the_free_slots() {
    use nacre_files::service::group::{MAKE_ABOVE, OPEN_SLOTS, REPLY_OBJECTS, Replies, SHRINK_BELOW, slots_fit};
    use nacre_files::proto::SESSIONS;
    let mut pool = Replies::default();
    assert!(!pool.can_take(MAKE_ABOVE), "nothing is made at the margin");
    assert!(pool.can_take(MAKE_ABOVE + 1));
    let mut n = 0;
    while pool.may_make(MAKE_ABOVE + 1) {
        n += 1;
        pool.add(n);
    }
    assert_eq!(n as usize, REPLY_OBJECTS - 1, "never past the most a full set of sessions can park");
    // All bound: none idle, none may be made, and the pool is exhausted.
    let mut bound = vec![];
    while let Some(o) = pool.take() {
        bound.push(o);
    }
    assert!(pool.exhausted() && !pool.can_take(1000));
    // One answered: it is idle again, and can be given up for a slot.
    pool.give(bound.pop().unwrap());
    assert!(pool.can_take(0));
    assert!(pool.give_up().is_some());
    assert!(pool.give_up().is_none());
    pool.forget();
    assert!(pool.may_make(MAKE_ABOVE + 1), "a deleted object may be made again");
    assert!(SHRINK_BELOW >= OPEN_SLOTS);
    assert!(!slots_fit(SESSIONS + OPEN_SLOTS - 1) && slots_fit(SESSIONS + OPEN_SLOTS));
}
