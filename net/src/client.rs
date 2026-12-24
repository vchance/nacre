//! What a client of the service keeps of its answers (`user::net`).
//!
//! A client waits for one answer at a time, and answers to its other requests
//! arrive meanwhile. Only two kinds can still be asked for later: the `RECV`
//! and the `ACCEPT` outstanding on a socket, at most one of each a handle.
//! Those have a place each, so none is ever dropped for want of room; any other
//! answer (of a request that was given up, of a socket since closed) has
//! nobody to take it and is let go.

use crate::proto::HANDLES;

/// What is outstanding on a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    Recv,
    Accept,
}

#[derive(Clone, Copy)]
struct Place<T> {
    tag: u64,
    answer: Option<T>,
}

/// The outstanding requests of a client's sockets, with the answers that came
/// while it waited for something else. `T` is an answer.
pub struct Answers<T> {
    recv: [Option<Place<T>>; HANDLES],
    accept: [Option<Place<T>>; HANDLES],
}

impl<T: Copy> Default for Answers<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy> Answers<T> {
    pub const fn new() -> Self {
        Self { recv: [None; HANDLES], accept: [None; HANDLES] }
    }

    fn place(&mut self, wait: Wait, handle: u16) -> Option<&mut Option<Place<T>>> {
        match wait {
            Wait::Recv => self.recv.get_mut(usize::from(handle)),
            Wait::Accept => self.accept.get_mut(usize::from(handle)),
        }
    }

    /// The tag of the request outstanding on `handle`, answered or not.
    pub fn outstanding(&mut self, wait: Wait, handle: u16) -> Option<u64> {
        self.place(wait, handle).and_then(|p| p.as_ref().map(|p| p.tag))
    }

    /// A request with `tag` was made on `handle`.
    pub fn asked(&mut self, wait: Wait, handle: u16, tag: u64) {
        if let Some(place) = self.place(wait, handle) {
            *place = Some(Place { tag, answer: None });
        }
    }

    /// The request on `handle` was answered, and the answer used.
    pub fn done(&mut self, wait: Wait, handle: u16) {
        if let Some(place) = self.place(wait, handle) {
            *place = None;
        }
    }

    /// `handle` is closed: nothing on it is waited for, and what comes for it
    /// is not the next socket's of the same number.
    pub fn closed(&mut self, handle: u16) {
        self.done(Wait::Recv, handle);
        self.done(Wait::Accept, handle);
    }

    /// An answer to `tag` came while another was waited for.
    pub fn keep(&mut self, tag: u64, answer: T) {
        if let Some(place) = self.recv.iter_mut().chain(&mut self.accept).flatten().find(|p| p.tag == tag) {
            place.answer = Some(answer);
        }
    }

    /// The answer to `tag`, if it came before.
    pub fn take(&mut self, tag: u64) -> Option<T> {
        self.recv.iter_mut().chain(&mut self.accept).flatten().find(|p| p.tag == tag).and_then(|p| p.answer.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sockets closed with a receive posted, over and over: the answers nobody
    /// will take do not push out the one a client still waits for.
    #[test]
    fn answers_of_closed_sockets_leave_room_for_the_rest() {
        let mut a = Answers::new();
        a.asked(Wait::Accept, 0, 1);
        for tag in 2..100 {
            a.asked(Wait::Recv, 1, tag);
            a.closed(1);
            a.keep(tag, "closed");
            assert_eq!(a.take(tag), None);
        }
        a.keep(1, "accepted");
        assert_eq!(a.outstanding(Wait::Accept, 0), Some(1));
        assert_eq!(a.take(1), Some("accepted"));
        assert_eq!(a.take(1), None);
    }

    #[test]
    fn every_socket_has_a_place_for_both_answers() {
        let mut a = Answers::new();
        for h in 0..HANDLES as u16 {
            a.asked(Wait::Recv, h, u64::from(h));
            a.asked(Wait::Accept, h, 100 + u64::from(h));
        }
        for tag in (0..HANDLES as u64).chain(100..100 + HANDLES as u64) {
            a.keep(tag, tag);
        }
        for tag in (0..HANDLES as u64).chain(100..100 + HANDLES as u64) {
            assert_eq!(a.take(tag), Some(tag));
        }
    }

    /// A handle used again does not get its old socket's answer.
    #[test]
    fn a_reused_handle_starts_with_nothing_outstanding() {
        let mut a = Answers::new();
        a.asked(Wait::Accept, 3, 7);
        a.keep(7, ());
        a.closed(3);
        assert_eq!(a.outstanding(Wait::Accept, 3), None);
        assert_eq!(a.take(7), None);
        a.asked(Wait::Accept, 3, 8);
        a.keep(7, ());
        assert_eq!(a.take(8), None);
    }
}
