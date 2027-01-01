//! The screen program (docs/design-ui.md 2.1), stage 1: it makes one still
//! picture in memory of its own, hands the console a read-only capability to
//! it, and counts that it is alive. It holds no file, no key, no device and
//! no part of the screen: the console copies the picture, below a line of its
//! own, when the person asks for it.
//!
//! The test build (`desk-test`) is also told by the console's test keys to
//! change its picture, to stop counting, or to end.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Release, Ordering::SeqCst, fence};

use console::draw::{Canvas, Rect, still};
use console::picture::{self, BEAT_AT, COUNT_AT, FRAME_AT, HEADER, RECTS_AT};
use console::protocol::{Reply, Request};
use user::link::desk::{Argument, CONSOLE};
use user::mapping::Spot;
use user::terminal::{from_message, to_message};
use user::{
    BUDGET, NEVER, allocate, call, clock, create_notification, delete, derive, map, println, rights, wait_until,
};

/// Where its picture is.
const PICTURE: Spot = user::spot!(0x1000_0000, picture::HEADER + (64 << 20));
/// Between two counts of the beat: the console gives up after two seconds.
const BEAT: u64 = 500_000_000;

/// The word of the header at `offset`.
fn long(offset: usize) -> &'static AtomicU64 {
    // SAFETY: an aligned word of the header's page, mapped for as long as this
    // program runs; only this program writes it.
    unsafe { &*((PICTURE.here() + offset) as *const AtomicU64) }
}

fn word(offset: usize, value: usize) {
    // SAFETY: as for `long`.
    unsafe { &*((PICTURE.here() + offset) as *const AtomicU32) }.store(value as u32, SeqCst);
}

/// Says that `rect` changed, as a new frame.
fn frame(number: u64, rect: Rect) {
    for (n, value) in [rect.x, rect.y, rect.width, rect.height].into_iter().enumerate() {
        word(RECTS_AT + n * 4, value);
    }
    word(COUNT_AT, 1);
    // The pixels and the rectangle are there before the number says so.
    fence(SeqCst);
    long(FRAME_AT).store(number, Release);
}

fn run(argument: Argument) -> Result<(), &'static str> {
    let (width, height) = (argument.width, argument.height);
    let layout = font::Layout::from_code(u64::from(argument.layout));
    let bytes = picture::bytes(width, height)
        .filter(|&bytes| bytes <= picture::HEADER + (64 << 20))
        .ok_or("no such picture")?;
    let memory = allocate(bytes / 4096).map_err(|_| "no memory for the picture")?;
    map(memory, PICTURE.at(bytes)).map_err(|_| "could not map the picture")?;
    // SAFETY: the pixels after the header's page, mapped writable and this
    // program's alone to write.
    let pixels = unsafe { core::slice::from_raw_parts_mut((PICTURE.here() + HEADER) as *mut u32, width * height) };
    let mut canvas = Canvas::new(pixels, width, height, layout).ok_or("no such picture")?;
    still(&mut canvas);
    frame(1, Rect::new(0, 0, width, height));
    // The console reads it and no more.
    let shared = derive(memory, rights::READ, 0).map_err(|_| "could not derive")?;
    let request = Request::Picture { bytes: bytes as u64, width: width as u32, height: height as u32 };
    let answer = call(CONSOLE, &to_message(&request.encode(), Some(shared)), 0, NEVER)
        .map_err(|_| "the console did not answer")?;
    let _ = delete(shared);
    if Reply::decode(&from_message(&answer).0) != Ok(Reply::Pictured) {
        return Err("the console refused the picture");
    }
    // The test build says what it is, and `make_stick` refuses the text in
    // any kernel but the test's.
    #[cfg(feature = "desk-test")]
    println!("desk: {}", core::hint::black_box("NACRE-DESK-TEST-IMAGE"));
    let nap = create_notification(BUDGET).map_err(|_| "no notification")?;
    let mut due = clock();
    loop {
        due = due.max(clock()).saturating_add(BEAT);
        #[cfg(not(feature = "desk-test"))]
        let _ = wait_until(nap, 0, due);
        #[cfg(feature = "desk-test")]
        if !test(nap, due, &mut canvas) {
            return Ok(());
        }
        long(BEAT_AT).fetch_add(1, Release);
    }
}

/// Waits until `due` for a test key, and does what it says: false to end.
#[cfg(feature = "desk-test")]
fn test(nap: u64, due: u64, canvas: &mut Canvas<'_>) -> bool {
    use user::link::desk::{END, FRAMES, HANG, KEYS, MARK};
    while clock() < due {
        let Ok(bits) = wait_until(KEYS, 0, due) else {
            break;
        };
        if bits & HANG != 0 {
            let _ = wait_until(nap, 0, NEVER);
        }
        if bits & END != 0 {
            return false;
        }
        if bits & MARK != 0 {
            let rect = console::draw::mark(canvas);
            frame(2, rect);
            let _ = user::signal(FRAMES);
        }
    }
    true
}

user::program!(main);

fn main(argument: usize) {
    if let Err(what) = run(Argument::unpack(argument)) {
        println!("desk: {what}");
    }
}

const _: () = assert!(user::mapping::apart(&[&[PICTURE]]));
