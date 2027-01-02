//! The shell's part of the space (docs/design-ui.md 9e): the folders as
//! slabs, the remembered runs as panes on them and what running programs hold
//! as threads. It changes nothing itself: what the person chooses to do there
//! is written down for the shell's prompt, where the command of that meaning
//! asks as ever (9f, [`propose`]).
//!
//! Two threads of the shell's own do it, so that a command that works does not
//! keep it away. One **draws** and takes the keys, and never asks the file
//! service, so that a service that hangs cannot hang it. The other **reads**
//! the folders' names while the space is shown, gives up after
//! [`PATIENCE`], and looks again every [`AGAIN`]. What runs and programs there
//! are the shell's first thread tells them, which alone knows it.
//!
//! The picture goes straight to the console, with the shell's own capability:
//! the screen program has no part in it. Its memory is there only while the
//! space is shown.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::{Relaxed, Release, SeqCst}, fence};

use console::draw::Canvas;
use console::picture::{self, BEAT_AT, COUNT_AT, Damage, FRAME_AT, HEADER, RECTS, RECTS_AT};
use console::space::{Arrow, At, Chosen, Deed, Did, How, Listing, Names, Places, SLABS, Space, changed, child, enlarged, redraw};
use console::window::{Event, PAGE, Receiver, Reply, Request};
use nacre_files::proto::{ROOT_HANDLE, kind, status};
use nacre_files::undo::{Line, What};
use ring::Plain;
use user::files::{Error as FileError, Session};
use user::gui::ask;
use user::link::shell::{CONSOLE, FILES};
use user::mapping::Spot;
use user::stream::Mapped;
use user::sync::Mutex;
use user::{
    BUDGET, Error, NEVER, allocate, clock, create_notification, delete, derive, map, revoke, rights, signal,
    thread_create, thread_start, wait_until,
};

/// How long one look at the folders may take in all.
const PATIENCE: u64 = 5_000_000_000;
/// From the end of one look to the next, while the space is shown.
const AGAIN: u64 = 3_000_000_000;
/// How often the beat is written: well within `picture::SILENT`.
const BEAT: u64 = 500_000_000;
/// How long the console is waited for.
const CONSOLE_PATIENCE: u64 = 2_000_000_000;
/// The runs that are remembered (`undo::RUNS`).
const RUNS: usize = 8;
/// The bytes of paths kept of one run.
const RUN_BYTES: usize = 16 * 1024;
/// The requests for one folder's names, of up to 512 each: what is past them
/// is said to be there, and not counted.
const REQUESTS: usize = 4;
/// The names kept of a folder; the others are counted.
const ROWS: usize = console::space::ROWS;
/// The things held that are looked at, to see whether each is a folder.
const LOOKED: usize = 64;

// The shell has 64 places for capabilities, and eight programs in windows need
// nearly all that are free: of its own the space keeps three while it is not
// shown, its notification, what the threads are told by, and their stacks.

/// The bits of the one notification: bit 0 is the lock's
/// (`Mutex::with_first_bit`), then the console's signal and news for the
/// drawing thread, and the reading thread's.
const KEYS: u64 = 2;
const NEWS: u64 = 4;
const LOOK: u64 = 8;

/// The pages of the two stacks, and of what lies between them. They are one
/// object: under the lower one, the drawing thread's, nothing is mapped, so
/// that an overflow faults; under the other lie `APART` pages that are
/// nobody's, as many as it has itself.
const DRAW_PAGES: usize = 16;
const APART: usize = 8;
const READ_PAGES: usize = 8;
const STACK_PAGES: usize = DRAW_PAGES + APART + READ_PAGES;
const STACKS: Spot = user::spot!(0x8004_0000, STACK_PAGES * 4096);
const RING_AT: Spot = user::spot!(0x8008_0000, PAGE);
const PICTURE: Spot = user::spot!(0x6400_0000, HEADER + (64 << 20));
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[STACKS, RING_AT, PICTURE];

/// The notification; 0 while there is no space.
static NOTE: AtomicU64 = AtomicU64::new(0);
/// The capability that signals both threads; each then looks whether it was
/// meant: by [`FRESH`] the drawing thread, by [`WANTED`] the reading one.
static TELLS: AtomicU64 = AtomicU64::new(0);
static FRESH: AtomicU32 = AtomicU32::new(0);
static WANTED: AtomicU32 = AtomicU32::new(0);
/// Whether the space is on the screen.
static SEEN: AtomicU32 = AtomicU32::new(0);
/// Microseconds the last drawing took, and the pixels it blended.
static TOOK: AtomicU64 = AtomicU64::new(0);
static DREW: AtomicU64 = AtomicU64::new(0);
static MIXED: AtomicU64 = AtomicU64::new(0);

/// The state of the pool before a run: a commit's number, which means that
/// commit only while the service is at that generation.
#[derive(Clone, Copy)]
pub struct Then {
    pub commit: u64,
    pub generation: u64,
}

/// A run that is remembered.
struct Run {
    number: u32,
    program: String,
    then: Then,
    others: bool,
    /// What it was handed to write: folders.
    folders: Vec<String>,
    changes: Vec<(String, bool, Did)>,
    /// There are changes that are not in `changes`.
    cut: bool,
}

/// A program that runs.
struct Program {
    number: u32,
    name: String,
    /// Its domain, by which it is seen to have ended before the shell looks.
    domain: u64,
    holds: Vec<Held>,
}

/// A thing a program was handed, by its path; `here`: in the pool, and not on
/// a stick.
pub struct Held {
    pub path: String,
    pub how: How,
    pub here: bool,
}

/// What is known of one folder's names.
#[derive(PartialEq)]
enum Found {
    Waiting,
    Silent,
    Refused,
    /// Of a folder before a run: that state is not kept any more.
    NotKept,
    /// Of a folder before a run: it was not there.
    WasNot,
    There { rows: Vec<(Vec<u8>, bool)>, more: usize, unfinished: bool },
}

/// What the reading thread found.
#[derive(Default, PartialEq)]
struct Folders {
    /// In the order of the slabs; those past [`SLABS`] are only counted.
    paths: Vec<String>,
    found: Vec<Found>,
    unfinished: bool,
    /// The programs that ran then: one that ends by itself is heard of here,
    /// for the shell looks only at its next command.
    running: Vec<u32>,
}

/// The pane that is lifted, and what its folder held before the run.
struct Lift {
    folder: String,
    run: u32,
    found: Found,
}

struct Shared {
    runs: VecDeque<Run>,
    programs: Vec<Program>,
    folders: Folders,
    lift: Option<Lift>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    runs: VecDeque::new(),
    programs: Vec::new(),
    folders: Folders { paths: Vec::new(), found: Vec::new(), unfinished: false, running: Vec::new() },
    lift: None,
});

impl Shared {
    /// The programs that have not ended.
    fn running(&self) -> impl Iterator<Item = &Program> {
        self.programs.iter().filter(|program| !super::ended(program.domain))
    }
}

/// What was chosen here for the shell's prompt.
static CHOSEN: Mutex<Chosen> = Mutex::new(Chosen::new());

/// Said where a key cannot do what it is for.
const NOT_NOW: &str = "not now: the prompt is not free (a command works, a program has the terminal, or something is typed there)";
const NO_RUN: &str = "u undoes a run: go to its pane first";

/// The shell is about to read; `free`: at its prompt, with nothing before.
pub fn prompt(free: bool) {
    let note = NOTE.load(SeqCst);
    if note != 0 {
        CHOSEN.with_first_bit(note, |chosen| chosen.open(free));
    }
}

/// It has read `line`, or was interrupted: what it is to do instead, if that
/// was chosen here.
pub fn prompted(line: Option<&[u8]>) -> Option<Deed> {
    let note = NOTE.load(SeqCst);
    if note == 0 { None } else { CHOSEN.with_first_bit(note, |chosen| chosen.close(line)) }
}

/// Has the shell's prompt do `deed`, which asks the person there, on the text:
/// whether it will. If not, nothing of it is kept.
fn propose(note: u64, deed: Deed) -> bool {
    if !CHOSEN.with_first_bit(note, |chosen| chosen.offer(deed)) {
        return false;
    }
    let taken = ask(CONSOLE, Request::Act, [None, None], clock().saturating_add(CONSOLE_PATIENCE)) == Some(Reply::Done);
    if !taken {
        CHOSEN.with_first_bit(note, Chosen::withdraw);
    }
    taken
}

/// The program whose run `number` was, if it is remembered.
pub fn program_of(number: u32) -> Option<String> {
    let note = NOTE.load(SeqCst);
    if note == 0 {
        return None;
    }
    SHARED.with_first_bit(note, |shared| shared.runs.iter().find(|run| run.number == number).map(|run| run.program.clone()))
}

/// The drawing thread's alone; some tens of KiB, so not on its stack.
static SPACES: Mutex<[Space; 2]> = Mutex::new([const { Space::new() }; 2]);

/// Runs `f` with what the threads share, and has both look at it again; not at
/// all where there is no space.
fn tell(f: impl FnOnce(&mut Shared)) {
    let note = NOTE.load(SeqCst);
    if note == 0 {
        return;
    }
    SHARED.with_first_bit(note, f);
    WANTED.store(1, SeqCst);
    news();
}

/// There is something else to draw.
fn news() {
    FRESH.store(1, SeqCst);
    let _ = signal(TELLS.load(SeqCst));
}

/// The program `number` runs, and was handed `holds`.
pub fn started(number: u32, name: &str, domain: u64, holds: Vec<Held>) {
    let name = String::from(name);
    tell(|shared| shared.programs.push(Program { number, name, domain, holds }));
}

/// The program `number` no longer does.
pub fn ended(number: u32) {
    tell(|shared| shared.programs.retain(|program| program.number != number));
}

/// The run `number` of `program` is remembered: what it changed, as far as it
/// was looked at, of `total`, which is all of it if `whole`.
#[expect(clippy::too_many_arguments, reason = "what a run is, from one place")]
pub fn remembered(
    number: u32,
    program: &str,
    then: Then,
    folders: Vec<String>,
    lines: &[Line],
    total: usize,
    whole: bool,
    others: bool,
) {
    if NOTE.load(SeqCst) == 0 {
        return;
    }
    let mut changes = Vec::new();
    let mut room = RUN_BYTES;
    let mut cut = !whole || total > lines.len();
    for line in lines {
        let did = match line.what {
            What::Changed => Did::Changed,
            What::Replaced => Did::Replaced,
            What::Renamed => Did::Renamed,
            What::Removed => Did::Removed,
            What::Made => Did::Made,
            What::MovedIn => Did::MovedIn,
        };
        // A rename is shown where it went, and where it came from too if
        // that is another folder.
        let split = |path: &str| path.rsplit_once('/').map_or(0, |(folder, _)| folder.len());
        let from = match &line.to {
            Some(to) => (to[..split(to)] != line.path[..split(&line.path)]).then_some(&line.path),
            None => Some(&line.path),
        };
        for path in line.to.iter().chain(from) {
            match room.checked_sub(path.len()) {
                Some(left) => {
                    room = left;
                    changes.push((path.clone(), line.folder, did));
                }
                None => cut = true,
            }
        }
    }
    let run = Run { number, program: String::from(program), then, others, folders, changes, cut };
    tell(|shared| {
        if shared.runs.len() == RUNS {
            shared.runs.pop_front();
        }
        shared.runs.push_back(run);
    });
}

/// For `stats`: microseconds of the last drawing, the pixels it drew and those
/// it blended, if there was one.
pub fn drawn() -> Option<[u64; 3]> {
    let took = TOOK.load(Relaxed);
    (took != 0).then(|| [took, DREW.load(Relaxed), MIXED.load(Relaxed)])
}

// The reading thread.

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// The names of `folder`: each, as far as [`REQUESTS`] go, and whether there
/// are others.
fn names(session: &mut Session, folder: u64, buffer: &mut [u8], each: &mut dyn FnMut(&[u8], bool)) -> Result<bool, FileError> {
    let mut last = [0u8; 255];
    let mut last_len = 0;
    for _ in 0..REQUESTS {
        let (bytes, more) = session.list_after(folder, 0, &last[..last_len], buffer)?;
        let mut rest = &buffer[..bytes];
        // Each a kind byte, a length byte and the name.
        while let [kind, length, tail @ ..] = rest
            && let Some((name, next)) = tail.split_at_checked(usize::from(*length))
        {
            each(name, u64::from(*kind) == kind::DIR);
            last[..name.len()].copy_from_slice(name);
            last_len = name.len();
            rest = next;
        }
        if !more {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The first names of the folder at `path` below `top`, and how many more.
fn listed(session: &mut Session, top: u64, path: &str, buffer: &mut [u8]) -> Result<Found, FileError> {
    let folder = match path {
        "" => top,
        _ => session.lookup(top, 0, path)?,
    };
    let (mut rows, mut more) = (Vec::new(), 0);
    let done = names(session, folder, buffer, &mut |name, folder| match rows.len() < ROWS {
        true => rows.push((name.to_vec(), folder)),
        false => more += 1,
    });
    if folder != top {
        let _ = session.release(folder);
    }
    Ok(Found::There { rows, more, unfinished: done? })
}

/// What the folder at `path` held `then`. It only reads, by the calls that
/// `versions` and `undo` read the past with.
fn before(then: Then, path: &str) -> Found {
    let failed = |error: FileError| if is_silent(&error) { Found::Silent } else { Found::Refused };
    let mut session = match Session::open_apart(FILES, clock().saturating_add(PATIENCE)) {
        Ok(session) => session,
        Err(error) => return failed(error),
    };
    let found = if session.generation != then.generation {
        // The number may be another commit's since.
        Found::NotKept
    } else {
        match session.open_at(ROOT_HANDLE, then.commit) {
            Ok(top) => {
                let mut buffer = alloc::vec![0; nacre_files::proto::BUFFER];
                match listed(&mut session, top, path, &mut buffer) {
                    Ok(found) => found,
                    Err(FileError::Status(status::NOT_FOUND | status::NOT_DIR)) => Found::WasNot,
                    Err(FileError::Status(status::DROPPED)) => Found::NotKept,
                    Err(error) => failed(error),
                }
            }
            Err(FileError::Status(status::NOT_FOUND | status::DROPPED)) => Found::NotKept,
            Err(error) => failed(error),
        }
    };
    let _ = session.close();
    found
}

/// Finds what the lifted pane's folder held, if that is asked for: again at
/// each look where the service was silent.
fn find_lifted(note: u64) {
    let asked = SHARED.with_first_bit(note, |shared| {
        let lift = shared.lift.as_ref().filter(|lift| matches!(lift.found, Found::Waiting | Found::Silent))?;
        let run = shared.runs.iter().find(|run| run.number == lift.run)?;
        Some((run.then, lift.folder.clone(), lift.run))
    });
    let Some((then, folder, run)) = asked else { return };
    let found = before(then, &folder);
    // The person may be at another by now.
    SHARED.with_first_bit(note, |shared| {
        if let Some(lift) = shared.lift.as_mut().filter(|lift| lift.run == run && lift.folder == folder) {
            lift.found = found;
        }
    });
    news();
}

/// Whether the service did not answer, and is not to be asked more; anything
/// else is its answer about one folder.
fn is_silent(error: &FileError) -> bool {
    !matches!(error, FileError::Status(code) if *code != status::NO_SESSION && *code != status::LATER)
}

/// What the slabs are of: the folders that running programs hold, then those
/// that remembered runs were handed, the newest first, then the top of the
/// pool and its folders. Each once.
fn look(before: impl Fn(Folders)) -> Folders {
    let (running, held, handed) = SHARED.with_first_bit(NOTE.load(SeqCst), |shared| {
        let running: Vec<u32> = shared.running().map(|program| program.number).collect();
        let here = shared.running().flat_map(|program| &program.holds).filter(|held| held.here);
        let held: Vec<String> = here.map(|held| held.path.clone()).take(LOOKED).collect();
        let handed: Vec<String> = shared.runs.iter().rev().flat_map(|run| &run.folders).cloned().collect();
        (running, held, handed)
    });
    let mut folders = Folders { running, ..Folders::default() };
    let once = |paths: &mut Vec<String>, path: &str| {
        if !paths.iter().any(|one| one == path) {
            paths.push(String::from(path));
        }
    };
    // Shown while the service is asked, if nothing else is yet.
    let mut early = Folders::default();
    held.iter().chain(&handed).for_each(|path| once(&mut early.paths, path));
    once(&mut early.paths, "");
    early.found.resize_with(early.paths.len().min(SLABS), || Found::Waiting);
    before(early);

    let deadline = clock().saturating_add(PATIENCE);
    let mut buffer = alloc::vec![0; nacre_files::proto::BUFFER];
    let mut session = match Session::open_apart(FILES, deadline) {
        Ok(session) => Some(session),
        Err(error) => {
            held.iter().chain(&handed).for_each(|path| once(&mut folders.paths, path));
            once(&mut folders.paths, "");
            let silent = is_silent(&error);
            let found = || if silent { Found::Silent } else { Found::Refused };
            folders.found.resize_with(folders.paths.len().min(SLABS), found);
            return folders;
        }
    };
    // A file that is held is shown in its folder, and so is one that is not
    // there yet.
    for path in &held {
        let is_folder = session.as_mut().is_some_and(|s| {
            let Ok(found) = s.lookup(ROOT_HANDLE, 0, path) else { return false };
            let folder = s.stat(found, 0).is_ok_and(|stat| stat.kind == kind::DIR);
            let _ = s.release(found);
            folder
        });
        once(&mut folders.paths, if is_folder { path.as_str() } else { parent(path) });
    }
    handed.iter().for_each(|path| once(&mut folders.paths, path));
    once(&mut folders.paths, "");
    if let Some(session) = &mut session {
        let more = names(session, ROOT_HANDLE, &mut buffer, &mut |name, folder| {
            if folder && let Ok(name) = core::str::from_utf8(name) {
                once(&mut folders.paths, name);
            }
        });
        folders.unfinished = !matches!(more, Ok(false));
    }
    for path in folders.paths.iter().take(SLABS) {
        let asked = session.as_mut().map(|open| listed(open, ROOT_HANDLE, path, &mut buffer));
        folders.found.push(match asked {
            None => Found::Silent,
            Some(Ok(found)) => found,
            // It did not answer once, and is asked no more this time.
            Some(Err(error)) if is_silent(&error) => {
                if let Some(given_up) = session.take() {
                    let _ = given_up.close();
                }
                Found::Silent
            }
            Some(Err(_)) => Found::Refused,
        });
    }
    if let Some(session) = session {
        let _ = session.close();
    }
    folders
}

extern "C" fn reader(note: usize) -> ! {
    let note = note as u64;
    let put = |folders: Folders| {
        let other = SHARED.with_first_bit(note, |shared| {
            let other = shared.folders != folders;
            shared.folders = folders;
            other
        });
        if other {
            news();
        }
    };
    let mut next = NEVER;
    loop {
        match wait_until(note, LOOK, next) {
            Ok(_) | Err(Error::TimedOut) => {}
            Err(_) => user::thread_exit(),
        }
        if SEEN.load(SeqCst) == 0 {
            next = NEVER;
            continue;
        }
        // Told, or the time has come; else the signal was the other thread's.
        if WANTED.swap(0, SeqCst) == 0 && clock() < next {
            continue;
        }
        find_lifted(note);
        let found = look(|early| {
            if SHARED.with_first_bit(note, |shared| shared.folders.paths.is_empty()) {
                put(early);
            }
        });
        put(found);
        next = clock().saturating_add(AGAIN);
    }
}

// The drawing thread.

/// The picture in the shell's memory.
struct Picture {
    memory: u64,
    width: usize,
    height: usize,
    frame: u64,
}

fn counter(at: usize) -> &'static AtomicU64 {
    // SAFETY: a counter of the header's page, which is mapped, writable and
    // aligned for as long as there is a `Picture`, and used only then.
    unsafe { &*((PICTURE.here() + at) as *const AtomicU64) }
}

fn word(at: usize, value: u32) {
    // SAFETY: as for `counter`.
    unsafe { &*((PICTURE.here() + at) as *const AtomicU32) }.store(value, Relaxed);
}

impl Picture {
    /// Memory for one on a screen whose part is `width` by `height`: at the
    /// size the space is drawn at, or at one pixel a dot of the font if that
    /// is more than half of what the shell has. With it the dot's pixels.
    fn new(width: usize, height: usize) -> Option<(Picture, usize)> {
        let scale = font::scale(width);
        let fine = enlarged(width);
        [Some(fine), (scale != fine).then_some(scale)].into_iter().flatten().find_map(|by| {
            let (wide, high) = (width / by, height / by);
            let bytes = picture::bytes(wide, high).filter(|&bytes| bytes <= PICTURE.size().min(super::pool() * 4096 / 2))?;
            // Said where a person who looks into it finds it: the console's
            // line says only that the memory does not suffice.
            let why = |error: &Error|user::println!("shell: no picture of the space, {} pages: {error:?}", bytes / 4096);
            let memory = allocate(bytes / 4096).inspect_err(why).ok()?;
            if map(memory, PICTURE.at(bytes)).inspect_err(why).is_err() {
                let _ = delete(memory);
                return None;
            }
            Some((Picture { memory, width: wide, height: high, frame: 0 }, scale / by))
        })
    }

    /// Hands it to the console, which reads it and no more: whether it was
    /// taken.
    fn hand(&self) -> bool {
        let Ok(shared) = derive(self.memory, rights::READ, 0) else {
            return false;
        };
        let request = Request::Space { width: self.width as u32, height: self.height as u32 };
        let deadline = clock().saturating_add(CONSOLE_PATIENCE);
        let taken = ask(CONSOLE, request, [Some(shared), None], deadline) == Some(Reply::Done);
        let _ = delete(shared);
        taken
    }

    fn give_up(self) {
        // What was derived for the console goes with it, and the mapping.
        let _ = revoke(self.memory);
        let _ = delete(self.memory);
    }

    /// Draws `damage` of `space`, and says in the header what it is.
    fn draw(&mut self, space: &Space, at: Option<At>, layout: font::Layout, dot: usize, damage: &Damage) {
        let started = clock();
        // SAFETY: the pixels after the header's page, mapped writable and
        // this thread's alone to write, as long as there is a `Picture`.
        let pixels = unsafe {
            core::slice::from_raw_parts_mut((PICTURE.here() + HEADER) as *mut u32, self.width * self.height)
        };
        let Some(mut canvas) = Canvas::new(pixels, self.width, self.height, layout) else {
            return;
        };
        redraw(&mut canvas, space, at, dot, damage);
        MIXED.store(canvas.blended() as u64, Relaxed);
        DREW.store(damage.pixels() as u64, Relaxed);
        // The console may be reading the rectangles of the frame before: it
        // sees by this number that they change (`picture::is_settled`).
        word(COUNT_AT, RECTS as u32 + 1);
        fence(SeqCst);
        for (n, rect) in damage.rects().enumerate() {
            for (m, value) in [rect.x, rect.y, rect.width, rect.height].into_iter().enumerate() {
                word(RECTS_AT + n * 16 + m * 4, value as u32);
            }
        }
        fence(SeqCst);
        word(COUNT_AT, damage.count() as u32);
        self.frame += 1;
        // The pixels and the rectangles are there before the number says so.
        fence(SeqCst);
        counter(FRAME_AT).store(self.frame, Release);
        TOOK.store((clock().saturating_sub(started) / 1000).max(1), Relaxed);
    }
}

/// The deepest of `paths`, the slabs, that `path` is in, by its place, with
/// the name there and whether `path` is further down.
fn place<'a>(paths: &[String], path: &'a str) -> Option<(usize, &'a str, bool)> {
    paths
        .iter()
        .enumerate()
        .filter_map(|(n, slab)| child(slab, path).map(|(name, inside)| (slab.len(), (n, name, inside))))
        .max_by_key(|(length, _)| *length)
        .map(|(_, found)| found)
}

/// A number for each folder that stays its own while it is shown.
#[derive(Default)]
struct Numbers {
    known: Vec<(String, u64)>,
    last: u64,
}

impl Numbers {
    fn path(&self, number: u64) -> Option<String> {
        self.known.iter().find(|(_, one)| *one == number).map(|(path, _)| path.clone())
    }

    fn of(&mut self, paths: &[String]) -> Vec<u64> {
        self.known.retain(|(path, _)| paths.contains(path));
        let mut numbers = Vec::new();
        for path in paths {
            let known = self.known.iter().find(|(one, _)| one == path).map(|(_, number)| *number);
            numbers.push(known.unwrap_or_else(|| {
                self.last += 1;
                self.known.push((path.clone(), self.last));
                self.last
            }));
        }
        numbers
    }
}

/// `found` as the space takes it, each name with what `mark` says of it.
fn listing(found: &Found, mark: impl Fn(&[u8]) -> Option<(Did, u32)>) -> Listing {
    match found {
        Found::Waiting => Listing::Waiting,
        Found::Silent => Listing::Silent,
        Found::Refused => Listing::Refused,
        Found::NotKept => Listing::NotKept,
        Found::WasNot => Listing::WasNot,
        Found::There { rows, more, unfinished } => {
            let mut names = Names::new();
            for (name, folder) in rows {
                names.add(name, *folder, mark(name));
            }
            names.left_out(*more);
            if *unfinished {
                names.unfinished();
            }
            Listing::There(names)
        }
    }
}

/// Puts together in `space` what is known.
fn build(space: &mut Space, shared: &Shared, numbers: &mut Numbers) {
    let folders = &shared.folders;
    let slabs = &folders.paths[..folders.paths.len().min(SLABS)];
    let ids = numbers.of(slabs);
    space.clear();
    for (path, id) in slabs.iter().zip(&ids) {
        space.slab(*id, path);
    }
    // Those past the limit are counted, each once; no number is theirs.
    for (path, n) in folders.paths[slabs.len()..].iter().zip(0..) {
        space.slab(u64::MAX - n, path);
    }
    if folders.unfinished {
        space.slabs_unfinished();
    }
    // What each run changed, by slab: a folder with many changes inside it is
    // named once.
    let mut marks: Vec<(u32, usize, &str, bool, Did)> = Vec::new();
    for run in &shared.runs {
        space.run(run.number, run.program.as_bytes(), run.others);
        let first = marks.len();
        for (path, folder, did) in &run.changes {
            let Some((slab, name, inside)) = place(slabs, path) else { continue };
            let (folder, did) = if inside { (true, Did::Inside) } else { (*folder, *did) };
            if inside && marks[first..].iter().any(|mark| (mark.1, mark.2, mark.4) == (slab, name, did)) {
                continue;
            }
            marks.push((run.number, slab, name, folder, did));
            space.changed(ids[slab], name.as_bytes(), folder, did);
        }
        if run.cut {
            space.run_unfinished();
        }
    }
    for ((slab, id), found) in ids.iter().enumerate().zip(&folders.found) {
        space.listing(*id, listing(found, |name| {
            let newest = marks.iter().rev().find(|mark| mark.1 == slab && mark.2.as_bytes() == name);
            newest.map(|mark| (mark.4, mark.0))
        }));
    }
    if let Some(lift) = &shared.lift
        && let Some(slab) = slabs.iter().position(|slab| *slab == lift.folder)
    {
        space.lift(ids[slab], lift.run, listing(&lift.found, |_| None));
    }
    for program in shared.running() {
        space.program(program.number, program.name.as_bytes());
        for Held { path, how, here } in &program.holds {
            if !here {
                space.holds_elsewhere(path, *how);
                continue;
            }
            // The folder itself, or the one it is in.
            let slab = slabs.iter().position(|slab| slab == path).or_else(|| place(slabs, path).map(|found| found.0));
            space.holds(path, *how, slab.map_or(u64::MAX, |slab| ids[slab]));
        }
    }
}

/// What the person does in the space.
#[derive(Clone, Copy)]
enum Act {
    Go(Arrow),
    /// Enter: lifts the pane they are at, or puts it back.
    Lift,
    /// Undoes the run whose pane they are at, once they said yes at the prompt.
    Undo,
    /// A press at this pixel of the screen's part below the line: goes to what
    /// is there, and is as Enter on the pane they are at already.
    Press(usize, usize),
    /// Leaves the space, which puts the pane back, also where they are here
    /// again before that was seen.
    Leave,
    /// The test build's: from now on everything is drawn each time, as it was
    /// before only changes were, or no longer. For comparing the two.
    #[cfg(feature = "desk-test")]
    Whole,
}

/// What a key does, if it does anything.
fn act(key: &[u8]) -> Option<Act> {
    Some(match key {
        b"\r" | b"\n" => Act::Lift,
        b"u" => Act::Undo,
        #[cfg(feature = "desk-test")]
        b"w" => Act::Whole,
        [0x1b, b'[' | b'O', b'A'] => Act::Go(Arrow::Up),
        [0x1b, b'[' | b'O', b'B'] => Act::Go(Arrow::Down),
        [0x1b, b'[' | b'O', b'C'] => Act::Go(Arrow::Right),
        [0x1b, b'[' | b'O', b'D'] => Act::Go(Arrow::Left),
        _ => return None,
    })
}

/// Hands the console a new ring for the space's keys: the page's slot if it
/// was taken, which it is at the start and while the space is on the screen.
fn hand_ring(note: u64) -> Result<u64, Error> {
    let page = allocate(1)?;
    let handed = map(page, RING_AT.at(PAGE)).and_then(|()| {
        let ring = derive(page, rights::READ | rights::WRITE, 0)?;
        let keys = derive(note, rights::SIGNAL, KEYS).inspect_err(|_| {
            let _ = delete(ring);
        })?;
        let taken = ask(CONSOLE, Request::Ring, [Some(ring), Some(keys)], clock().saturating_add(CONSOLE_PATIENCE));
        for slot in [ring, keys] {
            let _ = delete(slot);
        }
        if taken == Some(Reply::Done) { Ok(page) } else { Err(Error::Refused) }
    });
    if handed.is_err() {
        drop_ring(page);
    }
    handed
}

/// The console keeps what signals it, and writes to the page no more.
fn drop_ring(page: u64) {
    let _ = revoke(page);
    let _ = delete(page);
}

/// Has the console say that there is no memory for the space, if it waits.
fn bare() {
    let _ = ask(CONSOLE, Request::Bare, [None, None], clock().saturating_add(CONSOLE_PATIENCE));
}

extern "C" fn drawer(packed: usize) -> ! {
    // The screen's part, and how it keeps a colour.
    let (width, height) = (packed & 0xffff, packed >> 16 & 0xffff);
    let layout = font::Layout::from_code((packed >> 32) as u64);
    let note = NOTE.load(SeqCst);
    let mut ring: Option<(u64, Receiver)> = None;
    let mut numbers = Numbers::default();
    let mut picture: Option<(Picture, usize)> = None;
    let mut at = None;
    // The pane that is lifted: always the one the person is at.
    let mut lifted = None;
    // Why the last key did nothing, until the next one.
    let mut notice = None;
    // Which of the two spaces was drawn last, and whether all of it is drawn
    // each time, as the test build can be told to.
    let mut last = 0;
    #[cfg_attr(not(feature = "desk-test"), allow(unused_mut))]
    let mut whole = false;
    let (mut shown, mut beat, mut again) = (false, 0, false);
    loop {
        let until = if shown { beat } else { NEVER };
        let bits = match core::mem::take(&mut again) {
            true => KEYS,
            false => match wait_until(note, KEYS | NEWS, until) {
                Ok(bits) => bits,
                Err(Error::TimedOut) => 0,
                Err(_) => user::thread_exit(),
            },
        };
        let before = ring.is_some();
        if !before {
            if bits & KEYS == 0 {
                continue;
            }
            match hand_ring(note) {
                Ok(page) => ring = Some((page, Receiver::default())),
                // The space is not on the screen.
                Err(Error::Refused) => shown = false,
                Err(_) => {
                    bare();
                    shown = false;
                }
            }
        }
        // All that is there is taken before anything is done for it: only the
        // last face counts.
        let (mut came, mut lost, mut acts) = (false, false, Vec::new());
        if let Some((_, keys)) = &mut ring {
            // SAFETY: the page is mapped there for as long as there is a ring.
            let page: Mapped<Plain> = unsafe { Mapped::new(RING_AT.here()) };
            while let Ok(Some(event)) = keys.next(&page) {
                match event {
                    Event::Seen { shown: now } => {
                        came |= now;
                        shown = now;
                        if !now {
                            acts.push(Act::Leave);
                        }
                    }
                    // What was lost may have been the face: a new ring begins
                    // with it. The picture stays meanwhile.
                    Event::Lost => {
                        lost = true;
                        break;
                    }
                    Event::Key { len, bytes } => acts.extend(act(&bytes[..usize::from(len).min(bytes.len())])),
                    Event::Pointer { x, y, .. } => acts.push(Act::Press(usize::from(x), usize::from(y))),
                    _ => {}
                }
            }
        }
        if lost && let Some((page, _)) = ring.take() {
            drop_ring(page);
            again = true;
            continue;
        }
        SEEN.store(u32::from(shown), SeqCst);
        if !shown {
            notice = None;
            // Whoever comes back finds every pane where it lies.
            if lifted.take().is_some() {
                SHARED.with_first_bit(note, |shared| shared.lift = None);
            }
            if let Some((picture, _)) = picture.take() {
                picture.give_up();
            }
            if let Some((page, _)) = ring.take() {
                drop_ring(page);
                // It may be on the screen again already: then the signal was
                // taken with the one before.
                again = before;
            }
            continue;
        }
        if came {
            // The names of now are read.
            WANTED.store(1, SeqCst);
            let _ = signal(TELLS.load(SeqCst));
        }
        let fresh = picture.is_none();
        if fresh {
            picture = Picture::new(width, height);
        }
        let Some((picture, dot)) = &mut picture else {
            // The console goes to another face, and says so in the ring.
            bare();
            shown = false;
            SEEN.store(0, SeqCst);
            continue;
        };
        let drawn = SPACES.with_first_bit(note, |spaces| {
            let other = FRESH.swap(0, SeqCst) != 0 || fresh;
            // What is put together anew is so beside what was drawn last, to
            // be compared with it.
            let mut next = last;
            if other {
                next = 1 - last;
                SHARED.with_first_bit(note, |shared| build(&mut spaces[next], shared, &mut numbers));
            }
            let space = &spaces[next];
            let places = Places::of(space, picture.width, picture.height, *dot);
            let (was, was_lifted, was_notice) = (at, lifted, notice);
            at = space.settle(at, &places);
            for one in &acts {
                notice = None;
                let lift = match *one {
                    Act::Undo => {
                        let Some(At::Pane { run, .. }) = at else {
                            notice = Some(NO_RUN);
                            continue;
                        };
                        if propose(note, Deed::Undo(run)) {
                            // The text is shown now: what else was pressed
                            // was pressed before the person saw it.
                            break;
                        }
                        notice = Some(NOT_NOW);
                        false
                    }
                    Act::Go(arrow) => {
                        at = space.moved(at, arrow, &places);
                        false
                    }
                    Act::Lift => true,
                    Act::Leave => {
                        lifted = None;
                        false
                    }
                    #[cfg(feature = "desk-test")]
                    Act::Whole => {
                        whole = !whole;
                        false
                    }
                    Act::Press(x, y) => {
                        let by = (width / picture.width.max(1)).max(1);
                        let to = places.under(space, at, x / by, y / by);
                        let same = to.is_some() && to == at;
                        at = to.or(at);
                        same
                    }
                };
                lifted = match at {
                    Some(At::Pane { .. }) if lift && lifted != at => at,
                    _ if lift => None,
                    _ => lifted.filter(|_| lifted == at),
                };
            }
            lifted = lifted.filter(|_| lifted == at);
            if lifted != was_lifted {
                let lift = match lifted {
                    Some(At::Pane { slab, run }) => numbers.path(slab).map(|folder| Lift { folder, run, found: Found::Waiting }),
                    _ => None,
                };
                SHARED.with_first_bit(note, |shared| shared.lift = lift);
                WANTED.store(1, SeqCst);
                let _ = signal(TELLS.load(SeqCst));
            }
            if lifted != was_lifted || notice != was_notice {
                next = 1 - last;
                SHARED.with_first_bit(note, |shared| build(&mut spaces[next], shared, &mut numbers));
            }
            if next != last {
                spaces[next].notice(notice);
            }
            let size = (picture.width, picture.height);
            let damage = match fresh || whole {
                true if fresh || next != last || at != was => Damage::whole(size.0, size.1),
                true => Damage::NONE,
                false => changed((&spaces[last], was), (&spaces[next], at), size, *dot),
            };
            last = next;
            if !damage.is_none() {
                picture.draw(&spaces[next], at, layout, *dot, &damage);
            }
            !damage.is_none()
        });
        let now = clock();
        if now >= beat {
            counter(BEAT_AT).store(now, Release);
            beat = now.saturating_add(BEAT);
        }
        // One that is refused was late: the face is another by now, and that
        // is heard of.
        if came {
            picture.hand();
        } else if drawn {
            // Without it the console would find the frame at its next look,
            // a quarter of a second later.
            let _ = ask(CONSOLE, Request::Drawn, [None, None], clock().saturating_add(CONSOLE_PATIENCE));
        }
    }
}

/// For `stats`: the bytes of the drawing and of the reading thread's stack
/// that were never used.
pub fn stacks_free() -> Option<[usize; 2]> {
    if NOTE.load(SeqCst) == 0 {
        return None;
    }
    // From `from` on, the bytes before the first word that is not 0, as all of
    // them were at the start.
    let untouched = |from: usize, to: usize| {
        let used = |at: &usize| {
            // SAFETY: a word of the stacks, which stay mapped. Their threads
            // may be writing it: it is read once, and only compared with 0.
            unsafe { (*at as *const u64).read_volatile() != 0 }
        };
        let (from, to) = (STACKS.here() + from * 4096, STACKS.here() + to * 4096);
        (from..to).step_by(8).find(used).unwrap_or(to) - from
    };
    // What lies under the reading thread's is looked at with it.
    let reader = untouched(DRAW_PAGES, STACK_PAGES).saturating_sub(APART * 4096);
    Some([untouched(0, DRAW_PAGES), reader])
}

/// Starts both threads, with a desktop on the screen.
pub fn start() -> Result<(), Error> {
    let deadline = clock().saturating_add(CONSOLE_PATIENCE);
    let Some(Reply::Size { width, height, layout }) = ask(CONSOLE, Request::Size, [None, None], deadline) else {
        return Err(Error::Refused);
    };
    let note = create_notification(BUDGET)?;
    TELLS.store(derive(note, rights::SIGNAL, NEWS | LOOK)?, SeqCst);
    map(allocate(STACK_PAGES)?, STACKS.at(STACK_PAGES * 4096))?;
    // That there is a space: the console keeps the signal. Before the threads,
    // which have the ring's place from then on. If one of them then does not
    // start, the line offers a space that the console leaves after 2 s.
    drop_ring(hand_ring(note)?);
    NOTE.store(note, SeqCst);
    for (top, entry, argument) in [
        (DRAW_PAGES, drawer as extern "C" fn(usize) -> !, width as usize | (height as usize) << 16 | usize::from(layout) << 32),
        (STACK_PAGES, reader as extern "C" fn(usize) -> !, note as usize),
    ] {
        let thread = thread_create(BUDGET)?;
        thread_start(thread, entry, STACKS.here() + top * 4096, argument)?;
        delete(thread)?;
    }
    Ok(())
}
