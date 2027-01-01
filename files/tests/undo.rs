//! What a run changed and putting it back (`docs/design-run-undo.md` 3 and
//! 4): `nacre_files::undo` against the service itself, on a device in memory.

use std::collections::BTreeMap;

use nacre_files::changes::{FILTER_BYTES, Filter};
use nacre_files::proto::{self, BUFFER, ROOT_BYTES, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_files::undo::{self, Failed, Line, Link, Outcome, Root, Run, What, Why};
use nacre_fs::format::TimeKind;
use nacre_fs::{FormatOptions, Fs, MemDevice, Rights, Stamp, WallClock};

/// What the tree holds: a file's content, or nothing for a folder.
type Tree = BTreeMap<String, Option<Vec<u8>>>;

/// What is done between two requests of the undo, once.
type Meddle = Box<dyn FnMut(&mut World, u32) -> bool>;

struct World {
    service: Service<MemDevice>,
    buffer: Vec<u8>,
    now: u64,
    shell: usize,
    /// Requests the undo may make before the person presses Ctrl-C.
    allowed: Option<usize>,
    /// The most bytes of folders the walk may hold, if less than usual.
    room: Option<usize>,
    meddle: Option<Meddle>,
    /// The folder a run is handed.
    handed: &'static str,
}

impl Link for World {
    fn call(&mut self, label: u32, words: [u64; 4], input: &[u8], _: Option<usize>, out: &mut Vec<u8>) -> Result<[u64; 4], u32> {
        if let Some(mut meddle) = self.meddle.take() {
            if !meddle(self, label) {
                self.meddle = Some(meddle);
            }
        }
        if let Some(allowed) = &mut self.allowed {
            *allowed = allowed.saturating_sub(1);
        }
        let shell = self.shell;
        let (status, words, bytes) = self.request(shell, label, words, input);
        *out = bytes;
        match status {
            status::OK => Ok(words),
            status => Err(status),
        }
    }

    fn stop(&mut self) -> bool {
        self.allowed == Some(0)
    }

    fn room(&self) -> usize {
        self.room.unwrap_or(undo::HELD_MOST)
    }
}

impl World {
    fn new() -> World {
        let options = FormatOptions { pool: *b"run undo pool !!", ..FormatOptions::default() };
        let fs = Fs::format(MemDevice::new(32 << 10), options).unwrap();
        let mut world = World { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 1_000_000_000, shell: 0, allowed: None, room: None, meddle: None, handed: "in" };
        world.shell = world.open(0x1_0000 | u64::from(Rights::ALL.0));
        world
    }

    fn open(&mut self, grant: u64) -> usize {
        self.service.open(grant, proto::VERSION, self.now).unwrap().slot
    }

    fn request(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], Vec<u8>) {
        self.now += 25_000_000;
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
        let (status, words, out) = self.request(slot, label, words, input);
        assert_eq!(status, status::OK, "operation {label:#x}");
        (words, out)
    }

    fn at(&mut self, slot: usize, path: &str) -> u64 {
        match path {
            "" => ROOT_HANDLE,
            path => self.ok(slot, op::LOOKUP, [ROOT_HANDLE, 0, path.len() as u64, 0], path.as_bytes()).0[0],
        }
    }

    fn done(&mut self, slot: usize, handle: u64) {
        if handle != ROOT_HANDLE {
            self.ok(slot, op::RELEASE, [handle, 0, 0, 0], &[]);
        }
    }

    fn make(&mut self, slot: usize, path: &str, what: u64) -> u64 {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let dir = self.at(slot, folder);
        let made = self.ok(slot, op::CREATE, [dir, 0, name.len() as u64, what], name.as_bytes()).0[0];
        self.done(slot, dir);
        made
    }

    fn mkdir(&mut self, slot: usize, path: &str) {
        let made = self.make(slot, path, kind::DIR);
        self.done(slot, made);
    }

    fn put(&mut self, slot: usize, path: &str, content: &str) {
        let file = self.make(slot, path, kind::FILE);
        self.ok(slot, op::WRITE, [file, 0, 0, content.len() as u64], content.as_bytes());
        self.done(slot, file);
    }

    /// Writes a file anew in place.
    fn edit(&mut self, slot: usize, path: &str, content: &str) {
        let file = self.at(slot, path);
        self.ok(slot, op::TRUNCATE, [file, 0, 0, 0], &[]);
        self.ok(slot, op::WRITE, [file, 0, 0, content.len() as u64], content.as_bytes());
        self.done(slot, file);
    }

    fn rm(&mut self, slot: usize, path: &str) {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let dir = self.at(slot, folder);
        self.ok(slot, op::REMOVE, [dir, 0, name.len() as u64, 0], name.as_bytes());
        self.done(slot, dir);
    }

    fn mv(&mut self, slot: usize, from: &str, to: &str) {
        let (from_folder, name) = from.rsplit_once('/').unwrap_or(("", from));
        let (to_folder, new_name) = to.rsplit_once('/').unwrap_or(("", to));
        let source = self.at(slot, from_folder);
        let into = self.at(slot, to_folder);
        let lengths = name.len() as u64 | (new_name.len() as u64) << 32;
        let both = [name.as_bytes(), new_name.as_bytes()].concat();
        self.ok(slot, op::RENAME, [source, 0, into, lengths], &both);
        self.done(slot, source);
        self.done(slot, into);
    }

    fn tree(&mut self) -> Tree {
        let shell = self.shell;
        let mut tree = Tree::new();
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let dir = self.at(shell, &folder);
            let mut after = Vec::new();
            loop {
                let (words, out) = self.ok(shell, op::LIST, [dir, 0, after.len() as u64, 0], &after.clone());
                let mut at = 0;
                while at < out.len() {
                    let (what, length) = (u64::from(out[at]), usize::from(out[at + 1]));
                    let name = String::from_utf8(out[at + 2..at + 2 + length].to_vec()).unwrap();
                    after = name.clone().into_bytes();
                    at += 2 + length;
                    let path = if folder.is_empty() { name } else { format!("{folder}/{name}") };
                    // The shell's own, which `shelf` looks at.
                    if path == undo::SHELF {
                        continue;
                    }
                    if what == kind::DIR {
                        tree.insert(path.clone(), None);
                        folders.push(path);
                    } else {
                        let file = self.at(shell, &path);
                        let content = self.ok(shell, op::READ, [file, 0, 0, BUFFER as u64], &[]).1;
                        self.done(shell, file);
                        tree.insert(path, Some(content));
                    }
                }
                if words[2] == 0 {
                    break;
                }
            }
            self.done(shell, dir);
        }
        tree
    }

    /// The names in the shell's folder.
    fn shelf(&mut self) -> Vec<String> {
        let shell = self.shell;
        let path = undo::SHELF.as_bytes();
        let (status, words, _) = self.request(shell, op::LOOKUP, [ROOT_HANDLE, 0, path.len() as u64, 0], path);
        if status != status::OK {
            return Vec::new();
        }
        let out = self.ok(shell, op::LIST, [words[0], 0, 0, 0], &[]).1;
        self.done(shell, words[0]);
        let mut names = Vec::new();
        let mut at = 0;
        while at < out.len() {
            let length = usize::from(out[at + 1]);
            names.push(String::from_utf8(out[at + 2..at + 2 + length].to_vec()).unwrap());
            at += 2 + length;
        }
        names
    }

    fn sync(&mut self) -> (u64, u64) {
        let shell = self.shell;
        let words = self.ok(shell, op::SYNC, [0; 4], &[]).0;
        (words[2], words[3])
    }

    /// A grant of the folder `in`, and its session.
    fn derive(&mut self, watch: bool) -> (u64, usize) {
        let shell = self.shell;
        let folder = self.at(shell, self.handed);
        let mut input = [0; ROOT_BYTES];
        input[..8].copy_from_slice(&folder.to_le_bytes());
        input[8..].copy_from_slice(&proto::GIVEN.to_le_bytes());
        let number = self.ok(shell, op::DERIVE, [u64::from(watch), 0, ROOT_BYTES as u64, 0], &input).0[0];
        self.done(shell, folder);
        let session = self.open(number);
        (number, session)
    }

    /// `act` as a run: the commits around it and what others changed.
    fn around(&mut self, watch: bool, act: impl FnOnce(&mut World, usize)) -> Run {
        let (number, program) = self.derive(watch);
        let (before, generation) = self.sync();
        act(self, program);
        let (after, _) = self.sync();
        let shell = self.shell;
        let out = self.ok(shell, op::UNDERIVE, [number, 0, 0, 0], &[]).1;
        assert_eq!(out.len(), FILTER_BYTES);
        let others = Some(Box::new(Filter(out.try_into().unwrap())));
        Run { before, after, generation, roots: vec![Root { folder: self.handed.into(), file: None }], others }
    }

    fn run(&mut self, act: impl FnOnce(&mut World, usize)) -> Run {
        self.around(false, act)
    }

    fn undo(&mut self, run: &Run) -> Vec<Line> {
        let mut lines = Vec::new();
        undo::undo(self, run, false, &mut |line| lines.push(line)).unwrap();
        self.service.fs().unwrap().checkpoint().unwrap();
        let report = self.service.fs().unwrap().check().unwrap();
        assert!(report.ok(), "{:#?}", report.errors);
        lines
    }

    fn list(&mut self, run: &Run) -> Vec<Line> {
        let mut lines = Vec::new();
        undo::list(self, run, &mut |line| lines.push(line)).unwrap();
        lines
    }
}

/// `in` with files and a folder in it.
fn world() -> (World, Tree) {
    let mut world = World::new();
    let shell = world.shell;
    world.mkdir(shell, "in");
    world.mkdir(shell, "in/sub");
    for (path, content) in [("in/a", "alpha"), ("in/b", "bravo"), ("in/c", "charlie"), ("in/sub/d", "delta")] {
        world.put(shell, path, content);
    }
    let tree = world.tree();
    (world, tree)
}

fn said(lines: &[Line]) -> Vec<(What, String, Outcome)> {
    let mut said: Vec<_> = lines.iter().map(|line| (line.what, line.path.clone(), line.outcome)).collect();
    said.sort_by(|a, b| a.1.cmp(&b.1));
    said
}

fn outcome(lines: &[Line], path: &str) -> Outcome {
    lines.iter().rfind(|line| line.path == path).unwrap_or_else(|| panic!("nothing said of {path}: {lines:#?}")).outcome
}

fn all_done(lines: &[Line]) {
    for line in lines {
        assert!(matches!(line.outcome, Outcome::Done | Outcome::Already), "{line:#?}");
    }
}

/// One of every kind of change, by the program (its root is `in`).
fn everything(world: &mut World, program: usize) {
    world.edit(program, "a", "ALPHA, edited");
    world.mv(program, "b", "renamed");
    world.rm(program, "c");
    world.mkdir(program, "new");
    world.put(program, "new/made", "made");
    world.mv(program, "sub/d", "new/d");
    world.rm(program, "sub");
}

#[test]
fn every_kind_of_change_is_listed_and_put_back() {
    let (mut world, before) = world();
    let run = world.run(everything);
    let listed = said(&world.list(&run));
    let done = Outcome::Done;
    assert_eq!(
        listed,
        [
            (What::Changed, "in/a".into(), done),
            (What::Renamed, "in/b".into(), done),
            (What::Removed, "in/c".into(), done),
            (What::Made, "in/new".into(), done),
            (What::Made, "in/new/made".into(), done),
            (What::Removed, "in/sub".into(), done),
            (What::Renamed, "in/sub/d".into(), done),
        ]
    );
    // A plan changes nothing.
    let after = world.tree();
    let mut plan = Vec::new();
    undo::undo(&mut world, &run, true, &mut |line| plan.push(line)).unwrap();
    all_done(&plan);
    assert_eq!(world.tree(), after);

    let lines = world.undo(&run);
    all_done(&lines);
    assert_eq!(world.tree(), before);
    // Again: everything is back already.
    let lines = world.undo(&run);
    for line in &lines {
        assert_eq!(line.outcome, Outcome::Already, "{line:#?}");
    }
    assert_eq!(world.tree(), before);
}

#[test]
fn what_was_changed_since_is_left_and_the_rest_is_put_back() {
    let (mut world, before) = world();
    let run = world.run(|world, program| {
        world.edit(program, "a", "by the program");
        world.edit(program, "b", "by the program");
        world.put(program, "made", "by the program");
        world.mv(program, "c", "moved");
    });
    let shell = world.shell;
    world.edit(shell, "in/a", "by hand, later");
    world.edit(shell, "in/made", "by hand, later");
    world.edit(shell, "in/moved", "by hand, later");
    let lines = world.undo(&run);
    let changed = Outcome::Left(Why::ChangedSince);
    assert_eq!(outcome(&lines, "in/a"), changed);
    assert_eq!(outcome(&lines, "in/c"), changed);
    assert!(matches!(outcome(&lines, "in/made"), Outcome::Left(_)));
    assert_eq!(outcome(&lines, "in/b"), Outcome::Done);
    let tree = world.tree();
    assert_eq!(tree["in/b"], before["in/b"]);
    assert_eq!(tree["in/a"], Some(b"by hand, later".to_vec()));
    assert_eq!(tree["in/made"], Some(b"by hand, later".to_vec()));
    assert_eq!(tree["in/moved"], Some(b"by hand, later".to_vec()));
    assert!(!tree.contains_key("in/c"));
}

#[test]
fn a_save_between_the_plan_and_the_step_is_not_overwritten() {
    let (mut world, _) = world();
    let run = world.run(|world, program| world.edit(program, "a", "by the program"));
    // When the step's transaction begins, after everything was looked at.
    world.meddle = Some(Box::new(|world, label| {
        if label != op::BEGIN {
            return false;
        }
        let shell = world.shell;
        world.edit(shell, "in/a", "saved just now");
        true
    }));
    let lines = world.undo(&run);
    assert_eq!(outcome(&lines, "in/a"), Outcome::Left(Why::ChangedSince));
    assert_eq!(world.tree()["in/a"], Some(b"saved just now".to_vec()));
}

#[test]
fn what_another_wrote_during_the_run_is_left() {
    let (mut world, before) = world();
    let shell = world.shell;
    world.mkdir(shell, "out");
    world.put(shell, "out/theirs", "a person's own");
    let run = world.run(|world, program| {
        let shell = world.shell;
        // The person moves a file of theirs in, and writes another.
        world.mv(shell, "out/theirs", "in/x");
        world.put(shell, "in/note", "written meanwhile");
        world.mv(program, "x", "y");
        world.edit(program, "a", "by the program");
    });
    let lines = world.undo(&run);
    assert!(matches!(outcome(&lines, "in/y"), Outcome::Left(_)), "{lines:#?}");
    assert_eq!(outcome(&lines, "in/note"), Outcome::Left(Why::Others));
    assert_eq!(outcome(&lines, "in/a"), Outcome::Done);
    let tree = world.tree();
    assert_eq!(tree["in/y"], Some(b"a person's own".to_vec()), "never removed");
    assert_eq!(tree["in/note"], Some(b"written meanwhile".to_vec()));
    assert_eq!(tree["in/a"], before["in/a"]);
}

#[test]
fn nothing_the_run_made_is_removed_when_something_cannot_be_brought_back() {
    let (mut world, _) = world();
    // A "move" by copying and removing.
    let run = world.run(|world, program| {
        world.put(program, "copy", "alpha");
        world.rm(program, "a");
    });
    let shell = world.shell;
    world.put(shell, "in/a", "another file by that name");
    let lines = world.undo(&run);
    assert_eq!(outcome(&lines, "in/a"), Outcome::Left(Why::Taken));
    assert_eq!(outcome(&lines, "in/copy"), Outcome::Left(Why::NotBroughtBack));
    assert_eq!(world.tree()["in/copy"], Some(b"alpha".to_vec()));
}

#[test]
fn a_renamed_folder_goes_back_as_one_rename_with_what_was_made_in_it() {
    let (mut world, before) = world();
    let run = world.run(|world, program| {
        world.mv(program, "sub", "other");
        world.put(program, "other/made", "made");
    });
    let listed = said(&world.list(&run));
    assert_eq!(listed, [(What::Made, "in/other/made".into(), Outcome::Done), (What::Renamed, "in/sub".into(), Outcome::Done)]);
    let lines = world.undo(&run);
    all_done(&lines);
    assert_eq!(world.tree(), before);
}

#[test]
fn a_renamed_folder_that_got_something_since_stays() {
    let (mut world, _) = world();
    let run = world.run(|world, program| world.mv(program, "sub", "other"));
    let shell = world.shell;
    world.put(shell, "in/other/later", "a person's, after the run");
    let lines = world.undo(&run);
    assert_eq!(outcome(&lines, "in/sub"), Outcome::Left(Why::ChangedSince));
    assert_eq!(world.tree()["in/other/later"], Some(b"a person's, after the run".to_vec()));
}

#[test]
fn names_exchanged_and_chains_come_back() {
    let (mut world, before) = world();
    let run = world.run(|world, program| {
        // a and b exchange their names.
        world.mv(program, "a", "t");
        world.mv(program, "b", "a");
        world.mv(program, "t", "b");
        // c to e, then sub/d to c.
        world.mv(program, "c", "e");
        world.mv(program, "sub/d", "c");
    });
    let lines = world.undo(&run);
    all_done(&lines);
    assert_eq!(world.tree(), before);
    all_done(&world.undo(&run));
    assert_eq!(world.tree(), before);
}

#[test]
fn a_save_by_writing_anew_and_renaming_over_is_one_change() {
    let (mut world, before) = world();
    let run = world.run(|world, program| {
        world.put(program, "a.new", "written anew");
        world.rm(program, "a");
        world.mv(program, "a.new", "a");
        // And one that keeps the old file beside it.
        world.mv(program, "b", "b~");
        world.put(program, "b", "newer");
    });
    let listed = said(&world.list(&run));
    assert_eq!(
        listed,
        [
            (What::Replaced, "in/a".into(), Outcome::Done),
            (What::Made, "in/b".into(), Outcome::Done),
            (What::Renamed, "in/b".into(), Outcome::Done),
        ]
    );
    all_done(&world.undo(&run));
    assert_eq!(world.tree(), before);
}

/// An exchange of two, changed too, and a ring of three.
fn rings(world: &mut World, program: usize) {
    world.edit(program, "a", "changed before it moved");
    world.mv(program, "a", "t");
    world.mv(program, "b", "a");
    world.mv(program, "t", "b");
    world.mv(program, "c", "t");
    world.mv(program, "sub/d", "c");
    world.put(program, "e", "made");
    world.mv(program, "e", "sub/d");
    world.mv(program, "t", "e");
}

#[test]
fn an_undo_stopped_at_any_point_is_finished_by_the_next() {
    for act in [everything as fn(&mut World, usize), rings] {
        stopped_everywhere(act);
    }
}

fn stopped_everywhere(act: fn(&mut World, usize)) {
    // Every place it can stop at, until it is not stopped any more.
    for allowed in (1..3000).step_by(3) {
        let (mut world, before) = world();
        let run = world.run(act);
        world.allowed = Some(allowed);
        let stopped = undo::undo(&mut world, &run, false, &mut |_| {});
        world.allowed = None;
        if stopped.is_ok() {
            assert_eq!(world.tree(), before);
            return;
        }
        assert_eq!(stopped, Err(Failed::Stopped), "after {allowed}");
        let lines = world.undo(&run);
        all_done(&lines);
        assert_eq!(world.tree(), before, "stopped after {allowed}: {lines:#?}");
        assert_eq!(world.shelf(), Vec::<String>::new(), "stopped after {allowed}");
    }
    panic!("it never finished");
}

#[test]
fn nothing_half_written_is_ever_in_a_folder_of_the_persons() {
    let (mut world, before) = world();
    let run = world.run(everything);
    // Before every transaction: the file it brings is written and not in place.
    world.meddle = Some(Box::new(|world, label| {
        if label == op::BEGIN {
            let tree = world.tree();
            assert!(!tree.keys().any(|path| path.contains(".nacre") || path.contains("undo-")), "{tree:#?}");
        }
        false
    }));
    all_done(&world.undo(&run));
    world.meddle = None;
    assert_eq!(world.tree(), before);
    assert_eq!(world.shelf(), Vec::<String>::new());
}

#[test]
fn a_file_with_the_name_of_the_shelf_is_said_before_anything_is_changed() {
    let (mut world, _) = world();
    let run = world.run(|world, program| world.edit(program, "a", "by the program"));
    let shell = world.shell;
    world.put(shell, ".nacre", "a person's own");
    for dry in [true, false] {
        assert_eq!(undo::undo(&mut world, &run, dry, &mut |_| {}), Err(Failed::NoShelf));
    }
}

#[test]
fn what_a_stopped_undo_left_on_the_shelf_goes_with_the_next() {
    let (mut world, _) = world();
    let run = world.run(|world, program| world.edit(program, "a", "by the program"));
    let shell = world.shell;
    world.mkdir(shell, ".nacre");
    world.put(shell, ".nacre/undo-999", "half of a file");
    world.put(shell, ".nacre/volumes", "the shell's other things");
    all_done(&world.undo(&run));
    assert_eq!(world.shelf(), ["volumes"]);
}

#[test]
fn an_exchange_never_takes_a_file_that_was_moved_in() {
    let (mut world, _) = world();
    let shell = world.shell;
    world.mkdir(shell, "out");
    world.put(shell, "out/theirs", "a person's own");
    let run = world.run(|world, program| {
        let shell = world.shell;
        world.mv(shell, "out/theirs", "in/x");
        world.mv(program, "b", "c2");
        world.mv(program, "x", "b");
    });
    let lines = world.undo(&run);
    assert!(matches!(outcome(&lines, "in/b"), Outcome::Left(_)), "{lines:#?}");
    let tree = world.tree();
    assert_eq!(tree["in/b"], Some(b"a person's own".to_vec()));
    assert_eq!(tree["in/c2"], Some(b"bravo".to_vec()));
}

#[test]
fn a_ring_is_exchanged_without_writing_and_keeps_its_objects() {
    let (mut world, before) = world();
    let run = world.run(rings);
    all_done(&world.undo(&run));
    assert_eq!(world.tree(), before);
}

#[test]
fn a_file_that_keeps_no_versions_is_not_replaced() {
    let (mut world, _) = world();
    let run = world.run(|world, program| {
        world.rm(program, "a");
        let file = world.make(program, "a", kind::FILE | proto::mark::NO_HISTORY << 8);
        world.ok(program, op::WRITE, [file, 0, 0, 4], b"only");
        world.done(program, file);
    });
    let lines = world.undo(&run);
    assert_eq!(outcome(&lines, "in/a"), Outcome::Left(Why::NoHistory));
    assert_eq!(world.tree()["in/a"], Some(b"only".to_vec()));
}

#[test]
fn a_made_file_renamed_to_an_old_name_by_a_person_stays() {
    let (mut world, _) = world();
    let run = world.run(|world, program| {
        world.mv(program, "b", "c2");
        world.put(program, "made", "made");
    });
    let shell = world.shell;
    world.mv(shell, "in/made", "in/b");
    let lines = world.undo(&run);
    assert_eq!(outcome(&lines, "in/b"), Outcome::Left(Why::Taken), "{lines:#?}");
    assert_eq!(world.tree()["in/b"], Some(b"made".to_vec()));
}

#[test]
fn an_old_folder_with_any_first_letter_is_made_again() {
    let mut world = World::new();
    let shell = world.shell;
    // The path from the top begins with a letter of two bytes.
    world.handed = "Übung";
    world.mkdir(shell, "Übung");
    world.mkdir(shell, "Übung/sub");
    world.mkdir(shell, "Übung/sub/deep");
    world.put(shell, "Übung/sub/deep/x", "ex");
    let before = world.tree();
    // A folder is moved back before the removed ones are made, so its old
    // parent is made for it.
    let run = world.run(|world, program| {
        world.mv(program, "sub/deep", "deep");
        world.rm(program, "sub");
    });
    all_done(&world.undo(&run));
    assert_eq!(world.tree(), before);
}

#[test]
fn more_folders_than_are_held_are_said_before_anything_changes() {
    let (mut world, _) = world();
    let run = world.run(|world, program| {
        for n in 0..20 {
            world.mkdir(program, &format!("folder{n:02}"));
        }
    });
    let after = world.tree();
    world.room = Some(512);
    assert_eq!(undo::undo(&mut world, &run, false, &mut |_| {}), Err(Failed::TooManyFolders));
    assert_eq!(undo::list(&mut world, &run, &mut |_| {}), Err(Failed::TooManyFolders));
    assert_eq!(world.tree(), after);
}

#[test]
fn a_made_file_saved_just_before_its_removal_stays() {
    let (mut world, _) = world();
    let run = world.run(|world, program| world.put(program, "made", "by the program"));
    world.meddle = Some(Box::new(|world, label| {
        if label != op::BEGIN {
            return false;
        }
        let shell = world.shell;
        world.edit(shell, "in/made", "saved just now");
        true
    }));
    let lines = world.undo(&run);
    assert_eq!(outcome(&lines, "in/made"), Outcome::Left(Why::ChangedSince));
    assert_eq!(world.tree()["in/made"], Some(b"saved just now".to_vec()));
}

#[test]
fn a_blocker_saved_just_before_the_rename_back_stays() {
    let (mut world, _) = world();
    let run = world.run(|world, program| {
        world.mv(program, "b", "c2");
        world.put(program, "b", "made");
    });
    world.meddle = Some(Box::new(|world, label| {
        if label != op::BEGIN {
            return false;
        }
        let shell = world.shell;
        world.edit(shell, "in/b", "saved just now");
        true
    }));
    let lines = world.undo(&run);
    assert!(lines.iter().any(|line| matches!(line.outcome, Outcome::Left(Why::ChangedSince))), "{lines:#?}");
    let tree = world.tree();
    assert_eq!(tree["in/b"], Some(b"saved just now".to_vec()));
    assert_eq!(tree["in/c2"], Some(b"bravo".to_vec()));
}

#[test]
fn an_undo_can_be_undone() {
    let (mut world, before) = world();
    let run = world.run(everything);
    let after = world.tree();
    let undone = world.around(true, |world, _| all_done(&world.undo(&run)));
    assert_eq!(world.tree(), before);
    let lines = world.undo(&undone);
    all_done(&lines);
    assert_eq!(world.tree(), after);
}

#[test]
fn many_changes_are_all_put_back() {
    let (mut world, _) = world();
    let shell = world.shell;
    for n in 0..300 {
        world.put(shell, &format!("in/f{n:03}"), "as it was");
    }
    let before = world.tree();
    let run = world.run(|world, program| {
        for n in 0..300 {
            let name = format!("f{n:03}");
            match n % 3 {
                0 => world.edit(program, &name, "changed"),
                1 => world.rm(program, &name),
                _ => world.mv(program, &name, &format!("g{n:03}")),
            }
            world.put(program, &format!("h{n:03}"), "made");
        }
    });
    assert_eq!(world.list(&run).len(), 600);
    all_done(&world.undo(&run));
    assert_eq!(world.tree(), before);
}

#[test]
fn a_run_of_unknown_writers_or_another_generation_is_not_undone() {
    let (mut world, _) = world();
    let mut run = world.run(|world, program| world.edit(program, "a", "by the program"));
    let after = world.tree();
    let others = run.others.take();
    assert_eq!(undo::undo(&mut world, &run, false, &mut |_| {}), Err(Failed::Unknown));
    assert_eq!(world.list(&run).len(), 1, "it is listed all the same");
    run.others = others;
    run.generation += 1;
    assert_eq!(undo::undo(&mut world, &run, false, &mut |_| {}), Err(Failed::Reopened));
    assert_eq!(world.tree(), after);
}

#[test]
fn a_commit_given_up_or_a_folder_renamed_is_said_before_anything_changes() {
    let (mut world, _) = world();
    let mut run = world.run(|world, program| world.edit(program, "a", "by the program"));
    let after = world.tree();
    let before = run.before;
    run.before = 1 << 40;
    assert_eq!(undo::undo(&mut world, &run, false, &mut |_| {}), Err(Failed::Dropped));
    run.before = before;
    assert_eq!(world.tree(), after);
    let shell = world.shell;
    world.mv(shell, "in", "elsewhere");
    assert_eq!(undo::undo(&mut world, &run, false, &mut |_| {}), Err(Failed::FolderMoved));
}
