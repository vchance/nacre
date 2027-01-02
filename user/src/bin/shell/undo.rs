//! What a run changed, at the person's shell (`docs/design-run-undo.md` 3 to
//! 5): what is remembered of each run that was handed something to write, the
//! line after it, `changes` and `undo`. The walk and the steps are
//! `nacre_files::undo`.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use console::shell::{Failure as Refusal, print_bytes, split_path as split};
use nacre_files::changes::{FILTER_BYTES, Filter};
use nacre_files::proto::{ROOT_HANDLE, kind, op, status};
use nacre_files::undo::{self, Failed, Line, Link, Outcome, Root, Run, UNANSWERED, What, Why};
use user::files::{Error, Session};
use user::link::shell::FILES;
use user::{delete, wait_until};

use super::{Jobs, storage};

/// The runs that are remembered, until the next start.
const RUNS: usize = 8;
/// The lines shown of each kind of list; the rest are counted.
const SHOWN: usize = 200;
/// The `COMPARE` requests of the look at a run's end: about 20,000 names, in
/// each of the walk's three passes.
const PAGES: usize = 600;

/// What is taken before a run starts.
pub(super) struct Before {
    commit: u64,
    generation: u64,
    roots: Vec<Root>,
}

struct Kept {
    number: u32,
    run: Run,
}

/// What is remembered of runs.
#[derive(Default)]
pub(super) struct Runs {
    /// Of the run being handed its folders.
    pub(super) next: Option<Before>,
    /// Of running jobs, by number.
    pub(super) going: Vec<(u32, Before)>,
    /// Of ended ones that changed something.
    kept: VecDeque<Kept>,
}

impl Runs {
    /// What was taken before the job `number` started.
    pub(super) fn ended(&mut self, number: u32) -> Option<Before> {
        let at = self.going.iter().position(|(of, _)| *of == number)?;
        Some(self.going.swap_remove(at).1)
    }

    fn keep(&mut self, number: u32, run: Run) {
        if self.kept.len() == RUNS {
            self.kept.pop_front();
        }
        self.kept.push_back(Kept { number, run });
    }

    fn find(&self, number: Option<u32>) -> Result<(u32, Run), Refusal> {
        let found = match number {
            Some(number) => self.kept.iter().find(|kept| kept.number == number),
            None => self.kept.back(),
        };
        match found {
            Some(kept) => Ok((kept.number, kept.run.clone())),
            None if number.is_some() => Err(Refusal::Said("that run is not remembered: the last eight that changed something are, until the next start")),
            None => Err(Refusal::Said("no run that changed something is remembered")),
        }
    }
}

/// A session as the walk uses it, until Ctrl-C or, with `pages` not
/// `usize::MAX`, that many comparisons.
struct Asked {
    session: Session,
    interrupt: u64,
    pages: usize,
    stopped: bool,
}

fn number_of(error: Error) -> u32 {
    match error {
        Error::Status(status) => status,
        Error::Call(user::Error::TimedOut) => UNANSWERED,
        _ => status::FAILED,
    }
}

impl Link for Asked {
    fn call(&mut self, label: u32, words: [u64; 4], input: &[u8], length: Option<usize>, out: &mut Vec<u8>) -> Result<[u64; 4], u32> {
        if label == op::COMPARE && self.pages != usize::MAX {
            self.pages = self.pages.saturating_sub(1);
        }
        let words = self.session.request(label, words, input).map_err(number_of)?;
        out.clear();
        if let Some(at) = length {
            out.resize(words[at] as usize, 0);
            self.session.fetch(out).map_err(number_of)?;
        }
        Ok(words)
    }

    fn stop(&mut self) -> bool {
        self.stopped |= wait_until(self.interrupt, 0, 0).is_ok();
        self.stopped || self.pages == 0
    }
}

/// The handed paths that may be written, as the walk takes them.
fn roots_of(session: &mut Session, paths: &[(String, bool)]) -> Result<Vec<Root>, Error> {
    let mut roots = Vec::new();
    for (path, _) in paths.iter().filter(|(_, write)| *write) {
        let found = session.lookup(ROOT_HANDLE, 0, path)?;
        let file = session.stat(found, 0)?.kind == kind::FILE;
        session.release(found)?;
        roots.push(match file {
            true => {
                let (folder, name) = split(path);
                Root { folder: folder.into(), file: Some(name.into()) }
            }
            false => Root { folder: path.clone(), file: None },
        });
    }
    Ok(roots)
}

/// What is to be remembered of a run that is about to be handed `paths` of
/// the pool; `None` if that could not be taken.
pub(super) fn before(paths: &[(String, bool)]) -> Option<Before> {
    let mut session = Session::open(FILES).ok()?;
    let taken = roots_of(&mut session, paths).and_then(|roots| {
        let landed = session.sync()?;
        Ok(Before { commit: landed.commit, generation: landed.generation, roots })
    });
    let _ = session.close();
    taken.ok()
}

/// The commit after a run, and what others changed during it: `UNDERIVE`
/// answers that. The second answer says whether the grant is gone.
fn finish(session: &mut Session, before: Before, grant: u64) -> (Option<Run>, bool) {
    let Ok(after) = session.sync() else { return (None, false) };
    let mut gone = false;
    let mut others = None;
    match session.request(op::UNDERIVE, [grant, 0, 0, 0], &[]) {
        Ok(words) => {
            gone = true;
            if words[0] == FILTER_BYTES as u64 {
                let mut filter = Box::new(Filter([0; FILTER_BYTES]));
                if session.fetch(&mut filter.0).is_ok() {
                    others = Some(filter);
                }
            }
        }
        Err(Error::Status(status::NOT_FOUND)) => gone = true,
        Err(_) => {}
    }
    let run = (after.generation == before.generation).then(|| Run {
        before: before.commit,
        after: after.commit,
        generation: before.generation,
        roots: before.roots,
        others,
    });
    (run, gone)
}

fn why(failed: Failed) -> &'static str {
    match failed {
        Failed::Dropped => "the file system does not keep the state of then any more (history was given up, or `keep off`)",
        Failed::Reopened => "the pool was opened again since",
        Failed::FolderMoved => "a folder that was handed over is not where it was",
        Failed::TooManyMoves => "too many files were renamed or moved",
        Failed::TooManyFolders => "there are too many folders to look at",
        Failed::Status(status::TOO_LARGE) => "a path there is longer than the file system takes",
        Failed::NoRoom => "the pool has not room enough",
        Failed::Unknown => "who else wrote there is not known",
        Failed::NoShelf => "a file is called .nacre: rename it",
        Failed::Stopped => "interrupted",
        Failed::Status(status::DENIED) => "not allowed",
        Failed::Status(UNANSWERED) => "the file system did not answer: whether the last step was done is not known",
        Failed::Status(_) => "the file system refused it",
    }
}

fn why_left(why: Why) -> &'static str {
    match why {
        Why::Others => "something else may have written it during the run",
        Why::ChangedSince => "changed since the run",
        Why::Taken => "its place is taken",
        Why::Kept => "it is kept",
        Why::NoHistory => "it keeps no versions",
        Why::TooLarge => "too large to replace in one step",
        Why::NotEmpty => "the folder holds other things",
        Why::MovedIn => "it came from outside what was handed over",
        Why::NotBroughtBack => "not removed, since something could not be brought back",
    }
}

/// Lines counted by what happened, the first of them kept.
#[derive(Default)]
struct Tally {
    first: Vec<Line>,
    total: usize,
    /// Renamed, removed, changed, made, replaced, moved in.
    counts: [usize; 6],
    folders: usize,
    others: bool,
}

const WORDS: [&str; 6] = ["renamed", "removed", "changed", "made", "replaced", "moved in"];

impl Tally {
    fn add(&mut self, line: Line) {
        let of = match line.what {
            What::Renamed => 0,
            What::Removed => 1,
            What::Changed => 2,
            What::Made => 3,
            What::Replaced => 4,
            What::MovedIn => 5,
        };
        self.counts[of] += 1;
        self.total += 1;
        self.folders += usize::from(line.folder);
        self.others |= line.others;
        if self.first.len() < SHOWN {
            self.first.push(line);
        }
    }

    /// `changed 4 files in invoices: 3 renamed, 1 removed`.
    fn said(&self, run: &Run) -> String {
        let what = match (self.folders, self.total) {
            (0, 1) => "file",
            (0, _) => "files",
            (_, 1) => "folder",
            _ => "files and folders",
        };
        let at = match run.roots.as_slice() {
            [Root { file: Some(file), .. }] => file.clone(),
            [root] => split(&root.folder).1.into(),
            roots => format!("{} places", roots.len()),
        };
        let mut said = format!("changed {} {what} in {at}:", self.total);
        let mut sign = " ";
        for (count, word) in self.counts.iter().zip(WORDS) {
            if *count != 0 {
                said.push_str(&format!("{sign}{count} {word}"));
                sign = ", ";
            }
        }
        said
    }
}

/// Has the space show `run`, which is kept, by the look that was taken at it:
/// `whole` if that saw all.
fn show(number: u32, program: &str, run: &Run, tally: &Tally, whole: bool) {
    let folders = run.roots.iter().map(|root| root.folder.clone()).collect();
    let others = tally.others || run.others.is_none();
    let then = super::space::Then { commit: run.before, generation: run.generation };
    super::space::remembered(number, program, then, folders, &tally.first, tally.total, whole, others);
}

impl Jobs {
    fn path(&mut self, path: &str) -> core::fmt::Result {
        print_bytes(self, path.as_bytes(), false)
    }

    /// One change as `changes` prints it.
    fn change(&mut self, line: &Line) -> core::fmt::Result {
        let what = match line.what {
            What::Renamed => "renamed ",
            What::Removed => "removed ",
            What::Changed => "changed ",
            What::Made => "made    ",
            What::Replaced => "replaced",
            What::MovedIn => "moved in",
        };
        write!(self, "  {what}  ")?;
        self.path(&line.path)?;
        if line.folder {
            self.write_str("/")?;
        }
        if let Some(to) = &line.to {
            self.write_str(" -> ")?;
            self.path(to)?;
            if line.edited {
                self.write_str(", and changed")?;
            }
        }
        if line.others {
            self.write_str("  (something else may have written it)")?;
        }
        writeln!(self)
    }

    /// What `undo` does, or did, about one change.
    fn step(&mut self, line: &Line) -> core::fmt::Result {
        if let Outcome::Left(left) = line.outcome {
            self.write_str("  left alone  ")?;
            self.path(line.to.as_deref().unwrap_or(&line.path))?;
            return writeln!(self, ": {}", why_left(left));
        }
        match (line.what, &line.to) {
            (What::Renamed, Some(to)) => {
                self.write_str("  rename      ")?;
                self.path(to)?;
                self.write_str(" back to ")?;
                self.path(&line.path)?;
            }
            (What::Made, _) => {
                self.write_str("  remove      ")?;
                self.path(&line.path)?;
                self.write_str(", which the run made")?;
            }
            (What::Removed, _) => {
                self.write_str("  bring back  ")?;
                self.path(&line.path)?;
            }
            _ => {
                self.write_str("  put back    ")?;
                self.path(&line.path)?;
                self.write_str(" as it was")?;
            }
        }
        writeln!(self)
    }

    fn more(&mut self, total: usize) -> core::fmt::Result {
        match total.checked_sub(SHOWN) {
            Some(more) if more != 0 => writeln!(self, "  and {more} more"),
            _ => Ok(()),
        }
    }

    /// Every change of `run`, counted; of `pages` comparisons at most.
    fn look(&mut self, run: &Run, pages: usize) -> (Tally, Result<(), Failed>) {
        let mut tally = Tally::default();
        let session = match Session::open(FILES) {
            Ok(session) => session,
            Err(error) => return (tally, Err(Failed::Status(number_of(error)))),
        };
        let mut asked = Asked { session, interrupt: self.interrupt, pages, stopped: false };
        let done = undo::list(&mut asked, run, &mut |line| tally.add(line));
        let _ = asked.session.close();
        (tally, done)
    }

    /// The job `number` has ended: what it changed is looked at, remembered
    /// and said in a line. `false` if its grant is still to be taken away.
    pub(super) fn run_ended(&mut self, number: u32, program: &str, before: Before, grant: u64) -> bool {
        let Ok(mut session) = Session::open(FILES) else { return false };
        let (run, gone) = finish(&mut session, before, grant);
        let _ = session.close();
        if let Some(run) = run {
            self.attended(|shell| {
                let (tally, done) = shell.look(&run, PAGES);
                if done.is_err() || tally.total != 0 {
                    show(number, program, &run, &tally, done.is_ok());
                }
                let _ = shell.say_run(number, run, &tally, done);
            });
        }
        gone
    }

    fn say_run(&mut self, number: u32, run: Run, tally: &Tally, done: Result<(), Failed>) -> core::fmt::Result {
        match done {
            Ok(()) if tally.total == 0 => return Ok(()),
            Ok(()) => {
                let more = match &run.others {
                    None => "; who else wrote there is not known",
                    Some(others) if others.crowded() && tally.others => "; too much else was written meanwhile to tell who wrote what",
                    Some(_) if tally.others => "; something else may have written there too",
                    Some(_) => "",
                };
                let said = tally.said(&run);
                print_bytes(self, said.as_bytes(), false)?;
                writeln!(self, "{more} (run {number}; `changes {number}` lists them, `undo {number}` puts them back)")?;
            }
            Err(Failed::Stopped) => writeln!(self, "not all that run {number} changed was looked at (`changes {number}`, `undo {number}`)")?,
            Err(failed) => writeln!(self, "what run {number} changed is not known: {}", why(failed))?,
        }
        self.runs.keep(number, run);
        Ok(())
    }

    /// `changes [run]`.
    pub(super) fn changes_of(&mut self, number: Option<u32>) -> Result<(), Refusal> {
        self.reap();
        let (number, run) = self.runs.find(number)?;
        self.attended(|shell| {
            let (tally, done) = shell.look(&run, usize::MAX);
            done.map_err(|failed| Refusal::Said(why(failed)))?;
            shell.say_changes(number, &run, &tally).map_err(|_| Refusal::Print)
        })
    }

    fn say_changes(&mut self, number: u32, run: &Run, tally: &Tally) -> core::fmt::Result {
        if tally.total == 0 {
            return writeln!(self, "run {number}: nothing differs");
        }
        let said = tally.said(run);
        write!(self, "run {number} ")?;
        print_bytes(self, said.as_bytes(), false)?;
        writeln!(self)?;
        for line in &tally.first {
            self.change(line)?;
        }
        self.more(tally.total)
    }

    /// `undo [run]`: says what it will do, asks, and does it.
    pub(super) fn undo_of(&mut self, number: Option<u32>) -> Result<(), Refusal> {
        self.reap();
        let (number, run) = self.runs.find(number)?;
        if run.others.is_none() {
            return Err(Refusal::Said("who else wrote there during that run is not known: `changes` lists it, and it is not undone"));
        }
        self.attended(|shell| shell.undo_watched(number, run))
    }

    fn undo_watched(&mut self, number: u32, run: Run) -> Result<(), Refusal> {
        let interrupts = self.interrupts()?;
        // The plan: what will be removed is said first.
        let (mut removes, mut does, mut left) = (Tally::default(), Tally::default(), Tally::default());
        let session = Session::open(FILES).map_err(|_| Refusal::Said("the file system cannot be used"))?;
        let mut asked = Asked { session, interrupt: self.interrupt, pages: usize::MAX, stopped: false };
        let planned = undo::undo(&mut asked, &run, true, &mut |line| match (line.outcome, line.what) {
            (Outcome::Done, What::Made) => removes.add(line),
            (Outcome::Done, _) => does.add(line),
            (Outcome::Left(_), _) => left.add(line),
            (Outcome::Already, _) => {}
        });
        let _ = asked.session.close();
        planned.map_err(|failed| Refusal::Said(why(failed)))?;
        let said = (|| {
            if removes.total + does.total == 0 {
                writeln!(self, "nothing of run {number} to put back")?;
            } else {
                writeln!(self, "undo of run {number} will:")?;
            }
            for tally in [&removes, &does, &left] {
                for line in &tally.first {
                    self.step(line)?;
                }
                self.more(tally.total)?;
            }
            Ok::<(), core::fmt::Error>(())
        })();
        said.map_err(|_| Refusal::Print)?;
        if removes.total + does.total == 0 {
            return Ok(());
        }
        if !self.ask("type yes to do it: ", b"yes\n", interrupts)? {
            let _ = writeln!(self, "nothing was changed");
            return Ok(());
        }
        self.undo_done(number, run)
    }

    /// The undo itself, through one session, which watches for every other
    /// writer: it is a run of its own, and can be undone.
    fn undo_done(&mut self, number: u32, run: Run) -> Result<(), Refusal> {
        let refused = storage::said;
        let mut session = Session::open(FILES).map_err(refused)?;
        let paths: Vec<(String, bool)> = run
            .roots
            .iter()
            .map(|root| match &root.file {
                Some(file) if root.folder.is_empty() => (file.clone(), true),
                Some(file) => (format!("{}/{file}", root.folder), true),
                None => (root.folder.clone(), true),
            })
            .collect();
        let watched = (|| {
            let mut handles = Vec::new();
            for (path, _) in &paths {
                handles.push((session.lookup(ROOT_HANDLE, 0, path)?, storage::WRITING));
            }
            let (capability, grant) = session.watch(&handles)?;
            // Nobody is given it.
            let _ = delete(capability);
            for (handle, _) in handles {
                session.release(handle)?;
            }
            let landed = session.sync()?;
            Ok((grant, Before { commit: landed.commit, generation: landed.generation, roots: run.roots.clone() }))
        })();
        let (grant, before) = match watched {
            Ok(watched) => watched,
            Err(error) => {
                let _ = session.close();
                return Err(refused(error));
            }
        };
        let mut asked = Asked { session, interrupt: self.interrupt, pages: usize::MAX, stopped: false };
        let (mut put, mut left) = (0, Tally::default());
        let done = undo::undo(&mut asked, &run, false, &mut |line| match line.outcome {
            Outcome::Done => put += 1,
            Outcome::Left(_) => left.add(line),
            Outcome::Already => {}
        });
        let (undone, gone) = finish(&mut asked.session, before, grant);
        if !gone {
            self.stale.push(grant);
        }
        let _ = asked.session.close();
        let said = (|| {
            if let Err(failed) = done {
                writeln!(self, "stopped: {}. What was put back stays; `undo {number}` again does the rest.", why(failed))?;
            }
            write!(self, "put back {put}")?;
            if left.total != 0 {
                writeln!(self, "; {} left alone:", left.total)?;
                for line in &left.first {
                    self.step(line)?;
                }
                self.more(left.total)?;
            } else {
                writeln!(self)?;
            }
            if let Some(undone) = undone
                && put != 0
            {
                self.number += 1;
                let number = self.number;
                writeln!(self, "(`undo {number}` takes this back)")?;
                if self.desktop {
                    self.attended(|shell| {
                        let (tally, done) = shell.look(&undone, PAGES);
                        show(number, "undo", &undone, &tally, done.is_ok());
                    });
                }
                self.runs.keep(number, undone);
            }
            Ok::<(), core::fmt::Error>(())
        })();
        said.map_err(|_| Refusal::Print)
    }
}
