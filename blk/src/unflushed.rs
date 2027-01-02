//! Whose completed writes no flush has covered yet, and who is still to be told
//! that they may be lost (`docs/filesystem.md` 4.3, rule 7).
//!
//! A flush covers the whole drive, and several clients share one drive. So a
//! flush that fails, or a write that fails, may have lost another client's
//! writes, which that client would else learn of from nobody: reads may still
//! show them, and its own next flush may succeed. The block service and the
//! storage manager each keep one of these, by client badge, not by session: a
//! client that opens its session again is told all the same. One that has a
//! session for each part of its volume is one client ([`crate::client_of`]), is
//! told once, and is forgotten only when its last part is released: one part may
//! leave while another has a failure to hear of.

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
    /// say. From then on a client that is not listed may be that one: its flush
    /// fails, and if it writes it is listed as owed a failure. Nothing shows
    /// that the writer has been met, so this does not end; what ends is each
    /// client's share of it. One that has been answered is listed, and stays
    /// listed until it is released, so it is failed once. One for which there
    /// is no place is failed every time.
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
        } else if !self.list(Client { badge, dirty: true, owed: self.broken }) {
            self.spilled = true;
        }
    }

    /// Puts a client that is not listed in a free place; `false` if there is none.
    fn list(&mut self, client: Client) -> bool {
        let free = self.clients.iter_mut().find(|c| c.is_none());
        free.map(|place| *place = Some(client)).is_some()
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
        } else if self.broken {
            self.list(Client { badge, dirty: false, owed: false });
        }
        self.forget();
    }

    /// Asked at a flush of `badge`, before the drive is: whether it is to be
    /// answered with a failure. `true` once for each time it came to be owed.
    #[must_use]
    pub fn take_failure(&mut self, badge: u64) -> bool {
        let Some(client) = self.clients.iter_mut().flatten().find(|c| c.badge == badge) else {
            if self.broken {
                self.list(Client { badge, dirty: false, owed: false });
            }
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
        // While `broken`, being listed says that the client is accounted for.
        if self.broken {
            return;
        }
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

    /// The file service has a session for each part of its volume. Whichever of
    /// them wrote, and whichever it asks first, it hears once of a flush that
    /// failed for another; and to let one part go takes nothing from it.
    #[test]
    fn a_client_with_several_parts_is_told_once() {
        use crate::{client_badge, client_of, part_badge};
        let part = |n| client_of(part_badge(client_badge(1), n));
        let mut u = Unflushed::new();
        u.wrote(part(1));
        u.flush_failed(B);
        assert!(u.take_failure(part(0)));
        for n in 0..4 {
            assert!(!u.take_failure(part(n)), "told twice, by part {n}");
        }
        u.wrote(part(2));
        u.flushed();
        u.flush_failed(B);
        assert!(!u.take_failure(part(2)), "one flush covers every part");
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
        assert!(u.take_failure(100), "with no place, nobody can say whether it was told");
    }

    /// A table full of writers, one more that is not recorded, and a failure.
    fn broken() -> Unflushed {
        let mut u = Unflushed::new();
        for badge in 0..CLIENTS as u64 {
            u.wrote(badge);
        }
        u.wrote(100);
        u.write_failed(0);
        u
    }

    #[test]
    fn who_was_not_recorded_and_writes_again_is_still_told() {
        let mut u = broken();
        u.release(1);
        u.wrote(100);
        assert!(u.take_failure(100), "its first write may be lost");
        assert!(!u.take_failure(100), "once");
        u.flushed();
        assert!(!u.take_failure(100), "and it stays met");
    }

    #[test]
    fn a_clean_stranger_is_failed_once_and_not_until_a_restart() {
        let mut u = broken();
        u.release(1);
        assert!(u.take_failure(200));
        assert!(!u.take_failure(200));
        u.flushed();
        assert!(!u.take_failure(200));
        // Who had the failure of a flush is not told again either.
        u.release(2);
        u.flush_failed(300);
        assert!(!u.take_failure(300));
    }
}
