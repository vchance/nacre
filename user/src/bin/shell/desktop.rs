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

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use console::protocol::Chunk;
use console::window::{self, MOST, Places, Reply, Request};
use user::gui::ask;
use user::link::shell::{CONSOLE, DESK};
use user::mapping::Spot;
use user::{
    BUDGET, Error, NEVER, allocate, clock, create_notification, delete, derive, domain_notify, map, rights,
    thread_create, thread_start, wait_until,
};

/// How long the screen program and the console are waited for: they answer
/// at once, and a prompt must not wait on them.
const PATIENCE: u64 = 500_000_000;

const STACK: Spot = user::spot!(0x8003_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 4;
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[STACK];

/// The thread's notification; 0 until there is one.
static NOTE: AtomicU64 = AtomicU64::new(0);
static PLACES: Places = Places::new();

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

extern "C" fn watcher(note: usize) -> ! {
    // The places whose windows are to go, a bit each.
    let mut ended = 0u64;
    loop {
        // One that did not answer is asked again.
        let until = if ended == 0 { NEVER } else { clock().saturating_add(PATIENCE) };
        match wait_until(note as u64, 0, until) {
            Ok(bits) => ended |= bits,
            Err(Error::TimedOut) => {}
            Err(_) => user::thread_exit(),
        }
        for place in 0..MOST {
            if ended & 1 << place != 0 && gone(place) {
                ended &= !(1 << place);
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
    /// The capability of it at the screen program and the one at the console,
    /// which the program is given.
    pub caps: [u64; 2],
    /// What says the window is to go, if its program is never started. Made
    /// before the window is, so that giving up cannot fail for want of a slot.
    gone: u64,
}

/// A new window `number` called `name`, which takes the keys while the text
/// is shown. `None` if either does not take it, or without the watching
/// thread, which is what takes a window away.
pub fn add(number: u32, name: &str) -> Option<Made> {
    if NOTE.load(SeqCst) == 0 {
        return None;
    }
    let place = PLACES.take(number)?;
    let Ok(gone) = derive(NOTE.load(SeqCst), rights::SIGNAL, 1 << place) else {
        PLACES.free(place);
        return None;
    };
    let request = Request::Add { number, focus: true, name: Chunk::take(name.as_bytes()) };
    let deadline = clock().saturating_add(PATIENCE);
    // The picture first: the console names only what is there to be seen.
    let both = [DESK, CONSOLE].into_iter().all(|to| ask(to, request, [None, None], deadline) == Some(Reply::Done));
    let badged = |from| derive(from, rights::SEND | rights::GRANT, window::badge(number)).ok();
    match (both, badged(DESK), badged(CONSOLE)) {
        (true, Some(desk), Some(console)) => Some(Made { place, caps: [desk, console], gone }),
        (_, desk, console) => {
            for slot in [desk, console].into_iter().flatten() {
                let _ = delete(slot);
            }
            abandon(gone);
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

/// The program was not started: its window goes.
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
