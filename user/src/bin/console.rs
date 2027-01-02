//! The console server (docs/terminal.md) and the drivers of what carries it:
//! the serial port and, on a PC, the screen and the PS/2 keyboard. It is one
//! console: what either input gives goes in, and output goes to both.
//!
//! A USB keyboard's scan codes come as `KEYS` messages from its driver,
//! through the one badge that may send them (`console::gate`), into a decoder
//! of their own, so that neither keyboard's modifiers are the other's.
//!
//! One program of two threads. The first serves the console protocol to
//! whoever calls; the second waits for the devices' interrupts. The kernel has
//! no way to wait for both in one thread, so the two share the console behind a
//! lock.
//!
//! The kernel prints to the same serial port, so output goes out through it
//! (`console_write`), which keeps both sides' lines whole.
//! This program changes no line setting: only interrupt enables (and, on a PC,
//! the modem control line that lets the port's interrupt out). The kernel keeps
//! the bottom of the screen; this program has the rest, which it never reads.
//!
//! Where there is a desktop (docs/design-ui.md stage 1) the top two lines of
//! text of the console's part are its own line, and it can show the screen
//! program's picture below that line in place of the text: a third thread
//! copies the picture's changed rectangles. **Ctrl-\** always ends at the
//! text, and Ctrl-] goes between the text, the windows and the shell's picture
//! of the space; the console acts on both alone and asks nobody.
#![no_std]
#![no_main]

use user::mapping::Spot;
use console::ask::{Fed, Question};
use console::draw::Rect;
use console::protocol::device;
use core::fmt::Write as _;
use console::pointer::{self, Action, Arrow, Mouse, Patch};
use console::protocol::{self, Message as Protocol, Reply, Request, Size, Then};
use console::pace::Pace;
use console::render::{Format, Surface};
use console::stream::{self, Step, Streams, Turns};
use console::terminal::{Scroll, Terminal};
use console::bar::{self, Face};
use console::clipboard::{self, Clipboard};
use console::keyboard::{Chord, Keyboard, Keys};
use console::window::{self, Event, Focus, LastLine, Reply as WindowReply, Request as WindowRequest, Server};
use user::gui::{from_message as from_window, to_message as window_message};
use console::picture;
use console::protocol::{Chunk, DESK_BADGE, Op};
use console::uart::{Cause, Uart};
use console::{Console, Gate, Handled, Ring, Sent, Settle, Signal, Transmit, gate, is_window};
#[cfg(feature = "desk-test")]
use user::link::console::DESK_KEYS;
use user::link::console::{Argument, DESK_FRAMES, DEVICE, INTERRUPT, KEYBOARD_INTERRUPT, SCREEN, SERVICE};
use user::rights::SIGNAL;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::{Relaxed, SeqCst}};

use ring::Guarded;
use user::guarded;
use user::stream::Mapped;
use user::sync::Mutex;
use user::terminal::{
    INTERRUPTS, PICTURES, SCREEN as SCREEN_PART, SCREEN_TIMES, SPACE_FRAME, STATS, STREAMS, TEXT, from_message, to_message,
};
use user::{
    BUDGET, Error, Message, NEVER, allocate, clock, console_write, create_notification, create_reply, delete,
    derive, interrupt_ack, interrupt_bind, map, println, receive, reply, signal, thread_create,
    thread_start, wait_until,
};

/// Ctrl-], the key that asks for the terminal back. It reaches the lender only,
/// never a program's input, so that Ctrl-C can be the programs' own.
const ATTENTION: u8 = 0x1d;
/// Ctrl-\, the text key, where there is a desktop: it always ends at the
/// text, and does for the terminal what [`ATTENTION`] does. No program reads
/// it there.
const TEXT_KEY: u8 = 0x1c;
/// The bits the console signals on the frames' notification to wake the
/// thread that copies; the screen program's are its badge's.
const SHOWN: u64 = 2;
/// How often that thread looks at the picture's beat while it is shown.
const LOOK: u64 = 250_000_000;
/// The least between two frames it copies (docs/design-ui.md 2.2).
const FRAME_GAP: u64 = 16_700_000;
/// Pixels read from the picture and written to the screen at a time.
const SPAN: usize = 512;
/// Where the copying thread's stack is.
const COPY_STACK: Spot = user::spot!(0x2300_0000, STACK_PAGES * 4096);
/// The most of the screen program's memory that is mapped: its page of header
/// and a picture of 64 MiB, and the page that guards it.
const PICTURE_MOST: usize = picture::HEADER + (64 << 20) + 4096;
const PICTURE: Spot = user::spot!(0x6000_0000, PICTURE_MOST);
/// The same of the shell's picture of the space (docs/design-ui.md 9e).
const SPACE: Spot = user::spot!(0x6800_0000, PICTURE_MOST);
/// How long a command of the shell's has worked when the line says so.
const BUSY: u64 = 1_000_000_000;
/// Output not yet in the port.
const OUTPUT: usize = 4096;
/// The interrupt thread's stack.
const STACK: Spot = user::spot!(0x2100_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 4;
/// The screen's cells: more than any screen up to 5120 by 2880 pixels has at
/// the size the font is drawn there (1919 by 1200, at one pixel a dot, has
/// 17925). A screen with more loses lines at the bottom.
const CELLS: usize = 20 * 1024;
/// Cells of scrollback: 1000 lines of 240 columns, and more of fewer. A cell is
/// two bytes, so 480 KiB of the program's 1 MiB (`CONSOLE_PAGES` in root.rs).
const HISTORY: usize = 240 * 1000;
/// The screen's text and what has scrolled off it.
type Text = Terminal<CELLS, HISTORY>;
/// The bits the two interrupts set in the notification.
const SERIAL_FIRED: u64 = 1;
const KEYBOARD_FIRED: u64 = 2;
/// Causes handled for one interrupt before the line is looked at anyway, so a
/// stuck device cannot hold the lock for ever.
const CAUSES: usize = 64;
/// The rings of text taken on at once: the shell's and three lent.
const RINGS: usize = 4;
/// From one ring's place to the next: the ring, and the guard page behind it
/// (`make_guards`). All are within one table.
const APART: usize = stream::BYTES + 4096;
const TEXT_AT: Spot = user::spot!(0x2200_0000, RINGS * APART);
/// Bytes taken from a ring at a time.
const TAKEN: usize = 256;
/// The longest a picture is drawn before the lock is let go, so that a key or
/// the port is not kept waiting.
const PIECE: u64 = 1_000_000;
/// How long the thread that draws and serves stands aside while the interrupt
/// thread wants the lock.
const ASIDE: u64 = 50_000;

#[cfg(target_arch = "aarch64")]
mod port {
    use console::uart::{Pl011, Registers};
    use user::mapping::Spot;
    use user::{Error, map};

    const AT: Spot = user::spot!(0x2000_0000, 4096);
    pub(super) const SPOTS: &[Spot] = &[AT];

    pub struct Mmio;

    impl Registers for Mmio {
        fn read(&mut self, register: usize) -> u32 {
            // SAFETY: a register of the PL011, within its mapped page.
            unsafe { ((AT.here() + (register & 0xffc)) as *const u32).read_volatile() }
        }

        fn write(&mut self, register: usize, value: u32) {
            // SAFETY: as for `read`.
            unsafe { ((AT.here() + (register & 0xffc)) as *mut u32).write_volatile(value) };
        }
    }

    pub type Port = Pl011<Mmio>;

    /// Maps the registers. The kernel's settings and the firmware's stay.
    pub fn open(device: u64, _first: u16) -> Result<Option<Port>, Error> {
        map(device, AT.at(4096))?;
        Ok(Some(Pl011::new(Mmio)))
    }
}

#[cfg(target_arch = "x86_64")]
mod port {
    use core::arch::asm;

    use console::uart::{Ns16550, Registers};
    use user::Error;

    /// The port's eight I/O ports from `0`, which the program holds.
    pub struct Ports(u16);

    impl Registers for Ports {
        fn read(&mut self, register: usize) -> u32 {
            let value: u8;
            // SAFETY: a port this program holds; no memory is touched.
            unsafe {
                asm!("in al, dx", in("dx") self.0 + (register & 7) as u16, out("al") value,
                     options(nomem, nostack))
            };
            u32::from(value)
        }

        fn write(&mut self, register: usize, value: u32) {
            // SAFETY: as for `read`.
            unsafe {
                asm!("out dx, al", in("dx") self.0 + (register & 7) as u16, in("al") value as u8,
                     options(nomem, nostack))
            };
        }
    }

    pub type Port = Ns16550<Ports>;

    /// The line settings are the kernel's and stay: `init` is not called, so
    /// the driver writes a byte only after it has seen the transmitter empty,
    /// as the kernel does. `None` if the PC has no port there.
    pub fn open(_device: u64, first: u16) -> Result<Option<Port>, Error> {
        let mut port = Ns16550::new(Ports(first));
        if !port.present() {
            return Ok(None);
        }
        // Data terminal ready, request to send, and OUT2, which a PC wires to
        // let the port's interrupt out.
        port.registers().write(4, 0x0b);
        Ok(Some(port))
    }
}

/// The PS/2 keyboard: a PC's i8042 controller, whose ports the program holds.
#[cfg(target_arch = "x86_64")]
mod keyboard {
    use core::arch::asm;

    use console::keyboard::{Absent, Controller, Keyboard, Keys, read, set_up};

    struct I8042;

    fn inb(port: u16) -> u8 {
        let value: u8;
        // SAFETY: a port this program holds; no memory is touched.
        unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) };
        value
    }

    fn outb(port: u16, value: u8) {
        // SAFETY: as for `inb`.
        unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) };
    }

    impl Controller for I8042 {
        fn status(&mut self) -> u8 {
            inb(0x64)
        }
        fn data(&mut self) -> u8 {
            inb(0x60)
        }
        fn command(&mut self, command: u8) {
            outb(0x64, command);
        }
        fn write_data(&mut self, byte: u8) {
            outb(0x60, byte);
        }
    }

    pub struct Ps2(Keyboard);

    impl Ps2 {
        pub fn open() -> Result<Ps2, Absent> {
            set_up(&mut I8042)?;
            Ok(Ps2(Keyboard::new()))
        }

        /// Takes a desktop's chords.
        pub fn set_chords(&mut self) {
            self.0.set_chords(true);
        }

        /// Asks the keyboard whether it is there: its answer comes with the
        /// codes.
        pub fn echo(&mut self) {
            // Without one, nothing answers, which is what it means.
            let _ = console::keyboard::echo(&mut I8042);
        }

        /// Gives `each` what has been pressed, a bounded number of codes at a
        /// time.
        pub fn drain(&mut self, each: &mut dyn FnMut(u8, Keys)) {
            for _ in 0..64 {
                let Some(code) = read(&mut I8042) else { break };
                each(code, self.0.code(code));
            }
        }
    }
}

/// No PC keyboard here.
#[cfg(target_arch = "aarch64")]
mod keyboard {
    use console::keyboard::Keys;

    #[derive(Debug)]
    pub struct Absent;

    pub struct Ps2;

    impl Ps2 {
        pub fn open() -> Result<Ps2, Absent> {
            Err(Absent)
        }
        pub fn drain(&mut self, _: &mut dyn FnMut(u8, Keys)) {}
        pub fn echo(&mut self) {}
        pub fn set_chords(&mut self) {}
    }
}

#[path = "console/desktop.rs"]
mod desktop;
#[path = "console/source.rs"]
mod source;
#[path = "console/windows.rs"]
mod windows;
use desktop::Desktop;
use source::Step as Copied;

/// The console's part of the screen, mapped write-combining and only written.
struct Screen {
    format: Format,
    /// The console's part in pixels.
    width: usize,
    height: usize,
    /// The first line of pixels of the text: below the console's line where
    /// there is a desktop, else 0.
    top: usize,
    /// The pixels the text's cells cover, from `top`.
    cells: (usize, usize),
    /// Microseconds the blanking at the start took, and one copy of the whole
    /// part from memory after it (docs/design-ui.md, stage 0).
    times: [u64; 2],
}

/// The source of the copy that is timed: 1024 pixels in memory, repeated
/// across a line, all black, so that nothing is seen of it.
static SOURCE: [u32; 1024] = [0; 1024];

/// The most of a screen that is mapped: a larger one is left alone.
const SCREEN_MOST: usize = 512 << 20;
const FRAMEBUFFER: Spot = user::spot!(0x3000_0000, SCREEN_MOST);

/// The framebuffer's pixels, written 64 bits at a time where they can be,
/// from pixel number `.0` of it.
struct Framebuffer(usize);

impl Framebuffer {
    fn pixel(at: usize, colour: u32) {
        // SAFETY: callers of `write` keep to the screen's lines, each under
        // the width, which is at most the stride, all of which is mapped.
        unsafe { ((FRAMEBUFFER.here() + at * 4) as *mut u32).write_volatile(colour) };
    }
}

/// The mouse's arrow, which every write to the screen goes under: where its
/// tip is (`x | y << 32`), the pixels to a dot (0: not shown) and the screen's
/// pixels to a line. Changed and read only with `STATE` held.
static ARROW_AT: AtomicU64 = AtomicU64::new(0);
static ARROW_SCALE: AtomicU32 = AtomicU32::new(0);
static STRIDE: AtomicU32 = AtomicU32::new(0);

fn arrow_shown() -> Option<Arrow> {
    let scale = ARROW_SCALE.load(Relaxed) as usize;
    let at = ARROW_AT.load(Relaxed);
    (scale != 0).then_some(Arrow { x: at as u32 as usize, y: (at >> 32) as usize, scale })
}

fn set_arrow(arrow: Option<Arrow>) {
    let arrow = arrow.unwrap_or_default();
    ARROW_AT.store(arrow.x as u64 | (arrow.y as u64) << 32, Relaxed);
    ARROW_SCALE.store(arrow.scale as u32, Relaxed);
}

impl Surface for Framebuffer {
    /// `pixels` are of one line of the screen. The arrow is written in their
    /// place where it lies, so that nothing ever shows over it.
    fn write(&mut self, at: usize, pixels: &[u32]) {
        let at = at + self.0;
        let stride = STRIDE.load(Relaxed) as usize;
        let covered = arrow_shown().filter(|_| stride != 0).and_then(|arrow| {
            let (x, y) = (at % stride, at / stride);
            let part = Rect::new(x, y, pixels.len(), 1).intersection(arrow.bounds())?;
            Some((arrow, y, part.x, part.x - x, part.width.min(pointer::ARROW_SPAN)))
        });
        let Some((arrow, y, x, from, count)) = covered else {
            Framebuffer::run(at, pixels);
            return;
        };
        let mut under = [0; pointer::ARROW_SPAN];
        under[..count].copy_from_slice(&pixels[from..from + count]);
        for (n, pixel) in under[..count].iter_mut().enumerate() {
            *pixel = arrow.at(x + n, y).unwrap_or(*pixel);
        }
        Framebuffer::run(at, &pixels[..from]);
        Framebuffer::run(at + from, &under[..count]);
        Framebuffer::run(at + from + count, &pixels[from + count..]);
    }
}

impl Framebuffer {
    /// Writes `pixels` from pixel number `at` on.
    fn run(mut at: usize, mut pixels: &[u32]) {
        // The mapping begins on a page: an even pixel is on 8 bytes.
        if !at.is_multiple_of(2)
            && let Some((&first, rest)) = pixels.split_first()
        {
            Framebuffer::pixel(at, first);
            (at, pixels) = (at + 1, rest);
        }
        let (pairs, last) = pixels.as_chunks::<2>();
        for &[low, high] in pairs {
            let both = u64::from(low) | u64::from(high) << 32;
            // SAFETY: as for `pixel`, two pixels of one line, and aligned.
            unsafe { ((FRAMEBUFFER.here() + at * 4) as *mut u64).write_volatile(both) };
            at += 2;
        }
        if let &[colour] = last {
            Framebuffer::pixel(at, colour);
        }
    }
}

impl Screen {
    /// Maps and blanks it, and says how many columns and lines it holds.
    fn open(to: Argument) -> Result<(Screen, usize, usize), Error> {
        let bytes = console::screen_bytes(to.stride, to.height, SCREEN_MOST).ok_or(Error::Invalid)?;
        map(SCREEN, FRAMEBUFFER.at(bytes))?;
        let format = Format {
            stride: to.stride,
            // As the kernel's strip below.
            scale: font::scale(to.width),
            layout: font::Layout::from_code(u64::from(to.layout)),
        };
        let (width, height) = (to.width.min(to.stride), to.height);
        STRIDE.store(to.stride as u32, Relaxed);
        let started = clock();
        format.blank(&mut Framebuffer(0), width, height);
        let blanked = clock();
        // Once more, the pixels read from memory: what showing another
        // program's picture costs, apart from reading a picture that large.
        format.tile(&mut Framebuffer(0), core::hint::black_box(&SOURCE[..]), width, height);
        let times = [
            blanked.saturating_sub(started) / 1000,
            clock().saturating_sub(blanked) / 1000,
        ];
        let top = if to.desktop { bar::height(to.width).min(height) } else { 0 };
        let columns = to.width / (font::WIDTH * format.scale);
        let rows = (height - top) / (font::HEIGHT * format.scale);
        let cells = (columns * font::WIDTH * format.scale, rows * font::HEIGHT * format.scale);
        Ok((Screen { format, width, height, top, cells, times }, columns, rows))
    }

    /// Where the text is drawn.
    fn text(&self) -> Framebuffer {
        Framebuffer(self.top * self.format.stride)
    }

    /// Blanks what is below the console's line and beside the text's cells,
    /// where the text never draws.
    fn blank_margins(&self) {
        let (wide, high) = self.cells;
        let stride = self.format.stride;
        let below = self.height - self.top;
        if wide < self.width {
            self.format.blank(&mut Framebuffer(self.top * stride + wide), self.width - wide, below);
        }
        if high < below {
            self.format.blank(&mut Framebuffer((self.top + high) * stride), self.width, below - high);
        }
    }
}

/// How long the pictures of half the screen's lines or more have taken, in
/// nanoseconds, and how many there were.
#[derive(Default)]
struct Took {
    last: u64,
    longest: u64,
    count: u64,
}

/// A picture being drawn: the next line to look at, how many differed and the
/// time spent with the lock.
#[derive(Default)]
struct Picture {
    row: usize,
    drawn: usize,
    spent: u64,
}

/// A surface whose pixel 0 is pixel `.1` of `.0`.
struct Below<'a, S: Surface>(&'a mut S, usize);

impl<S: Surface> Surface for Below<'_, S> {
    fn write(&mut self, at: usize, pixels: &[u32]) {
        self.0.write(self.1 + at, pixels);
    }
}

/// The screen's text. Only reached with `STATE` held, so its own lock is never
/// waited for.
static TERMINAL: Mutex<Text> = Mutex::new(Terminal::new());

/// Puts output where it goes: all of it or none.
fn put(output: &mut Ring<u8, OUTPUT>, serial: bool, terminal: &mut Text, bytes: &[u8]) -> bool {
    if serial && !output.push_all(bytes) {
        return false;
    }
    bytes.iter().for_each(|&b| terminal.feed(b));
    true
}

/// Where what the arrow covered is put together before it is written again.
/// Only reached with `STATE` held, as [`TERMINAL`] is.
static PATCH: Mutex<[u32; pointer::ARROW_PIXELS]> = Mutex::new([0; pointer::ARROW_PIXELS]);

/// What the threads share.
struct State {
    /// The mouse's pointer, and the cell of the shell's pane where the left
    /// button went down, while it is down.
    mouse: Mouse,
    marking: Option<(usize, usize)>,
    /// The notification of the locks.
    lock: u64,
    /// The desktop, in a kernel that has one and on a screen.
    desktop: Option<Desktop>,
    /// The read that waits is a lent program's, not the shell's.
    reader_lent: bool,
    /// Since when a command of the shell's own works.
    busy_since: Option<u64>,
    uart: Option<port::Port>,
    screen: Option<Screen>,
    keyboard: Option<keyboard::Ps2>,
    /// The decoder of the USB keyboard's codes.
    usb_keys: Keyboard,
    /// The question about a device on a port that is not named, and how
    /// often the USB keyboard has typed something.
    question: Question,
    usb_typed: u32,
    /// The copied text (docs/design-ui.md 2.6).
    clipboard: Clipboard,
    /// Where the last line was typed, and whether anything was done since.
    last_line: LastLine,
    /// The first line of the terminal the pane shows.
    pane_first: usize,
    console: Console<u64>,
    output: Ring<u8, OUTPUT>,
    transmit: Transmit,
    /// When a line the kernel cut is written again (`console::Settle`), and how
    /// many cuts it has been told of.
    settle: Settle,
    cuts_told: u32,
    /// The reply object of the read that waits.
    waiting: Option<u64>,
    /// The lender's notification and the bits the attention key sets in it.
    owner: Option<(u64, u64)>,
    /// A key was typed or the view moved: the screen is drawn at once.
    urgent: bool,
    took: Took,
    /// Writes that came as messages, and the bytes taken of them.
    messages: u64,
    message_bytes: u64,
    streams: Streams<Mapped<Guarded>, RINGS>,
    /// The memory of each stream.
    memories: [u64; RINGS],
    /// Times text was taken from rings, its bytes, rings taken on and
    /// refused.
    batches: [u64; 4],
    /// Between the rings and the write messages, for the port.
    turns: Turns,
}

/// A line being made; what does not fit is left out.
struct Said {
    bytes: [u8; 160],
    len: usize,
}

impl Default for Said {
    fn default() -> Said {
        Said { bytes: [0; 160], len: 0 }
    }
}

impl Said {
    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl core::fmt::Write for Said {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.bytes[self.len..];
        let n = text.len().min(room.len());
        room[..n].copy_from_slice(&text.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// How many times the thread that serves has woken.
static WAKES: AtomicU64 = AtomicU64::new(0);
/// Set while the interrupt thread wants `STATE`. The lock is not fair: a
/// thread that lets go and takes it again at once would get it before one
/// that waits has woken.
static WANTED: AtomicU32 = AtomicU32::new(0);

/// Lets the interrupt thread in, waiting on `nap`, which nothing signals.
fn stand_aside(nap: u64) {
    while WANTED.load(SeqCst) != 0 {
        let _ = wait_until(nap, 0, clock().saturating_add(ASIDE));
    }
}

/// Draws the lines that have changed, a piece at a time. `nap` is given by the
/// thread that serves, which stands aside between pieces.
fn picture(lock: u64, nap: Option<u64>) {
    let mut picture = Picture::default();
    loop {
        if let Some(nap) = nap {
            stand_aside(nap);
        }
        if STATE.with(lock, |s| s.as_mut().is_none_or(|s| s.draw(&mut picture))) {
            break;
        }
    }
}

/// Takes what the rings hold now, a piece at a time, standing aside for the
/// interrupt thread between pieces. `then`: what becomes of the lent rings.
/// `own`: the side of a write message that is about to be put out, whose text
/// goes first and whole.
fn drain(lock: u64, nap: u64, then: Then, own: Option<bool>) {
    stand_aside(nap);
    STATE.with(lock, |s| {
        if let Some(s) = s.as_mut() {
            match then {
                Then::Stay => {}
                Then::Close => s.streams.close_lent(),
                Then::Drop => s.streams.drop_lent(),
            }
            s.turns.mark(&mut s.streams, clock());
            s.reap();
        }
    });
    let mut taken = 0;
    for side in own.map(Some).into_iter().chain([None]) {
        loop {
            stand_aside(nap);
            if STATE.with(lock, |s| s.as_mut().is_none_or(|s| s.take(side, &mut taken))) {
                break;
            }
        }
    }
    if taken != 0 {
        STATE.with(lock, |s| {
            if let Some(s) = s.as_mut() {
                s.batches[0] += 1;
                s.batches[1] += taken as u64;
            }
        });
    }
}

/// Signals `bits` on the notification in `to`.
fn notify(to: u64, bits: u64) {
    // A badged capability sets its badge's bits; one that has a badge already
    // keeps it.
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

impl State {
    /// Draws a piece of `picture`: whether that was the last of it.
    fn draw(&mut self, picture: &mut Picture) -> bool {
        // Nothing of the text is drawn over the screen program's picture, but
        // in the shell's pane, where the console draws the foot of its text.
        let pane = self.pane();
        if self.is_picture() && pane.is_none() {
            return true;
        }
        let fresh = self.desktop.as_mut().is_some_and(Desktop::take_pane_fresh);
        let Some(screen) = &self.screen else {
            return true;
        };
        let started = clock();
        let pane_first = &mut self.pane_first;
        let (done, rows) = TERMINAL.with(self.lock, |t| {
            let rows = t.size().1;
            // The first pixel row drawn on, the first line shown and how many.
            let (top, first, shown) = match pane {
                None => (screen.top, 0, rows),
                Some((top, lines)) => {
                    let shown = lines.min(rows);
                    let first = match t.scrolled() {
                        0 => (t.cursor().1 + 1).saturating_sub(shown),
                        _ => rows - shown,
                    };
                    if fresh {
                        let below = &mut Framebuffer(top * screen.format.stride);
                        screen.format.blank(below, screen.width, screen.height - top);
                    }
                    if fresh || first != *pane_first {
                        t.redraw();
                        *pane_first = first;
                    }
                    (top, first, shown)
                }
            };
            while picture.row < rows {
                if let Some((column, cells)) = t.flush_line(picture.row)
                    && (first..first + shown).contains(&picture.row)
                {
                    let surface = &mut Framebuffer(top * screen.format.stride);
                    screen.format.line(surface, column, picture.row - first, cells);
                    picture.drawn += 1;
                }
                picture.row += 1;
                if clock().saturating_sub(started) >= PIECE {
                    break;
                }
            }
            (picture.row >= rows, rows)
        });
        picture.spent += clock().saturating_sub(started);
        if done && picture.drawn != 0 && picture.drawn * 2 >= rows {
            self.took.last = picture.spent;
            self.took.longest = self.took.longest.max(picture.spent);
            self.took.count += 1;
        }
        done
    }

    /// Whether the screen has a line to draw.
    fn is_changed(&self) -> bool {
        let seen = !self.is_picture() || self.pane().is_some();
        self.screen.is_some() && seen && TERMINAL.with(self.lock, Terminal::is_changed)
    }

    /// The shell's pane, while it is on the screen.
    fn pane(&self) -> Option<(usize, usize)> {
        self.desktop.as_ref().and_then(Desktop::pane)
    }

    /// Whether the keys are the shell's among the windows.
    fn in_pane(&self) -> bool {
        self.desktop.as_ref().is_some_and(|d| d.is_work() && d.focus() == Focus::Shell)
    }

    /// Whether the screen shows the screen program's picture.
    fn is_picture(&self) -> bool {
        self.desktop.as_ref().is_some_and(Desktop::is_shown)
    }

    /// Goes to the text, from the picture or from the text: the console alone,
    /// asking nobody. A piece of the picture is copied with the lock held, so
    /// none is copied after the text is drawn.
    fn to_text(&mut self) {
        self.urgent = true;
        let Some(desktop) = &mut self.desktop else {
            return;
        };
        if !desktop.hide() {
            return;
        }
        self.text_again();
    }

    /// Takes what the mouse did. It moves the pointer; a press on a window or
    /// on the shell's pane gives it the keys; a window's program is told what
    /// `console::pointer` says it may be.
    fn pointer(&mut self, report: protocol::Pointer) {
        let Some(desktop) = &mut self.desktop else {
            return;
        };
        let (numbers, count) = desktop.numbers();
        let layout = desktop.layout(&numbers[..count]);
        if desktop.face() == Face::Text {
            self.mouse.unseen(report, &layout);
            return;
        }
        let actions = self.mouse.report(report, &layout);
        for action in actions.into_iter().flatten() {
            self.act(action);
        }
        let width = self.screen.as_ref().map_or(0, |s| s.width);
        self.move_arrow(self.mouse.arrow(width));
    }

    fn act(&mut self, action: Action) {
        let Some(desktop) = &mut self.desktop else {
            return;
        };
        match action {
            Action::Focus(focus) => {
                self.last_line.acted();
                if desktop.choose(focus) {
                    notify(DESK_FRAMES, SHOWN);
                    self.urgent = true;
                }
            }
            Action::Tell { number, x, y, buttons, moved } => {
                desktop.tell(number, Event::Pointer { x, y, buttons }, moved);
            }
            Action::Swap(a, b) => {
                // The copier is woken whether it was made or not: one that the screen program was too busy for is tried
                // again at once.
                desktop.swap(a, b);
                notify(DESK_FRAMES, SHOWN);
                self.urgent = true;
            }
            Action::Pane { x, y, buttons, pressed } => self.mark(x, y, buttons, pressed),
            // A press before the picture is there is on nothing yet.
            Action::Space { .. } if desktop.awaits_space() => {}
            Action::Space { x, y } => desktop.space_event(Event::Pointer { x, y, buttons: pointer::LEFT }),
        }
    }

    /// A drag with the left button in the shell's pane marks cells; a press
    /// alone takes the mark away.
    fn mark(&mut self, x: usize, y: usize, buttons: u8, pressed: bool) {
        let (Some((_, lines)), Some(screen)) = (self.pane(), &self.screen) else {
            return;
        };
        let (wide, high) = (font::WIDTH * screen.format.scale, font::HEIGHT * screen.format.scale);
        let cell = (x / wide, self.pane_first + (y / high).min(lines.saturating_sub(1)));
        if pressed {
            self.marking = (buttons & pointer::LEFT != 0).then_some(cell);
            TERMINAL.with(self.lock, Terminal::unselect);
        } else if let Some(from) = self.marking
            && from != cell
        {
            TERMINAL.with(self.lock, |t| t.select(from, cell));
        }
        if buttons & pointer::LEFT == 0 {
            self.marking = None;
        }
        self.urgent = true;
    }

    /// Takes the arrow from where it is to `arrow`, putting back what it
    /// covered. Before the space's picture is there nothing could be put back:
    /// the arrow stays where it is until that comes.
    fn move_arrow(&mut self, arrow: Option<Arrow>) {
        let old = arrow_shown();
        if old == arrow || self.desktop.as_ref().is_some_and(Desktop::awaits_space) {
            return;
        }
        set_arrow(arrow);
        for covered in [old, arrow].into_iter().flatten() {
            self.repaint(covered.bounds());
        }
    }

    /// Writes `rect` of the console's part of the screen again, as it is with
    /// the picture shown: its line, the screen program's picture, the frame of
    /// the window with the keys and the shell's pane. The arrow goes on top,
    /// as on every write.
    fn repaint(&mut self, rect: Rect) {
        let pane = self.pane();
        let (Some(screen), Some(desktop)) = (&self.screen, &self.desktop) else {
            return;
        };
        let rect = rect.clip(screen.width, screen.height);
        let (lock, first, format) = (self.lock, self.pane_first, screen.format);
        PATCH.with(lock, |pixels| {
            pixels.fill(0);
            let Some(mut patch) = Patch::new(pixels, rect, format.stride) else {
                return;
            };
            desktop.paint(rect, &mut patch);
            if let Some((top, lines)) = pane {
                let high = font::HEIGHT * format.scale;
                let wide = font::WIDTH * format.scale;
                TERMINAL.with(lock, |t| {
                    for line in 0..lines.min(t.size().1.saturating_sub(first)) {
                        let y = top + line * high;
                        if y >= rect.y + rect.height || y + high <= rect.y {
                            continue;
                        }
                        let cells = t.drawn_line(first + line);
                        let last = (rect.x + rect.width).div_ceil(wide).min(cells.len());
                        for column in (rect.x / wide)..last {
                            if cells[column].0 != 0 {
                                // A surface that begins where the pane does.
                                let mut below = Below(&mut patch, top * format.stride);
                                format.line(&mut below, column, line, &cells[column..=column]);
                            }
                        }
                    }
                });
            }
            for (row, line) in pixels[..rect.width * rect.height].chunks(rect.width.max(1)).enumerate() {
                Framebuffer(0).write((rect.y + row) * format.stride + rect.x, line);
            }
        });
    }

    /// Draws the line and blanks what the text does not cover, and has the
    /// next picture of the text draw every cell.
    fn text_again(&mut self) {
        // There is no pointer on the text face: everything is drawn anew, and
        // what the arrow covered with it.
        set_arrow(None);
        self.mouse.let_go();
        self.marking = None;
        TERMINAL.with(self.lock, Terminal::unselect);
        if let Some(screen) = &self.screen {
            screen.blank_margins();
        }
        if let Some(desktop) = &self.desktop {
            desktop.line();
        }
        TERMINAL.with(self.lock, Terminal::redraw);
        self.urgent = true;
    }

    /// The Nacre key, where no program has the terminal: the next face
    /// (`Desktop::turn`).
    fn turn(&mut self) {
        let Some(desktop) = &mut self.desktop else {
            return;
        };
        if !desktop.turn(clock()) {
            return;
        }
        match desktop.face() {
            Face::Text => self.text_again(),
            Face::Work => {
                let width = self.screen.as_ref().map_or(0, |s| s.width);
                set_arrow(self.mouse.arrow(width));
                // The line was drawn before the arrow was there.
                desktop.line();
                notify(DESK_FRAMES, SHOWN);
                self.urgent = true;
            }
            Face::Space => self.space_shown(),
        }
    }

    /// The space has come in the windows' or the text's place: the copier
    /// waits for its picture.
    fn space_shown(&mut self) {
        let width = self.screen.as_ref().map_or(0, |s| s.width);
        set_arrow(self.mouse.arrow(width));
        if let Some(desktop) = &self.desktop {
            desktop.line();
        }
        self.mouse.let_go();
        self.marking = None;
        notify(DESK_FRAMES, SHOWN);
    }

    /// Whether what is typed at the terminal is a program's: of one that the
    /// shell named, or whose read waits.
    fn is_programs(&self) -> bool {
        self.desktop.as_ref().is_some_and(Desktop::is_lent) || self.console.is_reading() && self.reader_lent
    }

    /// Has the line say that a command of the shell's own works, once it has
    /// for a while, and no longer when the shell reads again or a program has
    /// the terminal: when this is to be asked again, if it is.
    fn busy(&mut self, now: u64) -> Option<u64> {
        let works = self.desktop.is_some() && !self.console.is_reading() && !self.is_programs();
        let desktop = self.desktop.as_mut()?;
        if !works {
            self.busy_since = None;
            desktop.set_busy("");
            return None;
        }
        let due = self.busy_since.get_or_insert(now).saturating_add(BUSY);
        if now < due {
            return Some(due);
        }
        desktop.set_busy(if self.console.is_watched() { bar::BUSY } else { bar::WORKING });
        None
    }

    /// Copies a piece of the picture: what it came to.
    fn copy_piece(&mut self) -> Copied {
        let Some(desktop) = &mut self.desktop else {
            return Copied::Idle;
        };
        let step = desktop.piece(PIECE);
        if step == Copied::Gone {
            self.text_again();
        }
        step
    }

    /// Moves output into the port while it takes it, asking for an interrupt
    /// if some is left.
    /// Sends what waits. `signalled` when an interrupt brought us here, which
    /// the kernel also raises when it ended the open line: that is asked about,
    /// as no byte waiting to go may be there to tell.
    fn flush(&mut self, signalled: bool) {
        let Some(uart) = &mut self.uart else {
            return;
        };
        let mut send = |piece: &[u8]| match console_write(DEVICE, piece) {
            Ok((_, true)) => Sent::Cut,
            Ok((taken, false)) => Sent::Took(taken),
            // Not the port of the kernel's log: written directly.
            Err(_) => Sent::Took(piece.iter().take_while(|&&byte| uart.send(byte)).count()),
        };
        // A line the kernel cut is written again 50 ms after the cut, or when
        // a key was pressed (`Settle`): not in the middle of a driver's next
        // piece, which it would tear.
        if self.transmit.is_held() && self.settle.ready(clock()) {
            self.transmit.release();
            self.settle.done(clock(), !self.output.is_empty());
        }
        if signalled {
            self.transmit.ask(&mut self.output, &mut send);
        }
        let mut more = self.transmit.run(&mut self.output, &mut send);
        if self.transmit.noticed() != self.cuts_told {
            self.cuts_told = self.transmit.noticed();
            // Held, unless a driver cuts it so often that output behind it
            // would crawl: then it is written at once.
            if self.transmit.is_held() && !self.settle.cut(clock(), !self.output.is_empty()) {
                self.transmit.release();
                more = self.transmit.run(&mut self.output, &mut send);
            }
        }
        uart.enable_interrupts(true, more);
        if !self.transmit.is_held() {
            self.settle.done(clock(), !self.output.is_empty());
        }
    }

    /// When the line that waits is to be written, if one does.
    fn settle_due(&self) -> Option<u64> {
        if self.transmit.is_held() { self.settle.due() } else { None }
    }

    fn answer(&mut self, reader: Option<Reply>) {
        if let Some(answer) = reader
            && let Some(to) = self.waiting.take()
        {
            // The reader may be gone, as when it was ended.
            let _ = reply(to, &to_message(&answer.encode(), None));
        }
    }

    /// Shift with Page Up or Down: moves the screen's view, and is no input.
    fn scroll(&mut self, way: Scroll) {
        match self.pane() {
            Some((_, lines)) => TERMINAL.with(self.lock, |t| t.scroll_of(way, lines)),
            None if self.is_picture() => return,
            None => TERMINAL.with(self.lock, |t| t.scroll(way)),
        }
        self.urgent = true;
    }

    /// One byte typed; `keyboard`: on one of the screen's keyboards, not on
    /// the serial port.
    fn typed(&mut self, byte: u8, keyboard: bool) {
        if self.desktop.is_some() {
            if byte == TEXT_KEY {
                self.to_text();
                if let Some((to, bits)) = self.owner {
                    notify(to, bits);
                }
                return;
            }
            // In the picture only the shell's pane shows what is typed at
            // the shell, and what cannot be seen being typed must not be
            // typed.
            if keyboard && self.is_picture() && !self.in_pane() {
                return;
            }
            // Where the last line came from: what it starts may then take
            // the keys (`Desktop::add_window`).
            let in_pane = self.in_pane();
            self.last_line.typed(byte, keyboard, in_pane);
            // With no program to take the terminal back from, the key
            // changes the face. The shell hears of it if it is reading, where
            // it may have asked something; a command of its own that works is
            // not stopped by looking at another face.
            if byte == ATTENTION && keyboard && !self.is_programs() {
                self.turn();
                if !self.console.is_reading() {
                    return;
                }
            }
        }
        // A line that waits to be written again is written at once.
        self.settle.key();
        // Whatever is typed, at either end, is typed at the bottom.
        TERMINAL.with(self.lock, Terminal::to_bottom);
        // The key's echo, and the bottom of the text, are seen at once.
        self.urgent = true;
        // Heard by the lender whoever is reading and in any mode, so that a
        // program it lent to cannot keep the terminal.
        if byte == ATTENTION {
            if let Some((to, bits)) = self.owner {
                notify(to, bits);
            }
            return;
        }
        let (output, serial) = (&mut self.output, self.uart.is_some());
        let console = &mut self.console;
        let typed = TERMINAL.with(self.lock, |t| {
            console.typed(byte, &mut |b| put(output, serial, t, b))
        });
        self.answer(typed.reader);
        if let Some(Signal { to, bits }) = typed.signal {
            notify(to, bits);
        }
    }

    /// What one scan code of the screen's keyboards came to. With windows on
    /// the screen it goes to the one that has the keys, and nothing of it to
    /// the shell or to a program that has the terminal.
    fn pressed(&mut self, keys: Keys) {
        if let Some(chord) = keys.chord() {
            self.last_line.acted();
            self.chord(chord);
            return;
        }
        // The question's, while it is on the screen: these are the screen's
        // keyboards, which are in use. Nothing of it goes to anyone else.
        let mut answering = false;
        for &byte in keys.as_bytes() {
            match self.question.typed(byte) {
                Fed::Not => {}
                Fed::Taken(shown) => {
                    answering = true;
                    match shown {
                        0 => {}
                        0x08 => self.say(b"\x08 \x08"),
                        shown => self.say(&[shown]),
                    }
                }
                Fed::Answered(yes) => {
                    answering = true;
                    self.say(if yes { b"\r\nconsole: yes: it is used\r\n" } else { b"\r\nconsole: not used\r\n" });
                }
            }
        }
        if answering {
            return;
        }
        if let Some(desktop) = &mut self.desktop
            && desktop.face() == Face::Space
        {
            // In the space the keys are the shell's drawing thread's, and no
            // program's; nothing typed there is a command.
            self.last_line.acted();
            match keys.as_bytes() {
                [] => {}
                [TEXT_KEY] => self.typed(TEXT_KEY, true),
                [ATTENTION] => self.turn(),
                bytes => desktop.space_event(Event::key(bytes)),
            }
            return;
        }
        if let Some(desktop) = &mut self.desktop
            && desktop.is_shown()
            && desktop.focus() != Focus::Shell
        {
            // A window has the keys, or nobody: then only the text key does
            // anything.
            if keys.scroll().is_some() || !keys.as_bytes().is_empty() {
                self.last_line.acted();
            }
            if let Some(way) = keys.scroll() {
                desktop.send(Event::Scroll { up: way == Scroll::Up });
            } else {
                match keys.as_bytes() {
                    [] => {}
                    [TEXT_KEY] => self.typed(TEXT_KEY, true),
                    // The Nacre key, never a program's.
                    [ATTENTION] => self.turn(),
                    bytes => desktop.send(Event::key(bytes)),
                }
            }
            return;
        }
        match keys.scroll() {
            Some(way) => self.scroll(way),
            None => {
                // These go to the text's line: a question waits for its end.
                self.question.line(keys.as_bytes());
                keys.as_bytes().iter().for_each(|&b| self.typed(b, true));
            }
        }
    }

    /// A chord for the windows: the next, copy or paste. It is the console's
    /// alone, and no program is told of it but as it says.
    fn chord(&mut self, chord: Chord) {
        let Some(desktop) = &mut self.desktop else {
            return;
        };
        let (work, shown, focus) = (desktop.is_work(), desktop.is_shown(), desktop.focus());
        // The console's own text, on the text face or in the pane.
        let text = !shown || work && focus == Focus::Shell;
        match chord {
            Chord::Next | Chord::Before => {
                if work && desktop.cycle(chord) {
                    notify(DESK_FRAMES, SHOWN);
                    self.urgent = true;
                }
            }
            Chord::Copy => {
                if let (true, Focus::Window(number)) = (work, focus) {
                    // The window is asked, and answers if it will.
                    self.clipboard.ask(number, clock());
                    desktop.send(Event::Copy);
                } else if text {
                    let now = clock();
                    TERMINAL.with(self.lock, |t| {
                        // What is marked, else the line above the cursor's.
                        let mut marked = [0; clipboard::MOST];
                        let len = t.selected(&mut marked);
                        self.clipboard.hold(if len == 0 { t.last_line() } else { &marked[..len] }, now);
                    });
                    desktop.set_copied(self.clipboard.is_held());
                }
            }
            Chord::Paste => {
                let mut held = [0; clipboard::MOST];
                let pasted = self.clipboard.text(clock());
                let len = pasted.len();
                held[..len].copy_from_slice(pasted);
                desktop.set_copied(len != 0);
                if let (true, Focus::Window(_)) = (work, focus) {
                    held[..len].chunks(window::KEY).for_each(|piece| desktop.send(Event::key(piece)));
                } else if text {
                    // Pasted onto the line as if typed: a question waits for
                    // its end too.
                    self.question.line(&held[..len]);
                    held[..len].iter().for_each(|&b| self.typed(b, true));
                }
            }
        }
    }

    /// Codes from the USB keyboard's driver, one `KEYS` message: whether caps
    /// lock is on after them.
    fn keys(&mut self, codes: &[u8]) -> bool {
        for &code in codes {
            let keys = self.usb_keys.code(code);
            if keys.chord().is_some() || !keys.as_bytes().is_empty() {
                self.usb_typed = self.usb_typed.saturating_add(1);
            }
            self.pressed(keys);
        }
        self.ask_tick();
        self.flush(false);
        self.usb_keys.caps_lock()
    }

    /// Everything the devices have to say.
    fn service(&mut self) {
        for _ in 0..CAUSES {
            match self.uart.as_mut().and_then(Uart::interrupt) {
                None => break,
                Some(Cause::Receive) => self.drain(),
                Some(_) => {}
            }
        }
        self.drain();
        if let Some(mut keyboard) = self.keyboard.take() {
            keyboard.drain(&mut |code, keys| {
                #[cfg(feature = "desk-test")]
                test_key(code);
                // Its answer to the echo, or a key: it is there.
                if code == console::keyboard::ECHO || !keys.as_bytes().is_empty() {
                    self.question.built_in();
                }
                self.pressed(keys);
            });
            self.keyboard = Some(keyboard);
        }
        self.ask_tick();
        self.flush(true);
    }

    /// Writes the question when the text face is there to show it, and forgets
    /// that it was written when the picture covers it.
    fn ask_tick(&mut self) {
        if self.is_picture() {
            self.question.hidden();
        } else if let Some(device) = self.question.to_show() {
            let mut line = Said::default();
            let place = user::link::usb::At(device.place);
            let instead = if device.replaces { " instead of the one in use" } else { "" };
            let _ = if device.mouse {
                write!(line, "\r\nconsole: a mouse is on port {place}. Use it{instead}? type yes and Enter: ")
            } else {
                write!(
                    line,
                    "\r\nconsole: a keyboard is on port {place}. It can type anything you can. Use it{instead}? type \
                     yes and Enter: "
                )
            };
            self.say(line.bytes());
        }
    }

    /// The console's own line, on the screen and on the serial port.
    fn say(&mut self, bytes: &[u8]) {
        let (output, serial) = (&mut self.output, self.uart.is_some());
        TERMINAL.with(self.lock, |t| {
            t.to_bottom();
            put(output, serial, t, bytes);
        });
        self.urgent = true;
        self.flush(false);
    }

    /// What the root task asks or says of a device on a port that is not
    /// named.
    fn device(&mut self, asked: protocol::Device) -> Reply {
        let state = match asked.what {
            device::KEYBOARDS => {
                let (state, echo) = self.question.keyboards(self.keyboard.is_some(), clock());
                if echo && let Some(keyboard) = &mut self.keyboard {
                    keyboard.echo();
                }
                state
            }
            device::SAY => {
                let kind = if asked.mouse { "mouse" } else { "keyboard" };
                let mut line = Said::default();
                let _ = write!(
                    line,
                    "\r\nconsole: the {kind} on port {} is used: no other {kind} is in use\r\n",
                    user::link::usb::At(asked.place)
                );
                self.say(line.bytes());
                device::NONE
            }
            device::ASK => {
                self.question.put(asked);
                device::OPEN
            }
            device::POLL => self.question.poll(),
            _ => {
                if self.question.poll() == device::OPEN {
                    self.say(b"\r\nconsole: the question is withdrawn\r\n");
                }
                self.question.withdraw();
                device::NONE
            }
        };
        self.ask_tick();
        Reply::Device { state, typed: self.usb_typed }
    }

    fn drain(&mut self) {
        // No more than a FIFO's worth many times over.
        for _ in 0..CAUSES * 4 {
            let Some(byte) = self.uart.as_mut().and_then(Uart::receive) else {
                break;
            };
            self.typed(byte, false);
        }
    }

    /// Shows the text and ends the shell's prompt with an empty line, for what
    /// the person chose in the space. Not while a command works or a program
    /// has the terminal, with something typed on the line, or with a question
    /// about a device, which would come up with the text and take the keys.
    fn act(&mut self) -> bool {
        let space = self.desktop.as_ref().is_some_and(|d| d.face() == Face::Space);
        let waits = self.console.is_reading() && !self.is_programs() && !self.console.is_editing();
        if !space || !waits || self.question.is_open() {
            return false;
        }
        self.to_text();
        self.typed(b'\n', true);
        true
    }

    /// A request about windows (`console::window`): from the shell, which
    /// says which there are, or from a window's own program, which hands over
    /// the page of its events. Every capability that is not kept is deleted.
    fn window(&mut self, message: &Message, badge: u64, caps: [Option<u64>; 2], from: u64) {
        let (request, mut caps) = (window::gate(Server::Console, badge, &from_window(message)), caps);
        // It carries no capability.
        if request == Some(WindowRequest::Act) {
            let answer = if self.act() { WindowReply::Done } else { WindowReply::Refused };
            let _ = reply(from, &window_message(&answer.encode(), [None, None]));
            return;
        }
        // The person asked for this window in the shell's pane, and has
        // done nothing since.
        let asked = self.last_line.asks();
        let done = match (request, &mut self.desktop) {
            (Some(WindowRequest::Add { number, focus, name }), Some(desktop)) => {
                desktop.add_window(number, focus, asked, name)
            }
            (Some(WindowRequest::Where), Some(_)) => self.last_line.from_pane(),
            (Some(WindowRequest::Copied { len }), Some(desktop)) => match (window::number_of(badge), caps[0]) {
                (Some(number), Some(memory)) if self.clipboard.answers(number, clock()) => {
                    let mut text = [0; clipboard::MOST];
                    let len = (len as usize).min(text.len());
                    // The memory is gone either way.
                    caps[0] = None;
                    let read = windows::copied(memory, &mut text[..len]);
                    if read {
                        self.clipboard.hold(&text[..len], clock());
                        desktop.set_copied(self.clipboard.is_held());
                    }
                    read
                }
                _ => false,
            },
            (Some(WindowRequest::Remove { number }), Some(desktop)) => desktop.remove_window(number),
            (Some(WindowRequest::Ring), Some(desktop)) => match (window::number_of(badge), caps) {
                (Some(number), [Some(memory), Some(note)]) if desktop.attach_window(number, memory, note) => {
                    caps = [None, None];
                    true
                }
                // The shell's, for the space.
                (None, [Some(memory), Some(note)]) if desktop.attach_space(memory, note) => {
                    caps = [None, None];
                    true
                }
                _ => false,
            },
            (Some(WindowRequest::Size), Some(desktop)) => {
                let _ = reply(from, &window_message(&desktop.size().encode(), [None, None]));
                return;
            }
            (Some(WindowRequest::Space { width, height }), Some(desktop)) => match caps[0] {
                Some(memory) => {
                    // The arrow goes to where the mouse is by now: the whole
                    // copy and the line are drawn over the old one.
                    let waited = desktop.awaits_space();
                    if waited {
                        set_arrow(self.mouse.arrow(self.screen.as_ref().map_or(0, |s| s.width)));
                    }
                    let taken = desktop.take_space(memory, width, height);
                    if taken {
                        caps[0] = None;
                    }
                    if waited {
                        desktop.line();
                    }
                    taken
                }
                None => false,
            },
            // The copier looks, as for everything that is done.
            (Some(WindowRequest::Drawn), Some(desktop)) => desktop.face() == Face::Space,
            (Some(WindowRequest::Bare), Some(desktop)) => {
                if desktop.no_space() {
                    self.text_again();
                } else {
                    notify(DESK_FRAMES, SHOWN);
                }
                true
            }
            _ => false,
        };
        for slot in caps.into_iter().flatten() {
            let _ = delete(slot);
        }
        if done {
            // The line, a frame that moved, a window that is gone: the copier
            // looks.
            notify(DESK_FRAMES, SHOWN);
            self.urgent = true;
        }
        let face = self.desktop.as_ref().map(Desktop::face);
        // The last window went, and the space came in its place.
        if done && face == Some(Face::Space) && matches!(request, Some(WindowRequest::Remove { .. })) {
            self.space_shown();
        }
        // A window added while the windows are not shown is not seen: the
        // shell says so.
        let unseen = matches!(request, Some(WindowRequest::Add { .. })) && face != Some(Face::Work);
        let answer = match done {
            true if unseen => WindowReply::Unseen,
            true => WindowReply::Done,
            false => WindowReply::Refused,
        };
        let _ = reply(from, &window_message(&answer.encode(), [None, None]));
    }

    /// One message received through `badge`, to be answered through `from`.
    /// Returns whether `from` is now held for a read that waits.
    fn message(&mut self, message: &Message, badge: u64, mut cap: Option<u64>, from: u64) -> bool {
        let (protocol, _) = from_message(message);
        let failed = |op| Reply::Failed { op, error: console::protocol::Error::Malformed };
        let answer = match gate(badge, &protocol) {
            Gate::Client => None,
            Gate::Keys(codes) if cap.is_none() => Some(Reply::Keys { caps_lock: self.keys(codes.as_bytes()) }),
            Gate::Keys(_) => Some(failed(None)),
            Gate::Picture { bytes, width, height } => {
                let taken = cap.zip(self.desktop.as_mut())
                    .is_some_and(|(memory, desktop)| desktop.take(memory, bytes, width, height));
                if taken {
                    // It is the desktop's now.
                    cap = None;
                    notify(DESK_FRAMES, SHOWN);
                    Some(Reply::Pictured)
                } else {
                    Some(failed(Some(Op::Picture)))
                }
            }
            Gate::Holder(name) if cap.is_none() => {
                if let Some(desktop) = &mut self.desktop {
                    desktop.set_holder(name);
                }
                Some(Reply::Held)
            }
            Gate::Holder(_) => Some(failed(Some(Op::Holder))),
            Gate::Pointer(pointer) if cap.is_none() => {
                self.pointer(pointer);
                Some(Reply::Pointed)
            }
            Gate::Pointer(_) => Some(failed(Some(Op::Pointer))),
            Gate::Device(asked) if cap.is_none() => Some(self.device(asked)),
            Gate::Device(_) => Some(failed(Some(Op::Device))),
            Gate::Refused(reply) => Some(reply),
        };
        if let Some(answer) = answer {
            if let Some(slot) = cap {
                let _ = delete(slot);
            }
            let _ = reply(from, &to_message(&answer.encode(), None));
            return false;
        }
        if badge == 0 && message.label == STATS && cap.is_none() {
            let c = self.console.counters();
            let words = match message.words[0] {
                INTERRUPTS => [c.interrupts_read, c.interrupts_watch, c.interrupts_kept, 0],
                PICTURES => {
                    let key = self.desktop.as_ref().map_or(0, |desktop| desktop.key_took);
                    [self.took.last / 1000, self.took.longest / 1000, self.took.count, key]
                }
                TEXT => [self.messages, self.message_bytes, WAKES.load(Relaxed), 0],
                STREAMS => self.batches,
                SCREEN_PART => self.screen.as_ref().map_or([0; 4], |s| {
                    [s.width, s.height, s.format.stride, s.width * s.height * 4].map(|n| n as u64)
                }),
                SCREEN_TIMES => {
                    let [picture, space] = self.desktop.as_ref().map_or([0; 2], Desktop::took);
                    self.screen.as_ref().map_or([0; 4], |s| [s.times[0], s.times[1], picture, space])
                }
                SPACE_FRAME => {
                    let [took, pixels] = self.desktop.as_ref().map_or([0; 2], Desktop::space_frame);
                    [took, pixels, 0, 0]
                }
                _ => [c.bytes_in, c.bytes_out, c.dropped, c.resets],
            };
            let _ = reply(from, &Message::new(STATS, words));
            return false;
        }
        if badge == 0
            && let Ok(Request::Watch { interrupt, .. }) = Request::decode(&protocol)
        {
            let new = cap.map(|cap| (cap, interrupt));
            if let Some((old, _)) = core::mem::replace(&mut self.owner, new) {
                let _ = delete(old);
            }
            let _ = reply(from, &to_message(&Reply::Watching.encode(), None));
            return false;
        }
        match Request::decode(&protocol) {
            Ok(Request::Stream) if cap.is_some() => {
                let answer = self.attach(cap.unwrap_or_default(), badge != 0);
                let _ = reply(from, &to_message(&answer.encode(), None));
                false
            }
            Ok(Request::Drain { .. }) if cap.is_none() => {
                let pending = self.streams.pending().try_into().unwrap_or(u32::MAX);
                let _ = reply(from, &to_message(&Reply::Drained { pending }.encode(), None));
                false
            }
            // Behind text of its own side that the port has no room for, or
            // while the other side has its turn: none of it is taken yet.
            Ok(Request::Write(_)) if cap.is_none() && !self.write_may(badge != 0) => {
                let _ = reply(from, &to_message(&Reply::Written(0).encode(), None));
                false
            }
            decoded => {
                if matches!(decoded, Ok(Request::Reset)) {
                    self.streams.drop_lent();
                    self.reap();
                }
                let waits = self.protocol(&protocol, cap, from);
                // The keys a raw program read were no line: once the mode is
                // changed or the program has ended, and the editor holds
                // nothing, no line holds a question back. One typed ahead in
                // line mode stays.
                if matches!(decoded, Ok(Request::Mode(_) | Request::Reset)) && !self.console.is_editing() {
                    self.question.line_over();
                    self.ask_tick();
                }
                if waits {
                    self.reader_lent = badge != 0;
                }
                waits
            }
        }
    }

    fn write_may(&mut self, lent: bool) -> bool {
        let (before, others) = (self.streams.pending_of(lent), self.streams.pending_of(!lent));
        self.turns.message_may(clock(), before, others)
    }

    /// Takes on the ring in the memory in `memory`, which the message gave.
    fn attach(&mut self, memory: u64, lent: bool) -> Reply {
        self.streams.probe();
        self.reap();
        let mut refused = console::protocol::Error::Busy;
        if let Some(place) = self.streams.free(lent) {
            refused = console::protocol::Error::Malformed;
            // What is longer than a ring meets the page mapped behind its
            // place, and nothing of it stays mapped.
            if map(memory, TEXT_AT.part(place * APART, stream::BYTES)).is_ok() {
                // SAFETY: mapped there, or gone by now; the accesses are the
                // guarded ones.
                let shared = unsafe { Mapped::new(TEXT_AT.here() + place * APART) };
                if self.streams.insert(place, shared, lent).is_ok() {
                    self.memories[place] = memory;
                    self.batches[2] += 1;
                    return Reply::Streaming;
                }
            }
        }
        let _ = delete(memory);
        self.batches[3] += 1;
        Reply::Failed { op: Some(console::protocol::Op::Stream), error: refused }
    }

    /// Gives up the memory of the streams that are over.
    fn reap(&mut self) {
        while let Some(place) = self.streams.reap() {
            let _ = delete(self.memories[place]);
        }
    }

    /// Takes a piece of what the rings were marked to hold: whether there is
    /// no more to do now. `own`: only that side's, whosever turn it is.
    fn take(&mut self, own: Option<bool>, taken: &mut usize) -> bool {
        let started = clock();
        let mut buffer = [0; TAKEN];
        let done = loop {
            let serial = self.uart.is_some();
            let (streams, console, output, lock) = (&mut self.streams, &mut self.console, &mut self.output, self.lock);
            let (turns, now) = (&mut self.turns, clock());
            let step = TERMINAL.with(lock, |t| {
                let mut sink = |bytes: &[u8]| console.text(bytes, &mut |b| put(output, serial, t, b));
                turns.step(streams, own, now, &mut buffer, &mut sink)
            });
            self.flush(false);
            match step {
                Step::Done => break true,
                Step::Took(n) => *taken += n,
                // The port's buffer filled: unless it has drained, another time.
                Step::Blocked(n) => {
                    *taken += n;
                    if self.output.room() < 2 {
                        break true;
                    }
                }
            }
            if clock().saturating_sub(started) >= PIECE {
                break false;
            }
        };
        self.reap();
        done
    }

    fn protocol(&mut self, message: &Protocol, cap: Option<u64>, from: u64) -> bool {
        let (output, serial) = (&mut self.output, self.uart.is_some());
        let console = &mut self.console;
        let Handled {
            reply: now,
            reader,
            release,
        } = TERMINAL.with(self.lock, |t| {
            console.handle(message, cap, &mut |b| put(output, serial, t, b))
        });
        if let Some(Reply::Written(taken)) = now {
            if taken == 0 {
                self.turns.refused(clock());
            } else {
                self.turns.taken();
            }
            self.messages += 1;
            self.message_bytes += u64::from(taken);
        }
        // The read that was waiting before this message.
        self.answer(reader);
        let waits = now.is_none();
        match now {
            Some(now) => {
                let _ = reply(from, &to_message(&now.encode(), None));
            }
            None => self.waiting = Some(from),
        }
        if let Some(slot) = release {
            let _ = delete(slot);
        }
        self.flush(false);
        waits
    }
}

/// The interrupt thread's turn: everything the devices have to say, and the
/// screen at once if a key was among it. Which devices there are, and when a
/// line the kernel cut is to be written, which this turn's flush has just
/// written if its time had come (`NEVER` if none waits).
fn service(lock: u64) -> ((bool, bool), u64) {
    WANTED.store(1, SeqCst);
    let turn = STATE.with(lock, |s| {
        // It has the lock: the other thread may wait for it in the usual way.
        WANTED.store(0, SeqCst);
        s.as_mut().map(|s| {
            s.service();
            (
                (s.uart.is_some(), s.keyboard.is_some()),
                core::mem::take(&mut s.urgent),
                s.settle_due().unwrap_or(NEVER),
            )
        })
    });
    let (present, urgent, due) = turn.unwrap_or(((false, false), false, NEVER));
    if urgent {
        picture(lock, None);
    }
    (present, due)
}

/// Waits for the devices' interrupts.
extern "C" fn interrupts(packed: usize) -> ! {
    // The interrupts' notification and the lock's.
    let (fired, lock) = ((packed & 0xffff) as u64, (packed >> 16) as u64);
    // The wait for an interrupt is also the wait for the time of a line the
    // kernel cut: the turn says when that is.
    let mut due = NEVER;
    loop {
        match wait_until(fired, 0, due) {
            Ok(_) => {}
            Err(Error::TimedOut) => {
                // Its time has come: the turn's flush writes it.
                due = service(lock).1;
                continue;
            }
            Err(_) => break,
        }
        let ((serial, keyboard), _) = service(lock);
        if serial {
            let _ = interrupt_ack(INTERRUPT);
        }
        if keyboard {
            let _ = interrupt_ack(KEYBOARD_INTERRUPT);
        }
        // An edge that came while a line was masked is not seen again.
        due = service(lock).1;
    }
    println!("console: WRONG, the interrupt thread stopped");
    user::thread_exit()
}

/// The thread that copies the screen program's picture, a piece at a time with
/// the lock held, and watches its beat while it is shown.
extern "C" fn copier(packed: usize) -> ! {
    // The lock's notification and one nothing signals, of this thread's own.
    let (lock, nap) = ((packed & 0xffff) as u64, (packed >> 16) as u64);
    loop {
        let shown = STATE.with(lock, |s| s.as_ref().is_some_and(State::is_picture));
        // Woken by a frame and by a change of face; while the picture is
        // shown, also to look whether its program still answers.
        let until = if shown { clock().saturating_add(LOOK) } else { NEVER };
        if !matches!(wait_until(DESK_FRAMES, 0, until), Ok(_) | Err(Error::TimedOut)) {
            break;
        }
        let started = clock();
        loop {
            stand_aside(nap);
            match STATE.with(lock, |s| s.as_mut().map_or(Copied::Idle, State::copy_piece)) {
                Copied::More => {}
                Copied::Idle | Copied::Done => break,
                Copied::Gone => {
                    picture(lock, Some(nap));
                    break;
                }
            }
        }
        // At most one frame in this long.
        let _ = wait_until(nap, 0, started.saturating_add(FRAME_GAP));
    }
    println!("console: WRONG, the copying thread stopped");
    user::thread_exit()
}

/// The test build's: pictures are copied as they once were, with a look at the
/// clock after each line, for comparing the two.
#[cfg(feature = "desk-test")]
static EACH_LINE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The test build's keys: F7 turns [`EACH_LINE`] on and off, and the others are
/// for the screen program, which has none of its own: F8 holds it up for some seconds, F9 has it refuse the next picture a window
/// hands in, F10 change its picture, F11 hang, F12 end.
#[cfg(feature = "desk-test")]
fn test_key(code: u8) {
    use user::link::desk::{END, HANG, LATE, MARK, REFUSE};
    let bits = match code {
        0x41 => {
            EACH_LINE.fetch_xor(true, Relaxed);
            return;
        }
        0x42 => LATE,
        0x43 => REFUSE,
        0x44 => MARK,
        0x57 => HANG,
        0x58 => END,
        _ => return,
    };
    notify(DESK_KEYS, bits);
}

/// The desktop's part of the start, where there is one: its line is drawn,
/// the page that guards the picture's place is mapped, and the thread that
/// copies is started.
fn start_desktop(screen: &Screen, lock: u64) -> Result<Desktop, Error> {
    let area = screen.height - screen.top;
    let desktop = Desktop::new(screen.format, screen.width, area);
    let bytes = picture::bytes(screen.width, area).filter(|&bytes| bytes < PICTURE_MOST).ok_or(Error::Invalid)?;
    let guard = allocate(1)?;
    map(guard, PICTURE.part(bytes, 4096))?;
    map(guard, SPACE.part(bytes, 4096))?;
    desktop.line();
    let stack = allocate(STACK_PAGES)?;
    map(stack, COPY_STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    let nap = create_notification(BUDGET)?;
    thread_start(thread, copier, COPY_STACK.here() + STACK_PAGES * 4096, (lock | nap << 16) as usize)?;
    Ok(desktop)
}

/// Two reply objects: one for the read that waits and one to receive with.
struct Setup {
    lock: u64,
    /// A notification nothing signals: what [`stand_aside`] waits on.
    nap: u64,
    replies: [u64; 2],
}

/// Maps a page of its own behind each ring's place, and keeps it. `map` maps
/// a whole object, and says no size: a longer one than a ring meets that page
/// and is refused, with nothing of it left mapped. The page tables of the
/// places are made by this, from a budget nothing has been asked of yet, so
/// that no program's memory costs the console any.
fn make_guards() -> Result<(), Error> {
    let guard = allocate(1)?;
    for place in 0..RINGS {
        map(guard, TEXT_AT.part(place * APART + stream::BYTES, 4096))?;
    }
    Ok(())
}

fn setup(to: Argument) -> Result<Setup, Error> {
    let uart = port::open(DEVICE, to.port)?;
    if uart.is_none() {
        println!("console: no serial port");
    }
    // Before the other thread is: text in another's memory may be gone.
    guarded::arm()?;
    make_guards()?;
    if to.desktop {
        windows::make_guards()?;
    }
    let mut size = Size::default();
    let mut screen = None;
    let lock = create_notification(BUDGET)?;
    if to.width != 0 {
        match Screen::open(to) {
            Ok((opened, columns, rows)) => {
                TERMINAL.with(lock, |t| {
                    t.resize(columns, rows);
                    let (columns, rows) = t.size();
                    size = Size {
                        rows: rows as u16,
                        columns: columns as u16,
                    };
                });
                screen = Some(opened);
            }
            Err(error) => println!("console: no screen: {error:?}"),
        }
    }
    let mut keyboard = if to.keyboard {
        keyboard::Ps2::open()
            .inspect_err(|error| println!("console: no keyboard: {error:?}"))
            .ok()
    } else {
        None
    };
    let fired = create_notification(BUDGET)?;
    let replies = [create_reply(BUDGET)?, create_reply(BUDGET)?];
    let (serial, typing) = (uart.is_some(), keyboard.is_some());
    let desktop = match &screen {
        Some(screen) if to.desktop => start_desktop(screen, lock)
            .inspect_err(|error| println!("console: no desktop: {error:?}"))
            .ok(),
        _ => None,
    };
    // Only where there is a desktop is Alt-Tab anything but Tab.
    let mut usb_keys = Keyboard::new();
    if desktop.is_some() {
        usb_keys.set_chords(true);
        if let Some(keyboard) = &mut keyboard {
            keyboard.set_chords();
        }
    }
    STATE.with(lock, |s| {
        *s = Some(State {
            mouse: Mouse::new(),
            marking: None,
            lock,
            desktop,
            reader_lent: false,
            busy_since: None,
            uart,
            screen,
            keyboard,
            usb_keys,
            question: Question::default(),
            usb_typed: 0,
            clipboard: Clipboard::new(),
            last_line: LastLine::new(),
            pane_first: 0,
            console: Console::new(size),
            output: Ring::new_with(0),
            transmit: {
                let mut transmit = Transmit::new();
                transmit.hold();
                transmit
            },
            settle: Settle::new(),
            cuts_told: 0,
            waiting: None,
            owner: None,
            // The first interrupt, signalled below, draws the screen.
            urgent: true,
            took: Took::default(),
            messages: 0,
            message_bytes: 0,
            streams: Streams::new(),
            memories: [0; RINGS],
            batches: [0; 4],
            turns: Turns::new(),
        });
    });
    if serial {
        interrupt_bind(INTERRUPT, fired, SERIAL_FIRED)?;
    }
    if typing {
        interrupt_bind(KEYBOARD_INTERRUPT, fired, KEYBOARD_FIRED)?;
    }
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    let packed = (fired | lock << 16) as usize;
    thread_start(thread, interrupts, STACK.here() + STACK_PAGES * 4096, packed)?;
    // What was typed before now raises no edge: look once. This also draws the
    // cursor.
    signal(fired)?;
    let nap = create_notification(BUDGET)?;
    Ok(Setup { lock, nap, replies })
}

user::program!(main);

fn main(argument: usize) {
    let Setup { lock, nap, replies } = match setup(Argument::unpack(argument)) {
        Ok(setup) => setup,
        Err(error) => {
            println!("console: WRONG, could not start: {error:?}");
            return;
        }
    };
    let mut current = replies[0];
    let mut pace = Pace::new();
    // When the rings are next looked at; `None` while none is to be.
    let mut look: Option<u64> = None;
    // When the line may have to say that a command works.
    let mut busy: Option<u64> = None;
    loop {
        if busy.is_some_and(|at| clock() >= at) {
            stand_aside(nap);
            busy = STATE.with(lock, |s| s.as_mut().and_then(|s| s.busy(clock())));
        }
        let due = pace.due().unwrap_or(NEVER);
        if due != NEVER && clock() >= due {
            picture(lock, Some(nap));
            pace.drawn(clock());
            continue;
        }
        if look.is_some_and(|at| clock() >= at) {
            drain(lock, nap, Then::Stay, None);
            let (awake, changed) = STATE.with(lock, |s| {
                s.as_mut().map(|s| {
                    s.streams.looked();
                    s.reap();
                    (s.streams.is_awake(), s.is_changed())
                })
            })
            .unwrap_or_default();
            if changed {
                pace.changed(clock());
            }
            look = awake.then(|| clock() + stream::POLL);
            continue;
        }
        let received = receive(SERVICE, current, 2, due.min(look.unwrap_or(NEVER)).min(busy.unwrap_or(NEVER)));
        WAKES.fetch_add(1, Relaxed);
        let got = match received {
            Ok(got) => got,
            Err(Error::TimedOut) => continue,
            Err(error) => {
                println!("console: WRONG, receiving gave {error:?}");
                return;
            }
        };
        let (_, cap) = from_message(&got.message);
        // Only a request about a window carries two capabilities.
        let caps = user::gui::capabilities(&got.message);
        let of_window = u64::from(got.message.label) >> 16 == window::PROTOCOL;
        // Every request is a call: a message nobody waits on the answer of
        // could take input that no one would see.
        if !got.message.called() {
            for slot in caps.into_iter().flatten() {
                let _ = delete(slot);
            }
            continue;
        }
        if of_window {
            stand_aside(nap);
            let urgent = STATE.with(lock, |s| {
                s.as_mut().is_some_and(|s| {
                    s.window(&got.message, got.badge, caps, current);
                    core::mem::take(&mut s.urgent)
                })
            });
            if urgent {
                picture(lock, Some(nap));
            }
            continue;
        }
        if let Some(slot) = caps[1] {
            let _ = delete(slot);
        }
        // What the rings hold was written before this was sent, or may have
        // been: it comes first. Keys and counts do not wait for it.
        let (protocol, _) = from_message(&got.message);
        let then = match Request::decode(&protocol) {
            Ok(Request::Drain { then }) if got.badge == 0 && cap.is_none() => then,
            _ => Then::Stay,
        };
        // Nor do the screen program's requests and a window's, which have no
        // text of their own.
        if got.badge != console::protocol::KEYS_BADGE
            && got.badge != console::protocol::MOUSE_BADGE
            && got.badge != console::protocol::DEVICE_BADGE
            && got.badge != DESK_BADGE
            && !is_window(got.badge)
            && got.message.label != STATS
        {
            let writes = matches!(Request::decode(&protocol), Ok(Request::Write(_)));
            drain(lock, nap, then, writes.then_some(got.badge != 0));
        }
        stand_aside(nap);
        let turn = STATE.with(lock, |s| {
            s.as_mut().map(|s| {
                let held = s.message(&got.message, got.badge, cap, current);
                (held, core::mem::take(&mut s.urgent), s.is_changed(), s.streams.is_awake(), s.busy(clock()))
            })
        });
        let (held, urgent, changed, awake, works) = turn.unwrap_or_default();
        busy = works;
        look = awake.then(|| look.unwrap_or_else(|| clock() + stream::POLL));
        // The USB keyboard's keys are seen at once; output in its own time.
        if urgent {
            picture(lock, Some(nap));
        } else if changed {
            pace.changed(clock());
        }
        if held {
            current = replies[usize::from(current == replies[0])];
        }
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[STACK, FRAMEBUFFER, TEXT_AT, COPY_STACK, PICTURE, SPACE],
    windows::SPOTS,
    user::gui::SPOTS,
    user::stream::SPOTS,
    #[cfg(target_arch = "aarch64")]
    port::SPOTS,
]));
