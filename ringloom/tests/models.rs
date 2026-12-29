//! Model checks of the doorbell protocol: every interleaving of two threads
//! running the library's own `publish` and `wait_until`, with loom's atomics
//! and fence behind `Words`, and a sticky signal behind `Bell`. A lost wake-up
//! shows up as a deadlock, which loom reports as a failure.
//!
//! The models are small on purpose: one or two entries, and no polling in the
//! second model, since polling only adds interleavings of loads.

#![cfg(loom)]

extern crate std;

use core::sync::atomic::Ordering;

use loom::sync::atomic::{AtomicU32, fence};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;

use ring::{Bell, Stats, Word, Words, publish, wait_until};

/// The six shared words, as loom atomics. With `locked_flags`, the two wake
/// flags are instead behind a mutex, which makes every access to them
/// sequentially consistent.
///
/// Loom 0.7 does not model sequentially consistent fences exactly: once a flag
/// has been stored, cleared and stored again, with a swap from the other
/// thread in between, it lets a load return a value the C++ fence rules
/// forbid (checked with the small litmus test at the end). So the fence itself
/// is checked on its own, in the first two models, where each flag is stored
/// once; the third model, which cycles the flags, takes the flags as
/// sequentially consistent and checks the protocol logic: that the flag is set
/// before the final look, cleared atomically, and that stale wake-ups are
/// harmless.
struct Model {
    words: [AtomicU32; 6],
    flags: [Mutex<u32>; 2],
    locked_flags: bool,
    /// Skips the fence, to show that the models notice.
    fenced: bool,
}

impl Model {
    fn new() -> Arc<Model> {
        Self::build(false, true)
    }

    fn without_fence() -> Arc<Model> {
        Self::build(false, false)
    }

    fn with_locked_flags() -> Arc<Model> {
        Self::build(true, true)
    }

    fn build(locked_flags: bool, fenced: bool) -> Arc<Model> {
        Arc::new(Model {
            words: core::array::from_fn(|_| AtomicU32::new(0)),
            flags: [Mutex::new(0), Mutex::new(0)],
            locked_flags,
            fenced,
        })
    }

    fn slot(word: Word) -> usize {
        word.offset() / 64 - 1
    }

    fn locked(&self, word: Word) -> Option<&Mutex<u32>> {
        match (self.locked_flags, word) {
            (true, Word::ServerWake) => Some(&self.flags[0]),
            (true, Word::ClientWake) => Some(&self.flags[1]),
            _ => None,
        }
    }
}

impl Words for Model {
    fn load(&self, word: Word, order: Ordering) -> u32 {
        match self.locked(word) {
            Some(flag) => *flag.lock().unwrap(),
            None => self.words[Self::slot(word)].load(order),
        }
    }
    fn store(&self, word: Word, value: u32, order: Ordering) {
        match self.locked(word) {
            Some(flag) => *flag.lock().unwrap() = value,
            None => self.words[Self::slot(word)].store(value, order),
        }
    }
    fn swap(&self, word: Word, value: u32, order: Ordering) -> u32 {
        match self.locked(word) {
            Some(flag) => core::mem::replace(&mut *flag.lock().unwrap(), value),
            None => self.words[Self::slot(word)].swap(value, order),
        }
    }
    fn fence(&self) {
        if self.fenced {
            fence(Ordering::SeqCst)
        }
    }
}

/// A notification: a pending bit that stays until a wait takes it, as the
/// kernel's does.
struct Notification {
    pending: Mutex<bool>,
    wake: Condvar,
}

struct LoomBell {
    mine: Arc<Notification>,
    theirs: Arc<Notification>,
}

impl Bell for LoomBell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        let mut pending = self.mine.pending.lock().unwrap();
        while !*pending {
            pending = self.mine.wake.wait(pending).unwrap();
        }
        *pending = false;
        Ok(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        *self.theirs.pending.lock().unwrap() = true;
        self.theirs.wake.notify_one();
        Ok(())
    }
}

fn bells() -> (LoomBell, LoomBell) {
    let new = || {
        Arc::new(Notification {
            pending: Mutex::new(false),
            wake: Condvar::new(),
        })
    };
    let (a, b) = (new(), new());
    (
        LoomBell {
            mine: a.clone(),
            theirs: b.clone(),
        },
        LoomBell { mine: b, theirs: a },
    )
}

fn run(model: impl Fn() + Send + Sync + 'static) {
    loom::model(model);
}

fn consumer_waits(model: Arc<Model>, poll: u32) {
    let (client_bell, server_bell) = bells();
    let producer = {
        let (model, mut bell) = (model.clone(), client_bell);
        thread::spawn(move || {
            let mut stats = Stats::default();
            publish(
                &*model,
                &mut bell,
                &mut stats,
                Word::SubmitHead,
                1,
                Word::ServerWake,
            )
            .unwrap();
        })
    };
    let mut bell = server_bell;
    let mut stats = Stats::default();
    wait_until(
        &*model,
        &mut bell,
        &mut stats,
        Word::ServerWake,
        poll,
        || model.load(Word::SubmitHead, Ordering::Acquire) != 0,
    )
    .unwrap();
    assert_eq!(model.load(Word::SubmitHead, Ordering::Acquire), 1);
    producer.join().unwrap();
}

/// A consumer sleeping on an empty ring is woken by the producer's publish.
#[test]
fn consumer_is_never_left_asleep() {
    for poll in [0, 1] {
        run(move || consumer_waits(Model::new(), poll));
    }
}

/// The same model without the fence loses a wake-up, so the models would
/// notice a missing fence.
#[test]
#[should_panic(expected = "deadlock")]
fn without_the_fence_a_wakeup_is_lost() {
    run(|| consumer_waits(Model::without_fence(), 0));
}

/// The same protocol the other way: a producer with a full ring of one entry
/// sleeps until the consumer's publish of its index wakes it.
#[test]
fn producer_is_never_left_asleep_on_a_full_ring() {
    run(|| {
        let model = Model::new();
        let (client_bell, server_bell) = bells();
        // The ring starts full: one submitted, none taken.
        model.store(Word::SubmitHead, 1, Ordering::Relaxed);
        let consumer = {
            let (model, mut bell) = (model.clone(), server_bell);
            thread::spawn(move || {
                let mut stats = Stats::default();
                publish(
                    &*model,
                    &mut bell,
                    &mut stats,
                    Word::SubmitTail,
                    1,
                    Word::ClientWake,
                )
                .unwrap();
            })
        };
        let mut bell = client_bell;
        let mut stats = Stats::default();
        wait_until(&*model, &mut bell, &mut stats, Word::ClientWake, 0, || {
            1u32.wrapping_sub(model.load(Word::SubmitTail, Ordering::Acquire)) != 1
        })
        .unwrap();
        consumer.join().unwrap();
    });
}

/// Both directions at once, on a ring of one entry: the client submits two
/// descriptors and the server takes two, each sleeping when it must.
#[test]
fn both_directions_together() {
    run(|| {
        let model = Model::with_locked_flags();
        let (client_bell, server_bell) = bells();
        let server = {
            let (model, mut bell) = (model.clone(), server_bell);
            thread::spawn(move || {
                let mut stats = Stats::default();
                for taken in 0..2u32 {
                    wait_until(&*model, &mut bell, &mut stats, Word::ServerWake, 0, || {
                        model.load(Word::SubmitHead, Ordering::Acquire) != taken
                    })
                    .unwrap();
                    publish(
                        &*model,
                        &mut bell,
                        &mut stats,
                        Word::SubmitTail,
                        taken + 1,
                        Word::ClientWake,
                    )
                    .unwrap();
                }
            })
        };
        let mut bell = client_bell;
        let mut stats = Stats::default();
        for head in 0..2u32 {
            wait_until(&*model, &mut bell, &mut stats, Word::ClientWake, 0, || {
                head.wrapping_sub(model.load(Word::SubmitTail, Ordering::Acquire)) != 1
            })
            .unwrap();
            publish(
                &*model,
                &mut bell,
                &mut stats,
                Word::SubmitHead,
                head + 1,
                Word::ServerWake,
            )
            .unwrap();
        }
        server.join().unwrap();
    });
}

/// Shows the loom limitation described on `Model`: the outcome below is
/// forbidden by the C++ fence rules (if the swap read 0, the server's last
/// store comes after it in modification order, so one of the two fences must
/// make the other side see the store), yet loom 0.7 produces it. If a later
/// loom fixes this, the test starts failing and the third model can go back to
/// plain atomics.
#[test]
#[should_panic(expected = "s=0 f=0 h=0")]
fn loom_misses_a_fence_ordering() {
    use core::sync::atomic::Ordering::Relaxed;
    loom::model(|| {
        let flag = Arc::new(AtomicU32::new(0));
        let head = Arc::new(AtomicU32::new(0));
        let (flag2, head2) = (flag.clone(), head.clone());
        let server = thread::spawn(move || {
            flag2.store(1, Relaxed);
            flag2.store(0, Relaxed);
            flag2.store(1, Relaxed);
            fence(Ordering::SeqCst);
            head2.load(Relaxed)
        });
        let s = flag.swap(0, Relaxed);
        head.store(2, Relaxed);
        fence(Ordering::SeqCst);
        let f = flag.load(Relaxed);
        let h = server.join().unwrap();
        assert!(s == 1 || f == 1 || h == 2, "s={s} f={f} h={h}");
    });
}
