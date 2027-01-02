//! The shell's part of the windows (docs/design-ui.md 2.3 and 2.4): it alone
//! says which there are, to the console and to the screen program, and makes
//! the two capabilities a program reaches its own window by. A thread of its
//! own hears of a program with a window that has ended and takes the window
//! away at once, whatever the shell is doing; a desktop has no network time,
//! whose thread this one stands in the place of.
//!
//! A window holds one of [`Places`] until it is off the screen, and the end
//! of its program is said by the bit of that place: so no end is ever taken
//! for another window's.
//!
//! A text program's window is `term`'s: when the program ends `term` is told
//! and shows it, and is asked again until the person has closed it.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering::SeqCst};

use console::protocol::Chunk;
use console::window::{self, MOST, Places, Reply, Request};
use user::gui::ask;
use user::link::shell::{CONSOLE, DESK, TERM};
use user::mapping::Spot;
use user::{
    BUDGET, Error, NEVER, allocate, clock, create_notification, delete, derive, domain_notify, map, rights,
    thread_create, thread_start, wait_until,
};

/// How long the screen program and the console are waited for: they answer
/// at once, and a prompt must not wait on them.
const PATIENCE: u64 = 500_000_000;
/// How long `term` is waited for to open a window: longer than it may itself
/// wait, four times two seconds, for the console and the screen program.
const OPENING: u64 = 10_000_000_000;

const STACK: Spot = user::spot!(0x8003_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 4;
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[STACK];

/// The thread's notification; 0 until there is one.
static NOTE: AtomicU64 = AtomicU64::new(0);
static PLACES: Places = Places::new();
/// The places whose window is `term`'s, a bit each.
static TEXT: AtomicU8 = AtomicU8::new(0);
const _: () = assert!(MOST <= 8);
/// The bit of `place` that says its window is to go: above the ones that say
/// a program has ended.
const fn closes(place: usize) -> u64 {
    1 << (MOST + place)
}

/// Asks both to take window `number` away: whether both answered, and so the
/// two lists agree.
fn remove(number: u32) -> bool {
    let request = Request::Remove { number };
    let deadline = clock().saturating_add(PATIENCE);
    // The console first: the keys leave it before it leaves the picture.
    let console = ask(CONSOLE, request, [None, None], deadline);
    let desk = ask(DESK, request, [None, None], deadline);
    console.is_some() && desk.is_some()
}

/// Takes the window of `place` away and gives the place back: false, and the
/// place stays taken, if one of the two did not answer.
fn gone(place: usize) -> bool {
    let Some(number) = PLACES.number(place) else {
        return true;
    };
    let done = remove(number);
    if done {
        PLACES.free(place);
    }
    done
}

/// Tells `term` that the program of `place` has ended: whether it no longer
/// shows the window.
fn closed(place: usize) -> bool {
    let Some(number) = PLACES.number(place) else {
        return true;
    };
    let request = Request::Ended { number };
    ask(TERM, request, [None, None], clock().saturating_add(PATIENCE)) == Some(Reply::Done)
}

extern "C" fn watcher(note: usize) -> ! {
    // The bits that are still to be acted on.
    let mut due = 0u64;
    loop {
        // One that did not answer, and `term` while the person has not
        // closed an ended window, is asked again.
        let until = if due == 0 { NEVER } else { clock().saturating_add(PATIENCE) };
        match wait_until(note as u64, 0, until) {
            Ok(bits) => due |= bits,
            Err(Error::TimedOut) => {}
            Err(_) => user::thread_exit(),
        }
        for place in 0..MOST {
            let end = 1u64 << place;
            let text = TEXT.load(SeqCst) & 1 << place != 0;
            // A program that was never started is, of a text window, one
            // that has ended: `term` shows it until the person closes it.
            if due & closes(place) != 0 && text {
                due = due & !closes(place) | end;
            }
            if due & end != 0 && (!text || closed(place)) && gone(place) {
                due &= !end;
            }
            if due & closes(place) != 0 && gone(place) {
                due &= !closes(place);
            }
        }
    }
}

/// Starts the thread.
pub fn start() -> Result<(), Error> {
    let note = create_notification(BUDGET)?;
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, watcher, STACK.here() + STACK_PAGES * 4096, note as usize)?;
    delete(thread)?;
    NOTE.store(note, SeqCst);
    Ok(())
}

/// A window as the shell keeps it.
#[derive(Clone, Copy)]
pub struct Made {
    place: usize,
    /// What the program is given: of a drawn window the capability of it at
    /// the screen program and the one at the console; of a text window its
    /// console at `term`, alone.
    pub caps: [Option<u64>; 2],
    /// `term` shows it.
    pub text: bool,
    /// The screen showed the text when it was added: the person does not see
    /// it.
    pub unseen: bool,
    /// What says the window is to go, if its program is never started. Made
    /// before the window is, so that giving up cannot fail for want of a slot.
    gone: u64,
}

/// Whether the last line was typed in the shell's pane among the windows.
pub fn from_pane() -> bool {
    let deadline = clock().saturating_add(PATIENCE);
    ask(CONSOLE, Request::Where, [None, None], deadline) == Some(Reply::Done)
}

/// A new window `number` called `name`, which takes the keys while the text
/// is shown. `None` if either does not take it, or without the watching
/// thread, which is what takes a window away.
pub fn add(number: u32, name: &str) -> Option<Made> {
    if NOTE.load(SeqCst) == 0 {
        return None;
    }
    let place = PLACES.take(number)?;
    let Ok(gone) = derive(NOTE.load(SeqCst), rights::SIGNAL, closes(place)) else {
        PLACES.free(place);
        return None;
    };
    TEXT.fetch_and(!(1 << place), SeqCst);
    let request = Request::Add { number, focus: true, name: Chunk::take(name.as_bytes()) };
    let deadline = clock().saturating_add(PATIENCE);
    // The picture first: the console names only what is there to be seen.
    let mut unseen = false;
    let both = [DESK, CONSOLE].into_iter().all(|to| {
        let answer = ask(to, request, [None, None], deadline);
        unseen |= answer == Some(Reply::Unseen);
        matches!(answer, Some(Reply::Done | Reply::Unseen))
    });
    let badged = |from| derive(from, rights::SEND | rights::GRANT, window::badge(number)).ok();
    match (both, badged(DESK), badged(CONSOLE)) {
        (true, Some(desk), Some(console)) => {
            Some(Made { place, caps: [Some(desk), Some(console)], text: false, unseen, gone })
        }
        (_, desk, console) => {
            for slot in [desk, console].into_iter().flatten() {
                let _ = delete(slot);
            }
            abandon(gone);
            None
        }
    }
}

/// As [`add`], for a text program: `term` takes the window on, and what is
/// answered is the program's console there.
pub fn add_text(number: u32, name: &str) -> Option<Made> {
    let made = add(number, name)?;
    let [Some(desk), Some(console)] = made.caps else {
        return None;
    };
    let lent = derive(TERM, rights::SEND | rights::GRANT, u64::from(number)).ok();
    // Before `term` is asked: a window it took on after the shell gave up is
    // then still asked about, and goes.
    TEXT.fetch_or(1 << made.place, SeqCst);
    let deadline = clock().saturating_add(OPENING);
    let shown = ask(TERM, Request::Open { number }, [Some(desk), Some(console)], deadline) == Some(Reply::Done);
    // `term` has its own: these are not revoked, only forgotten.
    for slot in [desk, console] {
        let _ = delete(slot);
    }
    match (shown, lent) {
        (true, Some(lent)) => Some(Made { caps: [Some(lent), None], text: true, ..made }),
        (_, lent) => {
            if let Some(lent) = lent {
                let _ = delete(lent);
            }
            abandon(made.gone);
            None
        }
    }
}

/// Has a window whose program was never started taken away by the watching
/// thread.
fn abandon(gone: u64) {
    let _ = user::signal(gone);
    let _ = delete(gone);
}

/// The program was not started: its window goes. One that `term` has taken on
/// stays, as one whose program ended, until the person closes it.
pub fn give_up(made: Made) {
    abandon(made.gone);
}

/// Has the window taken away when the program in `domain` ends.
pub fn watch(domain: u64, made: Made) {
    let _ = delete(made.gone);
    // A domain that has ended already signals at once. Where the kernel will
    // not register it the window stays until the next start: it cannot be
    // taken away while its program may still run.
    if domain_notify(domain, NOTE.load(SeqCst), 1 << made.place).is_err() {
        user::println!("shell: WRONG, a window's end will not be heard of");
    }
}
