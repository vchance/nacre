//! virtio-net's feature choice, configuration and used-ring checks against a
//! fake device that writes whatever a test tells it to into a real split
//! queue layout (`docs/design-network.md` 4.2 to 4.7, stage N2).

use std::cell::RefCell;

use nacre_virtio::net::{
    self, config, drain, feature, is_net, negotiate, received, Config, Misuse, Queue, Received,
    Refuse, Resets, Stall, Used, UsedRing, Violation, ACCEPTED, BUFFER, HEADER, PER_WAKE,
};
use nacre_virtio::{
    bring_up, reset, status, virtqueue, Bar, Mark, Queue as Placed, Reject, Regs, ACCESS_PLATFORM,
    VERSION_1,
};

const GOOD: u64 = VERSION_1 | ACCESS_PLATFORM | feature::MAC;
const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

/// A split queue in memory, as the device sees it, and a device that can do
/// anything to its used ring.
struct Device {
    memory: RefCell<Vec<u8>>,
    layout: nacre_virtio::Virtqueue,
    size: u16,
    /// Available entries the device has consumed.
    taken: u16,
    /// The used index it has published.
    used: u16,
}

impl Device {
    fn new(size: u16) -> Device {
        let layout = virtqueue(size).unwrap();
        Device { memory: RefCell::new(vec![0; layout.bytes]), layout, size, taken: 0, used: 0 }
    }

    /// What the driver does after `Queue::give`: the id in the available
    /// ring, then the index.
    fn publish(&self, (at, idx): (u16, u16), id: u16) {
        let mut m = self.memory.borrow_mut();
        let ring = self.layout.driver as usize;
        let slot = ring + 4 + 2 * usize::from(at);
        m[slot..slot + 2].copy_from_slice(&id.to_le_bytes());
        m[ring + 2..ring + 4].copy_from_slice(&idx.to_le_bytes());
    }

    /// The next id the driver made available, as an honest device takes it.
    fn next_available(&mut self) -> Option<u16> {
        let m = self.memory.borrow();
        let ring = self.layout.driver as usize;
        let idx = u16::from_le_bytes([m[ring + 2], m[ring + 3]]);
        if idx == self.taken {
            return None;
        }
        let slot = ring + 4 + 2 * usize::from(self.taken % self.size);
        self.taken = self.taken.wrapping_add(1);
        Some(u16::from_le_bytes([m[slot], m[slot + 1]]))
    }

    /// Writes a used entry, true or not, and publishes it.
    fn complete(&mut self, id: u32, len: u32) {
        self.write_entry(self.used, id, len);
        self.used = self.used.wrapping_add(1);
        self.set_idx(self.used);
    }

    fn write_entry(&self, position: u16, id: u32, len: u32) {
        let mut m = self.memory.borrow_mut();
        let at = self.layout.device as usize + 4 + 8 * usize::from(position % self.size);
        m[at..at + 4].copy_from_slice(&id.to_le_bytes());
        m[at + 4..at + 8].copy_from_slice(&len.to_le_bytes());
    }

    fn set_idx(&self, idx: u16) {
        let mut m = self.memory.borrow_mut();
        let at = self.layout.device as usize + 2;
        m[at..at + 2].copy_from_slice(&idx.to_le_bytes());
    }
}

impl UsedRing for Device {
    fn idx(&self) -> u16 {
        let m = self.memory.borrow();
        let at = self.layout.device as usize + 2;
        u16::from_le_bytes([m[at], m[at + 1]])
    }

    fn entry(&self, slot: u16) -> (u32, u32) {
        let m = self.memory.borrow();
        let at = self.layout.device as usize + 4 + 8 * usize::from(slot);
        let word = |k: usize| u32::from_le_bytes(m[k..k + 4].try_into().unwrap());
        (word(at), word(at + 4))
    }
}

fn give(queue: &mut Queue, device: &Device, id: u16) {
    let at = queue.give(id).unwrap();
    device.publish(at, id);
}

fn full(_: u16) -> u32 {
    BUFFER as u32
}

fn collect(queue: &mut Queue, device: &Device, max: usize) -> (Result<(usize, bool), Violation>, Vec<Used>) {
    let mut got = Vec::new();
    let result = drain(queue, device, max, full, |used| got.push(used));
    (result, got)
}

#[test]
fn only_modern_virtio_net_is_taken() {
    assert_eq!(is_net(0x1af4, 0x1041), Ok(()));
    assert_eq!(is_net(0x1af4, 0x1000), Err(Refuse::Transitional));
    assert_eq!(is_net(0x1af4, 0x1042), Err(Refuse::NotNet));
    assert_eq!(is_net(0x8086, 0x1041), Err(Refuse::NotNet));
}

#[test]
fn offloads_and_everything_else_offered_are_left_out() {
    let everything = u64::MAX;
    let taken = negotiate(Mark::Confined, everything).unwrap();
    assert_eq!(taken, ACCEPTED);
    for bit in [
        feature::CSUM,
        feature::GUEST_CSUM,
        feature::CTRL_GUEST_OFFLOADS,
        feature::GUEST_TSO4,
        feature::GUEST_TSO6,
        feature::GUEST_UFO,
        feature::HOST_TSO4,
        feature::HOST_UFO,
        feature::MRG_RXBUF,
        feature::CTRL_VQ,
        feature::MQ,
        feature::INDIRECT_DESC,
        feature::EVENT_IDX,
        feature::RING_PACKED,
        feature::RSS,
    ] {
        assert_eq!(taken & bit, 0, "bit {bit:#x} was taken");
    }
    assert_eq!(negotiate(Mark::Weaker, GOOD), Ok(GOOD));
    assert_eq!(negotiate(Mark::Confined, GOOD | feature::STATUS), Ok(GOOD | feature::STATUS));
}

#[test]
fn version_platform_and_mac_are_required_and_trusted_is_refused() {
    assert_eq!(negotiate(Mark::Trusted, GOOD), Err(Refuse::Common(Reject::Trusted)));
    assert_eq!(negotiate(Mark::Confined, GOOD & !VERSION_1), Err(Refuse::Common(Reject::Legacy)));
    assert_eq!(negotiate(Mark::Confined, GOOD & !ACCESS_PLATFORM), Err(Refuse::Common(Reject::NoPlatform)));
    assert_eq!(negotiate(Mark::Confined, GOOD & !feature::MAC), Err(Refuse::NoMac));
}

#[test]
fn the_configuration_is_checked() {
    let mut bytes = [0u8; 12];
    bytes[..6].copy_from_slice(&MAC);
    bytes[6] = 1;
    bytes[10..12].copy_from_slice(&1500u16.to_le_bytes());
    let all = GOOD | feature::STATUS | feature::MTU;
    assert_eq!(
        config(all, &bytes),
        Ok(Config { mac: MAC, link_up: Some(true), mtu: Some(1500) })
    );
    assert_eq!(config(GOOD, &bytes[..6]), Ok(Config { mac: MAC, link_up: None, mtu: None }));
    assert_eq!(config(all, &bytes[..8]), Err(Refuse::ShortConfig));
    let mut small = bytes;
    small[10..12].copy_from_slice(&1499u16.to_le_bytes());
    assert_eq!(config(all, &small), Err(Refuse::SmallMtu));
    let mut group = bytes;
    group[0] |= 1;
    assert_eq!(config(GOOD, &group), Err(Refuse::BadMac));
    assert_eq!(config(GOOD, &[0; 6]), Err(Refuse::BadMac));
    let mut down = bytes;
    down[6] = 0;
    assert_eq!(config(all, &down).unwrap().link_up, Some(false));
}

#[test]
fn a_received_buffer_is_checked_by_length_and_header() {
    let header = [0u8; HEADER];
    assert_eq!(received(12 + 60, &header), Ok(Received::Frame(60)));
    assert_eq!(received(12 + 1514, &header), Ok(Received::Frame(1514)));
    assert_eq!(received(12 + 13, &header), Ok(Received::Runt));
    assert_eq!(received(12, &header), Ok(Received::Runt));
    assert_eq!(received(11, &header), Err(Violation::Length));
    assert_eq!(received(0, &header), Err(Violation::Length));
    assert_eq!(received(12 + 1515, &header), Err(Violation::Length));
    assert_eq!(received(2049, &header), Err(Violation::Length));
    assert_eq!(received(u32::MAX, &header), Err(Violation::Length));
    let mut gso = header;
    gso[1] = 1;
    assert_eq!(received(100, &gso), Err(Violation::Gso));
    let mut flags = header;
    flags[0] = 0xff;
    assert_eq!(received(100, &flags), Ok(Received::Frame(88)), "flags are ignored");
}

#[test]
fn honest_completions_come_back_in_order_and_free_their_buffers() {
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    for id in [3, 0, 7] {
        give(&mut queue, &device, id);
    }
    assert_eq!(queue.outstanding(), 3);
    while let Some(id) = device.next_available() {
        device.complete(u32::from(id), 100);
    }
    let (result, got) = collect(&mut queue, &device, PER_WAKE);
    assert_eq!(result, Ok((3, false)));
    assert_eq!(got.iter().map(|u| u.id).collect::<Vec<_>>(), [3, 0, 7]);
    assert_eq!(queue.outstanding(), 0);
    // Nothing new: nothing taken.
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Ok((0, false)));
}

#[test]
fn indices_wrap_over_many_rounds() {
    let mut queue = Queue::new(4).unwrap();
    let mut device = Device::new(4);
    for round in 0..70_000u32 {
        let id = (round % 4) as u16;
        give(&mut queue, &device, id);
        let got = device.next_available().unwrap();
        assert_eq!(got, id);
        device.complete(u32::from(got), 0);
        let (result, used) = collect(&mut queue, &device, PER_WAKE);
        assert_eq!(result, Ok((1, false)), "round {round}");
        assert_eq!(used[0].id, id);
    }
}

#[test]
fn an_id_past_the_queue_is_a_violation() {
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    give(&mut queue, &device, 1);
    device.complete(8, 0);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::BadId));
    device.write_entry(0, u32::MAX, 0);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::BadId));
    assert!(queue.holds(1), "the buffer the device holds stays held");
}

#[test]
fn a_buffer_never_given_is_a_violation() {
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    give(&mut queue, &device, 1);
    device.complete(2, 0);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::NotOutstanding));
}

#[test]
fn a_double_completion_is_a_violation() {
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    give(&mut queue, &device, 1);
    give(&mut queue, &device, 2);
    device.complete(1, 0);
    device.complete(1, 0);
    let (result, got) = collect(&mut queue, &device, PER_WAKE);
    assert_eq!(result, Err(Violation::NotOutstanding));
    assert_eq!(got.len(), 1, "the first completion of 1 was good");
}

#[test]
fn completions_with_nothing_outstanding_are_a_violation() {
    let mut queue = Queue::new(8).unwrap();
    let device = Device::new(8);
    device.set_idx(1);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::Runaway));
    // More completions than buffers held, whatever the entries say.
    let mut device = Device::new(8);
    give(&mut queue, &device, 0);
    device.complete(0, 0);
    device.set_idx(2);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::Runaway));
    // An index that went backwards reads as a huge jump forward.
    let mut queue = Queue::new(8).unwrap();
    let device = Device::new(8);
    device.set_idx(u16::MAX);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::Runaway));
}

#[test]
fn a_length_beyond_the_buffer_is_a_violation() {
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    give(&mut queue, &device, 5);
    device.complete(5, BUFFER as u32 + 1);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::Length));
    // The limit is per buffer: a TX buffer of 100 bytes.
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    give(&mut queue, &device, 5);
    device.complete(5, 101);
    let result = drain(&mut queue, &device, PER_WAKE, |_| 100, |_| {});
    assert_eq!(result, Err(Violation::Length));
}

#[test]
fn at_most_the_bound_is_taken_in_one_wake() {
    let mut queue = Queue::new(256).unwrap();
    let mut device = Device::new(256);
    for id in 0..200 {
        give(&mut queue, &device, id);
    }
    while let Some(id) = device.next_available() {
        device.complete(u32::from(id), 0);
    }
    let (result, got) = collect(&mut queue, &device, PER_WAKE);
    assert_eq!(result, Ok((PER_WAKE, true)));
    assert_eq!(got.len(), PER_WAKE);
    let mut total = PER_WAKE;
    loop {
        let (result, got) = collect(&mut queue, &device, PER_WAKE);
        let (taken, more) = result.unwrap();
        assert_eq!(taken, got.len());
        total += taken;
        if !more {
            break;
        }
    }
    assert_eq!(total, 200);
    assert_eq!(queue.outstanding(), 0);
}

#[test]
fn the_stack_cannot_post_a_buffer_twice_or_outside_its_pool() {
    let mut queue = Queue::new(256).unwrap();
    let pool = 256 * BUFFER;
    let rx = BUFFER as u32..=BUFFER as u32;
    assert_eq!(queue.check(pool, 0, BUFFER as u32, rx.clone()), Ok(0));
    assert_eq!(queue.check(pool, 255 * BUFFER as u64, BUFFER as u32, rx.clone()), Ok(255));
    assert_eq!(queue.check(pool, 256 * BUFFER as u64, BUFFER as u32, rx.clone()), Err(Misuse::Offset));
    assert_eq!(queue.check(pool, 1, BUFFER as u32, rx.clone()), Err(Misuse::Offset));
    assert_eq!(queue.check(pool, u64::MAX - 2047, BUFFER as u32, rx.clone()), Err(Misuse::Offset));
    assert_eq!(queue.check(pool, 0, 2047, rx.clone()), Err(Misuse::Length));
    // A pool smaller than the queue: only its buffers.
    assert_eq!(queue.check(2 * BUFFER, 2 * BUFFER as u64, BUFFER as u32, rx.clone()), Err(Misuse::Offset));
    // A queue smaller than the pool: only its descriptors.
    let small = Queue::new(4).unwrap();
    assert_eq!(small.check(pool, 4 * BUFFER as u64, BUFFER as u32, rx.clone()), Err(Misuse::Offset));
    queue.give(7).unwrap();
    assert_eq!(queue.check(pool, 7 * BUFFER as u64, BUFFER as u32, rx.clone()), Err(Misuse::Held));
    assert_eq!(queue.give(7), Err(Misuse::Held));
    assert_eq!(queue.give(256), Err(Misuse::Offset));
}

#[test]
fn a_reset_gives_every_buffer_back_and_starts_the_rings_over() {
    let mut queue = Queue::new(8).unwrap();
    let mut device = Device::new(8);
    for id in [1, 6] {
        give(&mut queue, &device, id);
    }
    device.complete(9, 0);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Err(Violation::BadId));
    let held = queue.reset();
    assert_eq!(held[0], 1 << 1 | 1 << 6);
    assert_eq!(queue.outstanding(), 0);
    // The device starts over too: a fresh ring is honest again.
    let mut device = Device::new(8);
    give(&mut queue, &device, 1);
    device.next_available();
    device.complete(1, 64);
    assert_eq!(collect(&mut queue, &device, PER_WAKE).0, Ok((1, false)));
}

#[test]
fn the_transport_resets_and_brings_the_device_up_again() {
    let queues = [
        Placed { desc: 0x1000, driver: 0x2000, device: 0x3000, size: 256 },
        Placed { desc: 0x4000, driver: 0x5000, device: 0x6000, size: 256 },
    ];
    let mut bar = Bar::with_queues(GOOD | feature::CSUM, &[256, 256]);
    let take = |offered| negotiate(Mark::Confined, offered);
    bring_up(&mut bar, take, &queues).unwrap();
    assert_eq!(status(&bar) & 4, 4);
    assert!(reset(&mut bar, || panic!("the fake resets at once")));
    assert_eq!(status(&bar), 0);
    assert!(!bar.enabled(0) && !bar.enabled(1), "a reset drops the queues");
    bring_up(&mut bar, take, &queues).unwrap();
    assert!(bar.enabled(0) && bar.enabled(1));
    // The features written back were the negotiated ones, not CSUM.
    assert_eq!(bar.read8(0x14) & 8, 8);
}

#[test]
fn a_reset_that_does_not_finish_is_given_up_on() {
    let mut bar = Bar::with_queues(GOOD, &[256, 256]);
    bring_up(&mut bar, |offered| negotiate(Mark::Confined, offered), &[]).unwrap();
    bar.never_reset();
    let mut looks = 0;
    assert!(!reset(&mut bar, || {
        looks += 1;
        looks == 10
    }));
    assert_ne!(status(&bar), 0);
}

#[test]
fn three_resets_a_minute_then_the_device_is_retired() {
    let mut resets = Resets::default();
    let s = 1_000_000_000;
    assert!(resets.allow(10 * s));
    assert!(resets.allow(20 * s));
    assert!(resets.allow(30 * s));
    assert!(!resets.allow(40 * s), "a fourth within 60 s");
    assert!(!resets.allow(69 * s));
    // The first has left the window.
    assert!(resets.allow(71 * s));
    assert_eq!(resets.total(), 4);
}

#[test]
fn a_tx_queue_that_holds_buffers_for_five_seconds_has_stalled() {
    let s = 1_000_000_000;
    let mut stall = Stall::default();
    assert!(!stall.stalled(0, true, false, true));
    assert!(!stall.stalled(4 * s, true, false, true));
    assert!(stall.stalled(5 * s, true, false, true));
    // Progress starts the clock again.
    assert!(!stall.stalled(6 * s, true, true, true));
    assert!(!stall.stalled(10 * s, true, false, true));
    assert!(stall.stalled(11 * s, true, false, true));
    // With the link down, or nothing held, nothing stalls.
    let mut stall = Stall::default();
    assert!(!stall.stalled(0, true, false, false));
    assert!(!stall.stalled(100 * s, true, false, false));
    assert!(!stall.stalled(200 * s, false, false, true));
}

#[test]
fn queue_sizes_are_checked() {
    assert!(Queue::new(0).is_none());
    assert!(Queue::new(3).is_none());
    assert!(Queue::new(512).is_none());
    assert_eq!(Queue::new(net::QUEUE).unwrap().size(), 256);
}
