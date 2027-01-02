//! What must hold whatever a console is sent and whatever is typed. Shared by
//! the property tests and the fuzz target.

use abi::info;
use console::keyboard::{Controller, Keyboard, read, set_up};
use console::protocol::{DATA, Message, PROTOCOL, Reply, Request, Size};
use console::shell::{Shell, System};
use console::terminal::{Scroll, Terminal};
use console::{Console, LineDiscipline, QUEUE, Read, Ring};

/// A system that accepts everything and keeps nothing.
pub struct Quiet;

impl core::fmt::Write for Quiet {
    fn write_str(&mut self, _: &str) -> core::fmt::Result {
        Ok(())
    }
}

impl System for Quiet {
    fn program(&self, index: usize) -> Option<&str> {
        ["a", "a-name-longer-than-the-shell-keeps-éééééé"]
            .get(index)
            .copied()
    }
    fn running(&mut self, each: &mut dyn FnMut(u32, &str)) {
        for n in 0..40 {
            each(n, "éééééééééééééééééééé");
        }
    }
    fn run(&mut self, _: &str) -> Result<u32, console::shell::RunError> {
        Ok(1)
    }
    fn end(&mut self, _: u32) -> Result<(), console::shell::EndError> {
        Ok(())
    }
    fn stats(&mut self) -> core::fmt::Result {
        Ok(())
    }
}

/// Decoding takes any message; what it accepts has exactly one encoding.
pub fn decoding(message: &Message) {
    let label_only = Message {
        info: message.info & info::LABEL,
        ..*message
    };
    if let Ok(request) = Request::decode(message) {
        assert_eq!(request.encode(), label_only);
    }
    if let Ok(reply) = Reply::decode(message) {
        assert_eq!(reply.encode(), label_only);
    }
}

fn check_reply(reply: Option<Reply>) {
    if let Some(reply) = reply {
        assert_eq!(Reply::decode(&reply.encode()), Ok(reply));
    }
}

/// A message made of fuzz bytes, most of them close to a valid one.
pub fn message(bytes: &[u8]) -> Message {
    let mut b = [0u8; 40];
    let n = bytes.len().min(40);
    b[..n].copy_from_slice(&bytes[..n]);
    let word = |i: usize| u64::from_le_bytes(b[8 * i..8 * i + 8].try_into().unwrap());
    let mut message = Message {
        info: word(4),
        words: [word(0), word(1), word(2), word(3)],
        caps: b[39] >> 6,
    };
    // The low bits of the last byte of the label word choose how much of the
    // label and of word 0 to make sensible.
    if b[38] & 1 != 0 {
        message.info = PROTOCOL << 16 | (message.info & 0x87) | (message.info & 0x300);
    }
    if b[38] & 2 != 0 {
        message.words[0] %= DATA as u64 + 2;
        message.caps &= 1;
    }
    message
}

/// Runs a console from a script of messages, typed bytes and drains.
pub fn session(script: &[u8]) {
    let mut console: Console<u8> = Console::new(Size {
        rows: 24,
        columns: 80,
    });
    let mut tx: Ring<u8, 64> = Ring::new_with(0);
    let mut shell = Shell::new();
    let mut alone = LineDiscipline::new();
    let mut waiting = false;
    let mut rest = script;
    while let Some((&action, after)) = rest.split_first() {
        rest = after;
        match action % 8 {
            0 => {
                let take = rest.len().min(40);
                let m = message(&rest[..take]);
                rest = &rest[take..];
                decoding(&m);
                let cap = (m.caps == 1).then_some(action);
                let handled = console.handle(&m, cap, &mut |b| tx.push_all(b));
                check_reply(handled.reply);
                check_reply(handled.reader);
                let was = waiting;
                if handled.reader.is_some() {
                    assert!(was);
                    waiting = false;
                }
                if handled.reply.is_none() {
                    assert!(!waiting);
                    waiting = true;
                }
            }
            1 => while tx.pop().is_some() {},
            2 => {
                let size = Size {
                    rows: u16::from(action),
                    columns: 80,
                };
                console.resized(size);
            }
            3 => {
                if let Some(Read::Data(data)) = alone.read(usize::from(action >> 3)) {
                    assert!(!data.is_empty() && data.len() <= DATA);
                    shell.input(data.as_bytes(), &mut Quiet).unwrap();
                }
            }
            _ => {
                let byte = match action % 8 {
                    4 => b'\n',
                    _ => rest.first().copied().unwrap_or(action),
                };
                rest = rest.get(1..).unwrap_or(&[]);
                let typed = console.typed(byte, &mut |b| tx.push_all(b));
                check_reply(typed.reader);
                if typed.reader.is_some() {
                    assert!(waiting);
                    waiting = false;
                }
                let mut echoed = 0;
                alone.input(byte, &mut |b| {
                    echoed += b.len();
                    action & 0x80 == 0
                });
                // Kill line erases the most: three bytes a character.
                assert!(echoed <= 3 * console::LINE);
                assert!(alone.editing().len() <= console::LINE);
                if action & 0x40 != 0 {
                    let mut mode = alone.mode();
                    mode.raw = !mode.raw;
                    alone.set_mode(mode);
                }
            }
        }
        assert_eq!(console.is_reading(), waiting);
        assert!(tx.len() <= 64);
    }
    // Everything queued comes out, and no more than the queue holds.
    let mut reads = 0;
    while alone.read(DATA).is_some() {
        reads += 1;
        assert!(reads <= QUEUE);
    }
    assert!(!alone.has_input());
}

/// Whatever the keyboard and controller say, decoding goes on, gives bytes a
/// terminal could send, and setting up ends.
pub fn keyboard(script: &[u8]) {
    let mut keyboard = Keyboard::new();
    for &code in script {
        let keys = keyboard.code(code);
        assert!(keys.as_bytes().len() <= 4);
        assert!(keys.as_bytes().iter().all(u8::is_ascii));
        // A scroll is no input.
        assert!(keys.scroll().is_none() || keys.as_bytes().is_empty());
        // A release stands for nothing.
        if code & 0x80 != 0 {
            assert!(keys.as_bytes().is_empty() && keys.scroll().is_none());
        }
    }
    let mut controller = Scripted {
        bytes: script,
        at: 0,
    };
    let _ = set_up(&mut controller);
    let _ = read(&mut controller);
}

/// A controller that answers with whatever the script says, round and round.
struct Scripted<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Scripted<'_> {
    fn next(&mut self) -> u8 {
        self.at += 1;
        self.bytes
            .get(self.at % self.bytes.len().max(1))
            .copied()
            .unwrap_or(0xff)
    }
}

impl Controller for Scripted<'_> {
    fn status(&mut self) -> u8 {
        self.next()
    }
    fn data(&mut self) -> u8 {
        self.next()
    }
    fn command(&mut self, _: u8) {}
    fn write_data(&mut self, _: u8) {}
}

/// A terminal takes any output and any scrolling: the cursor stays on it, the
/// view within the history, and a flush draws each changed cell once.
pub fn terminal(script: &[u8]) {
    let Some((&shape, output)) = script.split_first() else {
        return;
    };
    // Little history, so that it fills and wraps.
    let mut terminal = Terminal::<256, 512>::new();
    terminal.resize(usize::from(shape % 32), usize::from(shape / 8));
    let (columns, rows) = terminal.size();
    assert!(columns * rows <= 256);
    for chunk in output.chunks(17) {
        for &byte in chunk {
            // Bytes output does not use stand for the view's moves.
            match byte {
                0x80 => terminal.scroll(Scroll::Up),
                0x81 => terminal.scroll(Scroll::Down),
                0x82 => terminal.to_bottom(),
                _ => terminal.feed(byte),
            }
            assert!(terminal.scrolled() <= terminal.capacity());
        }
        let (column, row) = terminal.cursor();
        assert!(rows == 0 || (column < columns && row < rows));
        let mut drawn = 0;
        terminal.flush(&mut |column, row, byte, fg, bg, _| {
            assert!(column < columns && row < rows);
            assert!((b' '..=b'~').contains(&byte));
            assert!(fg < 16 && bg < 16);
            drawn += 1;
        });
        assert!(drawn <= columns * rows);
        terminal.flush(&mut |_, _, _, _, _, _| panic!("nothing changed"));
    }
}

/// The screen program's header is anything: every rectangle read out of it is
/// inside the picture and not empty, and together they are at most a picture.
pub fn picture(data: &[u8]) {
    use console::picture::{Header, READ, RECTS};
    let mut raw = [0; READ];
    let side = data.first().copied().unwrap_or(1);
    let (width, height) = (usize::from(side & 15) * 40 + 1, usize::from(side >> 4) * 30 + 1);
    let rest = data.get(1..).unwrap_or_default();
    let len = rest.len().min(READ);
    raw[..len].copy_from_slice(&rest[..len]);
    // The count is made small half the time, so that the rectangles are read.
    if side & 1 == 0 {
        raw[17..20].fill(0);
    }
    let header = Header::parse(&raw, width, height);
    assert!(header.rects().len() <= RECTS);
    let mut area = 0;
    for rect in header.rects() {
        assert!(rect.width != 0 && rect.height != 0);
        assert!(rect.x + rect.width <= width && rect.y + rect.height <= height);
        area += rect.width * rect.height;
    }
    assert!(area <= width * height);
}

/// A window's page that the program writes anything into, between what the
/// console sends, and messages as a server of windows gets them.
pub fn windows(data: &[u8]) {
    use console::stream::{Lost, Shared};
    use console::window::{Event, PAGE, Receiver, Sender, Server, gate};
    use core::cell::Cell;
    struct Page([Cell<u32>; PAGE / 4]);
    impl Shared for Page {
        fn load(&self, at: usize) -> Result<u32, Lost> {
            self.0.get(at / 4).map(Cell::get).ok_or(Lost)
        }
        fn store(&self, at: usize, value: u32) -> Result<(), Lost> {
            self.0.get(at / 4).map(|c| c.set(value)).ok_or(Lost)
        }
        fn fence(&self) {}
        fn read(&self, _: usize, _: &mut [u8]) -> Result<(), Lost> {
            Err(Lost)
        }
        fn write(&self, _: usize, _: &[u8]) -> Result<(), Lost> {
            Err(Lost)
        }
    }
    let page = Page([const { Cell::new(0) }; PAGE / 4]);
    let (mut console, mut program) = (Sender::default(), Receiver::default());
    for chunk in data.chunks(8) {
        let mut bytes = [0; 8];
        bytes[..chunk.len()].copy_from_slice(chunk);
        let at = usize::from(u16::from_le_bytes([bytes[0], bytes[1]])) % (PAGE / 4);
        let value = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        page.0[at].set(value);
        if bytes[6] & 1 != 0 {
            assert!(console.send(&page, Event::key(&bytes)).is_ok());
        }
        if bytes[6] & 2 != 0 {
            assert!(program.next(&page).is_ok());
        }
    }
    let message = message(data);
    let badge = data.get(40..48).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()));
    for server in [Server::Console, Server::Desk] {
        if let Some(request) = gate(server, badge, &message) {
            assert_eq!(request.caps(), message.caps);
        }
    }
}
