//! What a hold of a lock does, counted, so that a test can say how long the
//! hold is without a clock (`docs/realtime.md` section 7, "Work of a hold").
//!
//! The code that looks at things says so as it does: `places(1)` where a slot
//! of a capability table is read, and so on. In the host tests these add to
//! counts of the thread that runs; everywhere else (the kernel, the fuzzers,
//! the models, the benchmarks) they are empty and cost nothing.
//!
//! What is counted is where the work is done, not where it is asked for: the
//! capability table, the thread's record, the tree and the lists count
//! themselves, so new code that walks one is counted without being told. Only
//! a loop over an array of the scheduler's own must go through
//! `scheduler::every_thread` and `every_domain`.
#![forbid(unsafe_code)]

/// How much of each kind of thing was looked at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    /// Slots of capability tables read.
    pub places: usize,
    /// Links followed or written in the derivation tree, in lists, and entries
    /// moved or compared in a run queue or a timer queue.
    pub links: usize,
    /// Threads looked at: each turn of a loop over them, and each lock of a
    /// record of one.
    pub threads: usize,
    /// Turns of loops over the domains.
    pub domains: usize,
    /// Objects looked up by their id, the budgets above a budget among them.
    pub objects: usize,
    /// Locks with a rank taken.
    pub locks: usize,
}

#[cfg(all(test, not(loom)))]
mod counted {
    use super::Tally;
    use std::cell::{Cell, RefCell};
    use std::vec::Vec;

    const NOTHING: Tally = Tally { places: 0, links: 0, threads: 0, domains: 0, objects: 0, locks: 0 };

    std::thread_local! {
        static SO_FAR: Cell<Tally> = const { Cell::new(NOTHING) };
        /// How many `Aside`s there are.
        static ASIDE: Cell<usize> = const { Cell::new(0) };
        /// The holds since `watch` began, if one is watching.
        static HOLDS: RefCell<Option<Vec<Held>>> = const { RefCell::new(None) };
    }

    fn add(change: impl FnOnce(&mut Tally)) {
        if ASIDE.get() == 0 {
            let mut tally = SO_FAR.get();
            change(&mut tally);
            SO_FAR.set(tally);
        }
    }

    pub fn places(n: usize) {
        add(|t| t.places += n);
    }

    pub fn links(n: usize) {
        add(|t| t.links += n);
    }

    pub fn threads(n: usize) {
        add(|t| t.threads += n);
    }

    pub fn domains(n: usize) {
        add(|t| t.domains += n);
    }

    pub fn objects(n: usize) {
        add(|t| t.objects += n);
    }

    pub fn locks(n: usize) {
        add(|t| t.locks += n);
    }

    impl Tally {
        fn since(self, start: Tally) -> Tally {
            Tally {
                places: self.places - start.places,
                links: self.links - start.links,
                threads: self.threads - start.threads,
                domains: self.domains - start.domains,
                objects: self.objects - start.objects,
                locks: self.locks - start.locks,
            }
        }

        /// The larger of each count: what one hold of several did at most.
        pub fn most(self, other: Tally) -> Tally {
            Tally {
                places: self.places.max(other.places),
                links: self.links.max(other.links),
                threads: self.threads.max(other.threads),
                domains: self.domains.max(other.domains),
                objects: self.objects.max(other.objects),
                locks: self.locks.max(other.locks),
            }
        }
    }

    /// One hold of the world lock, exclusive: what it was for
    /// (`metrics::bucket` of a call, or `metrics::LOCK_*`) and what it did.
    #[derive(Clone, Copy, Debug)]
    pub struct Held {
        pub kind: usize,
        pub did: Tally,
    }

    /// A hold in progress: it ends, and is noted, when this is dropped.
    pub struct Hold {
        kind: usize,
        start: Tally,
    }

    impl Hold {
        pub fn begin(kind: usize) -> Hold {
            Hold { kind, start: SO_FAR.get() }
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            HOLDS.with_borrow_mut(|holds| {
                if let Some(holds) = holds {
                    holds.push(Held { kind: self.kind, did: SO_FAR.get().since(self.start) });
                }
            });
        }
    }

    /// What is done while this lives is a check of the tests' own, and is not
    /// counted.
    pub struct Aside(());

    impl Aside {
        pub fn new() -> Aside {
            ASIDE.set(ASIDE.get() + 1);
            Aside(())
        }
    }

    impl Drop for Aside {
        fn drop(&mut self) {
            ASIDE.set(ASIDE.get() - 1);
        }
    }

    /// What `run` did in all, and each exclusive hold of the world lock in it,
    /// in order: those a call or the kernel takes with the tables
    /// (`lock_slow_for`). A shared section, and a test's own look at the
    /// global state (`lock_global`), are in the whole and not in the list.
    /// Not within another `watch`.
    pub fn watch(run: impl FnOnce()) -> (Tally, Vec<Held>) {
        HOLDS.with_borrow_mut(|holds| {
            assert!(holds.is_none(), "one watches at a time");
            *holds = Some(Vec::new());
        });
        let start = SO_FAR.get();
        run();
        let all = SO_FAR.get().since(start);
        (all, HOLDS.take().expect("put there above"))
    }
}

#[cfg(not(all(test, not(loom))))]
mod counted {
    #[inline(always)]
    pub fn places(_: usize) {}
    #[inline(always)]
    pub fn links(_: usize) {}
    #[inline(always)]
    pub fn threads(_: usize) {}
    #[inline(always)]
    pub fn domains(_: usize) {}
    #[inline(always)]
    pub fn objects(_: usize) {}
    #[inline(always)]
    pub fn locks(_: usize) {}

    /// Nothing, where nothing is counted.
    pub struct Hold;

    impl Hold {
        #[inline(always)]
        pub fn begin(_: usize) -> Hold {
            Hold
        }
    }
}

pub use counted::*;
