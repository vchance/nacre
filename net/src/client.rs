//! What a client of the service keeps of its answers (`user::net`).
//!
//! A client waits for one answer at a time, and answers to its other requests
//! arrive meanwhile. Only two kinds can still be asked for later: the `RECV`
//! and the `ACCEPT` outstanding on a socket, at most one of each a handle.
//! Those have a place each, so none is ever dropped for want of room. Any other
//! answer (of a request that was given up, of a socket since closed) has nobody
//! to take it and is let go; but one that made a socket names it nowhere else,
//! and the client closes it ([`made`]).
//!
//! Each outstanding `RECV` has a piece of the pool to itself: the service
//! writes there at any moment until it answers.

use crate::proto::{DONE, HANDLES, Raw, Status, op};

/// The socket an answer made, if it did: a connection accepted or opened, a UDP
/// socket or a listener.
pub fn made(answer: &Raw) -> Option<u16> {
    let makes = [op::ACCEPT, op::CONNECT, op::UDP, op::LISTEN].iter().any(|&o| answer.opcode == o | DONE);
    (makes && answer.inline[0] == u64::from(Status::Ok.code())).then_some(answer.inline[1] as u16)
}

/// What is outstanding on a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    Recv,
    Accept,
}

#[derive(Clone, Copy)]
struct Place<T> {
    tag: u64,
    /// The piece of the pool a `RECV` was given.
    piece: usize,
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

    /// A piece of the pool, of `pieces`, that no outstanding `RECV` has.
    pub fn free_piece(&self, pieces: usize) -> Option<usize> {
        (0..pieces).find(|&n| self.recv.iter().flatten().all(|p| p.piece != n))
    }

    /// The piece the `RECV` outstanding on `handle` was given.
    pub fn piece(&self, handle: u16) -> Option<usize> {
        self.recv.get(usize::from(handle)).copied().flatten().map(|p| p.piece)
    }

    /// A `RECV` with `tag` was posted on `handle`, into `piece`.
    pub fn posted(&mut self, handle: u16, tag: u64, piece: usize) {
        if let Some(place) = self.place(Wait::Recv, handle) {
            *place = Some(Place { tag, piece, answer: None });
        }
    }

    /// An `ACCEPT` with `tag` was made on `handle`.
    pub fn accepting(&mut self, handle: u16, tag: u64) {
        if let Some(place) = self.place(Wait::Accept, handle) {
            *place = Some(Place { tag, piece: 0, answer: None });
        }
    }

    /// The request on `handle` was answered, and the answer used.
    pub fn done(&mut self, wait: Wait, handle: u16) {
        if let Some(place) = self.place(wait, handle) {
            *place = None;
        }
    }

    /// `handle` is closed: nothing on it is waited for, and what comes for it
    /// is not the next socket's of the same number. The answer to its `ACCEPT`,
    /// if one came that nobody took.
    #[must_use]
    pub fn closed(&mut self, handle: u16) -> Option<T> {
        self.done(Wait::Recv, handle);
        self.place(Wait::Accept, handle).and_then(Option::take).and_then(|p| p.answer)
    }

    /// An answer to `tag` came while another was waited for. Returns it if
    /// nobody can ask for it any more.
    #[must_use]
    pub fn keep(&mut self, tag: u64, answer: T) -> Option<T> {
        match self.recv.iter_mut().chain(&mut self.accept).flatten().find(|p| p.tag == tag) {
            Some(place) => {
                place.answer = Some(answer);
                None
            }
            None => Some(answer),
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
    use crate::proto;

    /// Sockets closed with a receive posted, over and over: the answers nobody
    /// will take do not push out the one a client still waits for.
    #[test]
    fn answers_of_closed_sockets_leave_room_for_the_rest() {
        let mut a = Answers::new();
        a.accepting(0, 1);
        for tag in 2..100 {
            a.posted(1, tag, 0);
            assert_eq!(a.closed(1), None);
            assert_eq!(a.keep(tag, "closed"), Some("closed"));
            assert_eq!(a.take(tag), None);
        }
        assert_eq!(a.keep(1, "accepted"), None);
        assert_eq!(a.outstanding(Wait::Accept, 0), Some(1));
        assert_eq!(a.take(1), Some("accepted"));
        assert_eq!(a.take(1), None);
    }

    #[test]
    fn every_socket_has_a_place_for_both_answers() {
        let mut a = Answers::new();
        let tags = || (0..HANDLES as u64).chain(100..100 + HANDLES as u64);
        for h in 0..HANDLES as u16 {
            a.posted(h, u64::from(h), usize::from(h));
            a.accepting(h, 100 + u64::from(h));
        }
        for tag in tags() {
            assert_eq!(a.keep(tag, tag), None);
        }
        for tag in tags() {
            assert_eq!(a.take(tag), Some(tag));
        }
    }

    /// Two receives outstanding are never given the same memory, and a piece
    /// is free again only when its receive is over.
    #[test]
    fn receives_do_not_share_memory() {
        let mut a: Answers<()> = Answers::new();
        for h in 0..4 {
            let piece = a.free_piece(4).unwrap();
            assert!((0..h).all(|other| a.piece(other) != Some(piece)));
            a.posted(h, u64::from(h), piece);
        }
        assert_eq!(a.free_piece(4), None);
        // Answered, but the bytes are still to be read.
        assert_eq!(a.keep(2, ()), None);
        assert_eq!(a.free_piece(4), None);
        let piece = a.piece(2);
        a.done(Wait::Recv, 2);
        assert_eq!(a.free_piece(4), piece);
    }

    /// A handle used again does not get its old socket's answer, and an accept
    /// nobody took is given back.
    #[test]
    fn a_reused_handle_starts_with_nothing_outstanding() {
        let mut a = Answers::new();
        a.accepting(3, 7);
        assert_eq!(a.keep(7, "peer"), None);
        assert_eq!(a.closed(3), Some("peer"));
        assert_eq!(a.outstanding(Wait::Accept, 3), None);
        a.accepting(3, 8);
        assert_eq!(a.keep(7, "peer"), Some("peer"));
        assert_eq!(a.take(8), None);
    }

    #[test]
    fn only_an_answer_that_made_a_socket_names_one() {
        for opcode in [op::ACCEPT, op::CONNECT, op::UDP, op::LISTEN] {
            assert_eq!(made(&proto::complete(opcode, 1, Status::Ok, 5, 0, 0, 0)), Some(5));
            assert_eq!(made(&proto::complete(opcode, 1, Status::Closed, 5, 0, 0, 0)), None);
        }
        for opcode in [op::RECV, op::SEND, op::CLOSE, op::PING] {
            assert_eq!(made(&proto::complete(opcode, 1, Status::Ok, 5, 0, 0, 0)), None);
        }
    }
}
