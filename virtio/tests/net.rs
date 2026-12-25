//! virtio-net's feature choice, configuration and used-ring checks against a
//! fake device that writes whatever a test tells it to into a real split
//! queue layout (`docs/design-network.md` 4.2 to 4.7, stage N2).

use std::cell::RefCell;

use nacre_virtio::net::{
    self, bar_fits, bits, config, mac_word, Action, Backlog, Event, Wakes, MAX_BAR, STORM_WAKES,
    POLL_BACKOFF_MAX_NS, POLL_NS,
     drain, feature, is_net, negotiate, received, rx_batch, Config, Misuse, Queue,
    Attaches, Received, Refuse, Resets, RxSink, Stall, Used, UsedRing, Violation, ACCEPTED, BUFFER, HEADER,
    PER_WAKE,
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
    let written = bring_up(&mut bar, take, &queues).unwrap();
    // The caller learns the bits that were written, with no second read of
    // what the device offers.
    assert_eq!(written, GOOD);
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
fn eight_attaches_a_minute_then_the_ninth_is_refused() {
    let mut attaches = Attaches::default();
    let s = 1_000_000_000;
    for n in 0..8 {
        assert!(attaches.allow(n * s), "attach {n}");
    }
    assert!(!attaches.allow(10 * s), "a ninth within 60 s");
    assert!(!attaches.allow(59 * s));
    // The first two have left the window by 61 s: two more fit, not three.
    assert!(attaches.allow(61 * s));
    assert!(attaches.allow(61 * s));
    assert!(!attaches.allow(61 * s));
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

/// The stack's side of an RX wake: headers by id (default: a plain frame),
/// whether the completion ring has room, and what was done.
struct Sink {
    headers: std::collections::HashMap<u16, Option<[u8; HEADER]>>,
    room: bool,
    delivered: Vec<(u16, usize)>,
    runts: usize,
    republished: Vec<u16>,
}

impl Sink {
    fn new() -> Sink {
        Sink { headers: Default::default(), room: true, delivered: vec![], runts: 0, republished: vec![] }
    }
}

impl RxSink for Sink {
    fn header(&mut self, id: u16) -> Option<[u8; HEADER]> {
        self.headers.get(&id).copied().unwrap_or(Some([0; HEADER]))
    }

    fn frame(&mut self, used: Used, length: usize) -> bool {
        if self.room {
            self.delivered.push((used.id, length));
        }
        self.room
    }

    fn runt(&mut self) {
        self.runts += 1;
    }

    fn republish(&mut self, id: u16, _at: u16, _idx: u16) {
        self.republished.push(id);
    }
}

fn ids(map: [u64; 4]) -> Vec<u16> {
    bits(map).collect()
}

const FRAME: u32 = (HEADER + 60) as u32;

#[test]
fn a_violation_mid_batch_keeps_every_later_buffer_of_the_batch() {
    let mut device = Device::new(16);
    let mut queue = Queue::new(16).unwrap();
    for id in 0..6 {
        give(&mut queue, &device, id);
    }
    for id in 0..5u32 {
        device.complete(id, FRAME);
    }
    // Entry 2 carries a segmentation type that was never negotiated.
    let mut gso = [0u8; HEADER];
    gso[1] = 1;
    let mut sink = Sink::new();
    sink.headers.insert(2, Some(gso));
    let mut requeue = [0u64; 4];
    assert_eq!(rx_batch(&mut queue, &device, &mut requeue, &mut sink).unwrap_err(), Violation::Gso);
    // 0 and 1 went to the stack; 2, 3 and 4 were taken from the device and
    // must not be lost; 5 was never completed and is still the device's.
    assert_eq!(sink.delivered, vec![(0, 60), (1, 60)]);
    assert_eq!(ids(requeue), vec![2, 3, 4]);
    assert_eq!(ids(queue.reset_with(requeue)), vec![2, 3, 4, 5]);
}

#[test]
fn a_violation_in_the_ring_after_good_entries_still_delivers_them() {
    let mut device = Device::new(16);
    let mut queue = Queue::new(16).unwrap();
    for id in 0..3 {
        give(&mut queue, &device, id);
    }
    device.complete(0, FRAME);
    device.complete(1, FRAME);
    device.complete(1, FRAME); // a double completion
    let mut sink = Sink::new();
    let mut requeue = [0u64; 4];
    assert_eq!(rx_batch(&mut queue, &device, &mut requeue, &mut sink).unwrap_err(), Violation::NotOutstanding);
    assert_eq!(sink.delivered, vec![(0, 60), (1, 60)]);
    assert_eq!(requeue, [0; 4]);
    assert_eq!(ids(queue.reset_with(requeue)), vec![2]);
}

#[test]
fn a_frame_the_stack_has_no_room_for_goes_back_to_the_device() {
    let mut device = Device::new(16);
    let mut queue = Queue::new(16).unwrap();
    give(&mut queue, &device, 0);
    give(&mut queue, &device, 1);
    device.complete(0, FRAME);
    device.complete(1, (HEADER + 4) as u32); // a runt
    let mut sink = Sink::new();
    sink.room = false;
    let mut requeue = [0u64; 4];
    let rx = rx_batch(&mut queue, &device, &mut requeue, &mut sink).unwrap();
    assert!(rx.republished && !rx.more);
    assert!(sink.delivered.is_empty(), "nothing was delivered, so nothing counts as received");
    assert_eq!((sink.runts, sink.republished.clone()), (1, vec![0, 1]));
    assert_eq!(queue.outstanding(), 2, "both buffers are the device's again");
}

#[test]
fn a_pool_that_is_gone_passes_nothing_on() {
    let mut device = Device::new(16);
    let mut queue = Queue::new(16).unwrap();
    give(&mut queue, &device, 3);
    device.complete(3, FRAME);
    let mut sink = Sink::new();
    sink.headers.insert(3, None);
    let mut requeue = [0u64; 4];
    rx_batch(&mut queue, &device, &mut requeue, &mut sink).unwrap();
    assert!(sink.delivered.is_empty());
    assert_eq!(sink.republished, vec![3]);
}

fn flush_with_room(backlog: &mut Backlog, room: usize) -> (bool, Vec<Event>) {
    let mut posted = Vec::new();
    let empty = backlog.flush(|event| {
        if posted.len() == room {
            return false;
        }
        posted.push(event);
        true
    });
    (empty, posted)
}

#[test]
fn a_full_completion_ring_loses_nothing_of_the_backlog() {
    let mut backlog = Backlog::default();
    for id in [5, 6, 7] {
        backlog.tx_done(id);
    }
    // Asked for twice, said once: the state is what counts.
    backlog.link();
    backlog.link();
    let (empty, first) = flush_with_room(&mut backlog, 2);
    assert!(!empty);
    assert_eq!(first, vec![Event::TxDone(5), Event::TxDone(6)]);
    let (empty, rest) = flush_with_room(&mut backlog, 8);
    assert!(empty);
    assert_eq!(rest, vec![Event::TxDone(7), Event::Link]);
    assert_eq!(flush_with_room(&mut backlog, 8), (true, vec![]));
}

#[test]
fn gone_comes_last_and_survives_a_full_ring() {
    let mut backlog = Backlog::default();
    backlog.link();
    backlog.gone();
    assert_eq!(flush_with_room(&mut backlog, 0), (false, vec![]));
    assert_eq!(flush_with_room(&mut backlog, 8), (true, vec![Event::Link, Event::Gone]));
}

#[test]
fn wakes_that_get_nothing_done_fall_back_to_masked_polling_with_backoff() {
    let mut wakes = Wakes::default();
    // Wakes that did something are never a storm.
    for _ in 0..10 * STORM_WAKES {
        assert_eq!(wakes.observe(true, true), Action::Interrupts);
    }
    // Idle ticks without a wake are not a storm either.
    for _ in 0..10 * STORM_WAKES {
        assert_eq!(wakes.observe(false, false), Action::Interrupts);
    }
    for _ in 0..STORM_WAKES - 1 {
        assert_eq!(wakes.observe(true, false), Action::Interrupts);
    }
    assert_eq!(wakes.observe(true, false), Action::Masked(POLL_NS));
    assert!(wakes.polling());
    // Masked: the wait backs off while nothing happens.
    let mut last = POLL_NS;
    for _ in 0..20 {
        let Action::Masked(wait) = wakes.observe(false, false) else { panic!("still masked") };
        assert!(wait >= last && wait <= POLL_BACKOFF_MAX_NS);
        last = wait;
    }
    assert_eq!(last, POLL_BACKOFF_MAX_NS);
    // Progress brings the interrupt back, once, and the count starts again.
    assert_eq!(wakes.observe(false, true), Action::Unmask);
    assert!(!wakes.polling());
    assert_eq!(wakes.observe(true, false), Action::Interrupts);
}

#[test]
fn the_link_message_carries_the_validated_mac() {
    let word = mac_word(MAC);
    assert_eq!(word, 0x5634_1200_5452);
    assert_eq!(word.to_le_bytes()[..6], MAC);
    assert_eq!(word >> 48, 0);
}

#[test]
fn a_bar_over_128_mib_would_overlap_the_queue_windows() {
    assert_eq!(MAX_BAR, 128 << 20);
    assert!(bar_fits(MAX_BAR));
    assert!(bar_fits(16 << 10));
    assert!(!bar_fits(MAX_BAR + 4096));
    assert!(!bar_fits(0));
}

#[test]
fn a_tx_header_that_asks_for_an_offload_is_refused() {
    use nacre_virtio::net::{tx_header, HEADER};
    assert_eq!(tx_header(&[0; HEADER]), Ok(()));
    for at in 0..HEADER {
        for bit in 0..8 {
            let mut h = [0u8; HEADER];
            h[at] = 1 << bit;
            assert_eq!(tx_header(&h), Err(Misuse::Header), "byte {at} bit {bit}");
        }
    }
}

/// What `netserve` does with its passes: a storm of interrupts with nothing to
/// do reaches the mask, although each wake is followed by a second look before
/// the sleep; wakes with work between them never do.
#[test]
fn a_storm_is_masked_through_the_look_before_the_sleep() {
    use nacre_virtio::net::{Action, Passes, Wakes, STORM_WAKES};
    // How many wakes until the mask, when every `work`th wake finds work.
    let until_masked = |work: u32| {
        let (mut wakes, mut passes) = (Wakes::default(), Passes::default());
        (1..=1000u32).find(|&wake| {
            passes.woke();
            let mut busy = work != 0 && wake % work == 0;
            loop {
                if let Some(woke) = passes.pass(busy) {
                    let action = wakes.observe(woke, busy);
                    if !busy {
                        return matches!(action, Action::Masked(_));
                    }
                    busy = false;
                }
            }
        })
    };
    assert_eq!(until_masked(0), Some(STORM_WAKES));
    assert_eq!(until_masked(STORM_WAKES), None);
}
