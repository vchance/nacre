//! The text windows (docs/design-ui.md 5.3): for each text program shown, a
//! window and a console of its own, which speaks the console's protocol with
//! the same line discipline and terminal as the console itself
//! (`console::Console`, `console::terminal`). The shell lends a program its
//! console here as it lends the real one: an endpoint's capability badged with
//! the window's number.
//!
//! It holds no file and no shell. It sees every key typed into its windows and
//! could type into them: it is trusted for the programs it shows, which the
//! one shell started.
//!
//! Two threads: the first serves the programs and the shell, the second the
//! windows' events.
#![no_std]
#![no_main]

use console::protocol::{self, Reply, Request, Size, Then};
use console::render::{Format, Surface};
use console::pointer::LEFT;
use console::terminal::{Scroll, Terminal};
use console::window::{self, Event, MOST, Reply as Answer, Request as Ask, Server};
use console::{Console, Handled, Signal, draw::Rect};
use user::gui::{self, Window, events_bit, from_message as from_window, to_message as window_message};
use user::mapping::Spot;
use user::rights::SIGNAL;
use user::sync::Mutex;
use user::terminal::{STATS, from_message, to_message};
use user::{
    BUDGET, Error, Message, NEVER, NO_SLOT, allocate, clock, create_notification, create_reply, delete, derive, map,
    println, receive, reply, signal, thread_create, thread_start, wait_until,};

/// Its endpoint, which the root task puts here.
const SERVICE: u64 = user::link::term::SERVICE;

/// The most cells of a window, and of what has scrolled off it.
type Text = Terminal<8192, 49152>;
/// What of a program's output is kept to lay it out anew at another size.
const LOG: usize = 32 * 1024;
/// The least between two pictures of what programs write.
const FRAME_GAP: u64 = 16_700_000;
const ENDED: &[u8] = b"\r\n\x1b[0m[ended: press Enter to close]";

const STACK: Spot = user::spot!(0x2100_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 8;

/// A program's output as it was written, the newest last.
struct Log {
    bytes: [u8; LOG],
    len: usize,
}

impl Log {
    const NEW: Log = Log { bytes: [0; LOG], len: 0 };

    fn push(&mut self, byte: u8) {
        if self.len == LOG {
            // The older half goes, up to a line's end.
            let half = LOG / 2;
            let from = self.bytes[half..].iter().position(|&b| b == b'\n').map_or(half, |n| half + n + 1);
            self.bytes.copy_within(from.., 0);
            self.len = LOG - from;
        }
        self.bytes[self.len] = byte;
        self.len += 1;
    }
}

/// The cells and the logs of the places.
struct Texts {
    terminals: [Text; MOST],
    logs: [Log; MOST],
}

static TEXTS: Mutex<Texts> = Mutex::new(Texts { terminals: [const { Terminal::new() }; MOST], logs: [Log::NEW; MOST] });

/// One window's console.
struct Pane {
    number: u32,
    window: Window,
    console: Console<u64>,
    /// The reply object of the read that waits.
    reader: Option<u64>,
    /// The window's capabilities at the screen program and the console.
    caps: [u64; 2],
    ended: bool,
    /// The cell the left button went down on, while it is down.
    marking: Option<(usize, usize)>,
    /// Something is to be drawn; with `fresh`, all of it.
    dirty: bool,
    fresh: bool,
}

struct State {
    panes: [Option<Pane>; MOST],
    /// The lock of [`TEXTS`].
    texts: u64,
    /// Pixels to a dot of the font.
    scale: usize,
}

/// Set up where it lies: eight consoles are more than the first stack holds.
static STATE: Mutex<State> = Mutex::new(State { panes: [const { None }; MOST], texts: 0, scale: 1 });

/// Signals `bits` on the notification in `to`.
fn notify(to: u64, bits: u64) {
    match derive(to, SIGNAL, bits) {
        Ok(badged) => {
            let _ = signal(badged);
            let _ = delete(badged);
        }
        Err(_) => {
            let _ = signal(to);
        }
    }
}

fn answer(reader: &mut Option<u64>, what: Option<Reply>) {
    if let Some(what) = what
        && let Some(to) = reader.take()
    {
        // The reader may be gone, as when it was ended.
        let _ = reply(to, &to_message(&what.encode(), None));
    }
}

/// Puts `bytes` on the window's terminal and in its log.
fn put(terminal: &mut Text, log: &mut Log, bytes: &[u8]) {
    for &byte in bytes {
        terminal.feed(byte);
        log.push(byte);
    }
}

struct Pixels<'a>(&'a mut [u32]);

impl Surface for Pixels<'_> {
    fn write(&mut self, at: usize, pixels: &[u32]) {
        if let Some(into) = self.0.get_mut(at..at + pixels.len()) {
            into.copy_from_slice(pixels);
        }
    }
}

/// Draws the lines of `pane` that changed and says so.
fn draw(pane: &mut Pane, terminal: &mut Text, scale: usize) {
    if !core::mem::take(&mut pane.dirty) {
        return;
    }
    let fresh = core::mem::take(&mut pane.fresh);
    let (pixels, width, height, layout) = pane.window.surface();
    let mut changed = Rect::default();
    if fresh {
        pixels.fill(0);
        terminal.redraw();
        changed = Rect::new(0, 0, width, height);
    }
    let format = Format { stride: width, scale, layout };
    let (wide, high) = (font::WIDTH * scale, font::HEIGHT * scale);
    let mut surface = Pixels(pixels);
    for row in 0..terminal.size().1 {
        if let Some((column, cells)) = terminal.flush_line(row) {
            format.line(&mut surface, column, row, cells);
            changed = changed.union(Rect::new(column * wide, row * high, cells.len() * wide, high));
        }
    }
    if changed.width != 0 {
        let _ = pane.window.post(changed);
    }
}

/// The rows and columns a window's picture holds.
fn cells(window: &Window, scale: usize) -> (usize, usize) {
    let (width, height) = window.size_of_picture();
    (width / (font::WIDTH * scale), height / (font::HEIGHT * scale))
}

impl State {
    fn slot(&self, number: u32) -> Option<usize> {
        self.panes.iter().position(|p| p.as_ref().is_some_and(|p| p.number == number))
    }

    fn draw_all(&mut self) {
        let (scale, texts) = (self.scale, self.texts);
        TEXTS.with(texts, |t| {
            for (pane, terminal) in self.panes.iter_mut().zip(&mut t.terminals) {
                if let Some(pane) = pane {
                    draw(pane, terminal, scale);
                }
            }
        });
    }

    fn is_dirty(&self) -> bool {
        self.panes.iter().flatten().any(|p| p.dirty)
    }

    /// The shell's: a window for the program of window `number`, with the
    /// capabilities `caps`, which are the pane's if it answers true.
    fn open(&mut self, number: u32, caps: [u64; 2], note: u64) -> bool {
        if self.slot(number).is_some() {
            return false;
        }
        let Some(slot) = self.panes.iter().position(Option::is_none) else {
            return false;
        };
        let Ok(window) = Window::open(caps[0], caps[1], slot, note) else {
            return false;
        };
        let (columns, rows) = cells(&window, self.scale);
        let size = TEXTS.with(self.texts, |t| {
            t.terminals[slot].resize(columns, rows);
            t.logs[slot].len = 0;
            let (columns, rows) = t.terminals[slot].size();
            Size { rows: rows as u16, columns: columns as u16 }
        });
        self.panes[slot] = Some(Pane {
            number,
            window,
            console: Console::new(size),
            reader: None,
            caps,
            ended: false,
            marking: None,
            dirty: true,
            fresh: true,
        });
        true
    }

    /// The shell's: the program of window `number` has ended. True once the
    /// window is no longer shown here, when the shell may take it away.
    fn ended(&mut self, number: u32) -> bool {
        let Some(slot) = self.slot(number) else {
            return true;
        };
        let Some(pane) = &mut self.panes[slot] else {
            return true;
        };
        if !pane.ended {
            pane.ended = true;
            pane.dirty = true;
            pane.reader = None;
            // Its watch's capability goes with the program.
            if let Some(cap) = pane.console.handle(&Request::Reset.encode(), None, &mut |_| true).release {
                let _ = delete(cap);
            }
            TEXTS.with(self.texts, |t| {
                t.terminals[slot].to_bottom();
                put(&mut t.terminals[slot], &mut t.logs[slot], ENDED);
            });
        }
        false
    }

    /// The person closed the window: what is held of it goes. The shell
    /// learns it when it asks next, and takes the window off the screen.
    fn close(&mut self, slot: usize) {
        let Some(pane) = self.panes[slot].take() else {
            return;
        };
        pane.window.discard();
        for cap in pane.caps {
            let _ = delete(cap);
        }
    }

    /// One event of the window at `slot`.
    fn event(&mut self, slot: usize, event: Event) {
        let (texts, scale) = (self.texts, self.scale);
        let Some(pane) = &mut self.panes[slot] else {
            return;
        };
        pane.dirty = true;
        match event {
            Event::Key { len, bytes } => {
                for &byte in &bytes[..usize::from(len).min(bytes.len())] {
                    if pane.ended {
                        if byte == b'\r' {
                            self.close(slot);
                            return;
                        }
                        continue;
                    }
                    let console = &mut pane.console;
                    let typed = TEXTS.with(texts, |t| {
                        let (terminal, log) = (&mut t.terminals[slot], &mut t.logs[slot]);
                        terminal.to_bottom();
                        console.typed(byte, &mut |b| {
                            put(terminal, log, b);
                            true
                        })
                    });
                    answer(&mut pane.reader, typed.reader);
                    if let Some(Signal { to, bits }) = typed.signal {
                        notify(to, bits);
                    }
                }
            }
            Event::Resize { .. } => {
                // The picture is a new one: what was written is laid out
                // again at its size, as far back as the log goes.
                let (columns, rows) = cells(&pane.window, scale);
                let size = TEXTS.with(texts, |t| {
                    let (terminal, log) = (&mut t.terminals[slot], &t.logs[slot]);
                    terminal.resize(columns, rows);
                    log.bytes[..log.len].iter().for_each(|&b| terminal.feed(b));
                    let (columns, rows) = terminal.size();
                    Size { rows: rows as u16, columns: columns as u16 }
                });
                pane.fresh = true;
                if let Some(Signal { to, bits }) = pane.console.resized(size) {
                    notify(to, bits);
                }
            }
            Event::Scroll { up } => {
                let way = if up { Scroll::Up } else { Scroll::Down };
                TEXTS.with(texts, |t| t.terminals[slot].scroll(way));
            }
            // What is marked, else the line above the cursor's.
            Event::Copy => {
                let console = pane.caps[1];
                TEXTS.with(texts, |t| {
                    let mut marked = [0; console::clipboard::MOST];
                    let len = t.terminals[slot].selected(&mut marked);
                    gui::copied(console, if len == 0 { t.terminals[slot].last_line() } else { &marked[..len] });
                });
            }
            // A drag with the left button marks cells; a press alone takes the mark away.
            Event::Pointer { x, y, buttons } => {
                let cell = (usize::from(x) / (font::WIDTH * scale), usize::from(y) / (font::HEIGHT * scale));
                let down = buttons & LEFT != 0;
                let from = pane.marking;
                pane.marking = down.then(|| from.unwrap_or(cell));
                TEXTS.with(texts, |t| match from {
                    None if down => t.terminals[slot].unselect(),
                    // Only while the button is down: one let go while the text was shown is never told of.
                    Some(from) if down && from != cell => t.terminals[slot].select(from, cell),
                    _ => {}
                });
            }
            // The second is never a window's.
            Event::Lost | Event::Seen { .. } => {}
        }
    }

    /// A request of the console's protocol through the badge of window
    /// `number`, to be answered through `from`: whether `from` is now held
    /// for a read that waits.
    fn protocol(&mut self, message: &Message, number: u32, cap: Option<u64>, from: u64) -> bool {
        let (protocol, _) = from_message(message);
        let slot = self.slot(number);
        let refused = |op| Reply::Failed { op, error: protocol::Error::Malformed };
        let (Some(slot), true) = (slot, message.label != STATS) else {
            if let Some(cap) = cap {
                let _ = delete(cap);
            }
            let _ = reply(from, &to_message(&refused(None).encode(), None));
            return false;
        };
        let texts = self.texts;
        let Some(pane) = &mut self.panes[slot] else {
            return false;
        };
        let early = match Request::decode(&protocol) {
            // No ring of text here: the library writes by messages.
            Ok(request @ Request::Stream) => Some(refused(Some(request.op()))),
            Ok(Request::Drain { then: Then::Stay }) => Some(Reply::Drained { pending: 0 }),
            _ => None,
        };
        if let Some(early) = early {
            if let Some(cap) = cap {
                let _ = delete(cap);
            }
            let _ = reply(from, &to_message(&early.encode(), None));
            return false;
        }
        let console = &mut pane.console;
        let Handled { reply: now, reader, release } = TEXTS.with(texts, |t| {
            let (terminal, log) = (&mut t.terminals[slot], &mut t.logs[slot]);
            console.handle(&protocol, cap, &mut |b| {
                put(terminal, log, b);
                true
            })
        });
        pane.dirty = true;
        answer(&mut pane.reader, reader);
        let waits = now.is_none();
        match now {
            Some(now) => {
                let _ = reply(from, &to_message(&now.encode(), None));
            }
            None => pane.reader = Some(from),
        }
        if let Some(slot) = release {
            let _ = delete(slot);
        }
        waits
    }
}

/// Waits for the windows' events.
extern "C" fn events(packed: usize) -> ! {
    let (note, lock) = ((packed & 0xffff) as u64, (packed >> 16) as u64);
    let mask = (0..MOST).fold(0, |bits, slot| bits | events_bit(slot));
    loop {
        if wait_until(note, mask, NEVER).is_err() {
            break;
        }
        STATE.with(lock, |state| {
            for slot in 0..MOST {
                while let Some(event) = state.panes[slot].as_mut().and_then(|p| p.window.event()) {
                    state.event(slot, event);
                }
            }
            state.draw_all();
        });
    }
    println!("term: WRONG, the events' thread stopped");
    user::thread_exit()
}

struct Setup {
    lock: u64,
    note: u64,
    /// One reply object for each place's waiting read, and one to receive
    /// with.
    replies: [u64; MOST + 1],
}

fn setup(scale: usize) -> Result<Setup, Error> {
    let lock = create_notification(BUDGET)?;
    let texts = create_notification(BUDGET)?;
    let note = create_notification(BUDGET)?;
    let mut replies = [0; MOST + 1];
    for slot in &mut replies {
        *slot = create_reply(BUDGET)?;
    }
    STATE.with(lock, |s| (s.texts, s.scale) = (texts, scale));
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, events, STACK.here() + STACK_PAGES * 4096, (note | lock << 16) as usize)?;
    // It runs on; with eight windows a place is worth more than naming it.
    delete(thread)?;
    Ok(Setup { lock, note, replies })
}

user::program!(main);

fn main(argument: usize) {
    let scale = argument.clamp(1, 4);
    let Setup { lock, note, replies } = match setup(scale) {
        Ok(setup) => setup,
        Err(error) => {
            println!("term: could not start: {error:?}");
            return;
        }
    };
    let mut current = replies[0];
    let mut due = NEVER;
    loop {
        let received = receive(SERVICE, current, 2, due);
        let now = clock();
        let (held, dirty) = STATE.with(lock, |state| {
            let mut held = false;
            if let Ok(got) = &received {
                let message = &got.message;
                let mut caps = [0, 1, 2, 3].map(|n| (message.slots[n] != NO_SLOT).then_some(u64::from(message.slots[n])));
                if message.called() && u64::from(message.label) >> 16 == window::PROTOCOL {
                    let done = match (window::gate(Server::Term, got.badge, &from_window(message)), caps) {
                        (Some(Ask::Open { number }), [Some(desk), Some(console), ..])
                            if state.open(number, [desk, console], note) =>
                        {
                            caps = [None; 4];
                            true
                        }
                        (Some(Ask::Ended { number }), _) => state.ended(number),
                        _ => false,
                    };
                    let answer = if done { Answer::Done } else { Answer::Refused };
                    let _ = reply(current, &window_message(&answer.encode(), [None, None]));
                } else if message.called()
                    && let Ok(number) = u32::try_from(got.badge)
                {
                    let cap = caps[0].take();
                    held = state.protocol(message, number, cap, current);
                }
                for cap in caps.into_iter().flatten() {
                    let _ = delete(cap);
                }
            }
            if due != NEVER && now >= due {
                state.draw_all();
            }
            (held, state.is_dirty())
        });
        if let Err(error) = received
            && error != Error::TimedOut
        {
            println!("term: WRONG, receiving gave {error:?}");
            return;
        }
        due = match (dirty, due) {
            (false, _) => NEVER,
            (true, at) if at == NEVER || now >= at => now.saturating_add(FRAME_GAP),
            (true, at) => at,
        };
        if held {
            let taken = STATE.with(lock, |s| {
                replies.into_iter().find(|&r| !s.panes.iter().flatten().any(|p| p.reader == Some(r)))
            });
            current = taken.unwrap_or(current);
        }
    }
}

const _: () = assert!(user::mapping::apart(&[&[STACK], user::gui::SPOTS]));
