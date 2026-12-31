//! One thread, and a future run to its end on it: the timers of what waits, and what to do when everything does.

use alloc::sync::Arc;
use alloc::task::Wake;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::future::Future;
use core::pin::{Pin, pin};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::{AcqRel, Relaxed}};
use core::task::{Context, Poll, Waker};

use wasmtime::{Error, Result};

use crate::{idle, now};

/// Wakers of the pauses under way: (number of the pause, deadline, waker). One entry for each pause, until it ends or is dropped.
/// One thread only: `Pause::poll`, `Pause::drop` and `block_on` never run at the same moment, so nothing else touches the list.
struct Timers(UnsafeCell<Vec<(u64, u64, Waker)>>);
// SAFETY: see above; the engine runs on one thread (`hooks` checks it).
unsafe impl Sync for Timers {}
static TIMERS: Timers = Timers(UnsafeCell::new(Vec::new()));
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Wakes every pause whose time has come; true if there was one. (The entry goes; the pause, polled again, is ready.)
fn wake_due() -> bool {
    let now = now();
    // SAFETY: one thread, and not inside `Pause::poll`.
    let timers = unsafe { &mut *TIMERS.0.get() };
    let mut woke = false;
    let mut i = 0;
    while i < timers.len() {
        if timers[i].1 <= now {
            timers.swap_remove(i).2.wake();
            woke = true;
        } else {
            i += 1;
        }
    }
    woke
}

/// What wakes the future that `block_on` runs: a flag, which tells the loop that something is ready to be polled again.
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Relaxed);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Relaxed);
    }
}

/// What a wait that nothing can end says.
const STUCK: &str = "it waits for something that cannot happen";

/// Runs a future to its end on this thread. When it waits it is polled again as soon as something wakes it; when a timer is due it
/// is woken; when only timers are left, `idle` waits for the first. When it waits and nothing has woken it and there is no timer,
/// nothing can ever end the wait (one thread, and everything that could wake it is on this thread): that is an error, not a spin.
pub fn block_on<F: Future>(future: F) -> Result<F::Output> {
    let mut future = pin!(future);
    let woken = Arc::new(Woken(AtomicBool::new(false)));
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return Ok(value);
        }
        if woken.0.swap(false, AcqRel) {
            continue;
        }
        if !wake_due() {
            // SAFETY: one thread, and not inside `Pause::poll`.
            let until = unsafe { &*TIMERS.0.get() }.iter().map(|t| t.1).min();
            match until {
                Some(until) => idle(until),
                None => return Err(Error::msg(STUCK)),
            }
        }
    }
}

/// Waits until the monotonic clock says `deadline`. It has one entry in the list while it waits and none after it is ready or
/// dropped, so a wait that is given up (a cancelled call) leaves nothing behind.
pub struct Pause {
    deadline: u64,
    id: u64,
}

impl Pause {
    pub fn new(deadline: u64) -> Pause {
        Pause { deadline, id: NEXT.fetch_add(1, Relaxed) }
    }

    fn forget(&self) {
        // SAFETY: one thread, and not inside `wake_due`.
        let timers = unsafe { &mut *TIMERS.0.get() };
        timers.retain(|t| t.0 != self.id);
    }
}

impl Future for Pause {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.forget();
        if now() >= self.deadline {
            return Poll::Ready(());
        }
        // SAFETY: one thread, and not inside `wake_due`.
        unsafe { &mut *TIMERS.0.get() }.push((self.id, self.deadline, cx.waker().clone()));
        Poll::Pending
    }
}

impl Drop for Pause {
    fn drop(&mut self) {
        self.forget();
    }
}
