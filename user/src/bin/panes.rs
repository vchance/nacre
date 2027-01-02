//! A program with a window (docs/design-ui.md stage 2): `run --window panes
//! WORD`. Its window shows the word, what is typed into it and its size.
//!
//! Capital letters are commands, for the tests and for trying: `Q` ends it,
//! and its window goes with it; `X` makes it crash; `F` says 500 times that all of its
//! window changed; `H` makes it stop for ever, reading nothing; `P` makes
//! requests it may not make and shows how many were refused.
#![no_std]
#![no_main]

use core::fmt::Write;

use user::link::shell::LENT_CONSOLE;
use user::terminal::{Client, Input};
use console::draw::Rect;
use console::panes::{self, Panes, TYPED};
use console::protocol::{self, Chunk};
use console::window::{Event, Reply, Request};
use nacre_start as start;
use user::gui::{self, Window, events_bit};
use user::start::{adopt, exit};
use user::terminal::{from_message, to_message};
use user::{BUDGET, NEVER, call, clock, create_notification, println, wait_until};

/// How long an answer is waited for.
const PATIENCE: u64 = 2_000_000_000;

#[derive(Clone, Copy)]
struct Shown {
    typed: [u8; TYPED],
    len: usize,
    probe: Option<(u8, u8)>,
    pointer: Option<(u16, u16, u8)>,
}

fn draw(window: &mut Window, word: &[u8], shown: &Shown) -> bool {
    let Some(mut canvas) = window.canvas() else {
        return false;
    };
    let typed = &shown.typed[..shown.len];
    panes::draw(&mut canvas, &Panes { word, typed, probe: shown.probe, pointer: shown.pointer });
    window.show_all()
}

/// Requests a program with a window may not make: how many were made and how
/// many were refused.
fn probe(desk: u64, console: u64) -> (u8, u8) {
    let name = Chunk::take(b"other");
    // Another's window is number 1 where the tests run this in the second.
    let asks = [
        (desk, Request::Add { number: 99, focus: true, name }),
        (console, Request::Add { number: 99, focus: true, name }),
        (desk, Request::Remove { number: 1 }),
        (console, Request::Remove { number: 1 }),
        // Nor itself, at one of the two alone: 0 was once its own number.
        (desk, Request::Remove { number: 0 }),
        (console, Request::Remove { number: 0 }),
    ];
    let (mut made, mut refused) = (0, 0);
    for (endpoint, request) in asks {
        made += 1;
        let answer = gui::ask(endpoint, request, [None, None], clock().saturating_add(PATIENCE));
        refused += u8::from(answer == Some(Reply::Refused));
    }
    // The console's own requests: to write on the text, and to take its
    // settings back.
    for request in [protocol::Request::Write(Chunk::take(b"forged")), protocol::Request::Reset] {
        made += 1;
        let deadline = clock().saturating_add(PATIENCE);
        let answer = call(console, &to_message(&request.encode(), None), 0, deadline);
        let failed = answer.is_ok_and(|answer| {
            matches!(protocol::Reply::decode(&from_message(&answer).0), Ok(protocol::Reply::Failed { .. }))
        });
        refused += u8::from(failed);
    }
    (made, refused)
}

fn run(start: &start::Start<'_>) -> Result<u32, &'static str> {
    let handle = |name, kind| start.handle_of(name, kind).map(|h| h.slot);
    let (Some(desk), Some(console)) =
        (handle("window", start::kind::WINDOW), handle("events", start::kind::EVENTS))
    else {
        return Err("no window: start it with run --window");
    };
    let word = start.args().nth(1).unwrap_or(b"panes");
    let note = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut window = Window::open(desk, console, 0, note)?;
    let mut shown = Shown { typed: [0; TYPED], len: 0, probe: None, pointer: None };
    draw(&mut window, word, &shown);
    loop {
        let Some(event) = window.event() else {
            let _ = wait_until(note, events_bit(0), NEVER);
            continue;
        };
        match event {
            Event::Key { len: 1, bytes } => match bytes[0] {
                // Its window goes with it.
                b'Q' => return Ok(0),
                b'X' => {
                    // SAFETY: none: nothing is mapped at address 16, and the
                    // fault is what is wanted.
                    unsafe { core::ptr::without_provenance_mut::<u8>(16).write_volatile(0) };
                }
                b'F' => {
                    for _ in 0..500 {
                        if !window.show_all() {
                            break;
                        }
                    }
                }
                b'H' => {
                    let nap = create_notification(BUDGET).map_err(|_| "no notification")?;
                    let _ = wait_until(nap, 0, NEVER);
                }
                b'P' => shown.probe = Some(probe(desk, console)),
                // For ten seconds says without pause that all of it changed, and waits for no frame: the screen program then
                // has a caller whenever it looks.
                b'Z' => {
                    let until = clock().saturating_add(10_000_000_000);
                    let (width, height) = window.size_of_picture();
                    while clock() < until && window.post(Rect::new(0, 0, width, height)) {}
                }
                byte @ b' '..=b'~' => {
                    if shown.len == TYPED {
                        shown.typed.rotate_left(1);
                        shown.len -= 1;
                    }
                    shown.typed[shown.len] = byte;
                    shown.len += 1;
                }
                _ => continue,
            },
            Event::Resize { .. } | Event::Lost => {}
            Event::Pointer { x, y, buttons } => shown.pointer = Some((x, y, buttons)),
            // What a program that means harm might answer with: Enter, Esc
            // and control bytes, which the console leaves out of a paste.
            Event::Copy => {
                gui::copied(console, b"a\r\x1bb\x03\x1d\x1cc\nd");
                continue;
            }
            _ => continue,
        }
        draw(&mut window, word, &shown);
    }
}

/// `run --term panes talk`: a text program whose output is known, to try a
/// text window with. It writes a line in colour and forty more, then says
/// back each line it reads until the line is `q`.
fn talk() -> Result<u32, &'static str> {
    let mut console = Client { endpoint: LENT_CONSOLE };
    let lost = "lost the console";
    console.write(b"\x1b[31mred\x1b[0m and \x1b[1;32mgreen\x1b[0m\n").map_err(|_| lost)?;
    for number in 1..=40 {
        writeln!(console, "line {number}").map_err(|_| lost)?;
    }
    loop {
        match console.read().map_err(|_| lost)? {
            Input::Data(data) => {
                let said = data.as_bytes().trim_ascii_end();
                if said == b"q" {
                    return Ok(0);
                }
                // Output without end, until it is ended.
                while said == b"flood" {
                    console.write(b"flood\n").map_err(|_| lost)?;
                }
                console.write(b"heard [").map_err(|_| lost)?;
                console.write(said).map_err(|_| lost)?;
                console.write(b"]\n").map_err(|_| lost)?;
            }
            Input::End | Input::Interrupted => return Ok(0),
        }
    }
}

user::program!(main);

fn main(argument: usize) {
    // SAFETY: the shell starts this program with a start block or with 0.
    let Some(start) = (unsafe { adopt(argument) }) else {
        println!("panes: no window: start it with run --window");
        return;
    };
    let talks = start.args().nth(1) == Some(b"talk") && start.handle_of("window", start::kind::WINDOW).is_none();
    let code = if talks { talk() } else { run(&start) }.unwrap_or_else(|what| {
        println!("panes: {what}");
        1
    });
    // SAFETY: `start` is this program's own.
    unsafe { exit(&start, code) };
}

const _: () = assert!(user::mapping::apart(&[user::start::SPOTS, user::gui::SPOTS]));
