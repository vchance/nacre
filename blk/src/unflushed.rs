//! Whose completed writes no flush has covered yet, and who is still to be told
//! that they may be lost (`docs/filesystem.md` 4.3, rule 6).
//!
//! A flush covers the whole drive, and several clients share one drive. So a
//! flush that fails, or a write that fails, may have lost another client's
//! writes, which that client would else learn of from nobody: reads may still
//! show them, and its own next flush may succeed. The block service and the
//! storage manager each keep one of these, by client badge, not by session: a
//! client that opens its session again is told all the same.

/// The most clients remembered at once. Only one with something to say is, so
/// this is far more than [`crate::MAX_SESSIONS`].
const CLIENTS: usize = 16;

#[derive(Clone, Copy, Debug)]
struct Client {
    badge: u64,
    /// A write of its own completed that no flush has covered.
    dirty: bool,
    /// Its next flush is to fail.
    owed: bool,
}

/// The clients of one drive with writes that are not durable, or in doubt.
#[derive(Debug)]
pub struct Unflushed {
    clients: [Option<Client>; CLIENTS],
    /// A write was not recorded: there was no room.
    spilled: bool,
    /// Something failed while a write was not recorded: whose it was nobody can
    /// say, so no client that is not listed is told that a flush was done.
    broken: bool,
}

impl Default for Unflushed {
    fn default() -> Self {
        Self::new()
    }
}

impl Unflushed {
    /// Nothing written.
    pub const fn new() -> Self {
        Self { clients: [None; CLIENTS], spilled: false, broken: false }
    }

    /// A write of `badge` completed.
    pub fn wrote(&mut self, badge: u64) {
        if let Some(client) = self.clients.iter_mut().flatten().find(|c| c.badge == badge) {
            client.dirty = true;
        } else if let Some(free) = self.clients.iter_mut().find(|c| c.is_none()) {
            *free = Some(Client { badge, dirty: true, owed: false });
        } else {
            self.spilled = true;
        }
    }

    /// A write of `badge` was given to the drive and not reported done. It has
    /// the failure itself; every other client with writes not covered is owed
    /// one.
    pub fn write_failed(&mut self, badge: u64) {
        for client in self.clients.iter_mut().flatten().filter(|c| c.badge != badge && c.dirty) {
            client.owed = true;
            client.dirty = false;
        }
        self.broken |= self.spilled;
    }

    /// A flush was done: every write completed before it is durable. It undoes
    /// no failure that a client has yet to be told.
    pub fn flushed(&mut self) {
        for client in self.clients.iter_mut().flatten() {
            client.dirty = false;
        }
        self.spilled = false;
        self.forget();
    }

    /// A flush of `badge` failed, and is answered so.
    pub fn flush_failed(&mut self, badge: u64) {
        self.write_failed(badge);
        if let Some(client) = self.clients.iter_mut().flatten().find(|c| c.badge == badge) {
            client.dirty = false;
            client.owed = false;
        }
        self.forget();
    }

    /// Asked at a flush of `badge`, before the drive is: whether it is to be
    /// answered with a failure. `true` once for each time it came to be owed.
    #[must_use]
    pub fn take_failure(&mut self, badge: u64) -> bool {
        let Some(client) = self.clients.iter_mut().flatten().find(|c| c.badge == badge) else {
            return self.broken;
        };
        let owed = core::mem::take(&mut client.owed);
        self.forget();
        owed
    }

    /// `badge` is gone for good: its supervisor has said so.
    pub fn release(&mut self, badge: u64) {
        for client in &mut self.clients {
            if client.is_some_and(|c| c.badge == badge) {
                *client = None;
            }
        }
    }

    fn forget(&mut self) {
        for client in &mut self.clients {
            if client.is_some_and(|c| !c.dirty && !c.owed) {
                *client = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 1;
    const B: u64 = 2;
    const CLEAN: u64 = 3;

    #[test]
    fn another_clients_failed_flush_fails_the_next_flush_once() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.wrote(B);
        u.flush_failed(B);
        assert!(!u.take_failure(B), "told twice");
        assert!(!u.take_failure(CLEAN), "a client with no writes is not disturbed");
        assert!(u.take_failure(A));
        assert!(!u.take_failure(A), "once");
    }

    #[test]
    fn another_clients_failed_write_does_the_same() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.write_failed(B);
        assert!(!u.take_failure(B));
        assert!(u.take_failure(A));
        assert!(!u.take_failure(A));
    }

    #[test]
    fn a_flush_that_was_done_covers_everybody() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.flushed();
        u.flush_failed(B);
        assert!(!u.take_failure(A));
    }

    #[test]
    fn a_later_flush_of_another_does_not_cure_it() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.flush_failed(B);
        u.wrote(B);
        u.flushed();
        assert!(u.take_failure(A));
    }

    #[test]
    fn a_new_failure_after_new_writes_is_told_again() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.flush_failed(B);
        assert!(u.take_failure(A));
        u.wrote(A);
        u.flush_failed(B);
        assert!(u.take_failure(A));
    }

    #[test]
    fn who_had_the_failure_is_not_owed_one_for_it() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.flush_failed(A);
        u.write_failed(B);
        assert!(!u.take_failure(A));
        // A failed write of its own leaves what it wrote before to a later event.
        u.wrote(A);
        u.write_failed(A);
        assert!(!u.take_failure(A));
        u.flush_failed(B);
        assert!(u.take_failure(A));
    }

    #[test]
    fn what_one_is_owed_survives_its_own_failed_write_and_ends_with_its_release() {
        let mut u = Unflushed::new();
        u.wrote(A);
        u.write_failed(B);
        u.write_failed(A);
        assert!(u.take_failure(A));
        u.wrote(A);
        u.write_failed(B);
        u.release(A);
        assert!(!u.take_failure(A));
    }

    #[test]
    fn with_no_room_it_fails_closed() {
        let mut u = Unflushed::new();
        for badge in 0..CLIENTS as u64 {
            u.wrote(badge);
        }
        u.wrote(100);
        assert!(!u.take_failure(100), "nothing has failed");
        u.write_failed(0);
        assert!(u.take_failure(100));
        assert!(u.take_failure(100), "nobody can say whether it was told");
    }
}
