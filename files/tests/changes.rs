//! `COMPARE` and what the service notes of others' changes
//! (`docs/design-run-undo.md` 2), against a device in memory.

use nacre_files::changes::{self, FILTER_BYTES, Filter, IN_TXN, NAMES, ONLY, Side};
use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_BYTES, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::format::TimeKind;
use nacre_fs::{FormatOptions, Fs, MemDevice, Rights, Stamp, WallClock};

struct Rig {
    service: Service<MemDevice>,
    buffer: Vec<u8>,
    now: u64,
}

/// A name of one side and the other, as `COMPARE` answered it.
type Named = (String, Option<Side>, Option<Side>);

impl Rig {
    fn new() -> (Rig, usize) {
        let options = FormatOptions { pool: *b"compare pool !!!", ..FormatOptions::default() };
        let fs = Fs::format(MemDevice::new(16 << 10), options).unwrap();
        let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 1_000_000_000 };
        let slot = rig.open(0x1_0000 | u64::from(Rights::ALL.0));
        (rig, slot)
    }

    fn open(&mut self, grant: u64) -> usize {
        self.service.open(grant, proto::VERSION, self.now).unwrap().slot
    }

    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], Vec<u8>) {
        self.now += 1_000_000_000;
        self.buffer.fill(0xee);
        self.buffer[..input.len()].copy_from_slice(input);
        let clock = Clock {
            time: TimeKind::Unknown.into(),
            monotonic: self.now,
            wall: WallClock::Unconfirmed,
            stamp: Stamp { boot: [7; 16], monotonic: self.now, wall: None },
        };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, self.buffer[..reply.out].to_vec())
    }

    fn ok(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> ([u64; 4], Vec<u8>) {
        let (status, words, out) = self.call(slot, label, words, input);
        assert_eq!(status, status::OK, "operation {label:#x}");
        (words, out)
    }

    fn create(&mut self, slot: usize, dir: u64, txn: u64, name: &str, what: u64) -> u64 {
        self.ok(slot, op::CREATE, [dir, txn, name.len() as u64, what], name.as_bytes()).0[0]
    }

    fn write(&mut self, slot: usize, file: u64, txn: u64, data: &[u8]) {
        self.ok(slot, op::WRITE, [file, txn, 0, data.len() as u64], data);
    }

    fn rename(&mut self, slot: usize, from: u64, name: &str, to: u64, new_name: &str) {
        let lengths = name.len() as u64 | (new_name.len() as u64) << 32;
        let both = [name.as_bytes(), new_name.as_bytes()].concat();
        self.ok(slot, op::RENAME, [from, 0, to, lengths], &both);
    }

    fn lookup(&mut self, slot: usize, dir: u64, path: &str) -> u64 {
        self.ok(slot, op::LOOKUP, [dir, 0, path.len() as u64, 0], path.as_bytes()).0[0]
    }

    fn stat(&mut self, slot: usize, handle: u64) -> [u64; 4] {
        self.ok(slot, op::STAT, [handle, 0, 0, 0], &[]).0
    }

    fn sync(&mut self, slot: usize) -> u64 {
        self.ok(slot, op::SYNC, [0; 4], &[]).0[2]
    }

    fn release(&mut self, slot: usize, handle: u64) {
        self.ok(slot, op::RELEASE, [handle, 0, 0, 0], &[]);
    }

    /// A grant of the handle `dir` with all that may be given, and the
    /// session of it: (its number, the session).
    fn derive(&mut self, slot: usize, dir: u64, rights: u64, watch: bool) -> (u64, usize) {
        let mut input = [0; ROOT_BYTES];
        input[..8].copy_from_slice(&dir.to_le_bytes());
        input[8..].copy_from_slice(&rights.to_le_bytes());
        let number = self.ok(slot, op::DERIVE, [u64::from(watch), 0, ROOT_BYTES as u64, 0], &input).0[0];
        let session = self.open(number);
        (number, session)
    }

    fn underive(&mut self, slot: usize, number: u64) -> Option<Filter> {
        let (words, out) = self.ok(slot, op::UNDERIVE, [number, 0, 0, 0], &[]);
        assert_eq!(words[0] as usize, out.len());
        (!out.is_empty()).then(|| {
            assert_eq!(out.len(), FILTER_BYTES);
            Filter(out.try_into().unwrap())
        })
    }

    /// One `COMPARE` request.
    fn compare_once(&mut self, slot: usize, commits: (u64, u64), paths: (Option<&str>, Option<&str>), name: &str, flags: u64) -> (u32, Vec<Named>, String, bool) {
        let lengths = changes::lengths(paths.0, paths.1, name) | flags;
        let input = [paths.0.unwrap_or(""), paths.1.unwrap_or(""), name].concat();
        let (status, words, out) = self.call(slot, op::COMPARE, [ROOT_HANDLE, commits.0, commits.1, lengths], input.as_bytes());
        if status != status::OK {
            return (status, Vec::new(), String::new(), false);
        }
        assert_eq!(words[1] as usize, out.len());
        let answer = changes::answer(&out).unwrap();
        let mut rest = answer.entries;
        let mut names = Vec::new();
        while let Some((entry, next)) = changes::entry(rest) {
            names.push((String::from_utf8(entry.name.to_vec()).unwrap(), entry.was, entry.is));
            rest = next;
        }
        assert_eq!(names.len() as u64, words[0]);
        (status, names, String::from_utf8(answer.last.to_vec()).unwrap(), words[2] != 0)
    }

    /// Every entry of a folder, and how many requests it took.
    fn compare(&mut self, slot: usize, commits: (u64, u64), path: &str) -> (Vec<Named>, usize) {
        let (mut all, mut after, mut requests) = (Vec::new(), String::new(), 0);
        loop {
            let (status, names, last, more) = self.compare_once(slot, commits, (Some(path), Some(path)), &after, 0);
            assert_eq!(status, status::OK);
            requests += 1;
            all.extend(names);
            if !more {
                return (all, requests);
            }
            assert!(last > after);
            after = last;
        }
    }
}

/// The rights a program is given to write.
const WRITING: u64 = proto::GIVEN;

/// A rig with the folder `in` holding `kept`, `gone`, `old` and `edited`, and
/// beside it `out`.
fn folders() -> (Rig, usize, u64, u64) {
    let (mut rig, shell) = Rig::new();
    let inside = rig.create(shell, ROOT_HANDLE, 0, "in", kind::DIR);
    let outside = rig.create(shell, ROOT_HANDLE, 0, "out", kind::DIR);
    for name in ["edited", "gone", "kept", "old"] {
        let file = rig.create(shell, inside, 0, name, kind::FILE);
        rig.write(shell, file, 0, name.as_bytes());
        rig.release(shell, file);
    }
    (rig, shell, inside, outside)
}

#[test]
fn every_kind_of_difference_is_answered_and_nothing_else() {
    let (mut rig, shell, inside, _) = folders();
    let sub = rig.create(shell, inside, 0, "sub", kind::DIR);
    let a = rig.sync(shell);
    let edited = rig.lookup(shell, inside, "edited");
    rig.write(shell, edited, 0, b"otherwise");
    rig.ok(shell, op::REMOVE, [inside, 0, 4, 0], b"gone");
    rig.rename(shell, inside, "old", sub, "new");
    rig.create(shell, inside, 0, "made", kind::FILE);
    let b = rig.sync(shell);

    let (names, _) = rig.compare(shell, (a, b), "in");
    let said: Vec<(&str, bool, bool)> = names.iter().map(|(name, was, is)| (name.as_str(), was.is_some(), is.is_some())).collect();
    // `kept` is the same and is not answered; a folder always is.
    assert_eq!(said, [("edited", true, true), ("gone", true, false), ("made", false, true), ("old", true, false), ("sub", true, true)]);
    let (was, is) = (names[0].1.unwrap(), names[0].2.unwrap());
    assert_eq!((was.object, was.size, is.size), (is.object, 6, 9));
    assert!(was.changed <= a && is.changed > a && was.created == is.created);
    assert!(names[2].2.unwrap().created > a, "a new file was made after the first commit");
    // The moved file is the same object, made before.
    let (moved, _) = rig.compare(shell, (a, b), "in/sub");
    assert_eq!(moved[0].0, "new");
    assert_eq!(moved[0].2.unwrap().object, names[3].1.unwrap().object);
    assert!(moved[0].2.unwrap().created <= a);

    // One name only, differing or not, and against now.
    let (status, one, _, more) = rig.compare_once(shell, (a, 0), (Some("in"), Some("in")), "kept", ONLY);
    assert_eq!((status, one.len(), more), (status::OK, 1, false));
    assert_eq!(one[0].1, one[0].2);
    let (status, one, _, _) = rig.compare_once(shell, (a, 0), (Some("in"), Some("in")), "nothing", ONLY);
    assert_eq!((status, one.len()), (status::OK, 0), "a name that neither side has");
    // A side with no path, and one with no folder at it.
    let (status, names, _, _) = rig.compare_once(shell, (a, b), (None, Some("in/sub")), "", 0);
    assert_eq!((status, names.len()), (status::OK, 1));
    let (status, names, _, _) = rig.compare_once(shell, (a, b), (Some("nowhere"), None), "", 0);
    assert_eq!((status, names.len()), (status::OK, 0));
}

#[test]
fn a_long_folder_takes_several_requests_and_loses_nothing() {
    let (mut rig, shell, inside, _) = folders();
    let a = rig.sync(shell);
    for n in 0..3 * NAMES {
        let file = rig.create(shell, inside, 0, &format!("f{n:04}"), kind::FILE);
        rig.release(shell, file);
    }
    let b = rig.sync(shell);
    let (names, requests) = rig.compare(shell, (a, b), "in");
    assert_eq!(names.len(), 3 * NAMES);
    assert!(requests >= 3, "{requests}");
    assert!(names.windows(2).all(|two| two[0].0 < two[1].0));
}

#[test]
fn comparing_needs_history_and_a_program_has_none() {
    let (mut rig, shell, inside, _) = folders();
    let a = rig.sync(shell);
    let (_, program) = rig.derive(shell, inside, WRITING, false);
    let (status, ..) = rig.compare_once(program, (a, 0), (Some(""), Some("")), "", 0);
    assert_eq!(status, status::DENIED);
    let no_history = rig.open(0x2_0000 | u64::from(Rights::ALL.0 & !Rights::HISTORY.0));
    let (status, ..) = rig.compare_once(no_history, (a, 0), (Some("in"), Some("in")), "", 0);
    assert_eq!(status, status::DENIED);
    // A commit that is not there, and a transaction with a walk.
    let (status, ..) = rig.compare_once(shell, (a + 100, 0), (Some("in"), Some("in")), "", 0);
    assert_eq!(status, status::NOT_FOUND);
    let txn = rig.ok(shell, op::BEGIN, [0; 4], &[]).0[0];
    let (status, ..) = rig.compare_once(shell, (a, txn), (Some("in"), Some("in")), "", IN_TXN);
    assert_eq!(status, status::INVALID);
    let (status, ..) = rig.compare_once(shell, (a, 0), (Some("in"), Some("in")), "kept", ONLY | IN_TXN);
    assert_eq!(status, status::INVALID);
    // The one name is a name; a path is no longer than anywhere else.
    let (status, ..) = rig.compare_once(shell, (a, 0), (Some(""), Some("")), "in/kept", ONLY);
    assert_eq!(status, status::BAD_NAME);
    let long = "x".repeat(proto::PATH_MAX + 1);
    let (status, ..) = rig.compare_once(shell, (a, 0), (Some(&long), None), "", 0);
    assert_eq!(status, status::TOO_LARGE);
}

#[test]
fn the_now_side_is_read_in_the_transaction_path_and_all() {
    let (mut rig, shell, inside, outside) = folders();
    let a = rig.sync(shell);
    let txn = rig.ok(shell, op::BEGIN, [0; 4], &[]).0[0];
    // A folder made in the transaction is there for it.
    let new = rig.create(shell, inside, txn, "new", kind::DIR);
    rig.create(shell, new, txn, "inner", kind::FILE);
    let (status, names, _, _) = rig.compare_once(shell, (a, txn), (None, Some("in/new")), "inner", ONLY | IN_TXN);
    assert_eq!((status, names.len()), (status::OK, 1));

    // A parent renamed by another after the look.
    let txn = rig.ok(shell, op::BEGIN, [0; 4], &[]).0[0];
    let (status, ..) = rig.compare_once(shell, (a, txn), (Some("in"), Some("in")), "kept", ONLY | IN_TXN);
    assert_eq!(status, status::OK);
    rig.create(shell, outside, txn, "unrelated", kind::FILE);
    let other = rig.open(0x2_0000 | u64::from(Rights::ALL.0));
    rig.rename(other, ROOT_HANDLE, "in", ROOT_HANDLE, "elsewhere");
    let (status, ..) = rig.call(shell, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
    assert_eq!(status, status::CONFLICT);
}

#[test]
fn what_compare_notes_in_a_transaction_counts_against_its_limit() {
    let options = FormatOptions { pool: *b"compare pool !!!", ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(16 << 10), options).unwrap();
    let config = Config { txn_bytes: 2048, ..Config::F3 };
    let mut rig = Rig { service: Service::new(fs, config), buffer: vec![0; BUFFER], now: 1_000_000_000 };
    let shell = rig.open(0x1_0000 | u64::from(Rights::ALL.0));
    let a = rig.sync(shell);
    let txn = rig.ok(shell, op::BEGIN, [0; 4], &[]).0[0];
    let full = (0..2000).any(|n| {
        let name = format!("{n:0200}");
        let (status, ..) = rig.compare_once(shell, (a, txn), (None, Some("")), &name, ONLY | IN_TXN);
        assert!(status == status::OK || status == status::FULL, "{status}");
        status == status::FULL
    });
    assert!(full);
}

#[test]
fn a_page_stored_before_the_grant_and_written_back_after_it_is_noted() {
    let (mut rig, shell, inside, _) = folders();
    let a = rig.sync(shell);
    let file = rig.lookup(shell, inside, "kept");
    let map = rig.ok(shell, op::MAP, [file, 1, 0, 4096], &[]).0[0];
    rig.ok(shell, op::MAP_STORE, [map, 0, 0, 1], b"K");
    let (number, _) = rig.derive(shell, inside, WRITING, false);
    rig.ok(shell, op::WRITE_BACK | DURABLE, [map, 0, 0, 4096], &[]);
    let (status, one, _, _) = rig.compare_once(shell, (a, 0), (Some("in"), Some("in")), "kept", ONLY);
    assert_eq!((status, one.len()), (status::OK, 1));
    assert_ne!(one[0].1.unwrap().changed, one[0].2.unwrap().changed);
    let filter = rig.underive(shell, number).unwrap();
    assert!(filter.may(changes::object_key(one[0].2.unwrap().object)));
}

#[test]
fn a_compare_out_of_drive_reads_answers_one_name_and_goes_on() {
    let options = FormatOptions { pool: *b"compare pool !!!", ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(16 << 10), options).unwrap();
    let config = Config { list_reads: 0, ..Config::F3 };
    let mut rig = Rig { service: Service::new(fs, config), buffer: vec![0; BUFFER], now: 1_000_000_000 };
    let shell = rig.open(0x1_0000 | u64::from(Rights::ALL.0));
    let a = rig.sync(shell);
    for name in ["one", "two", "three"] {
        let file = rig.create(shell, ROOT_HANDLE, 0, name, kind::FILE);
        rig.release(shell, file);
    }
    let (names, requests) = rig.compare(shell, (a, 0), "");
    assert_eq!((names.len(), requests), (3, 3));
}

#[test]
fn every_way_of_changing_a_file_is_noted() {
    let (mut rig, shell, inside, _) = folders();
    let a = rig.sync(shell);
    let (number, _) = rig.derive(shell, inside, WRITING, false);
    let append = rig.lookup(shell, inside, "edited");
    rig.ok(shell, op::APPEND, [append, 0, 0, 1], b"x");
    let truncate = rig.lookup(shell, inside, "gone");
    rig.ok(shell, op::TRUNCATE, [truncate, 0, 0, 0], &[]);
    let keep = rig.lookup(shell, inside, "kept");
    rig.ok(shell, op::SET_NEVER_PURGE, [keep, 0, 0, 0], &[]);
    let b = rig.sync(shell);
    let filter = rig.underive(shell, number).unwrap();
    // One name at a time: a mark alone need not differ.
    for name in ["edited", "gone", "kept"] {
        let (status, one, _, _) = rig.compare_once(shell, (a, b), (Some("in"), Some("in")), name, ONLY);
        assert_eq!((status, one.len()), (status::OK, 1), "{name}");
        assert!(filter.may(changes::object_key(one[0].2.unwrap().object)), "{name}");
    }
}

#[test]
fn a_change_after_the_name_was_looked_at_fails_the_commit() {
    let (mut rig, shell, inside, _) = folders();
    let a = rig.sync(shell);
    let other = rig.open(0x2_0000 | u64::from(Rights::ALL.0));
    let txn = rig.ok(shell, op::BEGIN, [0; 4], &[]).0[0];
    let (status, ..) = rig.compare_once(shell, (a, txn), (Some("in"), Some("in")), "kept", ONLY | IN_TXN);
    assert_eq!(status, status::OK);
    // Another name, so that only the look is of `kept`.
    rig.ok(shell, op::REMOVE, [inside, txn, 4, 0], b"gone");
    let folder = rig.lookup(other, ROOT_HANDLE, "in");
    let file = rig.lookup(other, folder, "kept");
    rig.write(other, file, 0, b"saved meanwhile");
    let (status, ..) = rig.call(shell, op::COMMIT | DURABLE, [txn, 0, 0, 0], &[]);
    assert_eq!(status, status::CONFLICT);
}

/// The keys an entry of the folder `folder` is tested by.
fn noted(filter: &Filter, folder: u64, name: &str, object: u64) -> (bool, bool) {
    (filter.may(changes::name_key(folder, name.as_bytes())), filter.may(changes::object_key(object)))
}

#[test]
fn own_changes_are_not_noted_and_every_change_of_another_is() {
    let (mut rig, shell, inside, _) = folders();
    let (folder, ..) = (rig.stat(shell, inside), ());
    let _ = folder;
    let a = rig.sync(shell);
    let (number, program) = rig.derive(shell, inside, WRITING, false);
    // The program's own.
    let file = rig.lookup(program, ROOT_HANDLE, "kept");
    rig.write(program, file, 0, b"its own");
    rig.create(program, ROOT_HANDLE, 0, "its", kind::FILE);
    // The shell's: a write, a removal, a rename and a new file.
    let edited = rig.lookup(shell, inside, "edited");
    rig.write(shell, edited, 0, b"by hand");
    rig.ok(shell, op::REMOVE, [inside, 0, 4, 0], b"gone");
    rig.rename(shell, inside, "old", inside, "newer");
    rig.create(shell, inside, 0, "mine", kind::FILE);
    let b = rig.sync(shell);
    let (names, _) = rig.compare(shell, (a, b), "in");
    let filter = rig.underive(shell, number).expect("a grant that writes has a filter");
    let dir = {
        let lengths = changes::lengths(Some("in"), Some("in"), "");
        let (_, out) = rig.ok(shell, op::COMPARE, [ROOT_HANDLE, a, b, lengths], b"inin");
        changes::answer(&out).unwrap().folder_is
    };
    let object = |name: &str| names.iter().find(|n| n.0 == name).and_then(|n| n.2.or(n.1)).map_or(0, |side| side.object);
    assert!(!filter.may(changes::object_key(object("kept"))));
    assert_eq!(noted(&filter, dir, "its", object("its")), (false, false));
    assert!(filter.may(changes::object_key(object("edited"))));
    assert_eq!(noted(&filter, dir, "gone", object("gone")), (true, true));
    assert_eq!(noted(&filter, dir, "old", object("old")), (true, true));
    assert!(filter.may(changes::name_key(dir, b"newer")));
    assert_eq!(noted(&filter, dir, "mine", object("mine")), (true, true));
}

#[test]
fn a_file_moved_in_and_renamed_by_the_program_is_noted() {
    let (mut rig, shell, inside, outside) = folders();
    let theirs = rig.create(shell, outside, 0, "theirs", kind::FILE);
    let a = rig.sync(shell);
    let (number, program) = rig.derive(shell, inside, WRITING, false);
    let object_made = {
        rig.rename(shell, outside, "theirs", inside, "x");
        rig.rename(program, ROOT_HANDLE, "x", ROOT_HANDLE, "y");
        rig.sync(shell)
    };
    let (names, _) = rig.compare(shell, (a, object_made), "in");
    let y = names.iter().find(|n| n.0 == "y").unwrap().2.unwrap();
    assert!(y.created <= a, "it was made before the run, so it is never taken for the program's");
    let filter = rig.underive(shell, number).unwrap();
    assert!(filter.may(changes::object_key(y.object)), "what another moved is noted by object");
    let _ = theirs;
}

#[test]
fn a_transaction_begun_before_the_grant_is_noted_when_it_commits() {
    let (mut rig, shell, inside, _) = folders();
    let other = rig.open(0x2_0000 | u64::from(Rights::ALL.0));
    let folder = rig.lookup(other, ROOT_HANDLE, "in");
    let txn = rig.ok(other, op::BEGIN, [0; 4], &[]).0[0];
    let file = rig.lookup(other, folder, "edited");
    rig.write(other, file, txn, b"theirs");
    rig.create(other, folder, txn, "early", kind::FILE);
    let a = rig.sync(shell);
    let (number, _) = rig.derive(shell, inside, WRITING, false);
    rig.ok(other, op::COMMIT, [txn, 0, 0, 0], &[]);
    let b = rig.sync(shell);
    let (names, _) = rig.compare(shell, (a, b), "in");
    let filter = rig.underive(shell, number).unwrap();
    assert_eq!(names.iter().map(|n| n.0.as_str()).collect::<Vec<_>>(), ["early", "edited"]);
    for (name, was, is) in &names {
        let object = is.or(*was).unwrap().object;
        assert!(filter.may(changes::object_key(object)), "{name}");
    }
}

#[test]
fn a_watch_notes_every_session_but_the_one_that_asked() {
    let (mut rig, shell, inside, _) = folders();
    let a = rig.sync(shell);
    let (number, _) = rig.derive(shell, inside, WRITING, true);
    // Another session of the very same grant.
    let twin = rig.open(0x1_0000 | u64::from(Rights::ALL.0));
    let kept = rig.lookup(shell, inside, "kept");
    rig.write(shell, kept, 0, b"the undo");
    let folder = rig.lookup(twin, ROOT_HANDLE, "in");
    let edited = rig.lookup(twin, folder, "edited");
    rig.write(twin, edited, 0, b"someone");
    let b = rig.sync(shell);
    let (names, _) = rig.compare(shell, (a, b), "in");
    let filter = rig.underive(shell, number).unwrap();
    let of = |name: &str| names.iter().find(|n| n.0 == name).unwrap().2.unwrap().object;
    assert!(!filter.may(changes::object_key(of("kept"))));
    assert!(filter.may(changes::object_key(of("edited"))));
}

#[test]
fn a_grant_that_only_reads_has_no_filter() {
    let (mut rig, shell, inside, _) = folders();
    let (number, _) = rig.derive(shell, inside, 0b1_1001, false);
    assert_eq!(rig.underive(shell, number), None);
}
