//! `Requests` over a device that completes in any order, late, twice, never,
//! or with lies in the used ring.

use nacre_blk::*;

const QUEUE: u64 = 0x1000_0000;
const CLIENT: u64 = 0x2000_0000;
const PATIENCE: u64 = VIRTIO_PATIENCE_NS;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The request ends with this status byte.
    Status(u8),
    /// It is never completed.
    Drop,
    /// Its element is in the used ring twice.
    Twice,
    /// The element names this descriptor.
    Id(u32),
    /// The element says so many bytes were written.
    Length(u32),
    /// The used index moves, and is back when the driver looks again.
    Flicker,
    /// The used index goes this much too far.
    Jump(u16),
}

struct Device {
    rings: Virtqueue,
    size: u16,
    memory: Vec<u8>,
    clock: u64,
    /// What one request takes.
    each_ns: u64,
    tick: u64,
    random: u64,
    in_order: bool,
    taken: u16,
    used: u16,
    /// Head, kind, sector, bytes, place in the order they were posted.
    held: Vec<(u16, u32, u64, u32, usize)>,
    /// Kind, sector and bytes of all that were posted.
    posted: Vec<(u32, u64, u32)>,
    done: usize,
    deepest: usize,
    notified: usize,
    fault: Option<(usize, Fault)>,
    second: Option<(usize, Fault)>,
    resets: usize,
    /// Until the driver has looked at the index, nothing more completes.
    jumped: bool,
}

impl Device {
    fn new(size: u16, seed: u64) -> (Self, Requests) {
        let rings = virtqueue(size).unwrap();
        let device = Self {
            rings,
            size,
            memory: vec![0; 4096],
            clock: 7,
            each_ns: 1000,
            tick: 0,
            random: seed | 1,
            in_order: seed == 0,
            taken: 0,
            used: 0,
            held: Vec::new(),
            posted: Vec::new(),
            done: 0,
            deepest: 0,
            notified: 0,
            fault: None,
            second: None,
            resets: 0,
            jumped: false,
        };
        (device, Requests::new(rings, size, QUEUE).unwrap())
    }

    fn pick(&mut self, below: usize) -> usize {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random as usize % below
    }

    fn half(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.memory[at..at + 2].try_into().unwrap())
    }

    fn descriptor(&self, n: u16) -> (u64, u32, u16, u16) {
        assert!(n < self.size);
        let d = &self.memory[usize::from(n) * 16..][..16];
        let half = |at: usize| u16::from_le_bytes(d[at..at + 2].try_into().unwrap());
        (u64::from_le_bytes(d[..8].try_into().unwrap()), u32::from_le_bytes(d[8..12].try_into().unwrap()), half(12), half(14))
    }

    /// Walks the chain, and checks it as a device does.
    fn accept(&mut self, head: u16) {
        assert!(self.held.iter().all(|held| held.0 != head), "descriptor {head} was given twice");
        let (at, bytes, flags, next) = self.descriptor(head);
        assert_eq!((bytes, flags), (16, DESC_NEXT));
        let header = &self.memory[(at - QUEUE) as usize..][..16];
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..].try_into().unwrap());
        let (at, bytes, flags, next) = self.descriptor(next);
        let (at, bytes) = if kind == T_FLUSH {
            assert_eq!((bytes, flags), (1, DESC_WRITE));
            assert!(self.held.is_empty(), "a flush beside another request");
            (at, 0)
        } else {
            assert_eq!(at, CLIENT + sector * 512);
            assert_eq!(flags, DESC_NEXT | if kind == T_IN { DESC_WRITE } else { 0 });
            let (status, one, flags, _) = self.descriptor(next);
            assert_eq!((one, flags), (1, DESC_WRITE));
            (status, bytes)
        };
        assert_eq!(self.memory[(at - QUEUE) as usize], 0xff, "an old status byte");
        assert!(self.held.iter().all(|held| held.1 != T_FLUSH), "a request beside a flush");
        self.held.push((head, kind, sector, bytes, self.posted.len()));
        self.posted.push((kind, sector, bytes));
        self.deepest = self.deepest.max(self.held.len());
    }

    fn status_at(&self, head: u16) -> usize {
        let mut d = self.descriptor(head);
        while d.2 & DESC_NEXT != 0 {
            d = self.descriptor(d.3);
        }
        (d.0 - QUEUE) as usize
    }

    fn element(&mut self, id: u32, bytes: u32) {
        let at = self.rings.device as usize + 4 + 8 * usize::from(self.used % self.size);
        self.memory[at..at + 4].copy_from_slice(&id.to_le_bytes());
        self.memory[at + 4..at + 8].copy_from_slice(&bytes.to_le_bytes());
        self.used = self.used.wrapping_add(1);
        self.publish_used(self.used);
    }

    fn publish_used(&mut self, index: u16) {
        let at = self.rings.device as usize + 2;
        self.memory[at..at + 2].copy_from_slice(&index.to_le_bytes());
    }

    /// Completes one of those held. False: none can be.
    fn complete(&mut self) -> bool {
        let dropped = |held: &(u16, u32, u64, u32, usize)| [self.fault, self.second].contains(&Some((held.4, Fault::Drop)));
        let able: Vec<usize> = (0..self.held.len()).filter(|i| !dropped(&self.held[*i])).collect();
        if able.is_empty() {
            return false;
        }
        let which = if self.in_order { 0 } else { self.pick(able.len()) };
        let (head, kind, _, bytes, place) = self.held.remove(able[which]);
        self.clock += self.each_ns;
        self.done += 1;
        let status = self.status_at(head);
        self.memory[status] = S_OK;
        let written = 1 + if kind == T_IN { bytes } else { 0 };
        match [self.fault, self.second].into_iter().flatten().find(|(at, _)| *at == place).map(|(_, fault)| fault) {
            Some(Fault::Status(byte)) => {
                self.memory[status] = byte;
                self.element(u32::from(head), written);
            }
            Some(Fault::Twice) => {
                self.element(u32::from(head), written);
                self.element(u32::from(head), written);
            }
            Some(Fault::Id(id)) => self.element(id, written),
            Some(Fault::Length(bytes)) => self.element(u32::from(head), bytes),
            Some(Fault::Jump(by)) => {
                self.element(u32::from(head), written);
                self.publish_used(self.used.wrapping_add(by));
                self.jumped = true;
            }
            Some(Fault::Drop | Fault::Flicker) => unreachable!(),
            None => self.element(u32::from(head), written),
        }
        true
    }
}

impl Lane for Device {
    fn write(&mut self, at: usize, bytes: &[u8]) {
        assert_eq!(self.resets, 0, "a write to the queue of a retired device");
        // Nothing of a request the device holds is touched.
        let parts = queue_parts(self.rings, depth_of(self.size).unwrap()).unwrap();
        for (head, ..) in &self.held {
            let slot = usize::from(*head) / 3;
            for (from, length) in [(48 * slot, 48), (parts.header_at + 16 * slot, 16), (parts.status_at + slot, 1)] {
                assert!(at + bytes.len() <= from || from + length <= at, "slot {slot} is in flight");
            }
        }
        assert!(at + bytes.len() <= parts.end);
        self.memory[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn read8(&mut self, at: usize) -> u8 {
        self.memory[at]
    }

    fn read16(&mut self, at: usize) -> u16 {
        self.half(at)
    }

    fn read32(&mut self, at: usize) -> u32 {
        u32::from_le_bytes(self.memory[at..at + 4].try_into().unwrap())
    }

    fn publish(&mut self, at: usize, index: u16) {
        assert_eq!(self.resets, 0, "a notify of a retired device");
        assert_eq!(at, self.rings.driver as usize + 2);
        assert_ne!(index, self.taken, "a notify for nothing");
        self.notified += 1;
        while self.taken != index {
            let head = self.half(self.rings.driver as usize + 4 + 2 * usize::from(self.taken % self.size));
            self.accept(head);
            self.taken = self.taken.wrapping_add(1);
        }
    }

    fn wait(&mut self, at: usize, seen: u16, deadline: u64) -> bool {
        assert_eq!(at, self.rings.device as usize + 2);
        // One, or a few at once.
        let more = if self.in_order { 0 } else { self.pick(4) };
        self.jumped = false;
        if self.fault == Some((0, Fault::Flicker)) {
            self.clock += 1000;
            assert!(self.clock < DRIVER_CALL_WAIT_NS, "waits without end");
            return true;
        }
        for _ in 0..=more {
            if self.jumped || self.clock + self.each_ns > deadline || !self.complete() {
                break;
            }
        }
        if self.half(at) == seen {
            self.clock = self.clock.max(deadline);
        }
        self.half(at) != seen
    }

    fn now(&mut self) -> u64 {
        self.clock += self.tick;
        self.clock
    }

    fn retire(&mut self) {
        self.resets += 1;
        self.held.clear();
    }
}

fn requests(kind: u32, count: usize) -> Vec<Request> {
    let one = |i: u64| Request {
        kind,
        sector: i * 64,
        data: Some((CLIENT + i * 64 * 512, 4096 * (1 + i as u32 % 8))),
        device_writes: kind == T_IN,
    };
    (0..count as u64).map(one).collect()
}

const FLUSH_REQUEST: Request = Request { kind: T_FLUSH, sector: 0, data: None, device_writes: false };

#[test]
fn depths_and_queues_that_hold_no_request() {
    for (size, depth) in [(1, None), (2, None), (4, Some(1)), (8, Some(2)), (16, Some(5)), (32, Some(10)), (64, Some(16)), (128, Some(16))] {
        assert_eq!(depth_of(size), depth);
        assert_eq!(Requests::new(virtqueue(size).unwrap(), size, QUEUE).map(|r| r.depth()), depth);
    }
    assert!(Requests::new(virtqueue(64).unwrap(), 64, u64::MAX - 100).is_none());
    // Beside the identity they fit in the queue's one page.
    assert!(queue_parts(virtqueue(QUEUE_WANT).unwrap(), DEPTH_WANT).unwrap().end + ID_BYTES <= 4096);
}

#[test]
fn every_request_goes_out_once_in_any_order_and_a_flush_follows_them_all() {
    for size in [4, 8, 16, 64] {
        for seed in 0..40 {
            let (mut device, mut queue) = Device::new(size, seed);
            let mut expected = Vec::new();
            // Enough for the 16-bit indices to come round.
            let rounds = if seed == 1 { 1200 } else { 6 };
            for round in 0..rounds {
                let wanted = requests(if round % 3 == 0 { T_IN } else { T_OUT }, [64, 1, 7, 20][round % 4]);
                assert_eq!(queue.run(&mut device, &wanted), Ok(wanted.len()));
                assert!(device.held.is_empty(), "answered with a request in flight");
                assert_eq!(queue.run(&mut device, &[FLUSH_REQUEST]), Ok(1));
                expected.extend(wanted.iter().map(|r| (r.kind, r.sector, r.data.unwrap().1)));
                expected.push((T_FLUSH, 0, 0));
            }
            assert_eq!(device.posted, expected);
            assert_eq!(device.deepest, queue.depth());
            assert_eq!(device.resets, 0);
        }
    }
    let (mut device, mut queue) = Device::new(64, 0);
    assert_eq!(queue.run(&mut device, &requests(T_OUT, 16)), Ok(16));
    assert_eq!(device.notified, 1, "one notify for a wave");
    assert_eq!(queue.run(&mut device, &[]), Ok(0));
    assert_eq!(device.notified, 1);
}

#[test]
fn a_failed_request_ends_the_call_once_the_others_are_done() {
    for seed in 0..60 {
        for (at, kind) in [(0, T_OUT), (5, T_OUT), (5, T_IN), (30, T_IN)] {
            let (mut device, mut queue) = Device::new(64, seed);
            device.fault = Some((at, Fault::Status(S_IOERR)));
            let failed = queue.run(&mut device, &requests(kind, 64));
            assert_eq!(failed, Err(Failed { index: at, why: Why::Status(S_IOERR) }));
            assert!(device.held.is_empty() && device.done == device.posted.len());
            if seed == 0 {
                // In order: nothing was begun after the failure was seen.
                assert_eq!(device.posted.len(), (at + DEPTH_WANT).min(64));
            }
            assert_eq!(device.resets, 0);
            device.fault = None;
            assert_eq!(queue.run(&mut device, &[FLUSH_REQUEST]), Ok(1));
        }
    }
}

#[test]
fn a_read_that_came_short_is_not_a_success() {
    let (mut device, mut queue) = Device::new(64, 3);
    device.fault = Some((4, Fault::Length(4096)));
    // The fifth is 20 KiB.
    assert_eq!(queue.run(&mut device, &requests(T_IN, 9)), Err(Failed { index: 4, why: Why::Short }));
    // All of the data, without the status byte counted: enough.
    let (mut device, mut queue) = Device::new(64, 3);
    device.fault = Some((4, Fault::Length(5 * 4096)));
    assert_eq!(queue.run(&mut device, &requests(T_IN, 9)), Ok(9));
    // Of a write the device writes the status alone; some count nothing.
    let (mut device, mut queue) = Device::new(64, 3);
    device.fault = Some((4, Fault::Length(0)));
    assert_eq!(queue.run(&mut device, &requests(T_OUT, 9)), Ok(9));
    // And kvmtool what went to the disk.
    let (mut device, mut queue) = Device::new(64, 3);
    device.fault = Some((4, Fault::Length(5 * 4096)));
    assert_eq!(queue.run(&mut device, &requests(T_OUT, 9)), Ok(9));
    // Of a read, more than there was room for is a lie.
    for bytes in [5 * 4096 + 2, u32::MAX] {
        let (mut device, mut queue) = Device::new(64, 0);
        device.fault = Some((4, Fault::Length(bytes)));
        assert_eq!(queue.run(&mut device, &requests(T_IN, 9)), Err(Failed { index: 4, why: Why::Gone }));
        assert_eq!(device.resets, 1);
    }
}

#[test]
fn an_index_that_moves_and_moves_back_is_not_progress() {
    let (mut device, mut queue) = Device::new(64, 0);
    device.fault = Some((0, Fault::Flicker));
    assert_eq!(queue.run(&mut device, &requests(T_OUT, 3)), Err(Failed { index: 0, why: Why::Gone }));
    assert_eq!(device.resets, 1);
}

#[test]
fn a_device_that_loses_a_request_or_lies_is_retired_before_the_answer() {
    let faults = [
        Fault::Drop,
        Fault::Twice,
        // The middle of another chain and of its own, a free slot, past the
        // slots, past the queue.
        Fault::Id(1),
        Fault::Id(25),
        Fault::Id(26),
        Fault::Id(45),
        Fault::Id(48),
        Fault::Id(64),
        Fault::Id(u32::MAX),
        // "Done", with the status byte as the driver left it.
        Fault::Status(0xff),
        Fault::Jump(1),
        Fault::Jump(40),
        Fault::Jump(0x8000),
    ];
    for fault in faults {
        for seed in 0..60 {
            let (mut device, mut queue) = Device::new(64, seed);
            // Nine at once: the last slots stay free.
            device.fault = Some((8, fault));
            let failed = queue.run(&mut device, &requests(T_OUT, 9)).expect_err(&format!("{fault:?}, seed {seed}"));
            assert_eq!(failed.why, Why::Gone, "{fault:?}, seed {seed}");
            assert!(failed.index <= 8);
            assert_eq!(device.resets, 1);
            let posted = device.posted.len();
            assert_eq!(queue.run(&mut device, &[FLUSH_REQUEST]), Err(Failed { index: 0, why: Why::Gone }));
            assert_eq!((device.posted.len(), device.resets), (posted, 1));
        }
    }
}

#[test]
fn all_before_the_index_of_a_retired_device_were_done() {
    for seed in 1..200 {
        let (mut device, mut queue) = Device::new(64, seed);
        device.fault = Some((20, Fault::Drop));
        // Everything else completes, so the lost one is the first in doubt.
        assert_eq!(queue.run(&mut device, &requests(T_OUT, 24)), Err(Failed { index: 20, why: Why::Gone }));
        assert_eq!(device.done, 23);
    }
}

#[test]
fn of_two_that_fail_the_first_of_the_call_is_named() {
    for seed in 0..60 {
        for (first, second) in [(3, 11), (11, 3)] {
            let (mut device, mut queue) = Device::new(64, seed);
            device.fault = Some((first, Fault::Status(S_IOERR)));
            device.second = Some((second, Fault::Status(S_IOERR)));
            assert_eq!(queue.run(&mut device, &requests(T_OUT, 16)), Err(Failed { index: 3, why: Why::Status(S_IOERR) }));
            // One fails and one never ends: the device is gone, from the first.
            for (failed, lost) in [(3, 11), (11, 3)] {
                let (mut device, mut queue) = Device::new(64, seed);
                device.fault = Some((failed, Fault::Status(S_IOERR)));
                device.second = Some((lost, Fault::Drop));
                assert_eq!(queue.run(&mut device, &requests(T_OUT, 16)), Err(Failed { index: 3, why: Why::Gone }));
                assert_eq!((device.done, device.resets), (15, 1));
            }
        }
    }
}

#[test]
fn a_request_that_cannot_be_posted_sends_none_of_the_call() {
    for at in [0, 3, 63] {
        for data in [(CLIENT, 0), (u64::MAX - 4000, 4096), (CLIENT, u32::MAX)] {
            let (mut device, mut queue) = Device::new(64, 1);
            let mut wanted = requests(T_OUT, 64);
            wanted[at].data = Some(data);
            assert_eq!(queue.run(&mut device, &wanted), Err(Failed { index: at, why: Why::Invalid }));
            assert!(device.posted.is_empty() && device.resets == 0);
        }
    }
}

#[test]
fn patience_is_for_the_next_completion_and_the_call_stays_bounded() {
    // One at a time, each almost as slow as may be: a device that was good
    // enough with one request in flight is with sixteen.
    let (mut device, mut queue) = Device::new(64, 0);
    device.each_ns = PATIENCE - 1000;
    let (mut from, wanted) = (0, requests(T_OUT, 64));
    while from < wanted.len() {
        let began = device.clock;
        let done = queue.run(&mut device, &wanted[from..]).unwrap();
        assert!(done > 0 && device.held.is_empty());
        from += done;
        assert_eq!(device.posted.len(), from);
        let took = device.clock - began;
        assert!(took + VIRTIO_RETIRE_PATIENCE_NS < DRIVER_CALL_WAIT_NS, "{took}");
        assert!(from == wanted.len() || took > VECTOR_BUDGET_NS);
    }
    assert_eq!(device.resets, 0);
    // And one that is slower is not.
    let (mut device, mut queue) = Device::new(64, 0);
    device.each_ns = PATIENCE + 1000;
    assert_eq!(queue.run(&mut device, &wanted), Err(Failed { index: 0, why: Why::Gone }));
    assert!(device.clock < PATIENCE + 1000);
    // The first is begun however late it is.
    let (mut device, mut queue) = Device::new(4, 0);
    device.tick = VECTOR_BUDGET_NS + 1;
    device.each_ns = 0;
    assert_eq!(queue.run(&mut device, &wanted), Ok(1));
}

#[test]
fn a_flush_may_take_longer_than_any_other_request() {
    let (mut device, mut queue) = Device::new(64, 0);
    device.each_ns = 2 * PATIENCE;
    assert_eq!(queue.run(&mut device, &[FLUSH_REQUEST]), Ok(1));
    assert_eq!(device.resets, 0);
    // Not for ever.
    device.each_ns = VIRTIO_FLUSH_PATIENCE_NS + 1000;
    let began = device.clock;
    assert_eq!(queue.run(&mut device, &[FLUSH_REQUEST]), Err(Failed { index: 0, why: Why::Gone }));
    assert!(device.clock - began + VIRTIO_RETIRE_PATIENCE_NS < DRIVER_CALL_WAIT_NS);
    assert_eq!(device.resets, 1);
}

/// Every status that is not `S_OK`, those of the specification and others, and a
/// request that never ends.
#[test]
fn every_failed_write_and_flush_leaves_doubt_and_nothing_else_does() {
    let faults = [S_IOERR, 2, 3, 0x7f, 0xfe].map(Fault::Status).into_iter().chain([Fault::Drop]);
    for fault in faults {
        for (kind, changes) in [(T_IN, false), (T_OUT, true)] {
            for at in [0, 5, 15] {
                let (mut device, mut queue) = Device::new(64, 1);
                device.fault = Some((at, fault));
                assert!(queue.run(&mut device, &requests(kind, 16)).is_err());
                assert_eq!(queue.in_doubt(), changes, "kind {kind}, {fault:?} at {at}");
                // What succeeds later, or is not posted any more, changes nothing.
                device.fault = None;
                let _ = queue.run(&mut device, &[FLUSH_REQUEST]);
                assert_eq!(queue.in_doubt(), changes, "kind {kind}, {fault:?} at {at}");
            }
        }
        let (mut device, mut queue) = Device::new(64, 1);
        device.fault = Some((0, fault));
        assert!(queue.run(&mut device, &[FLUSH_REQUEST]).is_err());
        assert!(queue.in_doubt(), "a flush, {fault:?}");
        // Nor does a read that fails later, or under which the device is retired,
        // take back what a write left.
        if fault != Fault::Drop {
            for later in [fault, Fault::Drop] {
                let (mut device, mut queue) = Device::new(64, 1);
                device.fault = Some((0, fault));
                assert!(queue.run(&mut device, &requests(T_OUT, 1)).is_err());
                device.fault = Some((device.posted.len(), later));
                assert!(queue.run(&mut device, &requests(T_IN, 1)).is_err());
                assert_eq!(device.posted.len(), 2);
                assert!(queue.in_doubt(), "a write, {fault:?}, then a read, {later:?}");
            }
        }
    }
    let (mut device, mut queue) = Device::new(64, 1);
    let bad = Request { data: Some((CLIENT, 0)), ..requests(T_OUT, 1)[0] };
    assert!(queue.run(&mut device, &[bad]).is_err());
    assert_eq!(queue.run(&mut device, &requests(T_OUT, 16)), Ok(16));
    assert_eq!(queue.run(&mut device, &[FLUSH_REQUEST]), Ok(1));
    assert!(!queue.in_doubt());
}

/// Each failed write of a call moves the count, the named one or not, and so
/// does a second failure after a first.
#[test]
fn every_failed_write_of_a_batch_is_counted() {
    for seed in 0..60 {
        let (mut device, mut queue) = Device::new(64, seed);
        for round in 1..=2u64 {
            let posted = device.posted.len();
            device.fault = Some((posted, Fault::Status(S_UNSUPP)));
            device.second = Some((posted + 7, Fault::Status(S_IOERR)));
            let failed = queue.run(&mut device, &requests(T_OUT, 16));
            assert_eq!(failed, Err(Failed { index: 0, why: Why::Status(S_UNSUPP) }));
            assert_eq!(queue.doubts(), 2 * round);
        }
    }
}

/// No status a device gives a write or a flush is one a client takes for a
/// replaced driver.
#[test]
fn a_status_the_device_gave_a_write_or_a_flush_is_its_failure() {
    for status in [S_IOERR, 3, 7, 0x80] {
        assert_eq!(Why::Status(status).status(true), Status::Medium(0), "{status}");
    }
    assert_eq!(Why::Status(3).status(false), Status::Invalid);
    // Of a read only the device's word for it is a block that does not read.
    assert_eq!(Why::Status(1).status(false), Status::Medium(0));
    assert_eq!(Why::Short.status(false), Status::Failed);
    assert_eq!(Why::Short.status(true), Status::Medium(0));
    for changes in [false, true] {
        assert_eq!(Why::Status(S_UNSUPP).status(changes), Status::Unsupported);
        assert_eq!(Why::Invalid.status(changes), Status::Invalid);
        assert_eq!(Why::Gone.status(changes), Status::Gone);
    }
}
