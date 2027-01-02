//! The shell's part of the space (docs/design-ui.md 9e): the folders as
//! slabs, the remembered runs as panes on them and what running programs hold
//! as threads. It only shows, and changes nothing.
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

use console::draw::{Canvas, Rect};
use console::picture::{self, BEAT_AT, COUNT_AT, FRAME_AT, HEADER, RECTS_AT};
use console::space::{Arrow, At, Did, How, Listing, Names, Places, SLABS, Space, child, draw, enlarged};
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
/// How often the beat is counted up: well within `picture::SILENT`.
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

/// The bits of the drawing thread's notification.
const KEYS: u64 = 1;
const NEWS: u64 = 2;

const DRAW_PAGES: usize = 16;
const READ_PAGES: usize = 8;
const DRAW_STACK: Spot = user::spot!(0x8004_0000, DRAW_PAGES * 4096);
const READ_STACK: Spot = user::spot!(0x8006_0000, READ_PAGES * 4096);
const RING_AT: Spot = user::spot!(0x8008_0000, PAGE);
const PICTURE: Spot = user::spot!(0x6400_0000, HEADER + (64 << 20));
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[DRAW_STACK, READ_STACK, RING_AT, PICTURE];

/// The notification of the lock; 0 while there is no space.
static LOCK: AtomicU64 = AtomicU64::new(0);
/// What the drawing thread waits on, a capability that tells it of news, and
/// what the reading thread waits on.
static DRAWS: AtomicU64 = AtomicU64::new(0);
static DRAW: AtomicU64 = AtomicU64::new(0);
static READ: AtomicU64 = AtomicU64::new(0);
/// Whether the space is on the screen.
static SEEN: AtomicU32 = AtomicU32::new(0);
/// Microseconds the last drawing took, and the pixels it blended.
static TOOK: AtomicU64 = AtomicU64::new(0);
static MIXED: AtomicU64 = AtomicU64::new(0);

/// A run that is remembered.
struct Run {
    number: u32,
    program: String,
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

struct Shared {
    runs: VecDeque<Run>,
    programs: Vec<Program>,
    folders: Folders,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    runs: VecDeque::new(),
    programs: Vec::new(),
    folders: Folders { paths: Vec::new(), found: Vec::new(), unfinished: false, running: Vec::new() },
});

impl Shared {
    /// The programs that have not ended.
    fn running(&self) -> impl Iterator<Item = &Program> {
        self.programs.iter().filter(|program| !super::ended(program.domain))
    }
}

/// The drawing thread's alone; some tens of KiB, so not on its stack.
static SPACE: Mutex<Space> = Mutex::new(Space::new());

/// Runs `f` with what the threads share, and has both look at it again; not at
/// all where there is no space.
fn tell(f: impl FnOnce(&mut Shared)) {
    let lock = LOCK.load(SeqCst);
    if lock == 0 {
        return;
    }
    SHARED.with(lock, f);
    for note in [&DRAW, &READ] {
        let _ = signal(note.load(SeqCst));
    }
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
pub fn remembered(number: u32, program: &str, folders: Vec<String>, lines: &[Line], total: usize, whole: bool, others: bool) {
    if LOCK.load(SeqCst) == 0 {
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
    let run = Run { number, program: String::from(program), others, folders, changes, cut };
    tell(|shared| {
        if shared.runs.len() == RUNS {
            shared.runs.pop_front();
        }
        shared.runs.push_back(run);
    });
}

/// For `stats`: microseconds of the last drawing and the pixels it blended,
/// if there was one.
pub fn drawn() -> Option<(u64, u64)> {
    let took = TOOK.load(Relaxed);
    (took != 0).then(|| (took, MIXED.load(Relaxed)))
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

/// A folder's first names, and how many more.
fn listed(session: &mut Session, path: &str, buffer: &mut [u8]) -> Result<Found, FileError> {
    let folder = match path {
        "" => ROOT_HANDLE,
        _ => session.lookup(ROOT_HANDLE, 0, path)?,
    };
    let (mut rows, mut more) = (Vec::new(), 0);
    let done = names(session, folder, buffer, &mut |name, folder| match rows.len() < ROWS {
        true => rows.push((name.to_vec(), folder)),
        false => more += 1,
    });
    if folder != ROOT_HANDLE {
        let _ = session.release(folder);
    }
    Ok(Found::There { rows, more, unfinished: done? })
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
    let lock = LOCK.load(SeqCst);
    let (running, held, handed) = SHARED.with(lock, |shared| {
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
    let mut session = match Session::open_by(FILES, deadline) {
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
        let asked = session.as_mut().map(|open| listed(open, path, &mut buffer));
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
    let lock = LOCK.load(SeqCst);
    let put = |folders: Folders| {
        let news = SHARED.with(lock, |shared| {
            let news = shared.folders != folders;
            shared.folders = folders;
            news
        });
        if news {
            let _ = signal(DRAW.load(SeqCst));
        }
    };
    loop {
        let shown = SEEN.load(SeqCst) != 0;
        let until = if shown { clock().saturating_add(AGAIN) } else { NEVER };
        match wait_until(note as u64, 0, until) {
            Ok(_) | Err(Error::TimedOut) => {}
            Err(_) => user::thread_exit(),
        }
        if SEEN.load(SeqCst) != 0 {
            let found = look(|early| {
                if SHARED.with(lock, |shared| shared.folders.paths.is_empty()) {
                    put(early);
                }
            });
            put(found);
        }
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
        [enlarged(width), scale].into_iter().find_map(|by| {
            let (wide, high) = (width / by, height / by);
            let bytes = picture::bytes(wide, high).filter(|&bytes| bytes <= PICTURE.size().min(super::pool() * 4096 / 2))?;
            // Said where a person who looks into it finds it: the console's
            // line says only that the memory does not suffice.
            let why = |error: &Error|user::println!("shell: no picture of the space, {} pages of {} free: {error:?}", bytes / 4096, super::free_pages());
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

    /// Draws `space` and says so in the header.
    fn draw(&mut self, space: &Space, at: Option<At>, layout: font::Layout, dot: usize) {
        let started = clock();
        // SAFETY: the pixels after the header's page, mapped writable and
        // this thread's alone to write, as long as there is a `Picture`.
        let pixels = unsafe {
            core::slice::from_raw_parts_mut((PICTURE.here() + HEADER) as *mut u32, self.width * self.height)
        };
        let Some(mut canvas) = Canvas::new(pixels, self.width, self.height, layout) else {
            return;
        };
        draw(&mut canvas, space, at, dot);
        MIXED.store(canvas.blended() as u64, Relaxed);
        let whole = Rect::new(0, 0, self.width, self.height);
        for (n, value) in [whole.x, whole.y, whole.width, whole.height].into_iter().enumerate() {
            word(RECTS_AT + n * 4, value as u32);
        }
        word(COUNT_AT, 1);
        self.frame += 1;
        // The pixels and the rectangle are there before the number says so.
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
        space.listing(*id, match found {
            Found::Waiting => Listing::Waiting,
            Found::Silent => Listing::Silent,
            Found::Refused => Listing::Refused,
            Found::There { rows, more, unfinished } => {
                let mut names = Names::new();
                for (name, folder) in rows {
                    let newest = marks.iter().rev().find(|mark| mark.1 == slab && mark.2.as_bytes() == name);
                    names.add(name, *folder, newest.map(|mark| (mark.4, mark.0)));
                }
                names.left_out(*more);
                if *unfinished {
                    names.unfinished();
                }
                Listing::There(names)
            }
        });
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

/// The arrow a key is, if it is one.
fn arrow(key: &[u8]) -> Option<Arrow> {
    let [0x1b, b'[' | b'O', way] = key else {
        return None;
    };
    Some(match way {
        b'A' => Arrow::Up,
        b'B' => Arrow::Down,
        b'C' => Arrow::Right,
        b'D' => Arrow::Left,
        _ => return None,
    })
}

extern "C" fn drawer(packed: usize) -> ! {
    // The screen's part, and how it keeps a colour.
    let (width, height) = (packed & 0xffff, packed >> 16 & 0xffff);
    let layout = font::Layout::from_code((packed >> 32) as u64);
    let (note, lock) = (DRAWS.load(SeqCst), LOCK.load(SeqCst));
    // SAFETY: the page mapped there by `start`, which stays.
    let ring: Mapped<Plain> = unsafe { Mapped::new(RING_AT.here()) };
    let mut keys = Receiver::default();
    let mut numbers = Numbers::default();
    let mut picture: Option<(Picture, usize)> = None;
    let mut at = None;
    let (mut shown, mut beat) = (false, 0);
    loop {
        let until = if shown { beat } else { NEVER };
        let bits = match wait_until(note, 0, until) {
            Ok(bits) => bits,
            Err(Error::TimedOut) => 0,
            Err(_) => user::thread_exit(),
        };
        // All that is there is taken before anything is done for it: only the
        // last face counts.
        let (mut came, mut arrows) = (false, Vec::new());
        while let Ok(Some(event)) = keys.next(&ring) {
            match event {
                Event::Seen { shown: now } => {
                    came |= now;
                    shown = now;
                }
                // What was lost may have been that it is shown.
                Event::Lost => (shown, came) = (true, true),
                Event::Key { len, bytes } => arrows.extend(arrow(&bytes[..usize::from(len).min(bytes.len())])),
                _ => {}
            }
        }
        SEEN.store(u32::from(shown), SeqCst);
        if !shown {
            if let Some((picture, _)) = picture.take() {
                picture.give_up();
            }
            continue;
        }
        if came {
            // The names of now are read.
            let _ = signal(READ.load(SeqCst));
        }
        let fresh = picture.is_none();
        if fresh {
            picture = Picture::new(width, height);
        }
        let Some((picture, dot)) = &mut picture else {
            let _ = ask(CONSOLE, Request::Bare, [None, None], clock().saturating_add(CONSOLE_PATIENCE));
            shown = false;
            SEEN.store(0, SeqCst);
            continue;
        };
        SPACE.with(lock, |space| {
            if fresh || bits & NEWS != 0 {
                SHARED.with(lock, |shared| build(space, shared, &mut numbers));
            }
            let places = Places::of(space, picture.width, picture.height, *dot);
            let was = at;
            at = space.settle(at, &places);
            for arrow in &arrows {
                at = space.moved(at, *arrow, &places);
            }
            if fresh || bits & NEWS != 0 || at != was {
                picture.draw(space, at, layout, *dot);
            }
        });
        let now = clock();
        if now >= beat {
            counter(BEAT_AT).fetch_add(1, Release);
            beat = now.saturating_add(BEAT);
        }
        // One that is refused was late: the face is another by now, and that
        // is heard of.
        if came {
            picture.hand();
        }
    }
}

/// Starts both threads, with a desktop on the screen.
pub fn start() -> Result<(), Error> {
    let deadline = clock().saturating_add(CONSOLE_PATIENCE);
    let Some(Reply::Size { width, height, layout }) = ask(CONSOLE, Request::Size, [None, None], deadline) else {
        return Err(Error::Refused);
    };
    let (draw, read) = (create_notification(BUDGET)?, create_notification(BUDGET)?);
    LOCK.store(create_notification(BUDGET)?, SeqCst);
    DRAWS.store(draw, SeqCst);
    DRAW.store(derive(draw, rights::SIGNAL, NEWS)?, SeqCst);
    READ.store(read, SeqCst);
    let page = allocate(1)?;
    map(page, RING_AT.at(PAGE))?;
    for (stack, pages, entry, argument) in [
        (DRAW_STACK, DRAW_PAGES, drawer as extern "C" fn(usize) -> !, width as usize | (height as usize) << 16 | usize::from(layout) << 32),
        (READ_STACK, READ_PAGES, reader as extern "C" fn(usize) -> !, read as usize),
    ] {
        map(allocate(pages)?, stack.at(pages * 4096))?;
        let thread = thread_create(BUDGET)?;
        thread_start(thread, entry, stack.here() + pages * 4096, argument)?;
        delete(thread)?;
    }
    // Last, so that the key goes to the space only once it is there.
    let (ring, note) = (derive(page, rights::READ | rights::WRITE, 0)?, derive(draw, rights::SIGNAL, KEYS)?);
    let taken = ask(CONSOLE, Request::Ring, [Some(ring), Some(note)], deadline) == Some(Reply::Done);
    for slot in [ring, note] {
        let _ = delete(slot);
    }
    if taken { Ok(()) } else { Err(Error::Refused) }
}
