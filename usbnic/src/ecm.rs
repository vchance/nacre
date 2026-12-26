//! Ethernet Control Model framing (`ECM` 3.3.1): one frame a transfer. A
//! transfer ends with a packet shorter than the endpoint's, so a frame whose
//! length is a multiple of the packet size is followed by a packet of no
//! bytes.

use crate::{FRAME_MAX, FRAME_MIN};

/// Bytes of each transfer the driver posts for receiving: more than any
/// frame, and a multiple of every bulk packet size (8 to 1024), so that a
/// device that sends more continues in the next transfer and babbles at none.
pub const RECEIVE_BYTES: usize = 2048;

/// What a received transfer was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received<'a> {
    /// A frame.
    Frame(&'a [u8]),
    /// Nothing: no bytes.
    Empty,
    /// Too short, too long, or a piece of something too long.
    Dropped,
}

/// The receiving side: it knows whether it is inside a segment that was too
/// long.
#[derive(Clone, Copy, Debug, Default)]
pub struct Receiver {
    skipping: bool,
}

impl Receiver {
    /// A transfer was cancelled or timed out after `moved` bytes of a segment:
    /// what follows is the rest of it, up to its end.
    pub fn cut(&mut self, moved: usize) {
        self.skipping |= moved != 0;
    }

    /// One completed transfer of [`RECEIVE_BYTES`], `bytes` long. The
    /// transfers must be given in the order they were posted.
    pub fn receive<'a>(&mut self, bytes: &'a [u8]) -> Received<'a> {
        // A full transfer has not ended its segment, unless a packet of no
        // bytes follows; that one is then taken for the segment's end.
        let ended = bytes.len() < RECEIVE_BYTES;
        if self.skipping {
            self.skipping = !ended;
            return Received::Dropped;
        }
        if !ended {
            self.skipping = true;
            return Received::Dropped;
        }
        match bytes.len() {
            0 => Received::Empty,
            FRAME_MIN..=FRAME_MAX => Received::Frame(bytes),
            _ => Received::Dropped,
        }
    }
}

/// Whether a packet of no bytes has to follow a frame of `length` bytes on an
/// endpoint of `packet` bytes a packet.
pub fn needs_zero_packet(length: usize, packet: u16) -> bool {
    packet != 0 && length % usize::from(packet) == 0
}
