//! The two descriptor rings (`I210` 7.1.4 and 7.2.2, `82576` 7.1.5 and
//! 7.2.2): which buffers the device holds, the descriptors that give them, and
//! the checks on what it writes back.
//!
//! The chip completes in ring order with a bit in the descriptor and names no
//! buffer, so the driver keeps the buffer each slot was given. A ring has
//! [`RING`] slots for at most [`BUFFERS`] buffers, so it is never full and the
//! tail never runs into the head, which would read as empty.
//!
//! Buffer `i` is `i * BUFFER` bytes into its pool, and the device is given the
//! address [`HEADER`] bytes further: it receives past those bytes and sends
//! from behind them. A receive buffer is stated as 2 048 bytes, more than the
//! 2 036 left; no frame the chip accepts with long packets off reaches them
//! (`I210` 8.10.1, `LPE`). For a device that does not keep to that, the next
//! buffer is in its window anyway, and the last one's overrun faults.

use core::sync::atomic::{fence, Ordering};

pub use nacre_virtio::net::Misuse;
use nacre_virtio::net::{bits, mark, BUFFER, HEADER, MAX_FRAME, MIN_FRAME, PER_WAKE};

use crate::{regs, Hw, Ring};

/// Descriptors in a ring.
pub const RING: usize = 512;
/// Bytes of one descriptor.
pub const DESCRIPTOR: usize = 16;
/// Bytes of a ring: two pages. A multiple of 128, as `RDLEN` wants.
pub const RING_BYTES: usize = RING * DESCRIPTOR;
/// Buffers in each pool.
pub const BUFFERS: u16 = 256;
/// The most the chip can write for one frame it accepts: 1 526 on the wire
/// with two tags, less the check sequence (`I210` 8.10.1; the 82576 states
/// 1 522 for any frame). The tags stay in the frame, since stripping is off.
pub const MAX_WRITTEN: usize = 1522;
/// The shortest frame the chip sends with padding on (`I210` 8.12.1).
pub const MIN_SENT: usize = 17;

/// Receive status: done, and end of packet. Byte 8 of a written-back
/// descriptor.
const DD: u32 = 1 << 0;
const EOP: u32 = 1 << 1;
/// The receive error bit for a frame the MAC found bad (RXE, bit 11 of the
/// extended errors, which start at bit 20).
const RXE: u32 = 1 << 31;

/// Transmit data descriptor: type 0011b, and the commands end-of-packet,
/// insert check sequence, report status and descriptor extension (`I210`
/// 7.2.2.3).
const DTYP_DATA: u32 = 3 << 20;
const DCMD: u32 = (1 | 1 << 1 | 1 << 3 | 1 << 5) << 24;
/// Where `PAYLEN` starts in the last word. `DD` is bit 0 of the same word.
const PAYLEN_SHIFT: u32 = 14;

/// Bytes into a descriptor of the word holding the done bit.
const RX_STATUS: usize = 8;
const RX_LENGTH: usize = 12;
const TX_STATUS: usize = 12;

/// How the device broke the rules. Each one stops it: the caller resets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    /// A received descriptor without end-of-packet.
    Fragment,
    /// A length no accepted frame has.
    Length,
    /// A descriptor behind the head was done and the head was not, at two
    /// looks in a row.
    Skipped,
}

/// Which buffers the device holds, and in which slots.
#[derive(Clone, Debug)]
struct Owned {
    /// The buffer each slot between `head` and `tail` was given.
    slot: [u16; RING],
    /// The next slot the device completes.
    head: u16,
    /// The next slot to fill.
    tail: u16,
    /// The tail the device was last told.
    told: u16,
    held: [u64; 4],
}

impl Owned {
    fn new() -> Self {
        Owned { slot: [0; RING], head: 0, tail: 0, told: 0, held: [0; 4] }
    }

    fn outstanding(&self) -> u16 {
        (self.tail + RING as u16 - self.head) % RING as u16
    }

    fn holds(&self, id: u16) -> bool {
        id < BUFFERS && self.held[usize::from(id / 64)] & 1 << (id % 64) != 0
    }

    fn check(&self, pool_len: usize, offset: u64) -> Result<u16, Misuse> {
        if offset % BUFFER as u64 != 0 {
            return Err(Misuse::Offset);
        }
        let index = offset / BUFFER as u64;
        if index >= (pool_len / BUFFER) as u64 || index >= u64::from(BUFFERS) {
            return Err(Misuse::Offset);
        }
        let id = index as u16;
        if self.holds(id) {
            return Err(Misuse::Held);
        }
        Ok(id)
    }

    /// Records buffer `id` as the device's and returns its slot.
    fn give(&mut self, id: u16) -> Result<usize, Misuse> {
        if id >= BUFFERS {
            return Err(Misuse::Offset);
        }
        if self.holds(id) {
            return Err(Misuse::Held);
        }
        let at = usize::from(self.tail);
        self.slot[at] = id;
        mark(&mut self.held, id);
        self.tail = (self.tail + 1) % RING as u16;
        Ok(at)
    }

    /// Takes the head's buffer back. Only with one outstanding.
    fn take(&mut self) -> u16 {
        let id = self.slot[usize::from(self.head)];
        self.held[usize::from(id / 64) % 4] &= !(1 << (id % 64));
        self.head = (self.head + 1) % RING as u16;
        id
    }

    fn publish(&mut self, hw: &mut impl Hw, register: usize) {
        if self.tail == self.told {
            return;
        }
        // The descriptors are written before the device is told.
        fence(Ordering::SeqCst);
        hw.notify(register, u32::from(self.tail));
        self.told = self.tail;
    }

    fn reset(&mut self, hw: &mut impl Hw, ring: Ring) -> [u64; 4] {
        for at in (0..RING_BYTES).step_by(4) {
            hw.store(ring, at, 0);
        }
        let held = self.held;
        *self = Owned::new();
        held
    }
}

fn write_descriptor(hw: &mut impl Hw, ring: Ring, slot: usize, words: [u32; 4]) {
    for (k, word) in words.into_iter().enumerate() {
        hw.store(ring, slot * DESCRIPTOR + 4 * k, word);
    }
}

/// What a received buffer holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Received {
    Frame(usize),
    Runt,
    Oversize,
    Errored,
}

/// Whether the receive descriptor of slot `slot`, taken round the ring, has
/// its done bit.
fn done(hw: &mut impl Hw, slot: u16) -> bool {
    let at = usize::from(slot) % RING * DESCRIPTOR;
    hw.load(Ring::Rx, at + RX_STATUS) & DD != 0
}

/// Checks the status and length words of a done descriptor.
fn received(status: u32, length: u32) -> Result<Received, Violation> {
    if status & EOP == 0 {
        return Err(Violation::Fragment);
    }
    // The high half is the VLAN tag.
    let length = (length & 0xffff) as usize;
    if length > MAX_WRITTEN {
        return Err(Violation::Length);
    }
    Ok(if status & RXE != 0 {
        Received::Errored
    } else if length < MIN_FRAME {
        Received::Runt
    } else if length > MAX_FRAME {
        Received::Oversize
    } else {
        Received::Frame(length)
    })
}

/// Frames dropped, by reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Shorter than an Ethernet header.
    pub runt: u64,
    /// Longer than the stack takes.
    pub oversize: u64,
    /// The device said the frame was bad.
    pub errored: u64,
}

/// What takes received frames.
pub trait RxSink {
    /// A frame of `length` bytes at [`HEADER`] bytes into buffer `id`. `false`
    /// if there is no room to say so: the frame is dropped and the buffer goes
    /// straight back to the device.
    fn frame(&mut self, id: u16, length: usize) -> bool;
}

/// What one receive wake did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Woke {
    /// Descriptors taken, at most [`PER_WAKE`].
    pub taken: usize,
    /// The bound was reached; there may be more.
    pub more: bool,
}

/// The receive ring.
#[derive(Clone, Debug)]
pub struct Rx {
    owned: Owned,
    /// Where the device finds the receive pool.
    pool: u64,
    counts: Counts,
    /// The head at the last look that found a descriptor done behind it.
    skipped: Option<u16>,
}

impl Rx {
    /// For a pool of [`BUFFERS`] buffers the device reaches at `pool`.
    pub fn new(pool: u64) -> Self {
        Rx { owned: Owned::new(), pool, counts: Counts::default(), skipped: None }
    }

    /// Buffers the device holds.
    pub fn outstanding(&self) -> u16 {
        self.owned.outstanding()
    }

    /// Whether the device holds buffer `id`.
    pub fn holds(&self, id: u16) -> bool {
        self.owned.holds(id)
    }

    /// Frames dropped.
    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// The buffer a post of `length` bytes at `offset` into a pool of
    /// `pool_len` names, if the device may be given it: a whole buffer.
    pub fn check(&self, pool_len: usize, offset: u64, length: u32) -> Result<u16, Misuse> {
        if length != BUFFER as u32 {
            return Err(Misuse::Length);
        }
        self.owned.check(pool_len, offset)
    }

    /// Writes the descriptor that gives the device buffer `id`. It is not
    /// told before [`Rx::publish`].
    pub fn post(&mut self, hw: &mut impl Hw, id: u16) -> Result<(), Misuse> {
        let slot = self.owned.give(id)?;
        let address = self.pool + u64::from(id) * BUFFER as u64 + HEADER as u64;
        // The second address is the header buffer, unused; its lowest bit is
        // where the done bit is written.
        write_descriptor(hw, Ring::Rx, slot, [address as u32, (address >> 32) as u32, 0, 0]);
        Ok(())
    }

    /// Tells the device of every descriptor posted.
    pub fn publish(&mut self, hw: &mut impl Hw) {
        self.owned.publish(hw, regs::RDT0);
    }

    /// Takes at most [`PER_WAKE`] completed descriptors, checks each and hands
    /// its frame to `sink`; a dropped one goes back to the device. A violation
    /// stops at the descriptor that made it, which stays the device's.
    pub fn wake(&mut self, hw: &mut impl Hw, sink: &mut impl RxSink) -> Result<Woke, Violation> {
        let mut taken = 0;
        let mut violation = None;
        while taken < PER_WAKE && self.owned.outstanding() > 0 {
            let at = usize::from(self.owned.head) * DESCRIPTOR;
            let status = hw.load(Ring::Rx, at + RX_STATUS);
            if status & DD == 0 {
                break;
            }
            // The rest of the descriptor, and the frame, are read after the
            // done bit.
            fence(Ordering::Acquire);
            let length = hw.load(Ring::Rx, at + RX_LENGTH);
            let checked = match received(status, length) {
                Ok(checked) => checked,
                Err(broke) => {
                    violation = Some(broke);
                    break;
                }
            };
            let id = self.owned.take();
            taken += 1;
            let delivered = match checked {
                Received::Frame(length) => sink.frame(id, length),
                Received::Runt => {
                    self.counts.runt += 1;
                    false
                }
                Received::Oversize => {
                    self.counts.oversize += 1;
                    false
                }
                Received::Errored => {
                    self.counts.errored += 1;
                    false
                }
            };
            if !delivered {
                // It cannot fail: the buffer was just taken back.
                let _ = self.post(hw, id);
            }
        }
        self.publish(hw);
        match violation {
            Some(violation) => Err(violation),
            None => Ok(Woke { taken, more: taken == PER_WAKE }),
        }
    }

    /// Looks for a device that completes a descriptor behind the head and not
    /// the head, which would end reception without a word. To be called about
    /// once a second; the second such look at the same head is a violation.
    /// Write-backs are posted writes in ring order, so a real chip never
    /// shows one without the head for that long.
    pub fn look(&mut self, hw: &mut impl Hw) -> Result<(), Violation> {
        let head = self.owned.head;
        let behind = (1..self.owned.outstanding()).any(|k| done(hw, head + k));
        if !behind || done(hw, head) {
            self.skipped = None;
            return Ok(());
        }
        if self.skipped.replace(head) == Some(head) {
            return Err(Violation::Skipped);
        }
        Ok(())
    }

    /// Takes every buffer back and clears the ring. Only for a device that has
    /// been stopped. The bitmap of the buffers it held.
    pub fn reset(&mut self, hw: &mut impl Hw) -> [u64; 4] {
        self.skipped = None;
        self.owned.reset(hw, Ring::Rx)
    }

    /// Posts every buffer in `map`, after a reset.
    pub fn repost(&mut self, hw: &mut impl Hw, map: [u64; 4]) {
        for id in bits(map) {
            // A bit is a buffer number, and none is held after a reset.
            let _ = self.post(hw, id);
        }
        self.publish(hw);
    }
}

/// What became of a transmit post.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The device holds the buffer until [`Tx::reap`] names it.
    Queued,
    /// Too short for the chip to pad ([`MIN_SENT`]): dropped. The buffer is
    /// still the stack's; it is owed its completion now.
    Dropped,
}

/// The transmit ring.
#[derive(Clone, Debug)]
pub struct Tx {
    owned: Owned,
    /// Where the device finds the transmit pool.
    pool: u64,
    dropped: u64,
}

impl Tx {
    /// For a pool of [`BUFFERS`] buffers the device reaches at `pool`.
    pub fn new(pool: u64) -> Self {
        Tx { owned: Owned::new(), pool, dropped: 0 }
    }

    /// Buffers the device holds.
    pub fn outstanding(&self) -> u16 {
        self.owned.outstanding()
    }

    /// Whether the device holds buffer `id`.
    pub fn holds(&self, id: u16) -> bool {
        self.owned.holds(id)
    }

    /// Frames dropped as too short to be sent ([`Sent::Dropped`]).
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The buffer a post of `length` bytes (the header and the frame) at
    /// `offset` into a pool of `pool_len` names, if the device may be given
    /// it. The header itself is checked by the caller, with
    /// [`nacre_virtio::net::tx_header`].
    pub fn check(&self, pool_len: usize, offset: u64, length: u32) -> Result<u16, Misuse> {
        if !length_taken(length) {
            return Err(Misuse::Length);
        }
        self.owned.check(pool_len, offset)
    }

    /// Writes the descriptor that sends the frame in buffer `id`, `length`
    /// bytes with its header. The device is not told before [`Tx::publish`].
    pub fn post(&mut self, hw: &mut impl Hw, id: u16, length: u32) -> Result<Sent, Misuse> {
        if !length_taken(length) {
            return Err(Misuse::Length);
        }
        if self.owned.holds(id) {
            return Err(Misuse::Held);
        }
        let frame = length - HEADER as u32;
        if (frame as usize) < MIN_SENT {
            if id >= BUFFERS {
                return Err(Misuse::Offset);
            }
            self.dropped += 1;
            return Ok(Sent::Dropped);
        }
        let slot = self.owned.give(id)?;
        let address = self.pool + u64::from(id) * BUFFER as u64 + HEADER as u64;
        let words = [address as u32, (address >> 32) as u32, frame | DTYP_DATA | DCMD, frame << PAYLEN_SHIFT];
        write_descriptor(hw, Ring::Tx, slot, words);
        Ok(Sent::Queued)
    }

    /// Tells the device of every descriptor posted.
    pub fn publish(&mut self, hw: &mut impl Hw) {
        self.owned.publish(hw, regs::TDT0);
    }

    /// Takes at most [`PER_WAKE`] sent buffers, in the order they were given,
    /// and calls `each` with every one.
    pub fn reap(&mut self, hw: &mut impl Hw, mut each: impl FnMut(u16)) -> Woke {
        let mut taken = 0;
        while taken < PER_WAKE && self.owned.outstanding() > 0 {
            let at = usize::from(self.owned.head) * DESCRIPTOR;
            if hw.load(Ring::Tx, at + TX_STATUS) & DD == 0 {
                break;
            }
            // The device has read the buffer before it is filled again.
            fence(Ordering::Acquire);
            each(self.owned.take());
            taken += 1;
        }
        Woke { taken, more: taken == PER_WAKE }
    }

    /// Takes every buffer back and clears the ring. Only for a device that has
    /// been stopped. The bitmap of the buffers it held.
    pub fn reset(&mut self, hw: &mut impl Hw) -> [u64; 4] {
        self.owned.reset(hw, Ring::Tx)
    }
}

fn length_taken(length: u32) -> bool {
    (HEADER + MIN_FRAME..=HEADER + MAX_FRAME).contains(&(length as usize))
}

#[cfg(test)]
mod tests;
