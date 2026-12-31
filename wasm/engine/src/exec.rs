//! One thread, and a future run to its end on it: the timers of what waits, and what to do when everything does.

use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::future::Future;
use core::pin::{Pin, pin};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use core::task::{Context, Poll, Waker};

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

/// Runs a future to its end on this thread. When it waits, wakes what is due, or else calls `idle`.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        if !wake_due() {
            // SAFETY: one thread, and not inside `Pause::poll`.
            let until = unsafe { &*TIMERS.0.get() }.iter().map(|t| t.1).min().unwrap_or(u64::MAX);
            idle(until);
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
