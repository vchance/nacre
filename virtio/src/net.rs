//! virtio-net (virtio 1.2, section 5.1) as `vnet` drives it
//! (`docs/design-network.md` 4.2 to 4.7, stage N2): which features are
//! taken, the 12-byte header, the device configuration, and the checks on
//! every used-ring entry that treat the device as hostile.
//!
//! One descriptor per buffer, and descriptor `i` always names buffer `i` of
//! its queue's pool (`i * BUFFER` bytes in). So a used-ring entry can only
//! hand back a buffer the driver gave, and the bitmap of buffers the device
//! holds is the same bitmap that checks the stack's posts (4.4).
//!
//! Nothing here touches memory: the program copies each used entry out of
//! the ring once and gives the copy to [`Queue::take`].

use crate::admit::{check_common, Mark, Reject, ACCESS_PLATFORM, VERSION_1};

/// Device id of a modern (non-transitional) virtio-net function.
pub const DEVICE_MODERN: u16 = 0x1041;
/// Device id of a transitional one. Refused: the matrix uses
/// `disable-legacy=on` (4.1).
pub const DEVICE_TRANSITIONAL: u16 = 0x1000;

/// Feature bits of virtio 1.2 section 5.1.3 that this module names. Only
/// [`ACCEPTED`] are ever written back; the rest are here so a test can show
/// that an offer of them is dropped.
pub mod feature {
    /// The device computes TX checksums (offload).
    pub const CSUM: u64 = 1 << 0;
    /// The driver takes RX frames with partial checksums (offload).
    pub const GUEST_CSUM: u64 = 1 << 1;
    /// Offloads can be changed through the control queue.
    pub const CTRL_GUEST_OFFLOADS: u64 = 1 << 2;
    /// `mtu` in the configuration is valid.
    pub const MTU: u64 = 1 << 3;
    /// `mac` in the configuration is valid.
    pub const MAC: u64 = 1 << 5;
    /// Receive TCP segmentation, IPv4 (offload).
    pub const GUEST_TSO4: u64 = 1 << 7;
    /// Receive TCP segmentation, IPv6 (offload).
    pub const GUEST_TSO6: u64 = 1 << 8;
    /// Receive UDP fragmentation (offload).
    pub const GUEST_UFO: u64 = 1 << 10;
    /// Transmit TCP segmentation, IPv4 (offload).
    pub const HOST_TSO4: u64 = 1 << 11;
    /// Transmit UDP fragmentation (offload).
    pub const HOST_UFO: u64 = 1 << 14;
    /// One frame may span several RX buffers.
    pub const MRG_RXBUF: u64 = 1 << 15;
    /// `status` in the configuration is valid.
    pub const STATUS: u64 = 1 << 16;
    /// A control virtqueue.
    pub const CTRL_VQ: u64 = 1 << 17;
    /// Several queue pairs.
    pub const MQ: u64 = 1 << 22;
    /// Indirect descriptors (virtio 1.2, section 6).
    pub const INDIRECT_DESC: u64 = 1 << 28;
    /// `used_event` and `avail_event` (virtio 1.2, section 6).
    pub const EVENT_IDX: u64 = 1 << 29;
    /// The packed ring layout (virtio 1.2, section 6).
    pub const RING_PACKED: u64 = 1 << 34;
    /// Receive-side scaling.
    pub const RSS: u64 = 1 << 60;
}

/// Every bit this driver may negotiate. Anything else the device offers is
/// left out, so offloads, mergeable buffers, the control queue, several
/// queues, event indices and the packed ring are never on (4.2).
pub const ACCEPTED: u64 = VERSION_1 | ACCESS_PLATFORM | feature::MAC | feature::STATUS | feature::MTU;

/// Bytes of `virtio_net_hdr` before every frame. With `VERSION_1` the header
/// always has `num_buffers`, so it is 12 bytes whether or not `MRG_RXBUF` is
/// on (virtio 1.2, section 5.1.6).
pub const HEADER: usize = 12;
/// One buffer of either pool: a header and the largest frame, rounded up so
/// buffers stay aligned (4.3).
pub const BUFFER: usize = 2048;
/// The largest Ethernet frame without FCS: no VLAN tag, no jumbo frames.
pub const MAX_FRAME: usize = 1514;
/// The smallest frame worth giving the stack: an Ethernet header.
pub const MIN_FRAME: usize = 14;
/// Entries a queue is asked for, and buffers in each pool (4.3).
pub const QUEUE: u16 = 256;
/// Used entries taken from one queue in one wake (4.5).
pub const PER_WAKE: usize = 64;
/// The RX queue's number.
pub const RX: u16 = 0;
/// The TX queue's number.
pub const TX: u16 = 1;
/// `gso_type` of a frame that is not a segmentation offload.
pub const GSO_NONE: u8 = 0;
/// `status` bit: the link is up.
pub const LINK_UP: u16 = 1;
/// The smallest MTU a device may state, when it states one.
pub const MIN_MTU: u16 = 1500;

/// Why the driver refuses a virtio-net device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    /// Not a modern virtio-net function.
    NotNet,
    /// A transitional function (device id `0x1000`).
    Transitional,
    /// One of the checks every virtio device must pass.
    Common(Reject),
    /// `MAC` is not offered (required: `docs/design-network.md` 4.2 allows a
    /// random address, which this stage does not make).
    NoMac,
    /// A MAC address with the group bit set, or all zero.
    BadMac,
    /// The device states an MTU under 1 500.
    SmallMtu,
    /// The device configuration region is too short for what was offered.
    ShortConfig,
}

impl From<Reject> for Refuse {
    fn from(reject: Reject) -> Self {
        Refuse::Common(reject)
    }
}

/// Before the claim: the ids. A transitional device is refused by name, so
/// the log says why.
pub fn is_net(vendor: u16, device: u16) -> Result<(), Refuse> {
    if vendor != crate::VENDOR {
        return Err(Refuse::NotNet);
    }
    match device {
        DEVICE_MODERN => Ok(()),
        DEVICE_TRANSITIONAL => Err(Refuse::Transitional),
        _ => Err(Refuse::NotNet),
    }
}

/// The bits to write back, from what the device offers: the checks every
/// device must pass, `MAC` required, and nothing outside [`ACCEPTED`].
pub fn negotiate(mark: Mark, offered: u64) -> Result<u64, Refuse> {
    check_common(mark, offered)?;
    if offered & feature::MAC == 0 {
        return Err(Refuse::NoMac);
    }
    Ok(offered & ACCEPTED)
}

/// Bytes of device configuration the driver reads for `features`: `mac`
/// (0..6), `status` (6..8), `max_virtqueue_pairs` (8..10, not read), `mtu`
/// (10..12).
pub fn config_bytes(features: u64) -> usize {
    if features & feature::MTU != 0 {
        12
    } else if features & feature::STATUS != 0 {
        8
    } else {
        6
    }
}

/// What the device configuration says, once checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// The device's address: unicast and not zero.
    pub mac: [u8; 6],
    /// `None` without `STATUS`: then the link is taken to be up.
    pub link_up: Option<bool>,
    /// `None` without `MTU`. The stack uses 1 500 whatever this says.
    pub mtu: Option<u16>,
}

/// Checks the configuration bytes `bytes` (offset 0 on) for the negotiated
/// `features`. `bytes` holds at least [`config_bytes`] of them.
pub fn config(features: u64, bytes: &[u8]) -> Result<Config, Refuse> {
    if bytes.len() < config_bytes(features) {
        return Err(Refuse::ShortConfig);
    }
    let mut mac = [0; 6];
    mac.copy_from_slice(&bytes[..6]);
    if mac[0] & 1 != 0 || mac == [0; 6] {
        return Err(Refuse::BadMac);
    }
    let link_up = (features & feature::STATUS != 0)
        .then(|| u16::from_le_bytes([bytes[6], bytes[7]]) & LINK_UP != 0);
    let mtu = (features & feature::MTU != 0).then(|| u16::from_le_bytes([bytes[10], bytes[11]]));
    if mtu.is_some_and(|mtu| mtu < MIN_MTU) {
        return Err(Refuse::SmallMtu);
    }
    Ok(Config { mac, link_up, mtu })
}

/// What a received buffer holds, from its used length and its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// A frame of this many bytes after the header.
    Frame(usize),
    /// Shorter than an Ethernet header: dropped and counted, not a
    /// violation (4.5).
    Runt,
}

/// Checks a received buffer: `len` from the used entry, `header` the first
/// [`HEADER`] bytes of the buffer, copied out once. `Err` is a device that
/// broke the rules: a length outside the buffer or the header, or a
/// segmentation type that was never negotiated.
pub fn received(len: u32, header: &[u8; HEADER]) -> Result<Received, Violation> {
    let len = len as usize;
    if !(HEADER..=BUFFER).contains(&len) {
        return Err(Violation::Length);
    }
    // `flags` is ignored: `DATA_VALID` means something only under
    // `GUEST_CSUM`, which is never on. `num_buffers` likewise without
    // `MRG_RXBUF`.
    if header[1] != GSO_NONE {
        return Err(Violation::Gso);
    }
    let frame = len - HEADER;
    if frame < MIN_FRAME {
        return Ok(Received::Runt);
    }
    // A frame over 1 514 bytes fits the buffer, but a device that sends it
    // ignored that no jumbo or VLAN feature was negotiated.
    if frame > MAX_FRAME {
        return Err(Violation::Length);
    }
    Ok(Received::Frame(frame))
}

/// The header the driver writes before every TX frame: all zero, no offload.
pub const TX_HEADER: [u8; HEADER] = [0; HEADER];

/// Checks the header a stack wrote before a TX frame (defence in depth: the
/// stack writes [`TX_HEADER`] itself and checks it too, but the device reads
/// what is in the buffer). Only the all-zero header is allowed.
pub fn tx_header(header: &[u8; HEADER]) -> Result<(), Misuse> {
    if *header == TX_HEADER { Ok(()) } else { Err(Misuse::Header) }
}

/// How the device broke the used-ring rules. Each one resets the device
/// (4.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Violation {
    /// The used index moved past the number of buffers the device holds:
    /// completions with nothing outstanding.
    Runaway,
    /// An id at or above the queue size.
    BadId,
    /// An id the device does not hold: a double completion, or one never
    /// given.
    NotOutstanding,
    /// A length outside the buffer, or outside what a frame may be.
    Length,
    /// A segmentation type on a received frame.
    Gso,
}

/// Why a post from the stack (or the driver's own use) was refused. The
/// stack broke the ring protocol: the driver resets and waits for a new
/// `ATTACH` (4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Misuse {
    /// The offset is not a multiple of [`BUFFER`], or names a buffer past
    /// the pool or the queue.
    Offset,
    /// The length is not one this queue takes.
    Length,
    /// The device holds that buffer already.
    Held,
    /// An opcode the stack may not send.
    Opcode,
    /// A TX buffer whose virtio header is not all zero: it asks for a
    /// checksum offload or segmentation that was never negotiated.
    Header,
}

/// A used entry the device gave back, checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Used {
    /// The buffer, and the descriptor: the same number.
    pub id: u16,
    /// Bytes the device says it wrote.
    pub len: u32,
}

/// The driver's view of one split queue: which buffers the device holds,
/// how far the driver has published the available ring and how far it has
/// read the used ring. The device never changes any of this; only checked
/// copies of what it wrote do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queue {
    size: u16,
    /// Buffer `i` is the device's.
    held: [u64; 4],
    count: u16,
    /// The next `avail.idx`.
    avail: u16,
    /// The used index the driver has read up to.
    seen: u16,
}

impl Queue {
    /// A queue of `size` entries, at most [`QUEUE`], a power of two.
    pub fn new(size: u16) -> Option<Queue> {
        if size == 0 || size > QUEUE || !size.is_power_of_two() {
            return None;
        }
        Some(Queue { size, held: [0; 4], count: 0, avail: 0, seen: 0 })
    }

    /// Entries.
    pub fn size(&self) -> u16 {
        self.size
    }

    /// Buffers the device holds.
    pub fn outstanding(&self) -> u16 {
        self.count
    }

    /// Whether the device holds buffer `id`.
    pub fn holds(&self, id: u16) -> bool {
        id < self.size && self.held[usize::from(id / 64)] & 1 << (id % 64) != 0
    }

    /// The buffer that `offset` bytes into a pool of `pool_len` bytes
    /// names, for a post of `len` bytes, if the device may be given it.
    /// `lengths` is the range of lengths this queue takes.
    pub fn check(&self, pool_len: usize, offset: u64, len: u32, lengths: core::ops::RangeInclusive<u32>) -> Result<u16, Misuse> {
        if offset % BUFFER as u64 != 0 {
            return Err(Misuse::Offset);
        }
        let index = offset / BUFFER as u64;
        let buffers = (pool_len / BUFFER) as u64;
        if index >= buffers || index >= u64::from(self.size) {
            return Err(Misuse::Offset);
        }
        if !lengths.contains(&len) {
            return Err(Misuse::Length);
        }
        let id = index as u16;
        if self.holds(id) {
            return Err(Misuse::Held);
        }
        Ok(id)
    }

    /// Gives buffer `id` to the device: the available-ring position to
    /// write `id` to, and the `avail.idx` to publish after it.
    pub fn give(&mut self, id: u16) -> Result<(u16, u16), Misuse> {
        if id >= self.size {
            return Err(Misuse::Offset);
        }
        if self.holds(id) {
            return Err(Misuse::Held);
        }
        self.held[usize::from(id / 64)] |= 1 << (id % 64);
        self.count += 1;
        let at = self.avail % self.size;
        self.avail = self.avail.wrapping_add(1);
        Ok((at, self.avail))
    }

    /// How many new used entries `used_idx`, read once from the ring, says
    /// there are, and the position of the first. More than the device holds
    /// is a violation.
    pub fn pending(&self, used_idx: u16) -> Result<(u16, u16), Violation> {
        let new = used_idx.wrapping_sub(self.seen);
        if new > self.count {
            return Err(Violation::Runaway);
        }
        Ok((new, self.seen % self.size))
    }

    /// Takes one used entry, `id` and `len` copied from the ring once.
    /// `limit` is the most bytes the device may say it wrote into that
    /// buffer. On success the buffer is the driver's again.
    pub fn take(&mut self, id: u32, len: u32, limit: u32) -> Result<Used, Violation> {
        if id >= u32::from(self.size) {
            return Err(Violation::BadId);
        }
        let id = id as u16;
        if !self.holds(id) {
            return Err(Violation::NotOutstanding);
        }
        if len > limit {
            return Err(Violation::Length);
        }
        self.held[usize::from(id / 64)] &= !(1 << (id % 64));
        self.count -= 1;
        self.seen = self.seen.wrapping_add(1);
        Ok(Used { id, len })
    }

    /// After a device reset every buffer is the driver's again, and both
    /// rings start over from zero. Returns the bitmap of buffers the device
    /// held, so the driver can give them again or hand them back.
    pub fn reset(&mut self) -> [u64; 4] {
        let held = self.held;
        *self = Queue { size: self.size, held: [0; 4], count: 0, avail: 0, seen: 0 };
        held
    }

    /// [`Queue::reset`], and the buffers in `extra` (taken back from the
    /// device earlier and not yet given again) merged in: the buffers the
    /// driver must give the device once it is up again.
    pub fn reset_with(&mut self, extra: [u64; 4]) -> [u64; 4] {
        let mut held = self.reset();
        for (word, more) in held.iter_mut().zip(extra) {
            *word |= more;
        }
        held
    }
}

/// Sets bit `id` of a bitmap of buffers.
pub fn mark(map: &mut [u64; 4], id: u16) {
    map[usize::from(id / 64) % 4] |= 1 << (id % 64);
}

/// The ids whose bits are set, lowest first.
pub fn bits(map: [u64; 4]) -> impl Iterator<Item = u16> {
    (0..256u16).filter(move |&id| map[usize::from(id / 64)] & 1 << (id % 64) != 0)
}

/// The used ring as the program reads it: each call is one read of the
/// device's memory.
pub trait UsedRing {
    /// `used.idx`.
    fn idx(&self) -> u16;
    /// `used.ring[slot]`: `id` and `len`.
    fn entry(&self, slot: u16) -> (u32, u32);
}

/// Takes at most `max` used entries from `ring` into `queue`, calling `each`
/// with every checked one. `limit` gives the most bytes the device may have
/// written into buffer `id`. Returns how many were taken and whether more
/// were waiting past `max`. The first violation stops it: the entries
/// before it were taken.
pub fn drain(
    queue: &mut Queue,
    ring: &impl UsedRing,
    max: usize,
    limit: impl Fn(u16) -> u32,
    mut each: impl FnMut(Used),
) -> Result<(usize, bool), Violation> {
    let (new, first) = queue.pending(ring.idx())?;
    let take = usize::from(new).min(max);
    for k in 0..take {
        let slot = (first as usize + k) % usize::from(queue.size());
        let (id, len) = ring.entry(slot as u16);
        let limit = if id < u32::from(queue.size()) { limit(id as u16) } else { 0 };
        each(queue.take(id, len, limit)?);
    }
    Ok((take, usize::from(new) > take))
}

/// What `vnet` does with each RX buffer the device hands back. The program
/// owns the pool and the stack's ring; [`rx_batch`] owns the decisions.
pub trait RxSink {
    /// The first [`HEADER`] bytes of buffer `id`, copied out once. `None`
    /// if the pool is gone from under the driver: the buffer is then not
    /// passed on.
    fn header(&mut self, id: u16) -> Option<[u8; HEADER]>;
    /// Tells the stack about a frame of `length` bytes after the header.
    /// `false` if the stack's completion ring has no room: the frame is
    /// dropped (and not counted as received).
    fn frame(&mut self, used: Used, length: usize) -> bool;
    /// A frame shorter than an Ethernet header was dropped.
    fn runt(&mut self);
    /// Buffer `id` was given to the device again: write its descriptor and
    /// publish it at available-ring position `at`, with `idx` after it.
    fn republish(&mut self, id: u16, at: u16, idx: u16);
}

/// What one RX wake did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rx {
    /// More used entries were waiting past the bound.
    pub more: bool,
    /// At least one buffer went straight back to the device: it needs a
    /// kick.
    pub republished: bool,
}

/// Takes at most [`PER_WAKE`] used RX entries from `ring`, checks each
/// against its header and hands it to `sink`. A frame the stack has no room
/// for and a runt go straight back to the device. On a violation at entry
/// `k` of the batch, every buffer of entries `k` to the end, which the
/// queue has already taken from the device, is put in `requeue`: the reset
/// that follows gives them back with [`Queue::reset_with`]. (The violating
/// entry of the ring itself, if it was the ring's, is still the device's as
/// far as the queue knows, and comes back from the reset on its own.)
pub fn rx_batch(
    queue: &mut Queue,
    ring: &impl UsedRing,
    requeue: &mut [u64; 4],
    sink: &mut impl RxSink,
) -> Result<Rx, Violation> {
    let mut done = [Used { id: 0, len: 0 }; PER_WAKE];
    let mut n = 0;
    let drained = drain(queue, ring, PER_WAKE, |_| BUFFER as u32, |used| {
        done[n] = used;
        n += 1;
    });
    let mut republished = false;
    for k in 0..n {
        let used = done[k];
        let checked = match sink.header(used.id) {
            Some(header) => received(used.len, &header),
            None => Ok(Received::Runt),
        };
        let back = match checked {
            Ok(Received::Frame(length)) => !sink.frame(used, length),
            Ok(Received::Runt) => {
                sink.runt();
                true
            }
            Err(violation) => {
                for rest in &done[k..n] {
                    mark(requeue, rest.id);
                }
                return Err(violation);
            }
        };
        if back {
            match queue.give(used.id) {
                Ok((at, idx)) => {
                    sink.republish(used.id, at, idx);
                    republished = true;
                }
                Err(_) => mark(requeue, used.id),
            }
        }
    }
    let (_, more) = drained?;
    Ok(Rx { more, republished })
}

/// A completion for the stack that the ring had no room for yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// TX buffer `id` is the stack's again.
    TxDone(u16),
    /// The link state, the MAC or the reset count changed.
    Link,
    /// The device is retired.
    Gone,
}

/// Completions owed to the stack, kept until the completion ring has room:
/// a full ring delays them and never loses them or aborts a recovery. `Link`
/// is a state, not a count: asking twice owes one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backlog {
    tx: [u64; 4],
    link: bool,
    gone: bool,
}

impl Backlog {
    /// Owes the stack TX buffer `id`.
    pub fn tx_done(&mut self, id: u16) {
        mark(&mut self.tx, id);
    }

    /// Owes the stack a `LINK`.
    pub fn link(&mut self) {
        self.link = true;
    }

    /// Owes the stack `GONE`.
    pub fn gone(&mut self) {
        self.gone = true;
    }

    /// Whether nothing is owed.
    pub fn is_empty(&self) -> bool {
        self.tx == [0; 4] && !self.link && !self.gone
    }

    /// Posts what is owed, TX buffers first, then `LINK`, then `GONE`,
    /// until `post` says there is no room. Whatever was not posted stays
    /// owed. Whether nothing is owed now.
    pub fn flush(&mut self, mut post: impl FnMut(Event) -> bool) -> bool {
        for id in bits(self.tx) {
            if !post(Event::TxDone(id)) {
                return false;
            }
            self.tx[usize::from(id / 64)] &= !(1 << (id % 64));
        }
        if self.link {
            if !post(Event::Link) {
                return false;
            }
            self.link = false;
        }
        if self.gone {
            if !post(Event::Gone) {
                return false;
            }
            self.gone = false;
        }
        true
    }
}

/// The MAC as one word for `LINK`, first byte lowest. Always from the
/// address `config` validated at bring-up, never read from the device again.
pub fn mac_word(mac: [u8; 6]) -> u64 {
    mac.iter().rev().fold(0, |word, &byte| word << 8 | u64::from(byte))
}

/// The most BAR bytes `vnet` maps: its queue windows start 128 MiB after the
/// BAR's, so a larger BAR would map over them.
pub const MAX_BAR: usize = 128 << 20;

/// Whether a BAR of `bytes` can be mapped without touching the windows
/// that follow it.
pub fn bar_fits(bytes: usize) -> bool {
    bytes > 0 && bytes <= MAX_BAR
}

/// Without a message the driver looks this often (4.6).
pub const POLL_NS: u64 = 1_000_000;
/// Masked polling backs off to this.
pub const POLL_BACKOFF_MAX_NS: u64 = 64_000_000;
/// Consecutive wakes that get nothing done before the interrupt is taken
/// for a storm (4.6).
pub const STORM_WAKES: u32 = 64;

/// What the wait loop does next, from [`Wakes::observe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Wait for the interrupt (or the next timer) as usual, acknowledging it.
    Interrupts,
    /// The interrupt stays masked (not acknowledged): wait this long, then
    /// look.
    Masked(u64),
    /// Progress was made while masked: acknowledge the interrupt once and go
    /// back to waiting for it.
    Unmask,
}

/// Counts wakes that find no work. A device that raises interrupts without
/// end then costs the driver one look a millisecond, backing off to 64 ms,
/// not its core.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wakes {
    idle: u32,
    masked: Option<u64>,
}

impl Wakes {
    /// Whether the interrupt is being left masked.
    pub fn polling(&self) -> bool {
        self.masked.is_some()
    }

    /// After a pass of the loop: whether an interrupt woke it, and whether
    /// it found anything to do.
    pub fn observe(&mut self, woke: bool, progress: bool) -> Action {
        if progress {
            self.idle = 0;
            return if self.masked.take().is_some() { Action::Unmask } else { Action::Interrupts };
        }
        if let Some(wait) = self.masked {
            let wait = (wait * 2).min(POLL_BACKOFF_MAX_NS);
            self.masked = Some(wait);
            return Action::Masked(wait);
        }
        if !woke {
            self.idle = 0;
            return Action::Interrupts;
        }
        self.idle += 1;
        if self.idle < STORM_WAKES {
            return Action::Interrupts;
        }
        self.masked = Some(POLL_NS);
        Action::Masked(POLL_NS)
    }
}

/// The passes of a serving loop from one sleep to the next, so that [`Wakes`]
/// sees one observation for each wake. A loop that finds nothing says it will
/// sleep and looks once more before it does; were that second look an
/// observation of its own, one that no interrupt woke, it would clear the count
/// after every wake, and a storm would never be masked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Passes {
    armed: bool,
    woke: bool,
}

impl Passes {
    /// The device's interrupt ended the sleep.
    pub fn woke(&mut self) {
        self.woke = true;
    }

    /// After a pass that did something (`busy`) or nothing. `None`: the loop
    /// is to say that it will sleep and pass once more. Otherwise, whether an
    /// interrupt woke it, for [`Wakes::observe`], and it then sleeps if the
    /// pass was not busy.
    pub fn pass(&mut self, busy: bool) -> Option<bool> {
        if !busy && !self.armed {
            self.armed = true;
            return None;
        }
        self.armed = false;
        Some(core::mem::take(&mut self.woke))
    }
}

/// Resets within a window, and when to stop resetting (4.7): at most
/// `MAX_RESETS` in `RESET_WINDOW_NS`; one more retires the device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resets {
    times: [u64; MAX_RESETS],
    total: u64,
}

/// Resets allowed in one window.
pub const MAX_RESETS: usize = 3;
/// The window: 60 s.
pub const RESET_WINDOW_NS: u64 = 60_000_000_000;
/// How long a reset may take before the device is retired: 100 ms.
pub const RESET_PATIENCE_NS: u64 = 100_000_000;
/// How long the device may hold TX buffers, with the link up, without
/// completing any: 5 s.
pub const TX_STALL_NS: u64 = 5_000_000_000;

impl Resets {
    /// Whether a reset at `now` is allowed. If it is, it is counted.
    pub fn allow(&mut self, now: u64) -> bool {
        let recent = self
            .times
            .iter()
            .take(self.total.min(MAX_RESETS as u64) as usize)
            .filter(|&&at| now.saturating_sub(at) < RESET_WINDOW_NS)
            .count();
        if recent >= MAX_RESETS {
            return false;
        }
        self.times[(self.total % MAX_RESETS as u64) as usize] = now;
        self.total += 1;
        true
    }

    /// Resets so far.
    pub fn total(&self) -> u64 {
        self.total
    }
}

/// Stacks the driver takes within a window (stage N6): at most `MAX_ATTACHES`
/// in `ATTACH_WINDOW_NS`; one more is refused and the driver stops. It is a
/// backstop under the supervisor's own limit (five restarts in ten minutes,
/// `nacre_supervise`), so it is higher than that limit allows in a minute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attaches {
    times: [u64; MAX_ATTACHES],
    total: u64,
}

/// `ATTACH`es allowed in one window.
pub const MAX_ATTACHES: usize = 8;
/// The window: 60 s.
pub const ATTACH_WINDOW_NS: u64 = 60_000_000_000;

impl Attaches {
    /// Whether an `ATTACH` at `now` is allowed. If it is, it is counted.
    pub fn allow(&mut self, now: u64) -> bool {
        let held = self.total.min(MAX_ATTACHES as u64) as usize;
        let recent = self.times.iter().take(held).filter(|&&at| now.saturating_sub(at) < ATTACH_WINDOW_NS).count();
        if recent >= MAX_ATTACHES {
            return false;
        }
        self.times[(self.total % MAX_ATTACHES as u64) as usize] = now;
        self.total += 1;
        true
    }
}

/// Watches the TX queue for a device that holds buffers and completes none
/// (4.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stall {
    since: Option<u64>,
}

impl Stall {
    /// At `now`, with `held` TX buffers outstanding, after `progress` (some
    /// were completed since the last look): whether the device has stalled.
    /// A link that is down stalls nothing.
    pub fn stalled(&mut self, now: u64, held: bool, progress: bool, link_up: bool) -> bool {
        if !held || progress || !link_up {
            self.since = held.then_some(now);
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.saturating_sub(since) >= TX_STALL_NS
    }
}
