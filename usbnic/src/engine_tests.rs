//! The engine of `usbnet` against the fake adapter, a session that only notes
//! what is posted, and a stack of a few buffers.

use nacre_usb::request::Setup;
use nacre_virtio::net::{BUFFER, Event, HEADER, Misuse};
use std::boxed::Box;
use std::collections::{BTreeMap, VecDeque};
use std::vec;
use std::vec::Vec;

use crate::engine::{
    Bounded, Buffers, ECM_SENDS, End, Engine, How, Io, LINK_EVERY_NS, NOTICES, Notice, Post, RECEIVE_SLOTS,
    SLOT_BYTES, START_NS, Stack, start,
};
use crate::ax_tests::{ax, device_block};
use crate::fake::{CLEAR, ECM, Fake, NCM, Shape};
use crate::{Adapter, Error, FRAME_MAX, Pipe, PipeError, Target, ncm};

const POOL: usize = 256 * BUFFER;

pub(crate) struct Session {
    pub(crate) fake: Fake,
    /// Posted and not answered, in order.
    out: Vec<(u64, Post)>,
    /// Answered in the session's ring and not taken yet.
    answers: VecDeque<(u64, How, usize)>,
    tag: u64,
    /// What the pool the controller writes holds.
    slots: Vec<Vec<u8>>,
    packet: Vec<u8>,
    sent: Vec<Vec<u8>>,
    gone: bool,
}

impl Pipe for Session {
    fn control(&mut self, setup: Setup, data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        assert!(self.out.is_empty(), "a control request beside transfers");
        self.fake.control(setup, data, timeout_ns)
    }
    fn clear_halt(&mut self, endpoint: u8, timeout_ns: u64) -> Result<(), PipeError> {
        self.fake.clear_halt(endpoint, timeout_ns)
    }
    fn now_ns(&mut self) -> u64 {
        self.fake.now_ns()
    }
}

impl Io for Session {
    fn post(&mut self, post: Post) -> Option<u64> {
        if self.gone {
            return None;
        }
        self.tag += 1;
        self.out.push((self.tag, post));
        assert!(self.out.len() <= 15, "{:?}", self.out);
        Some(self.tag)
    }
    fn received(&mut self, slot: usize, into: &mut [u8]) {
        into.copy_from_slice(&self.slots[slot][..into.len()]);
    }
    fn notified(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.packet[..into.len()]);
    }
    fn fill(&mut self, _slot: usize, bytes: &[u8]) {
        self.sent.push(bytes.to_vec());
    }
    fn answer(&mut self) -> Option<(u64, How, usize)> {
        self.answers.pop_front()
    }
    fn gone(&self) -> bool {
        self.gone
    }
}

#[derive(Default)]
struct Net {
    /// RX buffer and what was put into it.
    got: Vec<(u16, Vec<u8>)>,
    /// TX buffers' frames.
    frames: BTreeMap<u16, Vec<u8>>,
    full: bool,
}

impl Stack for Net {
    fn frame(&mut self, id: u16, into: &mut [u8]) -> bool {
        into.copy_from_slice(&self.frames[&id]);
        true
    }
    fn deliver(&mut self, id: u16, frame: &[u8]) -> bool {
        if !self.full {
            self.got.push((id, frame.to_vec()));
        }
        !self.full
    }
}

struct Rig {
    engine: Engine<'static, Bounded<Session>>,
    net: Net,
}

fn adapter(shape: Shape) -> Adapter<Bounded<Session>> {
    adapter_of(Fake::new(shape), 1)
}

fn adapter_of(fake: Fake, configuration: u8) -> Adapter<Bounded<Session>> {
    let speed = fake.speed;
    let session = Session {
        fake,
        out: Vec::new(),
        answers: VecDeque::new(),
        tag: 0,
        slots: vec![vec![0; SLOT_BYTES]; RECEIVE_SLOTS],
        packet: Vec::new(),
        sent: Vec::new(),
        gone: false,
    };
    let target = Target {
        interface: 0,
        configuration,
        speed,
    };
    Adapter::new(Bounded::new(session), target)
}

fn rig(shape: Shape) -> Rig {
    running(adapter(shape))
}

/// The adapter of `ax_tests`, which is in its configuration of value 2.
fn ax_rig() -> Rig {
    running(adapter_of(ax(), 2))
}

fn running(mut adapter: Adapter<Bounded<Session>>) -> Rig {
    start(&mut adapter, &mut [0; 4096]).expect("starts");
    let mut engine = Engine::new(adapter, Box::leak(Box::new(Buffers::new()))).expect("started");
    engine.begin().expect("posted");
    engine.attach().expect("attached");
    Rig {
        engine,
        net: Net::default(),
    }
}

fn frame(n: usize, fill: u8) -> Vec<u8> {
    vec![fill; n]
}

/// An interrupt transfer's bytes: the link of interface 0.
fn link(up: bool) -> Vec<u8> {
    vec![0xa1, 0, u8::from(up), 0, 0, 0, 0, 0]
}

impl Rig {
    fn session(&mut self) -> &mut Session {
        &mut self.engine.adapter().pipe().pipe
    }

    fn pump(&mut self) {
        while self.engine.pump(&mut self.net).expect("runs") {}
    }

    /// Answers the oldest request that `wanted` takes.
    fn answer(&mut self, wanted: impl Fn(&Post) -> bool, how: How, bytes: usize) -> Result<Post, End> {
        let out = &mut self.session().out;
        let at = out.iter().position(|(_, p)| wanted(p)).expect("posted");
        let (tag, post) = out.remove(at);
        self.engine.done(tag, how, bytes)?;
        Ok(post)
    }

    /// The oldest receive's answer, with `bytes`, comes into the ring.
    fn complete(&mut self, bytes: &[u8]) {
        let session = self.session();
        let at = session.out.iter().position(|(_, p)| receives(p)).expect("a receive is posted");
        let (tag, post) = session.out.remove(at);
        let Post::Receive { slot, .. } = post else { unreachable!() };
        session.slots[slot][..bytes.len()].copy_from_slice(bytes);
        session.answers.push_back((tag, How::Ok, bytes.len()));
    }

    /// The oldest receive brings `bytes`.
    fn arrive(&mut self, bytes: &[u8]) {
        let out = &self.session().out;
        let slot = out.iter().find_map(|(_, p)| match p {
            Post::Receive { slot, .. } => Some(*slot),
            _ => None,
        });
        let slot = slot.expect("a receive is posted");
        self.session().slots[slot][..bytes.len()].copy_from_slice(bytes);
        self.answer(receives, How::Ok, bytes.len()).expect("taken");
    }

    fn notify(&mut self, packet: Vec<u8>) {
        let n = packet.len();
        self.session().packet = packet;
        self.answer(|p| matches!(p, Post::Interrupt { .. }), How::Ok, n)
            .expect("taken");
    }

    fn rx_post(&mut self, id: u16) {
        let offset = u64::from(id) * BUFFER as u64;
        assert_eq!(self.engine.rx_post(POOL, 0, offset, BUFFER as u32), Ok(id));
    }

    fn send(&mut self, id: u16, bytes: Vec<u8>) {
        let offset = u64::from(id) * BUFFER as u64;
        let length = (HEADER + bytes.len()) as u32;
        self.net.frames.insert(id, bytes);
        assert_eq!(self.engine.send(POOL, 1, offset, length), Ok(id));
    }

    fn paid(&mut self) -> Vec<u16> {
        let mut out = Vec::new();
        self.engine.backlog().flush(|event| {
            if let Event::TxDone(id) = event {
                out.push(id);
            }
            true
        });
        out
    }

    fn count(&mut self, wanted: impl Fn(&Post) -> bool) -> usize {
        self.session().out.iter().filter(|(_, p)| wanted(p)).count()
    }
}

fn receives(p: &Post) -> bool {
    matches!(p, Post::Receive { .. })
}

fn sends(p: &Post) -> bool {
    matches!(p, Post::Send { .. })
}

#[test]
fn every_slot_and_the_interrupt_endpoint_are_posted() {
    for (shape, length) in [(ECM, 2048), (NCM, ncm::BLOCK_MAX)] {
        let mut rig = rig(shape);
        let out = rig.session().out.clone();
        assert_eq!(out.len(), RECEIVE_SLOTS + 1);
        assert!(matches!(out[0].1, Post::Interrupt { length: 16, .. }));
        for (n, (_, post)) in out[1..].iter().enumerate() {
            assert_eq!(
                *post,
                Post::Receive {
                    endpoint: 0x82,
                    slot: n,
                    length
                }
            );
        }
    }
}

#[test]
fn a_frame_waits_for_a_buffer_and_its_slot_with_it() {
    let mut rig = rig(ECM);
    rig.arrive(&frame(60, 1));
    rig.arrive(&frame(61, 2));
    rig.pump();
    assert!(rig.net.got.is_empty());
    assert_eq!(rig.count(receives), RECEIVE_SLOTS - 2);
    rig.rx_post(5);
    rig.pump();
    assert_eq!(rig.net.got, [(5, frame(60, 1))]);
    assert_eq!(rig.count(receives), RECEIVE_SLOTS - 1);
    rig.rx_post(3);
    rig.rx_post(4);
    rig.pump();
    assert_eq!(rig.net.got[1], (3, frame(61, 2)));
    assert_eq!(rig.count(receives), RECEIVE_SLOTS);
    // The buffer not used is still held; the ones delivered can come again.
    assert_eq!(rig.engine.rx_post(POOL, 0, 4 * BUFFER as u64, BUFFER as u32), Err(Misuse::Held));
    rig.rx_post(5);
}

#[test]
fn the_frames_of_a_block_take_a_buffer_each() {
    let mut rig = rig(NCM);
    let mut block = vec![0; ncm::BLOCK_MAX];
    let with = ncm::Parameters::parse(&rig.session().fake.parameters.clone()).unwrap();
    let mut builder = ncm::Builder::new(&mut block, with).unwrap();
    for n in 0..3 {
        builder.push(&frame(100 + n, n as u8 + 1));
    }
    let length = builder.finish(0, 512).unwrap();
    for id in 0..2 {
        rig.rx_post(id);
    }
    rig.arrive(&block[..length]);
    rig.pump();
    assert_eq!(rig.net.got.len(), 2);
    assert_eq!(rig.count(receives), RECEIVE_SLOTS - 1);
    rig.rx_post(2);
    rig.pump();
    assert_eq!(rig.net.got[2], (2, frame(102, 3)));
    assert_eq!(rig.count(receives), RECEIVE_SLOTS);
}

#[test]
fn ecm_sends_in_three_slots_each_with_its_packet_of_no_bytes() {
    let mut rig = rig(ECM);
    for id in 0..6 {
        rig.send(id, frame(512, id as u8));
    }
    rig.pump();
    // Copied into a slot: `net`'s again.
    assert_eq!(rig.paid(), [0, 1, 2]);
    assert_eq!(rig.count(sends), 2 * ECM_SENDS);
    assert_eq!(rig.session().out.len(), 14);
    assert_eq!(rig.session().sent, [frame(512, 0), frame(512, 1), frame(512, 2)]);
    // The slot is free when both its transfers are answered.
    rig.answer(sends, How::Ok, 512).unwrap();
    rig.pump();
    assert!(rig.paid().is_empty());
    rig.answer(sends, How::Ok, 0).unwrap();
    rig.pump();
    assert_eq!(rig.paid(), [3]);
}

#[test]
fn ncm_puts_what_waits_into_one_block() {
    let mut rig = rig(NCM);
    for id in 0..3 {
        rig.send(id, frame(200, id as u8));
    }
    rig.pump();
    assert_eq!(rig.paid(), [0, 1, 2]);
    assert_eq!(rig.count(sends), 1);
    let block = rig.session().sent[0].clone();
    let frames: Vec<_> = ncm::datagrams(&block).map(|d| d.to_vec()).collect();
    assert_eq!(frames, [frame(200, 0), frame(200, 1), frame(200, 2)]);
}

#[test]
fn what_net_may_not_post() {
    let mut rig = rig(ECM);
    let b = BUFFER as u64;
    let engine = &mut rig.engine;
    assert_eq!(engine.rx_post(POOL, 0, 1, BUFFER as u32), Err(Misuse::Offset));
    assert_eq!(engine.rx_post(POOL, 0, 256 * b, BUFFER as u32), Err(Misuse::Offset));
    assert_eq!(engine.rx_post(4 * BUFFER, 0, 4 * b, BUFFER as u32), Err(Misuse::Offset));
    assert_eq!(engine.rx_post(POOL, 1, 0, BUFFER as u32), Err(Misuse::Offset));
    assert_eq!(engine.rx_post(POOL, 0, 0, 2047), Err(Misuse::Length));
    for length in [0, 11, 25, (HEADER + FRAME_MAX) as u32 + 1, u32::MAX] {
        assert_eq!(engine.send(POOL, 1, 0, length), Err(Misuse::Length));
    }
    assert_eq!(engine.send(POOL, 0, 0, 100), Err(Misuse::Offset));
    assert_eq!(engine.send(POOL, 1, 0, 100), Ok(0));
    assert_eq!(engine.send(POOL, 1, 0, 100), Err(Misuse::Held));
}

#[test]
fn a_stall_cancels_one_endpoint_after_another_and_recovers() {
    let mut rig = rig(ECM);
    rig.send(0, frame(100, 1));
    rig.pump();
    rig.session().fake.take_log();
    let cancels = |p: &Post| matches!(p, Post::Cancel { .. });
    rig.answer(sends, How::Failed, 0).unwrap();
    for endpoint in [0x81, 0x82, 0x03] {
        let out = rig.session().out.clone();
        assert_eq!(out.iter().filter(|(_, p)| cancels(p)).count(), 1, "{out:?}");
        assert_eq!(out.last().unwrap().1, Post::Cancel { endpoint });
        // The controller answers what was on the endpoint, then the cancel;
        // nothing is posted again meanwhile.
        if endpoint == 0x81 {
            rig.answer(|p| matches!(p, Post::Interrupt { .. }), How::Cut, 0).unwrap();
        }
        if endpoint == 0x82 {
            for _ in 0..RECEIVE_SLOTS {
                rig.answer(receives, How::Cut, 0).unwrap();
            }
        }
        assert!(rig.session().fake.log.is_empty());
        rig.answer(cancels, How::Ok, 0).unwrap();
    }
    let cleared: Vec<u16> = rig.session().fake.take_log().iter().filter(|e| e.0 == CLEAR).map(|e| e.2).collect();
    assert_eq!(cleared, [0x81, 0x82, 0x03]);
    assert_eq!(rig.count(receives), RECEIVE_SLOTS);
    assert_eq!(rig.engine.notice(), Some(Notice::Recovered));
}

/// Fails a receive and answers everything until the engine runs again.
fn recover(rig: &mut Rig, moved: usize) -> Result<(), End> {
    rig.answer(receives, How::Failed, moved)?;
    loop {
        let out = rig.session().out.clone();
        if !out.iter().any(|(_, p)| matches!(p, Post::Cancel { .. })) {
            return Ok(());
        }
        for (_, post) in out {
            rig.answer(|p| *p == post, if matches!(post, Post::Cancel { .. }) { How::Ok } else { How::Cut }, 0)?;
        }
    }
}

#[test]
fn an_adapter_that_keeps_failing_is_given_up() {
    let mut rig = rig(ECM);
    for _ in 0..3 {
        recover(&mut rig, 0).expect("recovered");
    }
    assert_eq!(recover(&mut rig, 0), Err(End::Failed));
}

#[test]
fn the_rest_of_a_cut_frame_is_no_frame() {
    // One setting only: nothing is selected again, the rest still comes.
    let mut rig = rig(Shape { only_setting: true, ..ECM });
    recover(&mut rig, 512).expect("recovered");
    rig.rx_post(0);
    rig.arrive(&frame(100, 7));
    rig.pump();
    assert!(rig.net.got.is_empty());
    rig.arrive(&frame(100, 8));
    rig.pump();
    assert_eq!(rig.net.got, [(0, frame(100, 8))]);
    // Cancelled part way, without a recovery, is the same.
    rig.rx_post(1);
    rig.answer(receives, How::Cut, 512).unwrap();
    rig.arrive(&frame(100, 9));
    rig.pump();
    assert_eq!(rig.net.got.len(), 1);
}

#[test]
fn an_adapter_that_is_gone() {
    let mut rig = rig(NCM);
    assert_eq!(rig.answer(receives, How::Gone, 0), Err(End::Removed));
    assert_eq!(rig.engine.adapter().ended(), Some(Error::Removed));
}

#[test]
fn a_session_that_is_gone() {
    let mut rig = rig(ECM);
    rig.send(0, frame(100, 1));
    rig.session().gone = true;
    assert_eq!(rig.engine.pump(&mut rig.net), Err(End::Removed));
}

#[test]
fn the_link_is_told_once_a_second_at_most_and_with_the_latest() {
    let mut rig = rig(ECM);
    assert!(rig.engine.link());
    rig.notify(link(false));
    rig.pump();
    assert!(!rig.engine.link());
    // Down: what `net` sends is dropped, and paid at once.
    rig.send(0, frame(100, 1));
    rig.pump();
    assert_eq!(rig.paid(), [0]);
    assert_eq!(rig.count(sends), 0);
    for up in [true, false, true] {
        rig.notify(link(up));
        rig.pump();
        assert!(!rig.engine.link());
    }
    rig.session().fake.now += LINK_EVERY_NS;
    rig.pump();
    assert!(rig.engine.link());
}

#[test]
fn a_device_that_repeats_itself_gets_few_lines() {
    let mut rig = rig(ECM);
    let mut said = 0;
    for n in 0..100 {
        rig.session().fake.now += LINK_EVERY_NS / 10;
        rig.notify(link(n % 2 == 0));
        rig.pump();
        said += u32::from(rig.engine.notice().is_some());
    }
    assert_eq!(said, NOTICES);
}

#[test]
fn a_stack_with_no_room_keeps_its_buffer() {
    let mut rig = rig(ECM);
    rig.net.full = true;
    rig.rx_post(0);
    rig.arrive(&frame(60, 1));
    rig.pump();
    rig.net.full = false;
    rig.arrive(&frame(60, 2));
    rig.pump();
    assert_eq!(rig.net.got, [(0, frame(60, 2))]);
    assert_eq!(rig.engine.notice(), Some(Notice::Dropped(1)));
}

#[test]
fn a_new_stack_gets_nothing_old() {
    let mut rig = rig(ECM);
    rig.rx_post(0);
    rig.engine.detach();
    rig.arrive(&frame(60, 1));
    // And one whose answer nobody has taken: the program takes none while it
    // waits for a stack.
    rig.complete(&frame(60, 2));
    rig.engine.attach().unwrap();
    assert_eq!(rig.count(receives), RECEIVE_SLOTS);
    rig.rx_post(0);
    while rig.engine.take().unwrap() {}
    rig.pump();
    assert!(rig.net.got.is_empty(), "{:?}", rig.net.got);
}

#[test]
fn a_session_that_is_gone_ends_the_engine_after_its_answers() {
    let mut rig = rig(ECM);
    rig.rx_post(0);
    rig.complete(&frame(60, 1));
    rig.session().gone = true;
    // The answer that had come is taken first, then the end is seen.
    assert_eq!(rig.engine.take(), Ok(true));
    assert_eq!(rig.engine.take(), Err(End::Removed));
    let mut rig = self::rig(ECM);
    assert_eq!(rig.engine.take(), Ok(false));
    rig.session().gone = true;
    assert_eq!(rig.engine.take(), Err(End::Removed));
}

#[test]
fn a_send_cut_part_way_is_recovered() {
    let cancels = |p: &Post| matches!(p, Post::Cancel { .. });
    // Nothing of it: there may only be no cable. All of it: it was sent.
    let whole = |rig: &mut Rig| rig.session().out.iter().find_map(|(_, p)| match p {
        Post::Send { length, .. } => Some(*length),
        _ => None,
    });
    for shape in [ECM, NCM] {
        for part in [false, true] {
            let mut rig = rig(shape);
            rig.send(0, frame(1000, 1));
            rig.pump();
            let length = whole(&mut rig).expect("posted");
            let moved = if part { [1, length - 1] } else { [0, length] };
            rig.answer(sends, How::Cut, moved[0]).unwrap();
            rig.send(1, frame(1000, 2));
            rig.pump();
            assert_eq!(rig.count(cancels), usize::from(part), "moved {}", moved[0]);
            if !part {
                rig.answer(sends, How::Cut, moved[1]).unwrap();
                assert_eq!(rig.count(cancels), 0, "moved {}", moved[1]);
                continue;
            }
            let mut rig = self::rig(shape);
            rig.send(0, frame(1000, 1));
            rig.pump();
            rig.answer(sends, How::Cut, moved[1]).unwrap();
            assert_eq!(rig.count(cancels), 1, "moved {}", moved[1]);
        }
    }
}

#[test]
fn the_start_has_one_limit_for_all_its_requests() {
    let mut adapter = adapter(NCM);
    // Each request within its own patience, all of them not.
    adapter.pipe().pipe.fake.slow = 2_000_000_000;
    let failed = start(&mut adapter, &mut [0; 4096]).unwrap_err();
    assert_eq!(failed, Error::Control(PipeError::Timeout));
    assert!(adapter.pipe().pipe.fake.now <= START_NS);
}

#[test]
fn a_cut_zero_packet_after_whole_data_is_recovered() {
    let cancels = |p: &Post| matches!(p, Post::Cancel { .. });
    let zero = |p: &Post| matches!(p, Post::Send { length: 0, .. });
    let data = |p: &Post| matches!(p, Post::Send { length, .. } if *length != 0);
    for n in [512, 1024] {
        // How the data was answered, the bytes it moved, and whether the
        // packet of no bytes then cut leaves the adapter part way.
        for (how, moved, part) in [(How::Ok, n, true), (How::Cut, n, true), (How::Cut, 0, false)] {
            let mut rig = rig(ECM);
            // Once all of it goes, so that nothing is left over in the slot.
            rig.send(0, frame(n, 1));
            rig.pump();
            rig.answer(data, How::Ok, n).unwrap();
            rig.answer(zero, How::Ok, 0).unwrap();
            rig.send(1, frame(n, 2));
            rig.pump();
            rig.answer(data, how, moved).unwrap();
            rig.answer(zero, How::Cut, 0).unwrap();
            rig.send(2, frame(100, 3));
            rig.pump();
            assert_eq!(rig.count(cancels), usize::from(part), "{n}: {how:?} {moved}");
            assert_eq!(rig.count(sends), usize::from(!part), "{n}: {how:?} {moved}");
        }
    }
}

#[test]
fn a_failure_still_in_the_ring_is_recovered_as_a_stack_attaches() {
    let cancels = |p: &Post| matches!(p, Post::Cancel { .. });
    let mut rig = rig(ECM);
    rig.engine.detach();
    for n in 0..RECEIVE_SLOTS {
        let how = if n == 0 { How::Failed } else { How::Cut };
        let session = rig.session();
        let at = session.out.iter().position(|(_, p)| receives(p)).expect("posted");
        let (tag, _) = session.out.remove(at);
        session.answers.push_back((tag, how, 0));
    }
    assert_eq!(rig.engine.attach(), Ok(()));
    // The recovery is under way: nothing is posted until it is done.
    assert_eq!((rig.count(cancels), rig.count(receives)), (1, 0));
    while let Some(post) = rig.session().out.first().map(|o| o.1) {
        let how = if matches!(post, Post::Cancel { .. }) { How::Ok } else { How::Cut };
        rig.answer(|p| *p == post, how, 0).unwrap();
        if rig.count(cancels) == 0 {
            break;
        }
    }
    assert_eq!(rig.count(receives), RECEIVE_SLOTS);
    assert_eq!(rig.engine.notice(), Some(Notice::Recovered));
}

// The adapter shaped like the owner's (`ax_tests`).

#[test]
fn a_busy_block_and_the_packets_of_no_bytes_between_blocks() {
    let mut rig = ax_rig();
    let frames: Vec<_> = (0..10).map(|n| frame(FRAME_MAX, n)).collect();
    for id in 0..10 {
        rig.rx_post(id);
    }
    rig.arrive(&device_block(0, &frames));
    rig.arrive(&[]);
    rig.arrive(&device_block(1, &[frame(60, 99)]));
    rig.pump();
    // Ten buffers, ten frames; the last one waits for a buffer.
    assert_eq!(rig.net.got.iter().map(|g| g.1.clone()).collect::<Vec<_>>(), frames);
    rig.rx_post(10);
    rig.pump();
    assert_eq!(rig.net.got[10], (10, frame(60, 99)));
    assert_eq!(rig.count(receives), RECEIVE_SLOTS);
    assert_eq!(rig.engine.notice(), None);
}

#[test]
fn a_pull_with_everything_under_way() {
    // Whichever request is answered first.
    let posted = {
        let mut rig = ax_rig();
        rig.send(0, frame(100, 1));
        rig.pump();
        rig.session().out.clone()
    };
    for (_, first) in posted {
        let mut rig = ax_rig();
        rig.send(0, frame(100, 1));
        rig.pump();
        assert_eq!(rig.answer(|p| *p == first, How::Gone, 0), Err(End::Removed), "{first:?}");
        assert_eq!(rig.engine.adapter().ended(), Some(Error::Removed));
    }
}

#[test]
fn a_pull_at_any_step_of_a_recovery_in_the_engine() {
    let cancels = |p: &Post| matches!(p, Post::Cancel { .. });
    // While the cancels go.
    for cancelled in 0..3 {
        let mut rig = ax_rig();
        rig.answer(receives, How::Failed, 0).unwrap();
        for _ in 0..cancelled {
            rig.answer(cancels, How::Ok, 0).unwrap();
        }
        assert_eq!(rig.answer(cancels, How::Gone, 0), Err(End::Removed), "{cancelled}");
    }
    // And while the adapter is set up again.
    for requests in 0..8 {
        let mut rig = ax_rig();
        rig.session().fake.leaves_after = Some(requests);
        assert_eq!(recover(&mut rig, 0), Err(End::Removed), "{requests}");
    }
}
