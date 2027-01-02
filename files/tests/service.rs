//! The file service's engine against a device in memory: every request of
//! `docs/filesystem-service.md`, the owner's rules 12p to 12t as a client
//! sees them, the limits, and what a failed pool does.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use nacre_fs::format::TimeKind;
use nacre_fs::{FaultDevice, FormatOptions, Fs, MemDevice, Retention, Rights, Stamp, WallClock};
use nacre_files::proto::{self, BUFFER, DURABLE, HANDLES, ROOT_HANDLE, SESSIONS, kind, mark, op, status};
use nacre_files::service::{Clock, Config, Service};

const SECOND: u64 = 1_000_000_000;
/// Wall seconds when the monotonic clock reads 0.
const EPOCH: i64 = 1_800_000_000;

struct Rig<D: nacre_fs::BlockDevice + Clone> {
    service: Service<D>,
    buffer: Vec<u8>,
    now: u64,
    confirmed: bool,
    /// What is said of the rig's own clock.
    kind: TimeKind,
    /// Some(seconds): the clock is read as the program reads it (`Clock::from_wall`), that many seconds ahead of the rig's time.
    read_ahead: Option<i64>,
}

type Answer = (u32, [u64; 4], Vec<u8>);

impl<D: nacre_fs::BlockDevice + Clone> Rig<D> {
    fn new(device: D) -> Self {
        let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
        let fs = Fs::format(device, options).unwrap();
        Self { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown }
    }

    fn clock(&self) -> Clock {
        let wall = EPOCH + (self.now / SECOND) as i64;
        if let Some(ahead) = self.read_ahead {
            return Clock::from_wall(self.now, [7; 16], Some(wall + ahead), TimeKind::Hand.into());
        }
        Clock {
            time: self.kind.into(),
            monotonic: self.now,
            wall: if self.confirmed { WallClock::Confirmed(wall) } else { WallClock::Unconfirmed },
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: Some(wall) },
        }
    }

    fn open(&mut self, rights: Rights) -> Result<usize, u32> {
        self.service.open(0x1_0000 | u64::from(rights.0), proto::VERSION, self.now).map(|opened| opened.slot)
    }

    /// One request, as the program makes it: the bytes in, the answer's
    /// bytes out. Time moves a second.
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> Answer {
        self.now += SECOND;
        self.buffer.fill(0xee);
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = self.clock();
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, self.buffer[..reply.out].to_vec())
    }

    fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> ([u64; 4], Vec<u8>) {
        let (status, words, out) = self.call(slot, label, words, input);
        assert_eq!(status, status::OK, "operation {label:#x}");
        (words, out)
    }

    fn create(&mut self, slot: usize, dir: u64, name: &str, what: u64) -> u64 {
        self.ok(slot, op::CREATE | DURABLE, [dir, 0, name.len() as u64, what], name.as_bytes()).0[0]
    }

    fn lookup(&mut self, slot: usize, dir: u64, path: &str) -> Result<u64, u32> {
        match self.call(slot, op::LOOKUP, [dir, 0, path.len() as u64, 0], path.as_bytes()) {
            (status::OK, words, _) => Ok(words[0]),
            (status, ..) => Err(status),
        }
    }

    fn write(&mut self, slot: usize, file: u64, offset: u64, data: &[u8]) -> [u64; 4] {
        self.ok(slot, op::WRITE | DURABLE, [file, 0, offset, data.len() as u64], data).0
    }

    fn read(&mut self, slot: usize, file: u64, offset: u64, length: u64) -> Result<Vec<u8>, u32> {
        match self.call(slot, op::READ, [file, 0, offset, length], &[]) {
            (status::OK, _, out) => Ok(out),
            (status, ..) => Err(status),
        }
    }

    fn names(&mut self, slot: usize, dir: u64) -> Vec<(u64, String)> {
        let (words, out) = self.ok(slot, op::LIST, [dir, 0, 0, 0], &[]);
        let mut names = Vec::new();
        let mut at = 0;
        while at < out.len() {
            let length = out[at + 1] as usize;
            names.push((u64::from(out[at]), String::from_utf8(out[at + 2..at + 2 + length].to_vec()).unwrap()));
            at += 2 + length;
        }
        assert_eq!(words[0] as usize, names.len());
        names
    }

    fn sound(&mut self) {
        let fs = self.service.fs().unwrap();
        fs.checkpoint().unwrap();
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:#?}", report.errors);
    }
}

fn rig() -> Rig<MemDevice> {
    Rig::new(MemDevice::new(1024))
}

#[test]
fn files_and_folders() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let (words, _) = rig.ok(s, op::INFO, [0; 4], &[]);
    assert_eq!((words[0], words[3] & proto::flag::EXPERIMENTAL), (1, proto::flag::EXPERIMENTAL));

    let docs = rig.create(s, ROOT_HANDLE, "docs", kind::DIR);
    let note = rig.create(s, docs, "note", kind::FILE);
    let landed = rig.write(s, note, 0, b"hello, file service");
    assert_eq!(landed[3], 1, "the generation goes with the commit");
    assert_eq!(rig.read(s, note, 7, 100).unwrap(), b"file service");
    let (words, _) = rig.ok(s, op::APPEND, [note, 0, 0, 1], b"!");
    assert_eq!(words[0], 19);
    let (words, _) = rig.ok(s, op::STAT, [note, 0, 0, 0], &[]);
    assert_eq!((words[0], words[1] & 0xff, words[1] >> 32), (20, kind::FILE, 1));
    rig.ok(s, op::TRUNCATE, [note, 0, 5, 0], &[]);
    assert_eq!(rig.read(s, note, 0, 100).unwrap(), b"hello");

    // A path is walked downward from a handle, and nowhere else.
    let found = rig.lookup(s, ROOT_HANDLE, "docs/note").unwrap();
    assert_eq!(rig.read(s, found, 0, 5).unwrap(), b"hello");
    assert_eq!(rig.lookup(s, docs, "../docs"), Err(status::BAD_NAME));
    assert_eq!(rig.lookup(s, ROOT_HANDLE, "docs/none"), Err(status::NOT_FOUND));
    assert_eq!(rig.lookup(s, note, "x"), Err(status::NOT_DIR));

    // Rename within a folder and across two; the handle follows the file.
    rig.ok(s, op::RENAME, [docs, 0, docs, 4 | 5 << 32], b"notefinal");
    rig.ok(s, op::RENAME | DURABLE, [docs, 0, ROOT_HANDLE, 5 | 3 << 32], b"finaltop");
    assert_eq!(rig.names(s, ROOT_HANDLE), [(kind::DIR, "docs".into()), (kind::FILE, "top".into())]);
    assert!(rig.names(s, docs).is_empty());
    assert_eq!(rig.read(s, note, 0, 5).unwrap(), b"hello");
    let (status, ..) = rig.call(s, op::RENAME, [ROOT_HANDLE, 0, docs, 3 | 4 << 32], b"nonenope");
    assert_eq!(status, status::NOT_FOUND);

    // A listing goes on from a name.
    for n in 0..5 {
        rig.create(s, docs, &format!("f{n}"), kind::FILE);
        let again = rig.lookup(s, docs, &format!("f{n}")).unwrap();
        rig.ok(s, op::RELEASE, [again, 0, 0, 0], &[]);
    }
    let (words, out) = rig.ok(s, op::LIST, [docs, 0, 2, 0], b"f2");
    assert_eq!((words[0], &out[2..4]), (2, &b"f3"[..]));

    // Remove: a folder must be empty.
    let (status, ..) = rig.call(s, op::REMOVE, [ROOT_HANDLE, 0, 4, 0], b"docs");
    assert_eq!(status, status::NOT_EMPTY);
    rig.ok(s, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 3, 0], b"top");
    assert_eq!(rig.lookup(s, ROOT_HANDLE, "top"), Err(status::NOT_FOUND));
    rig.sound();
}

#[test]
fn history_follows_the_file_and_a_folder_shows_what_it_held() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let private = rig.create(s, ROOT_HANDLE, "private", kind::DIR);
    let shared = rig.create(s, ROOT_HANDLE, "shared", kind::DIR);
    let draft = rig.create(s, private, "draft", kind::FILE);
    let first = rig.write(s, draft, 0, b"first words")[2];
    let between = EPOCH + (rig.now / SECOND) as i64;
    rig.now += 10 * SECOND;
    let second = rig.write(s, draft, 0, b"second text")[2];
    assert!(second > first);
    rig.ok(s, op::RENAME | DURABLE, [private, 0, shared, 5 | 5 << 32], b"draftfinal");

    // 12s.1: the file's handle shows all of its versions, wherever it was.
    let found = rig.lookup(s, shared, "final").unwrap();
    let (words, out) = rig.ok(s, op::VERSIONS, [found, 0, 0, 0], &[]);
    assert!(words[0] >= 2);
    let commits: Vec<u64> = out.chunks(proto::VERSION_BYTES).map(|v| u64::from_le_bytes(v[8..16].try_into().unwrap())).collect();
    assert!(commits.windows(2).all(|pair| pair[0] > pair[1]));
    let (words, _) = rig.ok(s, op::OPEN_AT, [found, first, 0, 0], &[]);
    assert_eq!(rig.read(s, words[0], 0, 100).unwrap(), b"first words");
    let historical = words[0];
    let (_, snapshot) = rig.ok(s, op::MAP_VERSION, [historical, 0, 6, 64], &[]);
    assert_eq!(snapshot, b"words");
    for (request, error) in [
        ([found, 0, 0, 1], status::INVALID),
        ([historical, 0, 0, 0], status::INVALID),
        ([historical, 1, 0, 1], status::INVALID),
        ([historical, 0, u64::MAX, 1], status::INVALID),
        ([historical, 0, 0, proto::BUFFER as u64 + 1], status::TOO_LARGE),
    ] {
        assert_eq!(rig.call(s, op::MAP_VERSION, request, &[]).0, error);
    }
    // The past cannot be written.
    let (status, ..) = rig.call(s, op::WRITE, [words[0], 0, 0, 1], b"x");
    assert_eq!(status, status::DENIED);

    // 12s.2: a folder as of a commit lists what it had then.
    let (words, _) = rig.ok(s, op::OPEN_AT, [shared, first, 0, 0], &[]);
    assert!(rig.names(s, words[0]).is_empty());
    let (words, _) = rig.ok(s, op::OPEN_AT, [private, first, 0, 0], &[]);
    assert_eq!(rig.names(s, words[0]), [(kind::FILE, "draft".into())]);
    assert!(rig.names(s, private).is_empty());
    // By time: the newest commit made at or before it.
    let (words, _) = rig.ok(s, op::AT_TIME, [ROOT_HANDLE, between as u64, 0, 0], &[]);
    assert_eq!(words[0], first);
    let (words, _) = rig.ok(s, op::AT_TIME, [ROOT_HANDLE, 5, 0, 0], &[]);
    assert_eq!(words[0], 0);

    let mapper = rig.open(Rights::ALL.without(Rights::READ)).unwrap();
    let file = rig.lookup(mapper, ROOT_HANDLE, "shared/final").unwrap();
    let (old, _) = rig.ok(mapper, op::OPEN_AT, [file, first, 0, 0], &[]);
    assert_eq!(rig.read(mapper, old[0], 0, 5), Err(status::DENIED));
    let (_, bytes) = rig.ok(mapper, op::MAP_VERSION, [old[0], 0, 6, proto::BUFFER as u64], &[]);
    assert_eq!(bytes, b"words");
    assert!(rig.ok(mapper, op::MAP_VERSION, [old[0], 0, 11, 1], &[]).1.is_empty());

    let read_only = rig.open(Rights::ALL.without(Rights::MAP)).unwrap();
    let file = rig.lookup(read_only, ROOT_HANDLE, "shared/final").unwrap();
    let (old, _) = rig.ok(read_only, op::OPEN_AT, [file, first, 0, 0], &[]);
    assert_eq!(rig.read(read_only, old[0], 0, 5).unwrap(), b"first");
    assert_eq!(rig.call(read_only, op::MAP_VERSION, [old[0], 0, 0, 5], &[]).0, status::DENIED);

    // The right to history can be withheld from a grant, and then none of
    // this answers.
    let plain = rig.open(Rights::ALL.without(Rights::HISTORY)).unwrap();
    let theirs = rig.lookup(plain, ROOT_HANDLE, "shared/final").unwrap();
    assert_eq!(rig.read(plain, theirs, 0, 6).unwrap(), b"second");
    for (label, words) in [(op::VERSIONS, [theirs, 0, 0, 0]), (op::OPEN_AT, [theirs, first, 0, 0]), (op::AT_TIME, [theirs, 0, 0, 0])] {
        assert_eq!(rig.call(plain, label, words, &[]).0, status::DENIED);
    }
    // A commit that is not kept.
    assert_eq!(rig.call(s, op::OPEN_AT, [found, 9999, 0, 0], &[]).0, status::NOT_FOUND);
    rig.sound();
}

#[test]
fn a_file_removed_while_another_program_has_it_open() {
    let mut rig = rig();
    let (a, b) = (rig.open(Rights::ALL).unwrap(), rig.open(Rights::ALL).unwrap());
    let file = rig.create(a, ROOT_HANDLE, "report", kind::FILE);
    let kept = rig.write(a, file, 0, b"what it said")[2];
    let theirs = rig.lookup(b, ROOT_HANDLE, "report").unwrap();
    rig.ok(b, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 6, 0], b"report");

    // 12t: the next read or write says so.
    assert_eq!(rig.read(a, file, 0, 10), Err(status::REMOVED));
    for (label, words, input) in [
        (op::WRITE, [file, 0, 0, 1], &b"x"[..]),
        (op::APPEND, [file, 0, 0, 1], b"x"),
        (op::TRUNCATE, [file, 0, 0, 0], b""),
        (op::STAT, [file, 0, 0, 0], b""),
        (op::SET_NEVER_PURGE, [file, 0, 1, 0], b""),
    ] {
        assert_eq!(rig.call(a, label, words, input).0, status::REMOVED, "operation {label}");
    }
    assert_eq!(rig.read(b, theirs, 0, 10), Err(status::REMOVED));
    // History keeps the old version, for the holder of the handle.
    let (words, _) = rig.ok(a, op::VERSIONS, [file, 0, 0, 0], &[]);
    assert!(words[0] >= 1);
    let (words, _) = rig.ok(a, op::OPEN_AT, [file, kept, 0, 0], &[]);
    assert_eq!(rig.read(a, words[0], 0, 100).unwrap(), b"what it said");
    // A folder removed under a handle, and a name made in it.
    let dir = rig.create(a, ROOT_HANDLE, "d", kind::DIR);
    rig.ok(b, op::REMOVE, [ROOT_HANDLE, 0, 1, 0], b"d");
    assert_eq!(rig.call(a, op::CREATE, [dir, 0, 1, kind::FILE], b"x").0, status::REMOVED);
    assert_eq!(rig.call(a, op::LIST, [dir, 0, 0, 0], &[]).0, status::REMOVED);
    // A new file of the same name is another file.
    rig.create(b, ROOT_HANDLE, "report", kind::FILE);
    assert_eq!(rig.read(a, file, 0, 10), Err(status::REMOVED));
    rig.sound();
}

#[test]
fn marked_files() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let log = rig.create(s, ROOT_HANDLE, "log", kind::FILE | mark::NO_HISTORY << 8 | 12 << 16);
    let deed = rig.create(s, ROOT_HANDLE, "deed", kind::FILE | mark::NEVER_PURGE << 8);
    let first = rig.write(s, log, 0, b"line one")[2];
    rig.write(s, deed, 0, b"the first deed");
    rig.write(s, log, 0, b"line two");
    rig.write(s, deed, 0, b"the later deed");
    // The newest commit that holds the deed's first version: the one made
    // for the log, in which the deed did not change.
    let (_, versions) = rig.ok(s, op::VERSIONS, [deed, 0, 0, 0], &[]);
    let deeded = u64::from_le_bytes(versions[proto::VERSION_BYTES + 8..proto::VERSION_BYTES + 16].try_into().unwrap());
    let (words, _) = rig.ok(s, op::STAT, [log, 0, 0, 0], &[]);
    assert_eq!((words[1] >> 8) & 0xff, mark::NO_HISTORY);

    // No history: the folder of then still names it; its content says why
    // it cannot be read, and is never taken for damage.
    let (then, _) = rig.ok(s, op::OPEN_AT, [ROOT_HANDLE, first, 0, 0], &[]);
    assert!(rig.names(s, then[0]).contains(&(kind::FILE, "log".into())));
    let old = rig.lookup(s, then[0], "log").unwrap();
    assert_eq!(rig.read(s, old, 0, 8), Err(status::NO_HISTORY));
    assert_eq!(rig.call(s, op::MAP_VERSION, [old, 0, 0, 8], &[]).0, status::NO_HISTORY);
    assert_eq!(rig.call(s, op::OPEN_AT, [log, first, 0, 0], &[]).0, status::NO_HISTORY);
    let (words, _) = rig.ok(s, op::VERSIONS, [log, 0, 0, 0], &[]);
    assert_eq!(words[0], 1);
    assert_eq!(rig.read(s, log, 0, 8).unwrap(), b"line two");

    // Never purge: its commit is not given up, by name or by retention with
    // a clock a hundred years on; and the old version reads.
    let (words, out) = rig.ok(s, op::COMMITS, [ROOT_HANDLE, 0, 0, 0], &[]);
    assert_eq!(out.len(), words[0] as usize * proto::COMMIT_BYTES);
    let before = words[0];
    rig.now += 100 * 365 * 86400 * SECOND;
    let mut dropped = 0;
    for _ in 0..40 {
        let (words, _) = rig.ok(s, op::RETAIN, [ROOT_HANDLE, 50, 0, 0], &[]);
        assert_eq!(words[2], 0);
        dropped += words[0];
        if words[0] == 0 {
            assert!(words[1] >= 1, "the deed's commit is left, and said to be");
            break;
        }
    }
    assert!(dropped > 0 && dropped < before);
    let (words, _) = rig.ok(s, op::OPEN_AT, [deed, deeded, 0, 0], &[]);
    assert_eq!(rig.read(s, words[0], 0, 100).unwrap(), b"the first deed");
    assert_eq!(rig.service.fs().unwrap().drop_commit(deeded), Err(nacre_fs::Error::NeverPurge));

    // 12r: nobody vouches for the clock, nothing goes by age.
    rig.confirmed = false;
    let more = rig.write(s, deed, 20, b"x")[2];
    rig.write(s, log, 0, b"line 3");
    rig.now += 100 * 365 * 86400 * SECOND;
    let (words, _) = rig.ok(s, op::RETAIN, [ROOT_HANDLE, 100, 0, 0], &[]);
    assert_eq!((words[0], words[2]), (0, 1));
    assert!(rig.service.fs().unwrap().commit_info(more).is_ok());
    // The mark is set with WRITE and cleared with WRITE and HISTORY.
    let plain = rig.open(Rights::ALL.without(Rights::HISTORY)).unwrap();
    let theirs = rig.lookup(plain, ROOT_HANDLE, "deed").unwrap();
    assert_eq!(rig.call(plain, op::SET_NEVER_PURGE, [theirs, 0, 0, 0], &[]).0, status::DENIED);
    let writer = rig.open(Rights::ALL.without(Rights::ADMIN)).unwrap();
    rig.ok(s, op::SET_NEVER_PURGE, [deed, 0, 0, 0], &[]);
    // Volume-wide requests need the root folder with ADMIN (F-12).
    assert_eq!(rig.call(writer, op::COMMITS, [ROOT_HANDLE, 0, 0, 0], &[]).0, status::DENIED);
    assert_eq!(rig.call(writer, op::RETAIN, [ROOT_HANDLE, 10, 0, 0], &[]).0, status::DENIED);
    let sub = rig.create(s, ROOT_HANDLE, "sub", kind::DIR);
    assert_eq!(rig.call(s, op::COMMITS, [sub, 0, 0, 0], &[]).0, status::DENIED);
    assert_eq!(rig.call(s, op::RETAIN, [ROOT_HANDLE, 0, 0, 0], &[]).0, status::INVALID);
    rig.sound();
}

#[test]
fn transactions() {
    let mut rig = rig();
    let (a, b) = (rig.open(Rights::ALL).unwrap(), rig.open(Rights::ALL).unwrap());
    let file = rig.create(a, ROOT_HANDLE, "ledger", kind::FILE);
    rig.write(a, file, 0, b"balance 10");
    let theirs = rig.lookup(b, ROOT_HANDLE, "ledger").unwrap();

    // All or nothing, and unseen until the commit.
    let (words, _) = rig.ok(a, op::BEGIN, [0; 4], &[]);
    let t = words[0];
    rig.ok(a, op::WRITE, [file, t, 8, 2], b"25");
    let (made, _) = rig.ok(a, op::CREATE, [ROOT_HANDLE, t, 5, kind::FILE], b"audit");
    assert_eq!(rig.read(b, theirs, 0, 100).unwrap(), b"balance 10");
    assert_eq!(rig.lookup(b, ROOT_HANDLE, "audit"), Err(status::NOT_FOUND));
    let (status, _, seen) = rig.call(a, op::READ, [file, t, 0, 100], &[]);
    assert_eq!((status, &seen[..]), (status::OK, &b"balance 25"[..]));
    let (words, id) = rig.ok(a, op::COMMIT | DURABLE, [t, 0, 0, 0], &[]);
    assert_eq!((id.len(), words[3]), (proto::ID_BYTES, 1));
    let commit = rig.service.fs().unwrap().commit_info(words[2]).unwrap();
    assert_eq!(id, commit.id[..proto::ID_BYTES]);
    assert_eq!(rig.read(b, theirs, 0, 100).unwrap(), b"balance 25");
    assert!(rig.lookup(b, ROOT_HANDLE, "audit").is_ok());
    assert_eq!(rig.call(a, op::STAT, [made[0], 0, 0, 0], &[]).0, status::OK);
    // A transaction's number is not used again.
    assert_eq!(rig.call(a, op::COMMIT, [t, 0, 0, 0], &[]).0, status::ABORTED);
    assert_eq!(rig.call(a, op::WRITE, [file, t, 0, 1], b"x").0, status::ABORTED);

    // Aborted: nothing of it is there, and a handle made in it names nothing.
    let (words, _) = rig.ok(a, op::BEGIN, [0; 4], &[]);
    let t = words[0];
    let (ghost, _) = rig.ok(a, op::CREATE, [ROOT_HANDLE, t, 5, kind::FILE], b"ghost");
    rig.ok(a, op::ABORT, [t, 0, 0, 0], &[]);
    assert_eq!(rig.lookup(a, ROOT_HANDLE, "ghost"), Err(status::NOT_FOUND));
    assert_eq!(rig.read(a, ghost[0], 0, 1), Err(status::REMOVED));

    // Two transactions on one file: the second to commit is refused. A
    // request outside a transaction never is (F-21).
    let (first, _) = rig.ok(a, op::BEGIN, [0; 4], &[]);
    let (second, _) = rig.ok(b, op::BEGIN, [0; 4], &[]);
    rig.ok(a, op::APPEND, [file, first[0], 0, 1], b"a");
    rig.ok(b, op::APPEND, [theirs, second[0], 0, 1], b"b");
    rig.ok(a, op::COMMIT, [first[0], 0, 0, 0], &[]);
    assert_eq!(rig.call(b, op::COMMIT, [second[0], 0, 0, 0], &[]).0, status::CONFLICT);
    rig.ok(b, op::APPEND, [theirs, 0, 0, 1], b"b");
    assert_eq!(rig.read(a, file, 0, 100).unwrap(), b"balance 25ab");

    // An atomic commit is durable once SYNC says so.
    let landed = rig.ok(a, op::WRITE, [file, 0, 0, 1], b"B").0;
    let (synced, _) = rig.ok(a, op::SYNC, [landed[3], landed[2], 0, 0], &[]);
    assert!(synced[2] >= landed[2]);
    assert_eq!(rig.call(a, op::SYNC, [landed[3] + 1, landed[2], 0, 0], &[]).0, status::LOST);
    // The generation is current and the commit is not in the pool.
    assert_eq!(rig.call(a, op::SYNC, [landed[3], landed[2].saturating_add(1_000), 0, 0], &[]).0, status::LOST);
    assert_eq!(rig.ok(a, op::SYNC, [0, 0, 0, 0], &[]).0[3], landed[3]);

    // Limits: transactions a session, and what one may hold (F-19).
    let (one, _) = rig.ok(a, op::BEGIN, [0; 4], &[]);
    let (two, _) = rig.ok(a, op::BEGIN, [0; 4], &[]);
    assert_eq!(rig.call(a, op::BEGIN, [0; 4], &[]).0, status::FULL);
    let chunk = vec![7u8; BUFFER];
    let mut refused = None;
    for n in 0..64u64 {
        // One burst. Each `call` moves the clock a second, and a request
        // aborts a transaction that is 30 seconds old.
        rig.now = rig.now.saturating_sub(SECOND);
        let (status, ..) = rig.call(a, op::WRITE, [file, one[0], n * BUFFER as u64, BUFFER as u64], &chunk);
        if status != status::OK {
            refused = Some((n, status));
            break;
        }
    }
    let (n, status) = refused.expect("a transaction without end was let grow");
    assert_eq!(status, status::FULL);
    assert!(n * BUFFER as u64 <= proto::TXN_BYTES);
    assert_eq!(rig.call(a, op::COMMIT, [one[0], 0, 0, 0], &[]).0, status::ABORTED);
    assert_eq!(rig.read(a, file, 0, 100).unwrap(), b"Balance 25ab");

    // One left open too long is aborted; so is one whose session closes,
    // as when its program ends in the middle.
    rig.ok(a, op::WRITE, [file, two[0], 0, 1], b"Z");
    rig.now += Config::F3.txn_age;
    // The request aborts it. The test does not call `tick`.
    assert_eq!(rig.call(a, op::COMMIT, [two[0], 0, 0, 0], &[]).0, status::ABORTED);
    let (open, _) = rig.ok(b, op::BEGIN, [0; 4], &[]);
    rig.ok(b, op::WRITE, [theirs, open[0], 0, 1], b"Q");
    rig.service.close(b);
    assert_eq!(rig.read(a, file, 0, 100).unwrap(), b"Balance 25ab");
    assert_eq!(rig.call(b, op::INFO, [0; 4], &[]).0, status::NO_SESSION);
    rig.sound();
}

#[test]
fn sessions_and_grants() {
    let mut rig = rig();
    // No grant, a session's own badge, a version from the future.
    assert_eq!(rig.service.open(0, proto::VERSION, 0).err(), Some(status::DENIED));
    assert_eq!(rig.service.open(proto::SESSION_BADGE | 5, proto::VERSION, 0).err(), Some(status::DENIED));
    assert_eq!(rig.service.open(0x7ff, proto::VERSION + 1, 0).err(), Some(status::VERSION));

    let mut badges = Vec::new();
    for n in 0..SESSIONS {
        let opened = rig.service.open(0x7ff, proto::VERSION, rig.now).unwrap();
        assert_eq!((opened.slot, opened.words[0], opened.words[3]), (n, BUFFER as u64, HANDLES as u64));
        assert_eq!(rig.service.session_of(opened.badge), Some(n));
        badges.push(opened.badge);
    }
    // Every place taken, and nobody idle: refused, and nothing is lost.
    assert_eq!(rig.open(Rights::ALL).err(), Some(status::FULL));
    assert_eq!(rig.service.sessions(), SESSIONS);
    // A place given up is taken again, under a badge never used before.
    assert_eq!(rig.call(3, op::CLOSE, [0; 4], &[]).0, status::OK);
    assert_eq!(rig.service.session_of(badges[3]), None);
    let again = rig.service.open(0x7ff, proto::VERSION, rig.now).unwrap();
    assert_eq!(again.slot, 3);
    assert!(!badges.contains(&again.badge));
    assert_eq!(rig.service.session_of(badges[3]), None);
    assert_eq!(rig.service.session_of(badges[3] & !proto::SESSION_BADGE), None);
    // Full again. A session unused for the idle time gives up its place to
    // a newcomer, the one unused for longest; one in use does not.
    for slot in 0..SESSIONS {
        if slot != 5 {
            rig.now = 40 * SECOND + Config::F3.idle;
            let clock = rig.clock();
            let mut buffer = vec![0; BUFFER];
            assert_eq!(rig.service.request(slot, op::INFO, [0; 4], &mut buffer, &clock).status, status::OK);
        }
    }
    rig.now += SECOND;
    assert_eq!(rig.open(Rights::ALL), Ok(5));
    assert_eq!(rig.service.session_of(badges[5]), None);
    assert_eq!(rig.open(Rights::ALL).err(), Some(status::FULL));

    // What a grant lacks no request gets back.
    rig.service.close(0);
    let reader = rig.open(Rights::READ.with(Rights::LOOKUP).with(Rights::LIST)).unwrap();
    assert_eq!(rig.call(reader, op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE], b"x").0, status::DENIED);
    assert_eq!(rig.call(reader, op::REMOVE, [ROOT_HANDLE, 0, 1, 0], b"x").0, status::DENIED);
    assert!(rig.names(reader, ROOT_HANDLE).is_empty());

    // Handles are counted; the root's cannot be given up.
    let s = 1;
    rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    let mut held = 2;
    loop {
        match rig.lookup(s, ROOT_HANDLE, "f") {
            Ok(_) => held += 1,
            Err(status) => {
                assert_eq!(status, status::FULL);
                break;
            }
        }
    }
    assert_eq!(held, HANDLES);
    assert_eq!(rig.call(s, op::CREATE, [ROOT_HANDLE, 0, 1, kind::FILE], b"g").0, status::FULL);
    assert_eq!(rig.call(s, op::RELEASE, [ROOT_HANDLE, 0, 0, 0], &[]).0, status::INVALID);
    rig.ok(s, op::RELEASE, [5, 0, 0, 0], &[]);
    assert_eq!(rig.call(s, op::RELEASE, [5, 0, 0, 0], &[]).0, status::BAD_HANDLE);
    // The create that was refused for want of a handle made nothing.
    assert_eq!(rig.lookup(s, ROOT_HANDLE, "g"), Err(status::NOT_FOUND));
    for handle in [0, 5, 99, u64::MAX] {
        assert_eq!(rig.read(s, handle, 0, 1), Err(status::BAD_HANDLE));
    }
    rig.sound();
}

/// Requests nobody would write: none ends the service, changes another
/// session's view of its own handles, or leaves the pool unsound.
#[test]
fn malformed_requests() {
    let mut rig = rig();
    let (s, other) = (rig.open(Rights::ALL).unwrap(), rig.open(Rights::ALL).unwrap());
    let dir = rig.create(s, ROOT_HANDLE, "d", kind::DIR);
    let file = rig.create(s, dir, "f", kind::FILE);
    rig.write(s, file, 0, &vec![3u8; 9000]);
    let safe = rig.create(other, ROOT_HANDLE, "safe", kind::FILE);
    rig.write(other, safe, 0, b"untouched by the other session's handles");

    assert_eq!(rig.call(s, 200, [0; 4], &[]).0, status::UNSUPPORTED);
    assert_eq!(rig.call(s, op::OPEN, [1, 0, 0, 0], &[]).0, status::UNSUPPORTED);
    assert_eq!(rig.call(s, op::WRITE, [file, 0, 0, BUFFER as u64 + 1], &[]).0, status::TOO_LARGE);
    assert_eq!(rig.call(s, op::RENAME, [dir, 0, dir, u64::MAX], &[]).0, status::TOO_LARGE);
    assert_eq!(rig.call(s, op::LOOKUP, [dir, 0, 2, 0], &[0xff, 0xfe]).0, status::BAD_NAME);
    assert_eq!(rig.call(s, op::CREATE, [dir, 0, 1, 9], b"x").0, status::INVALID);
    assert_eq!(rig.call(s, op::CREATE, [dir, 0, 1, kind::FILE | 4 << 8], b"x").0, status::INVALID);
    assert_eq!(rig.call(s, op::CREATE, [dir, 0, 1, kind::FILE | 40 << 16], b"x").0, status::INVALID);
    assert_eq!(rig.call(s, op::CREATE, [dir, 0, 1, kind::DIR | mark::NO_HISTORY << 8], b"x").0, status::INVALID);
    assert_eq!(rig.call(s, op::WRITE, [file, 0, u64::MAX, 1], b"x").0, status::TOO_LARGE);
    assert_eq!(rig.call(s, op::READ, [file, 0, u64::MAX, u64::MAX], &[]), (status::OK, [0; 4], vec![]));
    assert_eq!(rig.read(s, file, 0, u64::MAX).unwrap().len(), 9000);
    let mut short = vec![0u8; 10];
    let clock = rig.clock();
    assert_eq!(rig.service.request(s, op::INFO, [0; 4], &mut short, &clock).status, status::INVALID);
    assert_eq!(rig.service.request(99, op::INFO, [0; 4], &mut rig.buffer, &clock).status, status::NO_SESSION);

    // Random words, labels and bytes.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut answered = [0u32; 32];
    for round in 0..30_000 {
        let label = (next() % 28) as u32 | if next() % 4 == 0 { DURABLE } else { 0 };
        let small = |n: u64| match n % 8 {
            0 => n >> 8,
            1..=4 => (n >> 8) % 8,
            5 => (n >> 8) % 70_000,
            _ => (n >> 8) % 300,
        };
        let words = [small(next()), small(next()) % 4, small(next()), small(next())];
        let names: [&[u8]; 6] = [b"d", b"f", b"dx", b"safe", b"d/f", b"new"];
        let name = names[(next() % 6) as usize];
        let mut input = vec![0u8; 64];
        input[..name.len()].copy_from_slice(name);
        if label & proto::OP_MASK == op::CLOSE {
            continue;
        }
        // Time stands still: every place and transaction stays as it is.
        rig.now -= SECOND;
        let (status, ..) = rig.call(s, label, words, &input);
        answered[status as usize] += 1;
        if round % 5000 == 0 {
            rig.sound();
        }
    }
    assert!(answered[status::OK as usize] > 1000 && answered[status::BAD_HANDLE as usize] > 100, "{answered:?}");
    assert_eq!(rig.call(s, op::INFO, [0; 4], &[]).0, status::OK);
    // The other session is served as before (its file may be gone: the
    // first session's grant reaches every name).
    assert_eq!(rig.call(other, op::INFO, [0; 4], &[]).0, status::OK);
    assert!(matches!(rig.read(other, safe, 0, 100), Ok(_) | Err(status::REMOVED)));
    rig.sound();
    let scrub = rig.service.fs().unwrap().scrub().unwrap();
    assert!(scrub.errors.is_empty(), "{:?}", scrub.errors);
}

/// F-20: a pool that fails is opened again in place, once; then read-only.
#[test]
fn a_pool_that_fails() {
    let mut rig = Rig::new(FaultDevice::new(1024));
    let (s, other) = (rig.open(Rights::ALL).unwrap(), rig.open(Rights::ALL).unwrap());
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    rig.write(s, file, 0, b"durable");
    let (open, _) = rig.ok(other, op::BEGIN, [0; 4], &[]);
    // Acknowledged, and not yet on the device.
    let pending = rig.ok(s, op::WRITE, [file, 0, 0, 7], b"pending").0;
    assert_eq!(rig.read(s, file, 0, 7).unwrap(), b"pending");

    rig.service.fs().unwrap().device_mut().fail_writes_after = Some(0);
    assert_eq!(rig.call(s, op::APPEND | DURABLE, [file, 0, 0, 1], b"!").0, status::FAILED);
    rig.service.fs().unwrap().device_mut().fail_writes_after = None;
    // Opened again: a new generation, sessions and handles as they were,
    // open transactions aborted, the last durable state, and SYNC of the
    // lost commit says it is lost.
    let (words, _) = rig.ok(s, op::INFO, [0; 4], &[]);
    assert_eq!(words[0], 2);
    assert_eq!(rig.read(s, file, 0, 100).unwrap(), b"durable");
    assert_eq!(rig.call(s, op::SYNC, [pending[3], pending[2], 0, 0], &[]).0, status::LOST);
    assert_eq!(rig.call(other, op::COMMIT, [open[0], 0, 0, 0], &[]).0, status::ABORTED);
    // It takes writes, and a checkpoint that succeeds proves it.
    assert_eq!(rig.write(s, file, 0, b"written")[3], 2);

    // A second failure with no checkpoint between the two reopenings:
    // read-only until the service is started again.
    rig.service.fs().unwrap().device_mut().fail_writes_after = Some(0);
    assert_eq!(rig.call(s, op::APPEND | DURABLE, [file, 0, 0, 1], b"!").0, status::FAILED);
    assert_eq!(rig.call(s, op::APPEND | DURABLE, [file, 0, 0, 1], b"!").0, status::FAILED);
    rig.service.fs().unwrap().device_mut().fail_writes_after = None;
    let (words, _) = rig.ok(s, op::INFO, [0; 4], &[]);
    assert_eq!((words[0], words[3] & proto::flag::READ_ONLY), (4, proto::flag::READ_ONLY));
    assert_eq!(rig.read(s, file, 0, 100).unwrap(), b"written");
    assert_eq!(rig.call(s, op::WRITE, [file, 0, 0, 1], b"x").0, status::READ_ONLY);
    assert_eq!(rig.open(Rights::ALL).map(|_| ()), Ok(()));
}

/// What `off` asks (`docs/terminal.md`): a `SYNC` that names the first generation of
/// the first instance. One that names none answers for the pool as it is now, and
/// each of the four tests below shows it say `OK`, or `READ_ONLY`, of a pool that
/// dropped what it had accepted.
fn finish<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize) -> u32 {
    rig.call(slot, op::SYNC, [nacre_files::attach::first_generation(0), 0, 0, 0], &[]).0
}

fn unnamed<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize) -> u32 {
    rig.call(slot, op::SYNC, [0; 4], &[]).0
}

/// A pool with a change that was accepted and is not durable.
fn pending() -> (Rig<FaultDevice>, usize, u64) {
    let mut rig = Rig::new(FaultDevice::new(1024));
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    rig.write(s, file, 0, b"durable");
    assert_eq!(finish(&mut rig, s), status::OK);
    rig.ok(s, op::WRITE, [file, 0, 0, 7], b"pending");
    (rig, s, file)
}

/// 1: a checkpoint that nobody asked for fails, before the first question.
#[test]
fn a_finish_after_a_failed_background_checkpoint_is_lost() {
    let (mut rig, s, file) = pending();
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    rig.now += 6 * SECOND;
    let clock = rig.clock();
    rig.service.tick(&clock);
    rig.service.fs().unwrap().device_mut().fail_flushes_after = None;
    assert_eq!(unnamed(&mut rig, s), status::OK);
    assert_eq!(finish(&mut rig, s), status::LOST);
    // It stays so, whatever succeeds later.
    rig.write(s, file, 0, b"written");
    assert_eq!(finish(&mut rig, s), status::LOST);
}

/// 2: a new driver, and a new instance of the service.
#[test]
fn a_finish_after_a_restart_is_lost() {
    let (mut rig, s, file) = pending();
    let device = rig.service.fs().unwrap().device_mut().clone();
    rig.service.rewire(device.clone(), true).unwrap();
    assert_eq!(rig.read(s, file, 0, 7).unwrap(), b"durable");
    assert_eq!(unnamed(&mut rig, s), status::OK);
    assert_eq!(finish(&mut rig, s), status::LOST);

    let fs = Fs::open(device, nacre_fs::OpenOptions::default()).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3).with_instance(2).unwrap(), buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
    let s = rig.open(Rights::ALL).unwrap();
    assert_eq!(unnamed(&mut rig, s), status::OK);
    assert_eq!(finish(&mut rig, s), status::LOST);
}

/// 3: read-only because it failed twice, and because it always was.
#[test]
fn a_finish_of_a_pool_that_became_read_only_is_lost() {
    let (mut rig, s, file) = pending();
    rig.service.fs().unwrap().device_mut().fail_writes_after = Some(0);
    for _ in 0..2 {
        assert_eq!(rig.call(s, op::APPEND | DURABLE, [file, 0, 0, 1], b"!").0, status::FAILED);
    }
    rig.service.fs().unwrap().device_mut().fail_writes_after = None;
    assert_eq!(unnamed(&mut rig, s), status::READ_ONLY);
    assert_eq!(finish(&mut rig, s), status::LOST);

    let device = rig.service.fs().unwrap().device_mut().clone();
    let fs = Fs::open(device, nacre_fs::OpenOptions { read_only: true, ..Default::default() }).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
    let s = rig.open(Rights::ALL).unwrap();
    assert_eq!(finish(&mut rig, s), status::READ_ONLY);
}

/// 4: the flush that a question waited for fails; asked again while no flush
/// succeeds, the pool opened again has nothing to say is durable either.
#[test]
fn a_finish_after_a_failed_flush_is_lost() {
    let (mut rig, s, _) = pending();
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    assert_eq!(finish(&mut rig, s), status::FAILED);
    // No flush succeeds yet, so the root that was read cannot be settled.
    assert_eq!(unnamed(&mut rig, s), status::FAILED);
    rig.service.fs().unwrap().device_mut().fail_flushes_after = None;
    assert_eq!(finish(&mut rig, s), status::LOST);
}

/// A device error on a read fails the pool. It is not reported as damage.
#[test]
fn a_read_meets_a_failed_device() {
    let mut rig = Rig::new(FaultDevice::new(1024));
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    // Larger than an inline file, so the bytes are a chunk the read must
    // fetch. One read fails and the device then answers, so reopening can.
    rig.write(s, file, 0, &vec![b'a'; 4096]);
    assert_eq!(rig.read(s, file, 0, 4).unwrap(), b"aaaa");
    let generation = rig.service.generation();
    rig.service.fs().unwrap().device_mut().fail_reads = 1;
    assert_eq!(rig.call(s, op::READ, [file, 0, 0, 4], &[]).0, status::FAILED);
    assert!(rig.service.generation() > generation);
    assert_eq!(rig.read(s, file, 0, 4).unwrap(), b"aaaa");
}

/// The checkpoint the service makes by itself, and the gap it keeps
/// between checkpoints that clients ask for (F-16).
#[test]
fn checkpoints_by_the_clock() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    let durable = rig.service.fs().unwrap().info().sequence;
    // Just after a checkpoint, the next one asked for waits out the gap.
    let waits = rig.service.delay(op::WRITE | DURABLE, rig.now + 1);
    assert!(waits > 0 && waits <= Config::F3.checkpoint_gap);
    assert_eq!(rig.service.delay(op::SYNC, rig.now + Config::F3.checkpoint_gap), 0);
    assert_eq!(rig.service.delay(op::WRITE, rig.now + 1), 0);
    // An atomic change is durable within `checkpoint_every`, unasked.
    rig.ok(s, op::WRITE, [file, 0, 0, 1], b"x");
    assert!(rig.service.fs().unwrap().unsaved());
    assert!(rig.service.next_deadline(rig.now) <= rig.now + Config::F3.checkpoint_every);
    rig.now += Config::F3.checkpoint_every;
    // The next request checkpoints. The test does not call `tick`.
    rig.ok(s, op::INFO, [0; 4], &[]);
    assert!(!rig.service.fs().unwrap().unsaved());
    assert!(rig.service.fs().unwrap().info().sequence > durable);
    assert!(rig.service.next_deadline(rig.now) > rig.now);
}

#[test]
fn demand_private_preserves_first_touch_and_writes_only_selected_bytes() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let f = rig.create(s, ROOT_HANDLE, "private", kind::FILE);
    rig.write(s, f, 0, b"abcdef");
    let map = rig.ok(s, op::MAP, [f, 1, 0, 8192], &[]).0[0];
    assert_eq!(rig.ok(s, op::MAP_STAT, [map, 0, 0, 0], &[]).0[0], 0);
    let page = rig.ok(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).1;
    assert_eq!(page.len(), 4096);
    assert_eq!(&page[..6], b"abcdef");
    assert!(page[6..].iter().all(|&b| b == 0));
    assert_eq!(rig.call(s, op::MAP_PAGE, [map, 0, 4096, 0], &[]).0, status::INVALID);
    rig.write(s, f, 0, b"uvwxyz");
    rig.ok(s, op::MAP_STORE, [map, 0, 1, 3], b"ABC");
    assert_eq!(&rig.ok(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).1[..6], b"aABCef");
    assert_eq!(rig.read(s, f, 0, 6).unwrap(), b"uvwxyz");
    let written = rig.ok(s, op::WRITE_BACK | DURABLE, [map, 0, 2, 1], &[]).0;
    assert_eq!(written[0], 1);
    assert_ne!(written[2], 0);
    assert_eq!(rig.read(s, f, 0, 6).unwrap(), b"uvBxyz");
    assert_eq!(rig.ok(s, op::MAP_STAT, [map, 0, 0, 0], &[]).0[1], 1);
    assert_eq!(rig.ok(s, op::WRITE_BACK, [map, 0, 0, 8192], &[]).0[0], 2);
    assert_eq!(rig.read(s, f, 0, 6).unwrap(), b"uABCyz");
    assert_eq!(rig.ok(s, op::MAP_STAT, [map, 0, 0, 0], &[]).0[1], 0);
    rig.ok(s, op::UNMAP, [map, 0, 0, 0], &[]);
    assert_eq!(rig.call(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).0, status::BAD_HANDLE);
    rig.sound();
}

#[test]
fn demand_versions_validate_authority_and_never_write() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let f = rig.create(s, ROOT_HANDLE, "fixed", kind::FILE);
    let first = rig.write(s, f, 0, b"old")[2];
    rig.write(s, f, 0, b"new");
    let old = rig.ok(s, op::OPEN_AT, [f, first, 0, 0], &[]).0[0];
    let map = rig.ok(s, op::MAP, [old, 0, 0, 4096], &[]).0[0];
    assert_eq!(&rig.ok(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).1[..3], b"old");
    assert_eq!(rig.call(s, op::MAP_STORE, [map, 0, 0, 1], b"x").0, status::DENIED);
    let reader = rig.open(Rights::ALL.without(Rights::MAP)).unwrap();
    let file = rig.lookup(reader, ROOT_HANDLE, "fixed").unwrap();
    assert_eq!(rig.call(reader, op::MAP, [file, 1, 0, 4096], &[]).0, status::DENIED);
    assert_eq!(rig.call(reader, op::MAP_PAGE, [map, 0, 0, 0], &[]).0, status::BAD_HANDLE);
    let mapper = rig.open(Rights::ALL.without(Rights::WRITE)).unwrap();
    let file = rig.lookup(mapper, ROOT_HANDLE, "fixed").unwrap();
    let private = rig.ok(mapper, op::MAP, [file, 1, 0, 4096], &[]).0[0];
    rig.ok(mapper, op::MAP_STORE, [private, 0, 0, 1], b"x");
    assert_eq!(rig.call(mapper, op::WRITE_BACK, [private, 0, 0, 1], &[]).0, status::DENIED);
    assert_eq!(rig.read(s, f, 0, 3).unwrap(), b"new");
}

#[test]
fn demand_evicts_versions_but_keeps_private_changes_on_failure() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "data", kind::FILE);
    let sequence = rig.write(s, file, 0, b"abc")[2];
    let fixed = rig.ok(s, op::OPEN_AT, [file, sequence, 0, 0], &[]).0[0];
    let private = rig.ok(s, op::MAP, [file, 1, 0, 4096], &[]).0[0];
    rig.ok(s, op::MAP_STORE, [private, 0, 0, 1], b"x");
    rig.ok(s, op::MAP_STORE, [private, 0, 2, 1], b"y");
    let mut first = None;
    for _ in 0..8 {
        let map = rig.ok(s, op::MAP, [fixed, 0, 0, 4096], &[]).0[0];
        first.get_or_insert(map);
        assert_eq!(&rig.ok(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).1[..3], b"abc");
    }
    let first = first.unwrap();
    assert_eq!(rig.ok(s, op::MAP_STAT, [first, 0, 0, 0], &[]).0[0], 0);
    assert_eq!(&rig.ok(s, op::MAP_PAGE, [first, 0, 0, 0], &[]).1[..3], b"abc");
    rig.ok(s, op::TRUNCATE | DURABLE, [file, 0, 2, 0], &[]);
    assert_eq!(rig.call(s, op::WRITE_BACK, [private, 0, 0, 3], &[]).0, status::INVALID);
    assert_eq!(rig.read(s, file, 0, 3).unwrap(), b"ab");
    assert_eq!(&rig.ok(s, op::MAP_PAGE, [private, 0, 0, 0], &[]).1[..3], b"xby");
    assert_eq!(rig.ok(s, op::WRITE_BACK, [private, 0, 0, 1], &[]).0[0], 1);
    assert_eq!(rig.read(s, file, 0, 3).unwrap(), b"xb");
    rig.sound();
}

/// The documented limit: private chunks stay until UNMAP, so that what the
/// mapper sees never changes, and one too many answers FULL.
#[test]
fn a_full_private_cache_answers_full_and_keeps_what_it_holds() {
    // The default chunk size; the cache holds three private chunks of it.
    const CHUNK: u64 = 128 * 1024;
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "big", kind::FILE);
    let sequence = rig.ok(s, op::TRUNCATE | DURABLE, [file, 0, 4 * CHUNK, 0], &[]).0[2];
    let fixed = rig.ok(s, op::OPEN_AT, [file, sequence, 0, 0], &[]).0[0];
    let map = rig.ok(s, op::MAP, [file, 1, 0, 4 * CHUNK], &[]).0[0];
    // One chunk stays clean, one is written back, one stays dirty.
    let clean = rig.ok(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).1;
    rig.ok(s, op::MAP_STORE, [map, 0, CHUNK, 1], b"w");
    rig.ok(s, op::WRITE_BACK, [map, 0, CHUNK, 1], &[]);
    rig.ok(s, op::MAP_STORE, [map, 0, 2 * CHUNK, 1], b"d");

    assert_eq!(rig.call(s, op::MAP_PAGE, [map, 0, 3 * CHUNK, 0], &[]).0, status::FULL);
    assert_eq!(rig.call(s, op::MAP_STORE, [map, 0, 3 * CHUNK, 1], b"x").0, status::FULL);
    let version = rig.ok(s, op::MAP, [fixed, 0, 0, 4096], &[]).0[0];
    assert_eq!(rig.call(s, op::MAP_PAGE, [version, 0, 0, 0], &[]).0, status::FULL);
    assert_eq!(rig.ok(s, op::MAP_STAT, [map, 0, 0, 0], &[]).0[..3], [3 * CHUNK / 4096, 1, 0]);

    // Another writer moves the head; the held chunks do not follow it.
    for chunk in 0..3 {
        rig.write(s, file, chunk * CHUNK, b"other");
    }
    assert_eq!(rig.ok(s, op::MAP_PAGE, [map, 0, 0, 0], &[]).1, clean);
    for (chunk, byte) in [(1, b'w'), (2, b'd')] {
        let page = rig.ok(s, op::MAP_PAGE, [map, 0, chunk * CHUNK, 0], &[]).1;
        assert_eq!(&page[..2], &[byte, 0]);
    }

    rig.ok(s, op::UNMAP, [map, 0, 0, 0], &[]);
    rig.ok(s, op::MAP_PAGE, [version, 0, 0, 0], &[]);
    rig.sound();
}

/// F-17 and the shell's `date set`: a clock that somebody set, years ahead, drops nothing however many passes there are, however long the
/// commits were written under that date, and putting the date back finds the history as it was. (With a confirmed clock the same passes
/// do thin it: the control, so that this test can fail.)
#[test]
fn a_clock_set_by_hand_years_ahead_drops_nothing() {
    const YEARS_40: i64 = 40 * 365 * 86400;
    let history = |ahead: Option<i64>| {
        let mut rig = rig();
        // Written under the right date, as the reviewer's history was.
        rig.read_ahead = Some(0);
        let s = rig.open(Rights::ALL).unwrap();
        let file = rig.create(s, ROOT_HANDLE, "ledger", kind::FILE);
        for n in 0..100u8 {
            rig.write(s, file, 0, &[n; 40]);
        }
        let commits = |rig: &mut Rig<MemDevice>| rig.ok(s, op::COMMITS, [ROOT_HANDLE, 0, 0, 0], &[]).0[0];
        let before = commits(&mut rig);
        rig.read_ahead = ahead;
        // Ten passes (and more) of the service's own retention, a minute apart, with the wrong date, and then with none.
        for _ in 0..30 {
            rig.now += 61 * SECOND;
            let clock = rig.clock();
            rig.service.tick(&clock);
            rig.read(s, file, 0, 1).unwrap();
        }
        let during = commits(&mut rig);
        rig.read_ahead = ahead.map(|_| 0);
        for _ in 0..30 {
            rig.now += 61 * SECOND;
            let clock = rig.clock();
            rig.service.tick(&clock);
        }
        (before, during, commits(&mut rig), rig)
    };
    // Read as the program reads it: the source SET is no confirmation.
    let (before, during, after, mut rig) = history(Some(YEARS_40));
    assert!(before >= 100);
    assert_eq!((during, after), (before, before), "history was dropped by a clock somebody set");
    rig.sound();
    // The control: the same history under a confirmed clock 40 years ahead is thinned, so that this test can fail.
    let mut rig = rig_with_history(100);
    rig.confirmed = true;
    rig.now += YEARS_40 as u64 * SECOND;
    let s = rig.open(Rights::ALL).unwrap();
    let before = rig.ok(s, op::COMMITS, [ROOT_HANDLE, 0, 0, 0], &[]).0[0];
    for _ in 0..30 {
        rig.now += 61 * SECOND;
        let clock = rig.clock();
        rig.service.tick(&clock);
    }
    let after = rig.ok(s, op::COMMITS, [ROOT_HANDLE, 0, 0, 0], &[]).0[0];
    assert!(after < before / 2, "the control must lose history ({before} to {after}) or the test shows nothing");
}

fn rig_with_history(n: u8) -> Rig<MemDevice> {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "ledger", kind::FILE);
    for k in 0..n {
        rig.write(s, file, 0, &[k; 40]);
    }
    rig
}

/// A file made and not yet durable is not in the pool that is opened again
/// after a failure, and its number is the next file's. A handle to it is not a
/// handle to that file (found by the fuzz target `files`).
#[test]
fn a_handle_to_a_file_the_reopened_pool_does_not_have_never_names_another() {
    let mut rig = Rig::new(FaultDevice::new(1024));
    let (s, other) = (rig.open(Rights::ALL).unwrap(), rig.open(Rights::ALL).unwrap());
    let kept = rig.create(s, ROOT_HANDLE, "kept", kind::FILE);
    let mine = rig.ok(s, op::CREATE, [ROOT_HANDLE, 0, 4, kind::FILE], b"mine").0[0];

    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    assert_eq!(rig.call(other, op::SYNC, [0; 4], &[]).0, status::FAILED);
    rig.service.fs().unwrap().device_mut().fail_flushes_after = None;
    assert_eq!(rig.lookup(s, ROOT_HANDLE, "mine"), Err(status::NOT_FOUND));

    let theirs = rig.create(other, ROOT_HANDLE, "theirs", kind::FILE);
    rig.write(other, theirs, 0, b"theirs alone");
    assert_eq!(rig.read(s, mine, 0, 64), Err(status::REMOVED));
    assert_eq!(rig.call(s, op::WRITE, [mine, 0, 0, 4], b"over").0, status::REMOVED);
    assert_eq!(rig.read(other, theirs, 0, 64).unwrap(), b"theirs alone");
    // What was on the device keeps its handle.
    assert_eq!(rig.read(s, kept, 0, 64).unwrap(), b"");
    rig.sound();
}

/// A drive with a volatile cache whose failed flush gives the writes up: they
/// are never on the medium, and reads still show them.
#[derive(Default)]
struct Cache {
    medium: Vec<u8>,
    /// What the next flush puts on the medium.
    cached: BTreeMap<u64, Vec<u8>>,
    /// Given up: readable until the power goes, and no flush brings them back.
    given_up: BTreeMap<u64, Vec<u8>>,
    /// Flushes that succeed before one fails.
    fail_after: Option<u32>,
    /// Whether the failing flush gives the writes up, or keeps them cached.
    forget: bool,
    writes: u64,
}

#[derive(Clone)]
struct Forgetful(Rc<RefCell<Cache>>);

impl Forgetful {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Cache { medium: vec![0; 1024 * 4096], ..Cache::default() })))
    }

    fn fail_flush(&self, after: u32, forget: bool) {
        let mut cache = self.0.borrow_mut();
        (cache.fail_after, cache.forget) = (Some(after), forget);
    }

    /// The pool on what is left when the power goes now.
    fn after_power_cut(&self) -> Fs<MemDevice> {
        Fs::open(MemDevice::from_image(self.0.borrow().medium.clone()), Default::default()).unwrap()
    }

    /// The service started again on this drive, whose cache is as it was. The
    /// first start of the program does no flush; a restart does one.
    fn restarted(&self, flush: bool) -> Rig<Forgetful> {
        let mut device = self.clone();
        if flush {
            nacre_fs::BlockDevice::flush(&mut device).unwrap();
        }
        let fs = Fs::open(device, Default::default()).unwrap();
        Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown }
    }
}

impl nacre_fs::BlockDevice for Forgetful {
    fn info(&self) -> nacre_fs::DeviceInfo {
        nacre_fs::DeviceInfo { fua: false, volatile_cache: true, flush: true, ..MemDevice::new(1024).info() }
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), nacre_fs::DeviceError> {
        let cache = self.0.borrow();
        for (n, part) in buffer.chunks_mut(4096).enumerate() {
            let at = block + n as u64;
            match cache.cached.get(&at).or_else(|| cache.given_up.get(&at)) {
                Some(held) => part.copy_from_slice(held),
                None => part.copy_from_slice(&cache.medium[at as usize * 4096..][..4096]),
            }
        }
        Ok(())
    }
    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), nacre_fs::DeviceError> {
        let mut cache = self.0.borrow_mut();
        cache.writes += 1;
        for (n, part) in data.chunks(4096).enumerate() {
            cache.given_up.remove(&(block + n as u64));
            cache.cached.insert(block + n as u64, part.to_vec());
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), nacre_fs::DeviceError> {
        let cache = &mut *self.0.borrow_mut();
        match cache.fail_after {
            Some(0) => {
                cache.fail_after = None;
                if cache.forget {
                    cache.given_up.append(&mut cache.cached);
                }
                return Err(nacre_fs::DeviceError::Timeout);
            }
            Some(n) => cache.fail_after = Some(n - 1),
            None => {}
        }
        for (at, part) in std::mem::take(&mut cache.cached) {
            cache.medium[at as usize * 4096..][..4096].copy_from_slice(&part);
        }
        Ok(())
    }
}

/// A pool with one durable file `f` and a write to it that a failed checkpoint
/// left in the drive's cache: the trees are flushed, the root record is not.
fn a_root_only_in_the_cache(forget: bool) -> (Forgetful, Rig<Forgetful>, usize, u64) {
    let device = Forgetful::new();
    let mut rig = Rig::new(device.clone());
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    rig.ok(s, op::WRITE, [file, 0, 0, 7], b"pending");
    // The flush of the trees succeeds, the flush of the root does not.
    device.fail_flush(1, forget);
    assert_eq!(rig.call(s, op::SYNC, [0; 4], &[]).0, status::FAILED);
    (device, rig, s, file)
}

/// `SYNC` answers `OK`, and what the pool then holds survives the power.
fn synced_is_on_the_medium(device: &Forgetful, rig: &mut Rig<Forgetful>) {
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.lookup(s, ROOT_HANDLE, "f").unwrap();
    assert_eq!(rig.read(s, file, 0, 64).unwrap(), b"pending");
    rig.ok(s, op::SYNC, [0; 4], &[]);
    let mut fs = device.after_power_cut();
    let root = fs.root();
    let found = fs.lookup(None, &root, "f").unwrap();
    assert_eq!(fs.read(None, &found, 0, 64).unwrap(), b"pending");
}

/// The machine is reset between a root record and its flush, the drive keeping
/// its cache; the first start of the program flushes nothing.
#[test]
fn a_root_read_from_the_cache_at_a_start_is_not_answered_as_durable() {
    let (device, rig, ..) = a_root_only_in_the_cache(false);
    drop(rig);
    synced_is_on_the_medium(&device, &mut device.restarted(false));
}

/// The failed flush gave the root record up; reads still show it, and the next
/// flush succeeds.
#[test]
fn a_root_a_failed_flush_gave_up_is_written_anew_before_sync_says_durable() {
    let (device, mut rig, ..) = a_root_only_in_the_cache(true);
    synced_is_on_the_medium(&device, &mut rig);
}

/// The same, and then the service is started again, which flushes first.
#[test]
fn a_root_a_failed_flush_gave_up_is_not_trusted_after_a_restart_either() {
    let (device, rig, ..) = a_root_only_in_the_cache(true);
    drop(rig);
    synced_is_on_the_medium(&device, &mut device.restarted(true));
}

/// A grouped `SYNC` waits for that root as for any change, and a start that
/// only reads writes nothing.
#[test]
fn a_start_writes_nothing_until_something_must_be_durable() {
    let (device, rig, ..) = a_root_only_in_the_cache(true);
    drop(rig);
    let mut rig = device.restarted(true);
    let before = device.0.borrow().writes;
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.lookup(s, ROOT_HANDLE, "f").unwrap();
    rig.read(s, file, 0, 64).unwrap();
    for _ in 0..5 {
        rig.now += 61 * SECOND;
        let clock = rig.clock();
        rig.service.tick(&clock);
    }
    assert_eq!(device.0.borrow().writes, before);
    let clock = rig.clock();
    let sequence = rig.service.pool_sequence();
    let parked = rig.service.request_grouped(s, 1, op::SYNC, [0; 4], &mut rig.buffer, &clock);
    assert!(matches!(parked, nacre_files::service::group::Submitted::Parked));
    assert!(rig.service.fs().is_some_and(|fs| !fs.unsaved() && fs.durable_pending()));
    let answered = rig.service.flush(&clock);
    assert_eq!(answered[0].reply.status, status::OK);
    assert!(device.0.borrow().writes > before);
    // The take-over made the root it opened at durable, and wrote no new one (format note, 7.3).
    assert_eq!(rig.service.pool_sequence(), sequence);
    assert!(rig.service.fs().is_some_and(|fs| !fs.durable_pending()));
    let mut fs = device.after_power_cut();
    assert_eq!(fs.info().sequence, sequence);
    let root = fs.root();
    let found = fs.lookup(None, &root, "f").unwrap();
    assert_eq!(fs.read(None, &found, 0, 64).unwrap(), b"pending");
}

/// M1, through restarts of the service: each new instance reads the root the
/// last one's failed flush gave up, and frees what was waiting three roots
/// back from it.
#[test]
fn roots_lost_in_a_row_across_restarts_leave_the_durable_one_whole() {
    let device = Forgetful::new();
    let mut rig = Rig::new(device.clone());
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    rig.write(s, file, 0, &[1; 40_000]);
    for round in 2..10u8 {
        drop(rig);
        rig = device.restarted(true);
        let s = rig.open(Rights::ALL).unwrap();
        let file = rig.lookup(s, ROOT_HANDLE, "f").unwrap();
        device.fail_flush(1, true);
        assert_eq!(rig.call(s, op::WRITE | DURABLE, [file, 0, 0, 40_000], &[round; 40_000]).0, status::FAILED);
    }
    let mut fs = device.after_power_cut();
    let root = fs.root();
    let found = fs.lookup(None, &root, "f").unwrap();
    assert_eq!(fs.read(None, &found, 0, 40_000).unwrap(), [1; 40_000]);
}

/// A pool with no room left is opened and synced all the same.
#[test]
fn a_full_pool_opened_again_can_still_be_synced() {
    let device = Forgetful::new();
    let mut rig = Rig::new(device.clone());
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    let chunk = vec![7u8; BUFFER];
    let mut at = 0;
    while rig.call(s, op::WRITE | DURABLE, [file, 0, at, chunk.len() as u64], &chunk).0 == status::OK {
        at += chunk.len() as u64;
    }
    drop(rig);
    for _ in 0..8 {
        let mut rig = device.restarted(true);
        let s = rig.open(Rights::ALL).unwrap();
        rig.ok(s, op::SYNC, [0; 4], &[]);
        rig.sound();
    }
}

/// And if the root written to settle the doubt fails too, nothing is answered
/// as durable and, after the second failure, nothing more is written.
#[test]
fn a_root_in_doubt_that_cannot_be_settled_leaves_the_pool_read_only() {
    let mut rig = Rig::new(FaultDevice::new(1024).with_fua(false));
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    rig.ok(s, op::WRITE, [file, 0, 0, 7], b"pending");
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(1);
    assert_eq!(rig.call(s, op::SYNC, [0; 4], &[]).0, status::FAILED);
    assert_eq!(rig.call(s, op::SYNC, [0; 4], &[]).0, status::FAILED);
    assert_eq!(rig.call(s, op::SYNC, [0; 4], &[]).0, status::READ_ONLY);
}

/// A handle fixed at a commit changes nothing, and is not told that it did:
/// clearing the never-purge mark through one answered `OK` when the file as it
/// was had no mark (found by the fuzz target `files`).
#[test]
fn a_fixed_handle_is_refused_the_mark_it_cannot_change() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    let then = rig.write(s, file, 0, b"unmarked")[2];
    rig.ok(s, op::SET_NEVER_PURGE | DURABLE, [file, 0, 1, 0], &[]);
    let fixed = rig.ok(s, op::OPEN_AT, [file, then, 0, 0], &[]).0[0];
    assert_eq!(rig.call(s, op::SET_NEVER_PURGE, [fixed, 0, 0, 0], &[]).0, status::DENIED);
    let (words, _) = rig.ok(s, op::STAT, [file, 0, 0, 0], &[]);
    assert_eq!(words[1] >> 8 & 0xff, mark::NEVER_PURGE);
}

#[test]
fn a_session_is_told_the_pool_and_the_volumes_name() {
    let mut rig = Rig::new(MemDevice::new(4096));
    let slot = rig.open(Rights::READ).unwrap();
    let (status, words, bytes) = rig.call(slot, op::VOLUME, [0; 4], &[]);
    assert_eq!((status, words[0], words[1], words[2]), (status::OK, 16, 0, 0));
    assert_eq!(bytes, b"file service pl!");
    assert_eq!(proto::input_len(op::VOLUME, [u64::MAX; 4]), Some(0));
    assert_eq!(nacre_files::attach::class(op::VOLUME), nacre_files::attach::Class::Read);
}

#[test]
fn a_session_is_told_the_partitions_of_the_volume() {
    use nacre_files::proto::{PART_BYTES, PartLine};
    let mut rig = Rig::new(MemDevice::new(4096));
    let fs = rig.service.fs().unwrap();
    fs.set_smallest_part(256);
    fs.join(MemDevice::new(2048), [9; 16]).unwrap();
    let slot = rig.open(Rights::READ).unwrap();
    let (status, words, bytes) = rig.call(slot, op::PARTS, [0; 4], &[]);
    let info = rig.service.fs().unwrap().info();
    assert_eq!((status, words[0], words[1], words[2]), (status::OK, 2 * PART_BYTES as u64, info.free_blocks, info.data_blocks));
    let lines: Vec<PartLine> = bytes.as_chunks().0.iter().map(PartLine::decode).collect();
    assert_eq!(lines.iter().map(|line| (line.blocks, line.left, line.state)).collect::<Vec<_>>(), [(4096, 0, 1), (2048, 0, 1)]);
    assert_eq!((lines[1].id, lines[1].place), ([9; 16], None));
    for place in [None, Some(0), Some(1 << 40)] {
        let progress = nacre_files::service::Progress { seconds: place.map(|_| 77), no_room: place.is_some(), unread: 9 };
        let line = PartLine { id: [3; 16], place, blocks: 5, left: 6, state: 2, progress };
        assert_eq!(PartLine::decode(&line.encode()), line);
    }
    assert_eq!(proto::input_len(op::PARTS, [u64::MAX; 4]), Some(0));
    assert_eq!(nacre_files::attach::class(op::PARTS), nacre_files::attach::Class::Read);
}

/// The third word of `VOLUME`: how much of the history a full pool gave up.
#[test]
fn a_session_is_told_how_much_history_was_given_up_for_room() {
    let mut rig = Rig::new(MemDevice::new(512));
    let slot = rig.open(Rights::ALL).unwrap();
    assert_eq!(rig.ok(slot, op::VOLUME, [0; 4], &[]).0[2], 0);
    let file = rig.create(slot, ROOT_HANDLE, "f", kind::FILE);
    for n in 0..100u8 {
        rig.write(slot, file, 0, &vec![n; BUFFER]);
    }
    let given_up = rig.ok(slot, op::VOLUME, [0; 4], &[]).0[2];
    assert!(given_up > 0 && given_up <= 101, "{given_up}");
}

/// A change in a transaction that meets damage part of the way has given the
/// transaction up: none of it can be committed.
#[test]
fn a_write_that_meets_damage_gives_its_transaction_up() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "f", kind::FILE);
    // Two chunks of 128 KiB.
    for half in 0..4u64 {
        let byte = if half < 2 { b'a' } else { b'b' };
        rig.write(s, file, half * BUFFER as u64, &vec![byte; BUFFER]);
    }
    let chunk = 2 * BUFFER as u64;
    let device = rig.service.fs().unwrap().device_mut();
    // Every copy, the ones kept for older commits too.
    for block in device.image_mut().chunks_mut(4096) {
        if block.iter().all(|&b| b == b'b') {
            block[7] ^= 1;
        }
    }
    for change in [op::WRITE, op::TRUNCATE] {
        let txn = rig.ok(s, op::BEGIN, [0; 4], &[]).0[0];
        // Over the end of the first chunk into the second, which does not read;
        // or a cut inside it.
        let (status, ..) = match change {
            op::WRITE => rig.call(s, change, [file, txn, chunk - 10, 20], &[b'x'; 20]),
            _ => rig.call(s, change, [file, txn, chunk + 10, 0], &[]),
        };
        assert_eq!(status, status::CORRUPT);
        assert_eq!(rig.call(s, op::STAT, [file, txn, 0, 0], &[]).0, status::ABORTED, "{change}");
        assert_eq!(rig.call(s, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]).0, status::ABORTED);
        assert_eq!(rig.read(s, file, chunk - 10, 10).unwrap(), b"aaaaaaaaaa");
    }
}

/// What `DERIVE` is asked: a handle and rights for each root.
fn roots(asked: &[(u64, u16)]) -> Vec<u8> {
    asked.iter().flat_map(|&(handle, rights)| [handle, u64::from(rights)]).flat_map(u64::to_le_bytes).collect()
}

fn derive<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize, asked: &[(u64, u16)], cap: u64) -> Result<u64, u32> {
    let input = roots(asked);
    match rig.call(slot, op::DERIVE, [0, 0, input.len() as u64, cap], &input) {
        (status::OK, words, _) => Ok(words[0]),
        (status, ..) => Err(status),
    }
}

const READING: u16 = Rights::READ.0 | Rights::LOOKUP.0 | Rights::LIST.0;
const WRITING: u16 = proto::GIVEN as u16;

/// The shell's session with `/in/a`, `/out/`, `/secret/s`, and handles of `in` and `out`.
fn granting() -> (Rig<MemDevice>, usize, u64, u64) {
    let mut rig = rig();
    let shell = rig.open(Rights::ALL).unwrap();
    let inside = rig.create(shell, ROOT_HANDLE, "in", kind::DIR);
    let out = rig.create(shell, ROOT_HANDLE, "out", kind::DIR);
    let secret = rig.create(shell, ROOT_HANDLE, "secret", kind::DIR);
    let a = rig.create(shell, inside, "a", kind::FILE);
    rig.write(shell, a, 0, b"inside");
    let s = rig.create(shell, secret, "s", kind::FILE);
    rig.write(shell, s, 0, b"secret");
    (rig, shell, inside, out)
}

fn opened(rig: &mut Rig<MemDevice>, badge: u64) -> Result<usize, u32> {
    rig.service.open(badge, proto::VERSION, rig.now).map(|o| o.slot)
}

#[test]
fn a_derived_grant_reaches_its_roots_and_nothing_else() {
    let (mut rig, shell, inside, out) = granting();
    let badge = derive(&mut rig, shell, &[(inside, READING), (out, WRITING)], 0).unwrap();
    assert_eq!(badge & proto::DERIVED_BADGE, proto::DERIVED_BADGE);
    let program = opened(&mut rig, badge).unwrap();
    // Its handles 1 and 2 are the folders, in the order asked for.
    let a = rig.lookup(program, 1, "a").unwrap();
    assert_eq!(rig.read(program, a, 0, 64).unwrap(), b"inside");
    assert_eq!(rig.lookup(program, 1, "../secret"), Err(status::BAD_NAME));
    assert_eq!(rig.lookup(program, 1, "secret"), Err(status::NOT_FOUND));
    assert_eq!(rig.lookup(program, 2, "s"), Err(status::NOT_FOUND));
    // No third root, and the roots stay.
    assert_eq!(rig.lookup(program, 3, "a").unwrap_err(), status::NOT_DIR);
    for root in [1, 2] {
        assert_eq!(rig.call(program, op::RELEASE, [root, 0, 0, 0], &[]).0, status::INVALID);
    }
    // Reading only: nothing is changed below the first.
    assert_eq!(rig.call(program, op::WRITE, [a, 0, 0, 1], b"x").0, status::DENIED);
    assert_eq!(rig.call(program, op::REMOVE, [1, 0, 1, 0], b"a").0, status::DENIED);
    assert_eq!(rig.call(program, op::CREATE, [1, 0, 1, kind::FILE], b"b").0, status::DENIED);
    // And it gives no grant of its own.
    assert_eq!(derive(&mut rig, program, &[(1, READING)], 0), Err(status::DENIED));
    // Writing: below the second, and not from the first into it.
    let made = rig.create(program, 2, "made", kind::FILE);
    rig.write(program, made, 0, b"new");
    assert_eq!(rig.call(program, op::RENAME, [1, 0, 2, 1 | 1 << 32], b"aa").0, status::DENIED);
    assert_eq!(rig.call(program, op::RENAME, [2, 0, 1, 4 | 1 << 32], b"madem").0, status::DENIED);
    // No history, no mark that would keep the pool full, no whole-volume request.
    for (label, words) in [(op::VERSIONS, [made, 0, 0, 0]), (op::OPEN_AT, [made, 1, 0, 0]), (op::SET_NEVER_PURGE, [made, 0, 1, 0]), (op::COMMITS, [1, 0, 0, 0])] {
        assert_eq!(rig.call(program, label, words, &[]).0, status::DENIED, "{label}");
    }
    let marked = rig.call(program, op::CREATE, [2, 0, 1, kind::FILE | mark::NEVER_PURGE << 8], b"k");
    assert_eq!(marked.0, status::DENIED);
}

#[test]
fn what_derive_refuses() {
    let (mut rig, shell, inside, _) = granting();
    // More than may be given, nothing, a handle that is none, too many, a part of a root.
    assert_eq!(derive(&mut rig, shell, &[(inside, Rights::HISTORY.0)], 0), Err(status::INVALID));
    assert_eq!(derive(&mut rig, shell, &[(inside, 0)], 0), Err(status::INVALID));
    assert_eq!(derive(&mut rig, shell, &[(99, READING)], 0), Err(status::BAD_HANDLE));
    assert_eq!(derive(&mut rig, shell, &[], 0), Err(status::INVALID));
    assert_eq!(derive(&mut rig, shell, &[(inside, READING); proto::ROOTS + 1], 0), Err(status::INVALID));
    assert_eq!(rig.call(shell, op::DERIVE, [0, 0, 15, 0], &[0; 15]).0, status::INVALID);
    assert_eq!(derive(&mut rig, shell, &[(inside, READING)], proto::DERIVED_CAP_MOST + 1), Err(status::INVALID));
    // A grant without `GRANT` derives nothing, and a capped one none either.
    let plain = rig.open(Rights(READING)).unwrap();
    assert_eq!(derive(&mut rig, plain, &[(ROOT_HANDLE, READING)], 0), Err(status::DENIED));
    let capped = opened(&mut rig, proto::capped(0x3_0000 | u64::from(Rights::ALL.0), 1)).unwrap();
    assert_eq!(derive(&mut rig, capped, &[(ROOT_HANDLE, READING)], 0), Err(status::DENIED));
    // A badge nobody made.
    assert_eq!(opened(&mut rig, proto::derived(0, 500, 0)), Err(status::DENIED));
    // Rights are never more than the source's.
    let looking = rig.open(Rights(Rights::GRANT.0 | READING)).unwrap();
    let folder = rig.lookup(looking, ROOT_HANDLE, "in").unwrap();
    let badge = derive(&mut rig, looking, &[(folder, WRITING)], 0).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    assert_eq!(rig.call(program, op::CREATE, [1, 0, 1, kind::FILE], b"b").0, status::DENIED);
    // And the table is bounded.
    for _ in 0..proto::GRANTS - 1 {
        derive(&mut rig, shell, &[(inside, READING)], 0).unwrap();
    }
    assert_eq!(derive(&mut rig, shell, &[(inside, READING)], 0), Err(status::FULL));
}

/// A kept file is not renamed by a program, so one that cannot be asked
/// whether it is kept renames nothing.
#[test]
fn a_derived_grant_that_cannot_look_up_renames_nothing() {
    let (mut rig, shell, _, out) = granting();
    let file = rig.create(shell, out, "f", kind::FILE);
    rig.ok(shell, op::SET_NEVER_PURGE, [file, 0, 1, 0], &[]);
    let badge = derive(&mut rig, shell, &[(out, WRITING & !Rights::LOOKUP.0)], 0).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    assert_eq!(rig.call(program, op::RENAME, [1, 0, 1, 1 | 1 << 32], b"fg").0, status::DENIED);
    let badge = derive(&mut rig, shell, &[(out, WRITING)], 0).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    assert_eq!(rig.call(program, op::RENAME, [1, 0, 1, 1 | 1 << 32], b"fg").0, status::NEVER_PURGE);
    // Nor does a program take the mark away, whatever it may write.
    let kept = rig.lookup(program, 1, "f").unwrap();
    assert_eq!(rig.call(program, op::SET_NEVER_PURGE, [kept, 0, 0, 0], &[]).0, status::DENIED);
    assert_eq!(rig.ok(program, op::STAT, [kept, 0, 0, 0], &[]).0[1] >> 8 & 0xff, mark::NEVER_PURGE);
}

#[test]
fn a_derived_grant_has_one_session_and_ends_with_underive() {
    let (mut rig, shell, inside, _) = granting();
    let badge = derive(&mut rig, shell, &[(inside, READING)], 0).unwrap();
    let first = opened(&mut rig, badge).unwrap();
    let sessions = rig.service.sessions();
    // A second open takes the first's place, not another of the service's.
    for _ in 0..SESSIONS * 2 {
        assert_eq!(opened(&mut rig, badge), Ok(first));
    }
    assert_eq!(rig.service.sessions(), sessions);
    // Only the grant that made it takes it away.
    // Any session of that grant.
    let other = rig.open(Rights::ALL).unwrap();
    let of_others = rig.service.open(0x2_0000 | u64::from(Rights::ALL.0), proto::VERSION, rig.now).unwrap().slot;
    assert_eq!(rig.call(of_others, op::UNDERIVE, [badge, 0, 0, 0], &[]).0, status::NOT_FOUND);
    assert_eq!(rig.call(first, op::UNDERIVE, [badge, 0, 0, 0], &[]).0, status::NOT_FOUND);
    assert_eq!(rig.call(other, op::UNDERIVE, [badge, 0, 0, 0], &[]).0, status::OK);
    assert_eq!(rig.call(first, op::STAT, [1, 0, 0, 0], &[]).0, status::NO_SESSION);
    assert_eq!(opened(&mut rig, badge), Err(status::DENIED));
}

#[test]
fn a_derived_root_that_is_moved_or_removed() {
    let (mut rig, shell, inside, out) = granting();
    let badge = derive(&mut rig, shell, &[(inside, READING), (out, WRITING)], 0).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    // Moved: the grant is of the folder, not of its name.
    rig.ok(shell, op::RENAME | DURABLE, [ROOT_HANDLE, 0, out, 2 | 5 << 32], b"inmoved");
    assert!(rig.lookup(program, 1, "a").is_ok());
    // Removed, and another made under its name: the grant reaches neither.
    let a = rig.lookup(shell, out, "moved/a").unwrap();
    rig.ok(shell, op::REMOVE | DURABLE, [inside, 0, 1, 0], b"a");
    assert_eq!(rig.call(shell, op::STAT, [a, 0, 0, 0], &[]).0, status::REMOVED);
    rig.ok(shell, op::REMOVE | DURABLE, [out, 0, 5, 0], b"moved");
    rig.create(shell, ROOT_HANDLE, "in", kind::DIR);
    assert_eq!(rig.lookup(program, 1, "a"), Err(status::REMOVED));
}

#[test]
fn a_derived_grant_stores_no_more_than_its_cap() {
    let (mut rig, shell, _, out) = granting();
    let badge = derive(&mut rig, shell, &[(out, WRITING)], 1).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    let file = rig.create(program, 1, "f", kind::FILE);
    let piece = vec![7; BUFFER];
    let mut stored = 0;
    let end = loop {
        match rig.call(program, op::WRITE | DURABLE, [file, 0, stored, BUFFER as u64], &piece).0 {
            status::OK => stored += BUFFER as u64,
            other => break other,
        }
        assert!(stored <= 4 << 20, "the cap held nothing back");
    };
    assert_eq!(end, status::NO_SPACE);
    assert!(stored <= 1 << 20);
    // Others go on.
    let mine = rig.create(shell, out, "mine", kind::FILE);
    rig.write(shell, mine, 0, &piece);
}

#[test]
fn a_derived_grant_after_the_pool_lost_its_root() {
    // A root made and not yet written is gone when the pool is opened again; its number goes to the next object.
    let mut rig = Rig::new(FaultDevice::new(1024));
    let shell = rig.open(Rights::ALL).unwrap();
    let made = rig.ok(shell, op::CREATE, [ROOT_HANDLE, 0, 1, kind::DIR], b"d").0[0];
    let badge = derive(&mut rig, shell, &[(made, WRITING)], 0).unwrap();
    let program = rig.service.open(badge, proto::VERSION, rig.now).unwrap().slot;
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    assert_eq!(rig.call(shell, op::SYNC, [0; 4], &[]).0, status::FAILED);
    rig.service.fs().unwrap().device_mut().fail_flushes_after = None;
    rig.create(shell, ROOT_HANDLE, "other", kind::DIR);
    assert_eq!(rig.call(program, op::STAT, [1, 0, 0, 0], &[]).0, status::REMOVED);
    let again = rig.service.open(badge, proto::VERSION, rig.now).unwrap().slot;
    assert_eq!(rig.call(again, op::STAT, [1, 0, 0, 0], &[]).0, status::REMOVED);
}

// ---- LIST_STAT ----

/// Files of these names in `dir`, on the disk when this returns. In several
/// transactions: the rig's time moves a second a request.
fn many<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize, dir: u64, names: &[String]) {
    for some in names.chunks(12) {
        let txn = rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0];
        for name in some {
            let handle = rig.ok(slot, op::CREATE, [dir, txn, name.len() as u64, kind::FILE], name.as_bytes()).0[0];
            rig.ok(slot, op::RELEASE, [handle, 0, 0, 0], &[]);
        }
        rig.ok(slot, op::COMMIT, [txn, 0, 0, 0], &[]);
    }
    rig.ok(slot, op::SYNC, [0; 4], &[]);
}

/// A service that has read nothing yet, over `image`, with one session.
fn cold(image: Vec<u8>) -> (Rig<MemDevice>, usize) {
    let fs = Fs::open(MemDevice::from_image(image), Default::default()).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
    let slot = rig.open(Rights::ALL).unwrap();
    (rig, slot)
}

fn reads(rig: &mut Rig<MemDevice>) -> u64 {
    rig.service.fs().unwrap().device().counts.reads
}

/// One `LIST_STAT` of `dir` in `txn` from after `after`, of at most `room`
/// bytes: its entries and whether there is more.
fn page<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize, dir: u64, txn: u64, after: &str, room: u64) -> (Vec<(String, proto::Listed<'static>)>, bool) {
    let (words, out) = rig.ok(slot, op::LIST_STAT, [dir, txn, after.len() as u64, room], after.as_bytes());
    assert_eq!(words[1] as usize, out.len());
    assert!(out.len() as u64 <= room);
    let mut rest = &out[..];
    let mut entries = Vec::new();
    while let Some((entry, next)) = proto::listed(rest) {
        entries.push((String::from_utf8(entry.name.to_vec()).unwrap(), proto::Listed { name: b"", ..entry }));
        rest = next;
    }
    assert!(rest.is_empty(), "a cut entry");
    assert_eq!(words[0] as usize, entries.len());
    (entries, words[2] != 0)
}

fn all<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize, dir: u64, txn: u64) -> Vec<(String, proto::Listed<'static>)> {
    let (mut found, mut after) = (Vec::new(), String::new());
    loop {
        let (entries, more) = page(rig, slot, dir, txn, &after, BUFFER as u64);
        if let Some((name, _)) = entries.last() {
            after = name.clone();
        }
        let none = entries.is_empty();
        found.extend(entries);
        if !more {
            return found;
        }
        assert!(!none, "more, and nothing");
    }
}

/// Each entry is what `LOOKUP` and then `STAT` say of its name.
fn as_one_by_one<D: nacre_fs::BlockDevice + Clone>(rig: &mut Rig<D>, slot: usize, dir: u64, txn: u64) -> usize {
    let found = all(rig, slot, dir, txn);
    for (name, entry) in &found {
        let handle = rig.ok(slot, op::LOOKUP, [dir, txn, name.len() as u64, 0], name.as_bytes()).0[0];
        let [size, what, changed, created] = rig.ok(slot, op::STAT, [handle, txn, 0, 0], &[]).0;
        rig.ok(slot, op::RELEASE, [handle, 0, 0, 0], &[]);
        assert_eq!(
            (entry.state, entry.size, u64::from(entry.kind), u64::from(entry.marks), u64::from(entry.links), entry.changed, entry.created),
            (status::OK, size, what & 0xff, (what >> 8) & 0xff, what >> 32, changed, created),
            "{name}"
        );
    }
    found.len()
}

#[test]
fn a_list_with_what_stat_says() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let docs = rig.create(s, ROOT_HANDLE, "docs", kind::DIR);
    assert!(all(&mut rig, s, docs, 0).is_empty());
    let note = rig.create(s, docs, "note", kind::FILE);
    rig.write(s, note, 0, b"hello");
    let large = rig.create(s, docs, "large", kind::FILE);
    rig.write(s, large, 0, &vec![7; BUFFER]);
    let kept = rig.create(s, docs, "kept", kind::FILE | mark::NEVER_PURGE << 8);
    rig.create(s, docs, "inner", kind::DIR);
    assert_eq!(as_one_by_one(&mut rig, s, docs, 0), 4);
    let names: Vec<String> = all(&mut rig, s, docs, 0).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["inner", "kept", "large", "note"]);

    // In a transaction, what the transaction has and nobody else.
    let txn = rig.ok(s, op::BEGIN, [0; 4], &[]).0[0];
    rig.ok(s, op::WRITE, [note, txn, 0, 9], b"rewritten");
    rig.ok(s, op::CREATE, [docs, txn, 3, kind::FILE], b"new");
    // A kept file is not removed, and the transaction goes on.
    assert_eq!(rig.call(s, op::REMOVE, [docs, txn, 4, 0], b"kept").0, status::NEVER_PURGE);
    rig.ok(s, op::SET_NEVER_PURGE, [kept, txn, 0, 0], &[]);
    rig.ok(s, op::REMOVE, [docs, txn, 4, 0], b"kept");
    assert_eq!(as_one_by_one(&mut rig, s, docs, txn), 4);
    let inside: Vec<(String, u64)> = all(&mut rig, s, docs, txn).into_iter().map(|(name, e)| (name, e.size)).collect();
    assert_eq!(inside[2..], [("new".into(), 0), ("note".into(), 9)]);
    assert_eq!(all(&mut rig, s, docs, 0).len(), 4);
    rig.ok(s, op::ABORT, [txn, 0, 0, 0], &[]);

    // As the folder was.
    rig.ok(s, op::SYNC, [0; 4], &[]);
    let then = rig.ok(s, op::INFO, [0; 4], &[]).0[1];
    let old = rig.ok(s, op::OPEN_AT, [docs, then, 0, 0], &[]).0[0];
    rig.ok(s, op::REMOVE | DURABLE, [docs, 0, 4, 0], b"note");
    assert_eq!(as_one_by_one(&mut rig, s, old, 0), 4);
    assert_eq!(all(&mut rig, s, docs, 0).len(), 3);

    assert_eq!(rig.call(s, op::LIST_STAT, [note, 0, 0, BUFFER as u64], &[]).0, status::REMOVED);
    assert_eq!(rig.call(s, op::LIST_STAT, [large, 0, 0, BUFFER as u64], &[]).0, status::NOT_DIR);
    for little in [0, proto::ENTRY_ROOM as u64 - 1] {
        assert_eq!(rig.call(s, op::LIST_STAT, [docs, 0, 0, little], &[]).0, status::INVALID);
    }
}

#[test]
fn a_list_without_the_right_to_look_up_says_no_more_than_list_does() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "secret", kind::FILE);
    rig.write(s, file, 0, b"0123456789");
    let lists = rig.open(Rights::LIST).unwrap();
    let found = all(&mut rig, lists, ROOT_HANDLE, 0);
    let nothing = proto::Listed { name: b"", state: status::DENIED, kind: kind::FILE as u8, marks: 0, links: 0, size: 0, changed: 0, created: 0 };
    assert_eq!(found, [("secret".to_string(), nothing)]);
    // To look up and not to read is enough, as for `LOOKUP` and `STAT`.
    let looks = rig.open(Rights::LIST.with(Rights::LOOKUP)).unwrap();
    assert_eq!(all(&mut rig, looks, ROOT_HANDLE, 0)[0].1.size, 10);
    let blind = rig.open(Rights::LOOKUP.with(Rights::READ)).unwrap();
    assert_eq!(rig.call(blind, op::LIST_STAT, [ROOT_HANDLE, 0, 0, BUFFER as u64], &[]).0, status::DENIED);
}

#[test]
fn a_long_list_comes_in_bounded_pieces() {
    let mut rig = Rig::new(MemDevice::new(16384));
    let s = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    let mut names: Vec<String> = (0..1300).map(|n| format!("f{n:05}")).collect();
    many(&mut rig, s, dir, &names);
    let (first, more) = page(&mut rig, s, dir, 0, "", BUFFER as u64);
    assert_eq!((first.len(), more), (proto::LIST_STAT_BATCH, true));
    let (little, more) = page(&mut rig, s, dir, 0, "", proto::ENTRY_ROOM as u64);
    assert_eq!((little.len(), more), (proto::ENTRY_ROOM / (proto::ENTRY_BYTES + 6), true));

    // Names come and go between the pieces.
    let (mut seen, mut after, mut turn) = (Vec::new(), String::new(), 0);
    loop {
        let (entries, more) = page(&mut rig, s, dir, 0, &after, 4096);
        after = entries.last().unwrap().0.clone();
        seen.extend(entries.into_iter().map(|(name, e)| (name, e.state)));
        if !more {
            break;
        }
        turn += 1;
        if turn == 2 {
            // One already listed and one still to come are renamed, one to
            // come is removed, one is added before and one after.
            let mut change = |label, words: [u64; 4], input: &[u8]| {
                rig.ok(s, label, words, input);
            };
            change(op::RENAME | DURABLE, [dir, 0, dir, 6 | 6 << 32], b"f00000g00000");
            change(op::RENAME | DURABLE, [dir, 0, dir, 6 | 6 << 32], b"f01000a00000");
            change(op::REMOVE | DURABLE, [dir, 0, 6, 0], b"f01200");
            change(op::CREATE | DURABLE, [dir, 0, 6, kind::FILE], b"a00001");
            change(op::CREATE | DURABLE, [dir, 0, 6, kind::FILE], b"z00000");
        }
    }
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0), "in order, and none twice");
    assert!(seen.iter().all(|(_, state)| *state == status::OK));
    // The renamed one that was listed comes again under its new name.
    names.retain(|n| n != "f01000" && n != "f01200");
    names.extend(["g00000".to_string(), "z00000".to_string()]);
    assert_eq!(seen.into_iter().map(|(name, _)| name).collect::<Vec<_>>(), names);
}

#[test]
fn a_piece_of_a_long_list_reads_only_its_own_part_of_the_tree() {
    let mut rig = Rig::new(MemDevice::new(16384));
    let s = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    many(&mut rig, s, dir, &(0..4000).map(|n| format!("f{n:05}")).collect::<Vec<_>>());
    let image = rig.service.fs().unwrap().device().image().to_vec();
    // The reads of one request, or of the whole list, after the handle.
    let cost = |room: Option<u64>| {
        let (mut rig, s) = cold(image.clone());
        let dir = rig.lookup(s, ROOT_HANDLE, "many").unwrap();
        let before = reads(&mut rig);
        match room {
            Some(room) => {
                page(&mut rig, s, dir, 0, "", room);
            }
            None => assert_eq!(all(&mut rig, s, dir, 0).len(), 4000),
        }
        reads(&mut rig) - before
    };
    let (one, batch, whole) = (cost(Some(proto::ENTRY_ROOM as u64)), cost(Some(BUFFER as u64)), cost(None));
    assert!(one <= batch && batch * 3 < whole, "reads: {one}, {batch}, {whole}");
}

#[test]
fn a_damaged_entry_is_said_to_be_damaged_and_the_others_are_listed() {
    let mut rig = Rig::new(MemDevice::new(16384));
    let s = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    many(&mut rig, s, dir, &(0..600).map(|n| format!("f{n:05}")).collect::<Vec<_>>());
    let image = rig.service.fs().unwrap().device().image().to_vec();
    let mut damaged = false;
    for block in 0..image.len() / 4096 {
        let at = block * 4096 + 100;
        if image[block * 4096..][..4096].iter().all(|&b| b == 0) {
            continue;
        }
        let mut copy = image.clone();
        copy[at] ^= 1;
        let Ok(fs) = Fs::open(MemDevice::from_image(copy), Default::default()) else { continue };
        let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
        let s = rig.open(Rights::ALL).unwrap();
        let Ok(dir) = rig.lookup(s, ROOT_HANDLE, "many") else { continue };
        let (status, _, out) = rig.call(s, op::LIST_STAT, [dir, 0, 0, BUFFER as u64], &[]);
        let mut rest = &out[..];
        let (mut bad, mut good) = (Vec::new(), 0);
        while let Some((entry, next)) = proto::listed(rest) {
            match entry.state {
                status::OK => good += 1,
                other => bad.push((String::from_utf8(entry.name.to_vec()).unwrap(), other)),
            }
            rest = next;
        }
        if status == status::OK && !bad.is_empty() && good > 0 {
            assert!(bad.iter().all(|(_, state)| *state == status::CORRUPT), "{bad:?}");
            // As one by one says it.
            let (name, _) = &bad[0];
            let found = rig.lookup(s, dir, name).unwrap();
            assert_eq!(rig.call(s, op::STAT, [found, 0, 0, 0], &[]).0, status::CORRUPT);
            damaged = true;
            break;
        }
    }
    assert!(damaged, "no block was found whose damage is some entries' alone");
}

/// Programs take no more places than their share, so that the shell and what
/// else the root task serves can always open one.
#[test]
fn derived_grants_leave_places_for_the_others() {
    let (mut rig, shell, inside, _) = granting();
    let badges: Vec<u64> = (0..proto::DERIVED_SESSIONS + 1).map(|_| derive(&mut rig, shell, &[(inside, READING)], 0).unwrap()).collect();
    for &badge in &badges[..proto::DERIVED_SESSIONS] {
        opened(&mut rig, badge).unwrap();
    }
    assert_eq!(opened(&mut rig, badges[proto::DERIVED_SESSIONS]), Err(status::FULL));
    // One that holds a place may open again, and the others still find one.
    opened(&mut rig, badges[0]).unwrap();
    rig.open(Rights::ALL).unwrap();
    // An idle one of theirs makes room for one of theirs.
    rig.now += 61 * SECOND;
    opened(&mut rig, badges[proto::DERIVED_SESSIONS]).unwrap();
}

/// What the program of the service does when whoever made grants has ended.
#[test]
fn the_grants_of_a_maker_that_is_gone_end() {
    let (mut rig, shell, inside, _) = granting();
    let by = rig.service.grant_of(shell).unwrap();
    let first = derive(&mut rig, shell, &[(inside, READING)], 0).unwrap();
    let second = derive(&mut rig, shell, &[(inside, READING)], 0).unwrap();
    let program = opened(&mut rig, first).unwrap();
    assert_eq!(rig.service.end_made_by(by + 1), 0);
    assert_eq!(rig.service.end_made_by(by), 1 << program);
    assert_eq!(rig.call(program, op::STAT, [1, 0, 0, 0], &[]).0, status::NO_SESSION);
    assert_eq!(opened(&mut rig, first), Err(status::DENIED));
    assert_eq!(opened(&mut rig, second), Err(status::DENIED));
}

#[test]
fn a_derived_grant_is_told_nothing_of_the_volume_and_the_top_is_not_derived() {
    let (mut rig, shell, inside, _) = granting();
    let badge = derive(&mut rig, shell, &[(inside, READING)], 0).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    for operation in [op::INFO, op::VOLUME, op::PARTS, op::UNREAD] {
        assert_eq!(rig.call(program, operation, [0; 4], &[]).0, status::DENIED, "{operation}");
    }
    assert_eq!(derive(&mut rig, shell, &[(ROOT_HANDLE, READING)], 0), Err(status::DENIED));
}

// ---- the bounds of one request and of a transaction's memory ----

fn configured(config: Config) -> (Rig<MemDevice>, usize) {
    let mut rig = Rig::new(MemDevice::new(16384));
    let fs = Fs::open(MemDevice::from_image(rig.service.fs().unwrap().device().image().to_vec()), Default::default()).unwrap();
    rig.service = Service::new(fs, config);
    let slot = rig.open(Rights::ALL).unwrap();
    (rig, slot)
}

/// Looks up names that are not there in `txn` until one is not answered
/// `NOT_FOUND`: how many were, and what was said instead.
fn misses(rig: &mut Rig<MemDevice>, slot: usize, txn: u64, most: usize) -> (usize, Option<u32>) {
    for n in 0..most {
        let name = format!("missing{n:05}");
        match rig.call(slot, op::LOOKUP, [ROOT_HANDLE, txn, name.len() as u64, 0], name.as_bytes()).0 {
            status::NOT_FOUND => {}
            other => return (n, Some(other)),
        }
    }
    (most, None)
}

fn begin(rig: &mut Rig<MemDevice>, slot: usize) -> u64 {
    rig.ok(slot, op::BEGIN, [0; 4], &[]).0[0]
}

/// The rig's time moves a second a request: nothing is to age out.
const NO_AGE: Config = Config { txn_age: u64::MAX, txn_kept: u64::MAX, idle: u64::MAX, ..Config::F3 };

#[test]
fn what_a_transaction_reads_counts_toward_what_it_may_hold() {
    let (mut rig, s) = configured(Config { txn_bytes: 8 << 10, ..NO_AGE });
    let file = rig.ok(s, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 5, kind::FILE | 12 << 16], b"holes").0[0];
    rig.ok(s, op::TRUNCATE | DURABLE, [file, 0, 64 << 20, 0], &[]);
    let gone = |rig: &mut Rig<MemDevice>, txn| assert_eq!(rig.call(s, op::STAT, [file, txn, 0, 0], &[]).0, status::ABORTED);

    // Refusals are noted too.
    let txn = begin(&mut rig, s);
    let (held, said) = misses(&mut rig, s, txn, 1000);
    assert_eq!(said, Some(status::FULL), "after {held}");
    assert!((200..600).contains(&held), "{held}");
    gone(&mut rig, txn);

    // Reads of a hole, a chunk's key each 4 KiB.
    let txn = begin(&mut rig, s);
    let status = (0..1000).map(|n| rig.call(s, op::READ, [file, txn, n * BUFFER as u64, BUFFER as u64], &[]).0).find(|&status| status != status::OK);
    assert_eq!(status, Some(status::FULL));
    gone(&mut rig, txn);

    // What was read once is not noted again.
    let txn = begin(&mut rig, s);
    for _ in 0..1000 {
        rig.ok(s, op::READ, [file, txn, 0, BUFFER as u64], &[]);
        rig.ok(s, op::LIST, [ROOT_HANDLE, txn, 0, 0], &[]);
        rig.ok(s, op::LIST_STAT, [ROOT_HANDLE, txn, 0, BUFFER as u64], &[]);
    }
    rig.ok(s, op::COMMIT, [txn, 0, 0, 0], &[]);

    // A listing notes each name's record.
    let names: Vec<String> = (0..600).map(|n| format!("f{n:05}")).collect();
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    many(&mut rig, s, dir, &names);
    let txn = begin(&mut rig, s);
    assert_eq!(rig.call(s, op::LIST_STAT, [dir, txn, 0, BUFFER as u64], &[]).0, status::FULL);
    gone(&mut rig, txn);
    rig.sound();
}

#[test]
fn no_session_takes_the_share_of_another() {
    let (mut rig, a) = configured(Config { txn_share: 16 << 10, txn_shared: 48 << 10, ..NO_AGE });
    let b = rig.open(Rights::ALL).unwrap();
    let alone = {
        let txn = begin(&mut rig, a);
        let (held, said) = misses(&mut rig, a, txn, 10_000);
        assert_eq!(said, Some(status::FULL));
        held
    };
    // Nearly all of it again, and kept.
    let theirs = begin(&mut rig, a);
    assert_eq!(misses(&mut rig, a, theirs, alone - 4), (alone - 4, None));
    let txn = begin(&mut rig, b);
    let (held, said) = misses(&mut rig, b, txn, 10_000);
    assert_eq!(said, Some(status::FULL));
    // Its share and what is left of the rest, and no more.
    assert!((16_384 / 100..alone / 2).contains(&held), "{held} of {alone}");
    assert_eq!(misses(&mut rig, a, theirs, 1), (1, None), "the other keeps what it had");
    // Given back, it is there for anybody.
    rig.ok(a, op::ABORT, [theirs, 0, 0, 0], &[]);
    let txn = begin(&mut rig, b);
    assert_eq!(misses(&mut rig, b, txn, alone - 4), (alone - 4, None));
}

#[test]
fn a_list_ends_its_answer_after_so_many_reads_of_the_drive() {
    // Names in another order than the files were made in.
    let names: Vec<String> = (0..3000).map(|n| format!("f{:05}", n * 7919 % 3000)).collect();
    let mut rig = Rig::new(MemDevice::new(16384));
    let s = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    many(&mut rig, s, dir, &names);
    let image = rig.service.fs().unwrap().device().image().to_vec();
    for (limit, least_requests) in [(Config::F3.list_reads, 6), (4, 10), (0, 3000)] {
        let fs = Fs::open(MemDevice::from_image(image.clone()), Default::default()).unwrap();
        let service = Service::new(fs, Config { list_reads: limit, ..NO_AGE });
        let mut rig = Rig { service, buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
        let s = rig.open(Rights::ALL).unwrap();
        let dir = rig.lookup(s, ROOT_HANDLE, "many").unwrap();
        let (mut after, mut listed, mut requests) = (String::new(), 0, 0);
        loop {
            let before = reads(&mut rig);
            let (entries, more) = page(&mut rig, s, dir, 0, &after, BUFFER as u64);
            let cost = reads(&mut rig) - before;
            // One entry and the names can go past it, by a few.
            assert!(cost <= limit + 10, "{cost} reads for one request at {limit}");
            requests += 1;
            listed += entries.len();
            assert!(!entries.is_empty() || !more, "a list that does not end");
            if !more {
                break;
            }
            after = entries.last().unwrap().0.clone();
        }
        assert_eq!(listed, 3000);
        assert!(requests >= least_requests, "{requests} requests at {limit}");
    }
}

#[test]
fn a_folder_changed_in_a_transaction_is_listed_as_the_transaction_has_it() {
    let (mut rig, s) = configured(NO_AGE);
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    let mut names: std::collections::BTreeSet<String> = (0..1200).map(|n| format!("f{n:05}")).collect();
    many(&mut rig, s, dir, &names.iter().cloned().collect::<Vec<_>>());
    let txn = begin(&mut rig, s);
    let remove = |rig: &mut Rig<MemDevice>, name: &str| {
        rig.ok(s, op::REMOVE, [dir, txn, name.len() as u64, 0], name.as_bytes());
    };
    let create = |rig: &mut Rig<MemDevice>, name: &str| {
        let handle = rig.ok(s, op::CREATE, [dir, txn, name.len() as u64, kind::FILE], name.as_bytes()).0[0];
        rig.ok(s, op::RELEASE, [handle, 0, 0, 0], &[]);
    };
    // Before the first, between, after the last; the first, a run across the
    // end of a batch, and the last removed.
    for name in ["a", "a0", "f00100x", "f00511x", "z", "zz"] {
        create(&mut rig, name);
        names.insert(name.to_string());
    }
    for n in [0, 1199].into_iter().chain(505..520) {
        remove(&mut rig, &format!("f{n:05}"));
        names.remove(&format!("f{n:05}"));
    }
    // Removed and made again.
    remove(&mut rig, "f00700");
    create(&mut rig, "f00700");
    let listed: Vec<String> = all(&mut rig, s, dir, txn).into_iter().map(|(name, _)| name).collect();
    assert_eq!(listed, names.iter().cloned().collect::<Vec<_>>());
    assert_eq!(rig.call(s, op::REMOVE, [ROOT_HANDLE, txn, 4, 0], b"many").0, status::NOT_EMPTY);
    for name in &names {
        remove(&mut rig, name);
    }
    assert!(all(&mut rig, s, dir, txn).is_empty());
    rig.ok(s, op::REMOVE, [ROOT_HANDLE, txn, 4, 0], b"many");
    rig.ok(s, op::ABORT, [txn, 0, 0, 0], &[]);
}

#[test]
fn a_handle_is_not_kept_for_a_request_that_ends_in_full() {
    let (mut rig, s) = configured(Config { txn_bytes: 0, ..NO_AGE });
    rig.create(s, ROOT_HANDLE, "there", kind::FILE);
    for n in 0..HANDLES + 8 {
        let txn = begin(&mut rig, s);
        assert_eq!(rig.call(s, op::LOOKUP, [ROOT_HANDLE, txn, 5, 0], b"there").0, status::FULL, "{n}");
        let txn = begin(&mut rig, s);
        assert_eq!(rig.call(s, op::CREATE, [ROOT_HANDLE, txn, 3, kind::FILE], b"new").0, status::FULL, "{n}");
    }
    assert!(rig.lookup(s, ROOT_HANDLE, "there").is_ok());
}

#[test]
fn a_read_that_finds_damage_is_bounded_all_the_same() {
    let (mut rig, s) = configured(Config { txn_bytes: 8 << 10, ..NO_AGE });
    let dir = rig.create(s, ROOT_HANDLE, "many", kind::DIR);
    many(&mut rig, s, dir, &(0..600).map(|n| format!("f{n:05}")).collect::<Vec<_>>());
    let image = rig.service.fs().unwrap().device().image().to_vec();
    // A block whose damage a list of the folder finds, and its lookup not.
    let (mut rig, s, dir) = (0..image.len() / 4096)
        .filter(|block| image[block * 4096..][..4096].iter().any(|&b| b != 0))
        .find_map(|block| {
            let mut copy = image.clone();
            copy[block * 4096 + 100] ^= 1;
            let fs = Fs::open(MemDevice::from_image(copy), Default::default()).ok()?;
            let service = Service::new(fs, Config { txn_bytes: 8 << 10, ..NO_AGE });
            let mut rig = Rig { service, buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
            let s = rig.open(Rights::ALL).unwrap();
            let dir = rig.lookup(s, ROOT_HANDLE, "many").ok()?;
            (rig.call(s, op::LIST, [dir, 0, 0, 0], &[]).0 == status::CORRUPT).then_some((rig, s, dir))
        })
        .expect("no block was found whose damage a list finds");
    for label in [op::LIST, op::LIST_STAT] {
        let txn = begin(&mut rig, s);
        let mut said = Vec::new();
        for n in 0..200 {
            let after = format!("a{n:0100}");
            let status = rig.call(s, label, [dir, txn, after.len() as u64, BUFFER as u64], after.as_bytes()).0;
            said.push(status);
            if status != status::CORRUPT {
                break;
            }
        }
        // What is wrong is still what is said, and then the transaction is gone.
        assert_eq!(said.last(), Some(&status::ABORTED), "{label}: {said:?}");
        assert!((5..100).contains(&said.len()), "{label}: {}", said.len());
    }
}

#[test]
fn a_list_starts_after_no_more_than_a_name() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let long = [b'a'; 256];
    for label in [op::LIST, op::LIST_STAT] {
        assert_eq!(rig.call(s, label, [ROOT_HANDLE, 0, 255, BUFFER as u64], &long[..255]).0, status::OK);
        assert_eq!(rig.call(s, label, [ROOT_HANDLE, 0, 256, BUFFER as u64], &long).0, status::BAD_NAME);
    }
}

#[test]
fn a_transaction_counts_the_pages_it_holds() {
    const PAGE: u64 = 4096;
    let mut fs = Fs::format(MemDevice::new(1024), FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() }).unwrap();
    let root = fs.root();
    let mut txn = fs.begin();
    // What it reads: a page, until the keys fill it.
    for name in [8, 248] {
        assert!(fs.lookup(Some(&mut txn), &root, &"n".repeat(name)).is_err());
        assert_eq!(txn.noted(), PAGE, "after a name of {name} bytes");
    }
    // A listed range: a page of ranges.
    fs.list(Some(&mut txn), &root, None, 10).unwrap();
    assert_eq!(txn.noted(), 2 * PAGE);
    // Each key once, whatever is asked again; asked in rising order, they
    // fill their pages.
    for _ in 0..2 {
        for n in 0..1000 {
            assert!(fs.lookup(Some(&mut txn), &root, &format!("{n:0100}")).is_err());
        }
        let keys = 1000 * (5 + 109);
        assert!((keys..3 * keys).contains(&txn.noted()), "{}", txn.noted());
    }
    // What it changes: pages too, and a long value pages of its own.
    assert_eq!(txn.held(), txn.noted());
    let file = fs.create_file(&mut txn, &root, "name").unwrap();
    assert_eq!(txn.held() - txn.noted(), PAGE);
    fs.write(&mut txn, &file, 0, &[7; 3000]).unwrap();
    assert_eq!(txn.held() - txn.noted(), 2 * PAGE);
}

/// A file of more chunks than one change may drop is cut and removed in
/// changes of the service's own; in a client's transaction, which is one
/// change, it is refused.
#[test]
fn a_file_of_very_many_chunks_is_truncated_and_removed() {
    let mut rig = Rig::new(MemDevice::new(32 << 10));
    let s = rig.open(Rights::ALL).unwrap();
    let pieces = 640u64;
    let fill = |rig: &mut Rig<MemDevice>, name: &str| {
        let file = rig.create(s, ROOT_HANDLE, name, kind::FILE | 12 << 16);
        for n in 0..pieces {
            rig.ok(s, op::WRITE, [file, 0, n << 16, 1 << 16], &[(n % 200) as u8 + 1; 1 << 16]);
        }
        file
    };
    let cut = fill(&mut rig, "cut");
    let gone = fill(&mut rig, "gone");
    let (words, _) = rig.ok(s, op::BEGIN, [0; 4], &[]);
    let txn = words[0];
    assert_eq!(rig.call(s, op::TRUNCATE, [cut, txn, 0, 0], &[]).0, status::FULL);
    assert_eq!(rig.call(s, op::REMOVE, [ROOT_HANDLE, txn, 4, 0], b"gone").0, status::FULL);
    rig.ok(s, op::TRUNCATE | DURABLE, [cut, 0, 5000, 0], &[]);
    let (words, _) = rig.ok(s, op::STAT, [cut, 0, 0, 0], &[]);
    assert_eq!(words[0], 5000);
    assert_eq!(rig.read(s, cut, 0, 10_000).unwrap(), [1; 5000]);
    rig.ok(s, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 4, 0], b"gone");
    assert_eq!(rig.lookup(s, ROOT_HANDLE, "gone"), Err(status::NOT_FOUND));
    assert_eq!(rig.call(s, op::STAT, [gone, 0, 0, 0], &[]).0, status::REMOVED);
    rig.sound();
}

// ---- a transaction overtaken by another commit ----

#[test]
fn a_file_changed_under_a_transaction_answers_conflict_and_not_corrupt() {
    let mut rig = rig();
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    rig.service = Service::new(Fs::format(MemDevice::new(1024), options).unwrap(), Config::F3);
    let a = rig.open(Rights::ALL).unwrap();
    let b = rig.open(Rights::ALL).unwrap();
    let mine = rig.create(a, ROOT_HANDLE, "f", kind::FILE);
    rig.write(a, mine, 0, b"small");
    let theirs = rig.lookup(b, ROOT_HANDLE, "f").unwrap();
    // Two transactions that hold the record, and another commit that
    // makes the file too long to be inline.
    let writing = begin(&mut rig, a);
    rig.ok(a, op::SET_NEVER_PURGE, [mine, writing, 1, 0], &[]);
    let reading = begin(&mut rig, a);
    rig.ok(a, op::SET_NEVER_PURGE, [mine, reading, 1, 0], &[]);
    rig.write(b, theirs, 0, &[7; 9000]);

    // A read says so and leaves the transaction open.
    assert_eq!(rig.call(a, op::READ, [mine, reading, 0, 100], &[]).0, status::CONFLICT);
    assert_eq!(rig.call(a, op::COMMIT, [reading, 0, 0, 0], &[]).0, status::CONFLICT);
    // A change that could not be made ends it, as every refusal of a
    // change does.
    assert_eq!(rig.call(a, op::WRITE, [mine, writing, 1, 1], b"y").0, status::CONFLICT);
    assert_eq!(rig.call(a, op::COMMIT, [writing, 0, 0, 0], &[]).0, status::ABORTED);
    // Asked again, it is done.
    let again = begin(&mut rig, a);
    rig.ok(a, op::WRITE, [mine, again, 1, 1], b"y");
    rig.ok(a, op::COMMIT, [again, 0, 0, 0], &[]);
    assert_eq!(rig.read(a, mine, 0, 3).unwrap(), [7, b'y', 7]);
    rig.sound();
}

/// Review of the derived grant, M1: a program that may only list asks for 400
/// lists in one transaction, each after a long name. A name of no folder's is
/// refused and nothing is noted of it; the longest there is counts, and ends
/// the transaction at what one may hold.
#[test]
fn lists_of_a_derived_grant_note_no_more_than_a_transaction_may_hold() {
    let (mut rig, shell) = configured(NO_AGE);
    let folder = rig.create(shell, ROOT_HANDLE, "in", kind::DIR);
    let badge = derive(&mut rig, shell, &[(folder, Rights::LIST.0)], 0).unwrap();
    let program = rig.service.open(badge, proto::VERSION, rig.now).unwrap().slot;
    for label in [op::LIST, op::LIST_STAT] {
        let txn = begin(&mut rig, program);
        let long = vec![b'a'; 65_000];
        for _ in 0..400 {
            let said = rig.call(program, label, [1, txn, long.len() as u64, BUFFER as u64], &long).0;
            assert_eq!(said, status::BAD_NAME);
        }
        rig.ok(program, op::ABORT, [txn, 0, 0, 0], &[]);
        // Names a folder could hold, all of them different.
        let txn = begin(&mut rig, program);
        let mut answered = 0;
        let said = loop {
            let name = format!("{answered:0255}");
            match rig.call(program, label, [1, txn, 255, BUFFER as u64], name.as_bytes()).0 {
                status::OK => answered += 1,
                other => break other,
            }
            assert!(answered < 20_000, "nothing held the transaction back");
        };
        assert_eq!(said, status::FULL, "after {answered}");
        assert_eq!(rig.call(program, label, [1, txn, 0, BUFFER as u64], &[]).0, status::ABORTED);
    }
}

/// A file that is never purged is not handed to a program to be written: what
/// it wrote would be kept for good. A folder that holds one is.
#[test]
fn a_never_purge_file_is_not_named_to_be_written() {
    let (mut rig, shell, inside, _) = granting();
    let kept = rig.create(shell, inside, "kept", kind::FILE);
    rig.ok(shell, op::SET_NEVER_PURGE, [kept, 0, 1, 0], &[]);
    assert_eq!(derive(&mut rig, shell, &[(kept, WRITING)], 0), Err(status::NEVER_PURGE));
    assert!(derive(&mut rig, shell, &[(kept, READING)], 0).is_ok());
    let badge = derive(&mut rig, shell, &[(inside, WRITING)], 0).unwrap();
    let program = rig.service.open(badge, proto::VERSION, rig.now).unwrap().slot;
    let file = rig.lookup(program, 1, "kept").unwrap();
    rig.ok(program, op::WRITE, [file, 0, 0, 1], b"x");
}

/// The entries `PAST` answers for `path`, page by page.
fn past(rig: &mut Rig<MemDevice>, slot: usize, path: &str) -> Vec<proto::Past> {
    let (mut before, mut all) = (0, Vec::new());
    loop {
        let (words, out) = rig.ok(slot, op::PAST, [ROOT_HANDLE, before, path.len() as u64, 0], path.as_bytes());
        let mut rest = &out[..];
        while let Some((entry, more)) = proto::Past::first(rest) {
            all.push(entry);
            rest = more;
        }
        if words[2] == 0 {
            return all;
        }
        assert!(before == 0 || words[2] < before, "it does not go on");
        before = words[2];
    }
}

/// The names `GONE` answers for the folder `dir`.
fn gone(rig: &mut Rig<MemDevice>, slot: usize, dir: u64) -> Vec<String> {
    let (mut cursor, mut after, mut all) = (0, String::new(), Vec::new());
    loop {
        let (words, out) = rig.ok(slot, op::GONE, [dir, cursor, after.len() as u64, 0], after.as_bytes());
        let mut rest = &out[..];
        let mut last = String::new();
        while let Some(((commit, _, _, name, _, _), more)) = proto::gone(rest) {
            last = String::from_utf8(name.to_vec()).unwrap();
            if commit != 0 {
                all.push(last.clone());
            }
            rest = more;
        }
        if words[2] == 0 {
            all.sort();
            all.dedup();
            return all;
        }
        after = if words[2] & proto::GONE_CUT == 0 { String::new() } else { last };
        cursor = words[2];
    }
}

/// Every source `TIME_READ` can give has its note, and one it cannot give yet claims nothing.
#[test]
fn every_source_of_the_clock_has_its_note() {
    use abi::time::{source, standing};
    use nacre_files::service::said_of;
    let note = |from, rests, bound| said_of(from, rests, bound).note();
    for from in [source::FIRMWARE, source::CMOS] {
        for rests in [standing::NONE, standing::CMOS_ALONE, standing::UNCONFIRMED, standing::FIRMWARE_UNZONED, standing::DISAGREES_ZONED, standing::DISAGREES_UNZONED, 99] {
            assert_eq!(note(from, rests, None), "time=hw", "{from} {rests}");
        }
        for rests in [standing::CONFIRMED, standing::FIRMWARE_ZONED] {
            assert_eq!(note(from, rests, None), "time=hw-zone", "{from} {rests}");
        }
    }
    for (from, said) in [
        (source::PL031, "time=hw"),
        (source::ZONE, "time=hw-zone"),
        (source::SET, "time=hand"),
        (source::NETWORK, "time=net"),
        (source::UNPROVEN, "time=net-unproven"),
        (source::NONE, ""),
        (8, ""),
        (255, ""),
    ] {
        assert_eq!(note(from, standing::CONFIRMED, None), said, "{from}");
    }
    // The bound is said in whole seconds, never less than it is, and what is written is read back.
    assert_eq!(note(source::NETWORK, 0, Some(1)), "time=net,±1s");
    assert_eq!(note(source::NETWORK, 0, Some(1_500_000_000)), "time=net,±2s");
    assert_eq!(note(99, 0, Some(1)), "");
    for bound in [None, Some(1), Some(u64::MAX)] {
        assert_eq!(TimeKind::of_note(&note(source::UNPROVEN, 0, bound)), TimeKind::Unproven);
    }
}

/// `versions` is told how far each time can be trusted: what the program said of the clock when the commit was made, and nothing
/// for a commit made before it said anything.
#[test]
fn a_version_and_a_gone_name_carry_their_clocks_kind() {
    let mut rig = rig();
    let s = rig.open(Rights::ALL).unwrap();
    let file = rig.create(s, ROOT_HANDLE, "a", kind::FILE);
    rig.ok(s, op::SYNC, [0; 4], &[]);
    rig.kind = TimeKind::Hand;
    rig.now += SECOND;
    rig.write(s, file, 0, b"by hand");
    rig.ok(s, op::SYNC, [0; 4], &[]);
    rig.kind = TimeKind::Network;
    rig.now += SECOND;
    rig.write(s, file, 0, b"by the network");
    rig.ok(s, op::SYNC, [0; 4], &[]);
    let entries = past(&mut rig, s, "a");
    let kinds: Vec<u8> = entries.iter().filter(|e| e.commit != 0).map(|e| e.clock).collect();
    assert_eq!(kinds, [TimeKind::Network as u8, TimeKind::Hand as u8, TimeKind::Unknown as u8]);
    assert!(entries.iter().filter(|e| e.commit != 0).all(|e| e.wall != i64::MIN));
    rig.ok(s, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 1, 0], b"a");
    let (_, out) = rig.ok(s, op::GONE, [ROOT_HANDLE, 0, 0, 0], &[]);
    let ((commit, _, _, name, wall, clock), _) = proto::gone(&out).unwrap();
    assert_eq!((name, clock), (&b"a"[..], TimeKind::Network as u8));
    assert_eq!(wall as i64, entries.iter().find(|e| e.commit == commit).unwrap().wall);
    rig.sound();
}

#[test]
fn what_a_path_named_before_and_what_left_a_folder() {
    let (mut rig, shell, inside, _) = granting();
    let a = rig.lookup(shell, inside, "a").unwrap();
    rig.write(shell, a, 0, b"second!");
    // Replaced by another object under the same name, then removed.
    let new = rig.create(shell, inside, "new", kind::FILE);
    rig.write(shell, new, 0, b"third");
    rig.ok(shell, op::REMOVE | DURABLE, [inside, 0, 1, 0], b"a");
    rig.ok(shell, op::RENAME | DURABLE, [inside, 0, inside, 3 | 1 << 32], b"newa");
    let sizes: Vec<u64> = past(&mut rig, shell, "in/a").iter().map(|p| p.size).collect();
    // Now; then each commit's run, newest first. Created empty in the oldest.
    assert_eq!(sizes[0], 5);
    let mut forms = sizes.clone();
    forms.dedup();
    assert_eq!(forms, [5, 7, 6, 0]);
    let entries = past(&mut rig, shell, "in/a");
    assert_eq!(entries[0].commit, 0);
    for entry in &entries[1..] {
        let (words, _) = rig.ok(shell, op::OPEN_AT, [ROOT_HANDLE, entry.commit, 0, 0], &[]);
        let then = rig.lookup(shell, words[0], "in/a").unwrap();
        assert_eq!(rig.read(shell, then, 0, 100).unwrap().len() as u64, entry.size);
        rig.ok(shell, op::RELEASE, [then, 0, 0, 0], &[]);
        rig.ok(shell, op::RELEASE, [words[0], 0, 0, 0], &[]);
    }
    assert_eq!(gone(&mut rig, shell, inside), ["new"]);
    rig.ok(shell, op::REMOVE | DURABLE, [inside, 0, 1, 0], b"a");
    assert_eq!(gone(&mut rig, shell, inside), ["a", "new"]);
    assert!(past(&mut rig, shell, "in/a").iter().all(|p| p.commit != 0));
    assert_eq!(past(&mut rig, shell, "in/never"), []);
    // A path is names, walked downward: no spelling goes round a refusal.
    for spelled in ["./in/a", "in/../in/a", "/in/a", "in//a", "in/a/"] {
        let status = rig.call(shell, op::PAST, [ROOT_HANDLE, 0, spelled.len() as u64, 0], spelled.as_bytes()).0;
        assert_eq!(status, status::BAD_NAME, "{spelled}");
    }
    rig.sound();
}

#[test]
fn a_long_history_is_answered_in_parts() {
    let mut rig = Rig::new(MemDevice::new(16 << 10));
    let shell = rig.open(Rights::ALL).unwrap();
    let inside = rig.create(shell, ROOT_HANDLE, "in", kind::DIR);
    let a = rig.create(shell, inside, "a", kind::FILE);
    rig.write(shell, a, 0, b"inside");
    rig.create(shell, inside, "early", kind::FILE);
    rig.ok(shell, op::REMOVE | DURABLE, [inside, 0, 5, 0], b"early");
    for n in 0..2 * proto::PAST_BATCH as u64 + 10 {
        let made = rig.create(shell, ROOT_HANDLE, &format!("other-{n}"), kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
    }
    rig.write(shell, a, 0, b"changed!!");
    let (words, _) = rig.ok(shell, op::PAST, [ROOT_HANDLE, 0, 4, 0], b"in/a");
    assert_ne!(words[2], 0, "one answer looked at all of it");
    let mut sizes: Vec<u64> = past(&mut rig, shell, "in/a").iter().map(|p| p.size).collect();
    sizes.dedup();
    assert_eq!(sizes, [9, 6, 0]);
    assert_eq!(gone(&mut rig, shell, inside), ["early"]);
}

#[test]
fn a_program_reads_nothing_of_the_past() {
    let (mut rig, shell, inside, out) = granting();
    let badge = derive(&mut rig, shell, &[(inside, READING), (out, WRITING)], 0).unwrap();
    let program = opened(&mut rig, badge).unwrap();
    let a = rig.lookup(program, 1, "a").unwrap();
    for (label, words, input) in [
        (op::PAST, [1, 0, 1, 0], &b"a"[..]),
        (op::GONE, [1, 0, 0, 0], b""),
        (op::OPEN_AT, [1, 1, 0, 0], b""),
        (op::OPEN_AT, [a, 1, 0, 0], b""),
        (op::VERSIONS, [a, 0, 0, 0], b""),
    ] {
        assert_eq!(rig.call(program, label, words, input).0, status::DENIED, "{label}");
    }
    // Nor is it given the right: asking `DERIVE` for it is refused.
    assert_eq!(derive(&mut rig, shell, &[(inside, READING | Rights::HISTORY.0)], 0), Err(status::INVALID));
    // And a past folder is no folder to ask about.
    let (words, _) = rig.ok(shell, op::OPEN_AT, [ROOT_HANDLE, 1, 0, 0], &[]);
    assert_eq!(rig.call(shell, op::PAST, [words[0], 0, 1, 0], b"a").0, status::DENIED);
}

/// What a file held while it was in a folder of its own is found by that path
/// only, and not by the one it was moved to.
#[test]
fn a_moved_file_brings_no_past_to_its_new_path() {
    let (mut rig, shell, inside, _) = granting();
    let hidden = rig.create(shell, ROOT_HANDLE, ".nacre", kind::DIR);
    let x = rig.create(shell, hidden, "x", kind::FILE);
    rig.write(shell, x, 0, b"the shell's own");
    rig.ok(shell, op::TRUNCATE | DURABLE, [x, 0, 0, 0], &[]);
    rig.write(shell, x, 0, b"given");
    rig.ok(shell, op::RENAME | DURABLE, [hidden, 0, inside, 1 | 1 << 32], b"xx");
    let seen = past(&mut rig, shell, "in/x");
    assert!(seen.iter().all(|p| p.size == 5), "{seen:?}");
    assert_eq!(gone(&mut rig, shell, inside), Vec::<String>::new());
    // The older version of the folder has no `x`.
    let oldest = seen.last().unwrap().commit;
    let (words, _) = rig.ok(shell, op::OPEN_AT, [ROOT_HANDLE, oldest - 1, 0, 0], &[]);
    assert_eq!(rig.lookup(shell, words[0], "in/x"), Err(status::NOT_FOUND));
}

/// Measured, not asserted on time: `cargo test -p nacre-files --release --test
/// service long_history_costs -- --ignored --nocapture`.
#[test]
#[ignore]
fn long_history_costs() {
    let mut rig = Rig::new(MemDevice::new(256 << 10));
    // Nothing is dropped by age while the clock is not confirmed.
    rig.confirmed = false;
    let shell = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(shell, ROOT_HANDLE, "d", kind::DIR);
    for n in 0..10_000 {
        let made = rig.create(shell, dir, &format!("name-{n:05}"), kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
    }
    for n in 0..100 {
        let name = format!("name-{:05}", n * 97 + 1);
        rig.ok(shell, op::REMOVE | DURABLE, [dir, 0, name.len() as u64, 0], name.as_bytes());
    }
    println!("{} commits", rig.service.fs().unwrap().commits().unwrap().len());
    let count = |rig: &mut Rig<MemDevice>| rig.service.fs().unwrap().device_reads();
    let (start, reads) = (std::time::Instant::now(), count(&mut rig));
    let entries = past(&mut rig, shell, "d/name-00097");
    println!("versions of one name: {} entries, {} reads, {:?}", entries.len(), count(&mut rig) - reads, start.elapsed());
    let (start, reads) = (std::time::Instant::now(), count(&mut rig));
    let names = gone(&mut rig, shell, dir);
    println!("names gone from the folder: {}, {} reads, {:?}", names.len(), count(&mut rig) - reads, start.elapsed());
}

#[test]
fn every_name_that_left_is_said_however_the_answers_are_cut() {
    let mut rig = Rig::new(MemDevice::new(32 << 10));
    rig.confirmed = false;
    let shell = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(shell, ROOT_HANDLE, "d", kind::DIR);
    let long = |n: usize| format!("{}-{n:03}", "n".repeat(240));
    for n in 0..600 {
        let made = rig.create(shell, dir, &long(n), kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
    }
    // One commit for most of them, more than one answer holds; then some in
    // commits of their own.
    for n in 0..600 {
        let label = if n < 400 { op::REMOVE } else { op::REMOVE | DURABLE };
        rig.ok(shell, label, [dir, 0, long(n).len() as u64, 0], long(n).as_bytes());
    }
    rig.ok(shell, op::SYNC, [0; 4], &[]);
    assert_eq!(gone(&mut rig, shell, dir), (0..600).map(long).collect::<Vec<_>>());
}

/// Reads of the drive that one request made.
fn reads_of(rig: &mut Rig<MemDevice>, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u64, [u64; 4]) {
    let before = rig.service.fs().unwrap().device_reads();
    let (words, _) = rig.ok(slot, label, words, input);
    (rig.service.fs().unwrap().device_reads() - before, words)
}

/// One pair of commits with much changed in it, in the folder and beside it,
/// as when the commits between have been given up: no request does it all.
#[test]
fn one_request_of_gone_stays_small_within_one_commit() {
    // Room for every commit, until they are given up here.
    let mut rig = Rig::new(MemDevice::new(256 << 10));
    rig.confirmed = false;
    let shell = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(shell, ROOT_HANDLE, "d", kind::DIR);
    let other = rig.create(shell, ROOT_HANDLE, "other", kind::DIR);
    let name = |n: usize| format!("name-{n:05}-{}", "x".repeat(100));
    for n in 0..3000 {
        for folder in [dir, other] {
            let made = rig.create(shell, folder, &name(n), kind::FILE);
            rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
        }
    }
    rig.ok(shell, op::SYNC, [0; 4], &[]);
    let before = *rig.service.fs().unwrap().commits().unwrap().last().map(|c| &c.sequence).unwrap();
    for n in 0..3000 {
        for folder in [dir, other] {
            // Every second name of `d` goes; the rest of both get another object.
            rig.ok(shell, op::REMOVE, [folder, 0, name(n).len() as u64, 0], name(n).as_bytes());
            if n % 2 == 1 || folder == other {
                let made = rig.create(shell, folder, &name(n), kind::FILE);
                rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
            }
        }
    }
    rig.ok(shell, op::SYNC, [0; 4], &[]);
    let fs = rig.service.fs().unwrap();
    let all: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
    for &between in &all[..all.len() - 1] {
        if between != before {
            fs.drop_commit(between).unwrap();
        }
    }
    assert_eq!(fs.commits().unwrap().len(), 2);
    let (reads, words) = reads_of(&mut rig, shell, op::GONE, [dir, 0, 0, 0], &[]);
    assert!(reads < 400, "{reads}");
    assert_ne!(words[2] & proto::GONE_CUT, 0);
    let names = gone(&mut rig, shell, dir);
    assert_eq!(names, (0..3000).step_by(2).map(name).collect::<Vec<_>>());
}

#[test]
fn a_cursor_of_gone_whose_commit_was_given_up_goes_on() {
    let (mut rig, shell, inside, _) = granting();
    rig.create(shell, inside, "early", kind::FILE);
    rig.ok(shell, op::REMOVE | DURABLE, [inside, 0, 5, 0], b"early");
    for n in 0..proto::PAST_BATCH + 10 {
        let made = rig.create(shell, ROOT_HANDLE, &format!("other-{n}"), kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
    }
    let (words, _) = rig.ok(shell, op::GONE, [inside, 0, 0, 0], &[]);
    let cursor = words[2];
    assert!(cursor != 0 && cursor & proto::GONE_CUT == 0);
    rig.service.fs().unwrap().drop_commit(cursor).unwrap();
    let (words, _) = rig.ok(shell, op::GONE, [inside, cursor, 0, 0], &[]);
    assert_eq!(words[0], 1, "`early` is still to be said");
}

/// A pool that takes no writes: asking to save fails, and the past is there.
#[test]
fn the_past_is_read_where_nothing_can_be_saved() {
    let (mut rig, shell, _, _) = granting();
    rig.ok(shell, op::SYNC, [0; 4], &[]);
    let image = rig.service.fs().unwrap().device().clone().into_image();
    let options = nacre_fs::OpenOptions { read_only: true, ..Default::default() };
    let fs = Fs::open(MemDevice::from_image(image), options).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), ..rig };
    let shell = rig.open(Rights::ALL).unwrap();
    let inside_now = rig.lookup(shell, ROOT_HANDLE, "in").unwrap();
    assert_eq!(past(&mut rig, shell, "in/a")[0].size, 6);
    assert_eq!(gone(&mut rig, shell, inside_now), Vec::<String>::new());
    let saved = rig.call(shell, op::SYNC, [0; 4], &[]).0;
    assert!(matches!(saved, status::OK | status::READ_ONLY), "{saved}");
}

/// Kept commits `between` the first and the last given up.
fn thin(rig: &mut Rig<MemDevice>, before: u64) {
    let fs = rig.service.fs().unwrap();
    let all: Vec<u64> = fs.commits().unwrap().iter().map(|c| c.sequence).collect();
    for &between in &all[..all.len() - 1] {
        if between != before {
            fs.drop_commit(between).unwrap();
        }
    }
}

/// The answer is full just as a pair of commits ends, and the next begins: the
/// pair is then asked from its start, and no name of it is passed over.
#[test]
fn an_answer_full_at_a_pairs_end_loses_no_name() {
    let mut rig = Rig::new(MemDevice::new(32 << 10));
    rig.confirmed = false;
    let shell = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(shell, ROOT_HANDLE, "d", kind::DIR);
    let long = |n: usize| format!("{}-{n:03}", "n".repeat(233));
    for n in 0..300 {
        let made = rig.create(shell, dir, &long(n), kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
    }
    for ten in 0..30 {
        let txn = rig.ok(shell, op::BEGIN, [0; 4], &[]).0[0];
        for n in ten * 10..ten * 10 + 10 {
            rig.ok(shell, op::REMOVE, [dir, txn, long(n).len() as u64, 0], long(n).as_bytes());
        }
        rig.ok(shell, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
    }
    assert_eq!(gone(&mut rig, shell, dir), (0..300).map(long).collect::<Vec<_>>());
}

/// Much rewritten between two commits and no name different in the end: what
/// the comparing alone reads is bounded too.
#[test]
fn comparing_one_pair_ends_after_enough_reads() {
    // A request that is to end after few reads, so that few names show it.
    let device = MemDevice::new(256 << 10);
    let options = FormatOptions { pool: *b"file service pl!", ..FormatOptions::default() };
    let service = Service::new(Fs::format(device, options).unwrap(), Config { list_reads: 4, ..Config::F3 });
    let mut rig = Rig { service, confirmed: false, ..Rig::new(MemDevice::new(1024)) };
    let shell = rig.open(Rights::ALL).unwrap();
    let dir = rig.create(shell, ROOT_HANDLE, "d", kind::DIR);
    let name = |n: usize| format!("name-{n:05}");
    for n in 0..12_000 {
        let made = rig.create(shell, dir, &name(n), kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
    }
    rig.ok(shell, op::SYNC, [0; 4], &[]);
    let before = rig.service.fs().unwrap().commits().unwrap().last().unwrap().sequence;
    for n in (0..12_000).step_by(8) {
        let temporary = format!("{}x", name(n));
        let made = rig.create(shell, dir, &temporary, kind::FILE);
        rig.ok(shell, op::RELEASE, [made, 0, 0, 0], &[]);
        rig.ok(shell, op::REMOVE, [dir, 0, temporary.len() as u64, 0], temporary.as_bytes());
    }
    rig.ok(shell, op::SYNC, [0; 4], &[]);
    thin(&mut rig, before);
    let (reads, words) = reads_of(&mut rig, shell, op::GONE, [dir, 0, 0, 0], &[]);
    assert!(reads < 40, "{reads}");
    assert_ne!(words[2] & proto::GONE_CUT, 0);
    assert_eq!(gone(&mut rig, shell, dir), Vec::<String>::new());
}

/// A stick's pool (`docs/design-pearl-sticks.md` 7.1, (a) 5): a service that holds until a change is made writes nothing by itself. The
/// history is old, the clock confirmed and years ahead, and the passes go on for half an hour: nothing is dropped and the device is not written,
/// `SYNC` writes no root; after one change the same passes thin the history (the control, so that this test can fail).
#[test]
fn a_held_pool_writes_nothing_until_a_change_is_made() {
    const YEARS_40: i64 = 40 * 365 * 86400;
    let held_rig = |hold: bool| {
        let mut rig = rig_with_history(100);
        let image = rig.service.fs().unwrap().device().image().to_vec();
        let fs = Fs::open(MemDevice::from_image(image), Default::default()).unwrap();
        let mut service = Service::new(fs, Config::F3);
        if hold {
            service = service.hold_until_change();
        }
        Rig { service, buffer: vec![0; BUFFER], now: SECOND + YEARS_40 as u64 * SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown }
    };
    let commits = |rig: &mut Rig<MemDevice>, s| rig.ok(s, op::COMMITS, [ROOT_HANDLE, 0, 0, 0], &[]).0[0];
    let passes = |rig: &mut Rig<MemDevice>| {
        for _ in 0..30 {
            rig.now += 61 * SECOND;
            let clock = rig.clock();
            rig.service.tick(&clock);
        }
    };
    let mut rig = held_rig(true);
    assert!(rig.service.untouched());
    let image = rig.service.fs().unwrap().device().image().to_vec();
    let s = rig.open(Rights::ALL).unwrap();
    let before = commits(&mut rig, s);
    assert!(before >= 100);
    passes(&mut rig);
    assert_eq!(commits(&mut rig, s), before, "a held pool dropped history");
    // A SYNC from any client is answered and writes nothing.
    rig.ok(s, op::SYNC, [0; 4], &[]);
    // Nor does a transaction that changed nothing.
    let (one, _) = rig.ok(s, op::BEGIN, [0; 4], &[]);
    rig.ok(s, op::COMMIT, [one[0], 0, 0, 0], &[]);
    passes(&mut rig);
    assert!(rig.service.untouched());
    assert_eq!(rig.service.fs().unwrap().device().image(), &image[..], "the device was written by a service that holds until a change");
    // One change, and the same passes thin the history.
    let file = rig.lookup(s, ROOT_HANDLE, "ledger").unwrap();
    rig.write(s, file, 0, b"a change");
    assert!(!rig.service.untouched());
    passes(&mut rig);
    assert!(commits(&mut rig, s) < before / 2, "after a change the control must lose history or the test shows nothing");
    // The control: the same pool, not held, loses history without any change.
    let mut loose = held_rig(false);
    let s = loose.open(Rights::ALL).unwrap();
    let before = commits(&mut loose, s);
    passes(&mut loose);
    assert!(commits(&mut loose, s) < before / 2, "the unheld control must lose history");
}

/// A held pool lets its retention minute go by without the pass, and its next deadline moves on: the program must not wake every 10 ms.
#[test]
fn a_held_pool_does_not_make_the_program_wake_every_ten_milliseconds() {
    let mut rig = rig_with_history(5);
    let image = rig.service.fs().unwrap().device().image().to_vec();
    let fs = Fs::open(MemDevice::from_image(image), Default::default()).unwrap();
    rig.service = Service::new(fs, Config::F3).hold_until_change();
    rig.now += 70 * SECOND;
    let clock = rig.clock();
    rig.service.tick(&clock);
    assert!(rig.service.untouched());
    assert!(rig.service.next_deadline(rig.now) > rig.now + SECOND, "a held pool's deadline is past");
}

/// A request that is refused for want of space may have written: then the pool does not say that it is untouched.
#[test]
fn a_held_pool_that_was_written_for_a_refused_request_is_not_untouched() {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let mut full = Fs::format(MemDevice::new(512), options).unwrap();
    // First with content, then with names, until an opening has no room for
    // one more name.
    let mut image = full.device().image().to_vec();
    let mut bytes = 8192;
    for n in 0.. {
        let root = full.root();
        let mut txn = full.begin();
        let file = full.create_file(&mut txn, &root, &format!("f{n}")).unwrap();
        full.write(&mut txn, &file, 0, &vec![1; bytes]).unwrap();
        let done = full.commit(txn, nacre_fs::Durability::Durable);
        if done.is_err() && bytes == 0 {
            break;
        }
        if done.is_err() {
            bytes = 0;
        } else {
            image = full.into_device().into_image();
        }
        full = Fs::open(MemDevice::from_image(image.clone()), Default::default()).unwrap();
    }
    let fs = Fs::open(MemDevice::from_image(image.clone()), Default::default()).unwrap();
    let mut rig = rig_with_history(1);
    rig.service = Service::new(fs, Config::F3).hold_until_change();
    let s = rig.open(Rights::ALL).unwrap();
    assert_eq!(rig.call(s, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 3, kind::FILE], b"new").0, status::NO_SPACE);
    let wrote = rig.service.fs().unwrap().device().image() != &image[..];
    assert!(wrote, "the case was not met");
    assert!(!rig.service.untouched());
}

/// A held pool that is read only answers a `SYNC` as it did: `READ_ONLY`, not `OK`.
#[test]
fn a_held_read_only_pool_still_refuses_a_sync() {
    let mut rig = rig_with_history(5);
    let image = rig.service.fs().unwrap().device().image().to_vec();
    let fs = Fs::open(MemDevice::from_image(image), nacre_fs::OpenOptions { read_only: true, ..Default::default() }).unwrap();
    rig.service = Service::new(fs, Config::F3).hold_until_change();
    let s = rig.open(Rights::ALL).unwrap();
    assert_eq!(rig.call(s, op::SYNC, [0; 4], &[]).0, status::READ_ONLY);
}

/// A change whose checkpoint then fails is not forgotten: the pool opened again has nothing unsaved and no checkpoints, and must not look untouched.
#[test]
fn a_change_whose_checkpoint_failed_is_not_untouched() {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(FaultDevice::new(1024), options).unwrap();
    let service = Service::new(fs, Config::F3).hold_until_change();
    let mut rig = Rig { service, buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown };
    let s = rig.open(Rights::ALL).unwrap();
    assert!(rig.service.untouched());
    // One request that changes and checkpoints: no tick sees the change between (a `SYNC` is ticked first, and would pass without the latch).
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    assert_eq!(rig.call(s, op::CREATE | DURABLE, [ROOT_HANDLE, 0, 4, kind::FILE], b"mine").0, status::FAILED);
    rig.service.fs().unwrap().device_mut().fail_flushes_after = None;
    assert!(!rig.service.untouched(), "a lost change looked untouched");
}

fn held_rig() -> Rig<FaultDevice> {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(FaultDevice::new(1024), options).unwrap();
    let service = Service::new(fs, Config::F3).hold_until_change();
    Rig { service, buffer: vec![0; BUFFER], now: SECOND, confirmed: true, read_ahead: None, kind: TimeKind::Unknown }
}

/// `docs/design-pearl-sticks.md` 7.1, (b) 1: what the supervisor is told before a stick is taken out.
#[test]
fn a_stick_that_was_not_changed_is_untouched_when_it_is_quiesced_and_nothing_is_written() {
    use nacre_files::service::Quiesced;
    let mut rig = held_rig();
    let s = rig.open(Rights::ALL).unwrap();
    let written = rig.service.fs().unwrap().device().counts.writes;
    let generation = rig.service.generation();
    assert_eq!(rig.service.quiesce(generation), Quiesced::Untouched);
    assert_eq!(rig.service.quiesce(0), Quiesced::Untouched);
    assert_eq!(rig.service.fs().unwrap().device().counts.writes, written, "a quiesce of an untouched pool wrote");
    // A change: the next one makes it durable, and a repeat is safe.
    rig.ok(s, op::CREATE, [ROOT_HANDLE, 0, 4, kind::FILE], b"mine");
    assert_eq!(rig.service.quiesce(generation), Quiesced::Durable);
    assert_eq!(rig.service.quiesce(generation), Quiesced::Durable);
    // Not the service's generation: nothing is done.
    assert_eq!(rig.service.quiesce(generation + 1), Quiesced::Lost);
}

#[test]
fn a_quiesce_whose_checkpoint_fails_says_lost_and_never_durable() {
    use nacre_files::service::Quiesced;
    let mut rig = held_rig();
    let s = rig.open(Rights::ALL).unwrap();
    rig.ok(s, op::CREATE, [ROOT_HANDLE, 0, 4, kind::FILE], b"mine");
    let generation = rig.service.generation();
    rig.service.fs().unwrap().device_mut().fail_flushes_after = Some(0);
    assert_eq!(rig.service.quiesce(generation), Quiesced::Lost);
    rig.service.fs().map(|fs| fs.device_mut().fail_flushes_after = None);
    // The generation has gone up: the first generation is never back, and 0 asks again for what the pool holds now.
    assert_eq!(rig.service.quiesce(generation), Quiesced::Lost);
    assert_ne!(rig.service.quiesce(0), Quiesced::Untouched, "a pool that lost a change looked untouched");
}

#[test]
fn a_read_only_pool_takes_no_writes_when_it_is_quiesced() {
    use nacre_files::service::Quiesced;
    let mut rig = rig_with_history(5);
    let image = rig.service.fs().unwrap().device().image().to_vec();
    let fs = Fs::open(MemDevice::from_image(image), nacre_fs::OpenOptions { read_only: true, ..Default::default() }).unwrap();
    rig.service = Service::new(fs, Config::F3).hold_until_change();
    let generation = rig.service.generation();
    assert_eq!(rig.service.quiesce(generation), Quiesced::TakesNoWrites);
}
