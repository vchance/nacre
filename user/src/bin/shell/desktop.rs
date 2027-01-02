//! The shell's part of the windows (docs/design-ui.md 2.3 and 2.4): it says
//! which there are, to the console and to the screen program, and makes the
//! two capabilities a program reaches its own window by. A thread of its own
//! hears of a program with a window that has ended and takes the window away
//! at once, whatever the shell is doing; a desktop has no network time, whose
//! thread this one stands in the place of.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

use console::protocol::Chunk;
use console::window::{self, Reply, Request};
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

const STACK: Spot = user::spot!(0x8002_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 4;
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[STACK];

/// The thread's notification; 0 until there is one.
static NOTE: AtomicU64 = AtomicU64::new(0);
/// The numbers of the windows whose programs are watched, each by its bit:
/// numbers only grow, so one bit is another program's only after 63 more.
const WATCHED: usize = 63;
static NUMBERS: [AtomicU32; WATCHED] = [const { AtomicU32::new(0) }; WATCHED];

/// Takes window `number` from the screen and from the console. Whether both
/// answered.
pub fn remove(number: u32) -> bool {
    let request = Request::Remove { number };
    let deadline = clock().saturating_add(PATIENCE);
    // The console first: the keys leave it before it leaves the picture.
    let console = ask(CONSOLE, request, [None, None], deadline);
    let desk = ask(DESK, request, [None, None], deadline);
    console.is_some() && desk.is_some()
}

extern "C" fn watcher(note: usize) -> ! {
    loop {
        let Ok(mut bits) = wait_until(note as u64, 0, NEVER) else {
            user::thread_exit()
        };
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let number = NUMBERS.get(bit).map_or(0, |n| n.swap(0, SeqCst));
            if number != 0 {
                let _ = remove(number);
            }
        }
    }
}

/// Starts the thread. Without it a window goes when the shell next looks at
/// its jobs.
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

/// Has the window `number` taken away when the program in `domain` ends.
pub fn watch(domain: u64, number: u32) {
    let note = NOTE.load(SeqCst);
    let bit = number as usize % WATCHED;
    if note == 0 {
        return;
    }
    NUMBERS[bit].store(number, SeqCst);
    let _ = domain_notify(domain, note, 1 << bit);
}

/// A new window `number` called `name`, which takes the keys: the capability
/// of it at the screen program and the one at the console, which the program
/// is given. `None` if either does not take it.
pub fn add(number: u32, name: &str) -> Option<[u64; 2]> {
    let request = Request::Add { number, focus: true, name: Chunk::take(name.as_bytes()) };
    let deadline = clock().saturating_add(PATIENCE);
    // The picture first: the console names only what is there to be seen.
    let both = [DESK, CONSOLE].into_iter().all(|to| ask(to, request, [None, None], deadline) == Some(Reply::Done));
    let badged = |from| derive(from, rights::SEND | rights::GRANT, window::badge(number)).ok();
    match (both, badged(DESK), badged(CONSOLE)) {
        (true, Some(desk), Some(console)) => Some([desk, console]),
        (_, desk, console) => {
            for slot in [desk, console].into_iter().flatten() {
                let _ = delete(slot);
            }
            let _ = remove(number);
            None
        }
    }
}
