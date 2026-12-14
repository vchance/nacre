use std::sync::Arc;
use std::thread;

use crate::sync::SpinLock;

const ROUNDS: u64 = if cfg!(miri) { 100 } else { 10_000 };

#[test]
fn a_lock_gives_one_thread_at_a_time() {
    let lock = Arc::new(SpinLock::new(0u64));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let lock = lock.clone();
            thread::spawn(move || {
                for _ in 0..ROUNDS {
                    // Not atomic: it only comes out right under the lock.
                    let mut guard = lock.lock();
                    let value = *guard;
                    *guard = value + 1;
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(*lock.lock(), 4 * ROUNDS);
}

#[test]
fn the_lock_is_free_again_after_its_guard_drops() {
    let lock = SpinLock::new(1);
    *lock.lock() += 1;
    *lock.lock() += 1;
    assert_eq!(*lock.lock(), 3);
}
