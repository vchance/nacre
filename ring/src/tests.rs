#![allow(unsafe_code)]
extern crate std;

use core::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Condvar, Mutex};
use std::vec::Vec;

use proptest::prelude::*;

use crate::*;

/// 64-byte-aligned memory with guard lines on each side.
#[repr(align(64))]
#[derive(Clone, Copy)]
struct Line([u8; 64]);

const GUARD: usize = 2;
const CANARY: u8 = 0xa5;

struct Memory {
    lines: Vec<Line>,
    len: usize,
}

impl Memory {
    fn new(len: usize) -> Memory {
        assert!(len.is_multiple_of(64));
        let mut lines = std::vec![Line([0; 64]); len / 64 + 2 * GUARD];
        for k in (0..GUARD).chain(len / 64 + GUARD..len / 64 + 2 * GUARD) {
            lines[k] = Line([CANARY; 64]);
        }
        Memory { lines, len }
    }

    fn region(&mut self) -> Region {
        // The pointer comes from the whole buffer, not from one line, so that
        // it may reach every line the region covers (Miri checks this).
        let base = self.lines.as_mut_ptr().wrapping_add(GUARD).cast::<u8>();
        // SAFETY: the buffer outlives the region in every test, and nothing
        // else touches it except through the region.
        unsafe { Region::new(base, self.len).unwrap() }
    }

    fn canaries_intact(&self) -> bool {
        (0..GUARD)
            .chain(self.len / 64 + GUARD..self.len / 64 + 2 * GUARD)
            .all(|k| self.lines[k].0.iter().all(|&b| b == CANARY))
    }
}

/// A doorbell for single-threaded tests: signals are free, sleeping is refused,
/// which is what a test wants when nothing could wake it.
struct NoSleep;

impl Bell for NoSleep {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Err(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

/// One direction's notification: a pending bit and a condition variable.
#[derive(Default)]
struct Notification {
    pending: Mutex<bool>,
    wake: Condvar,
}

struct ThreadBell {
    mine: Arc<Notification>,
    theirs: Arc<Notification>,
}

impl Bell for ThreadBell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        let mut pending = self.mine.pending.lock().unwrap();
        while !*pending {
            pending = self.mine.wake.wait(pending).unwrap();
        }
        *pending = false;
        Ok(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        *self.theirs.pending.lock().unwrap() = true;
        self.theirs.wake.notify_one();
        Ok(())
    }
}

fn thread_bells() -> (ThreadBell, ThreadBell) {
    let (a, b) = (
        Arc::new(Notification::default()),
        Arc::new(Notification::default()),
    );
    (
        ThreadBell {
            mine: a.clone(),
            theirs: b.clone(),
        },
        ThreadBell { mine: b, theirs: a },
    )
}

fn pair(submit: u32, complete: u32) -> (Memory, Client<NoSleep>, Server<NoSleep>) {
    let mut memory = Memory::new(8192);
    let region = memory.region();
    init(region, submit, complete).unwrap();
    let client = Client::attach(region, NoSleep, 0).unwrap();
    let server = Server::attach(region, NoSleep, 0).unwrap();
    (memory, client, server)
}

fn descriptor(tag: u64) -> Descriptor {
    Descriptor {
        opcode: 7,
        flags: 1,
        tag,
        pool: 0,
        length: 0,
        offset: 0,
        inline: [tag, !tag, 3, 4],
    }
}

#[test]
fn descriptor_words_round_trip() {
    let d = Descriptor {
        opcode: 1,
        flags: 2,
        tag: 3,
        pool: 4,
        length: 5,
        offset: 6,
        inline: [7, 8, 9, 10],
    };
    assert_eq!(Descriptor::from_words(d.to_words()), d);
}

#[test]
fn header_is_validated() {
    let mut memory = Memory::new(8192);
    let region = memory.region();
    assert_eq!(
        Client::attach(region, NoSleep, 0).err(),
        Some(ProtocolError::Header)
    );
    for (s, c) in [(0, 8), (3, 8), (8, 6), (1 << 17, 8), (8, 1 << 20)] {
        assert_eq!(
            init(region, s, c).err(),
            Some(ProtocolError::Header),
            "{s} {c}"
        );
    }
    // Too big for the memory.
    assert_eq!(init(region, 1024, 1024).err(), Some(ProtocolError::Header));
    init(region, 8, 8).unwrap();
    assert!(Server::attach(region, NoSleep, 0).is_ok());
    region.store_at(4, 99, Relaxed).unwrap();
    assert_eq!(
        Server::attach(region, NoSleep, 0).err(),
        Some(ProtocolError::Header)
    );
}

#[test]
fn swap_returns_the_previous_word() {
    use core::sync::atomic::Ordering::{Acquire, Release};
    let mut memory = Memory::new(4096);
    let region = memory.region();
    region.store(Word::SubmitHead, 0x11, Relaxed);
    assert_eq!(region.swap(Word::SubmitHead, 0x22, Relaxed), 0x11);
    assert_eq!(region.load(Word::SubmitHead, Acquire), 0x22);
    region.store(Word::SubmitTail, 0x33, Release);
    assert_eq!(region.load(Word::SubmitTail, Acquire), 0x33);
    // All ones is a value a descriptor can hold, not a stand-in for a fault.
    let line = [u64::MAX; 8];
    region.write_line(256, &line).unwrap();
    assert_eq!(region.read_line(256).unwrap(), line);
    assert!(memory.canaries_intact());
}

#[test]
fn misaligned_or_overflowing_regions_are_refused() {
    let mut memory = Memory::new(128);
    let base = memory.region();
    let _ = base;
    let pointer = memory.lines[GUARD].0.as_mut_ptr();
    // SAFETY: refused before any access.
    assert!(unsafe { Region::new(pointer.wrapping_add(4), 64) }.is_err());
    // SAFETY: refused before any access.
    assert!(unsafe { Region::new(pointer, usize::MAX) }.is_err());
}

#[test]
fn submit_receive_complete_in_order() {
    let (_memory, mut client, mut server) = pair(4, 4);
    assert_eq!(server.try_receive().unwrap(), None);
    for tag in 0..4 {
        assert!(client.try_submit(&descriptor(tag)).unwrap());
    }
    // Full: not an error, and nothing is lost.
    assert!(!client.try_submit(&descriptor(99)).unwrap());
    for tag in 0..4 {
        assert_eq!(server.try_receive().unwrap(), Some(descriptor(tag)));
    }
    assert_eq!(server.try_receive().unwrap(), None);
    for tag in 0..4 {
        assert!(server.try_post(&descriptor(tag + 10)).unwrap());
    }
    assert!(!server.try_post(&descriptor(0)).unwrap());
    for tag in 0..4 {
        assert_eq!(client.try_complete().unwrap(), Some(descriptor(tag + 10)));
    }
    assert_eq!(client.try_complete().unwrap(), None);
    client.drain().unwrap();
}

#[test]
fn no_doorbell_when_nobody_sleeps() {
    let (_memory, mut client, mut server) = pair(8, 8);
    for tag in 0..8 {
        client.submit(&descriptor(tag)).unwrap();
    }
    for _ in 0..8 {
        server.receive().unwrap();
    }
    assert_eq!(client.stats(), Stats::default());
    assert_eq!(server.stats(), Stats::default());
}

#[test]
fn indices_wrap_around() {
    for start in [u32::MAX - 2, u32::MAX, u32::MAX / 2 + 1] {
        let mut memory = Memory::new(8192);
        let region = memory.region();
        init(region, 4, 2).unwrap();
        let mut client = Client::attach(region, NoSleep, 0).unwrap();
        let mut server = Server::attach(region, NoSleep, 0).unwrap();
        for word in [
            Word::SubmitHead,
            Word::SubmitTail,
            Word::CompleteHead,
            Word::CompleteTail,
        ] {
            region.store_at(word.offset(), start, Relaxed).unwrap();
        }
        client.start_at(start);
        server.start_at(start);
        for tag in 0..20 {
            assert!(client.try_submit(&descriptor(tag)).unwrap());
            assert_eq!(server.try_receive().unwrap(), Some(descriptor(tag)));
            assert!(server.try_post(&descriptor(tag)).unwrap());
            assert_eq!(client.try_complete().unwrap(), Some(descriptor(tag)));
        }
    }
}

#[test]
fn nonsense_indices_are_errors() {
    let (mut memory, mut client, mut server) = pair(4, 4);
    let region = memory.region();
    // The client claims five descriptors in a ring of four.
    region
        .store_at(Word::SubmitHead.offset(), 5, Relaxed)
        .unwrap();
    assert_eq!(
        server.try_receive().err(),
        Some(Error::Protocol(ProtocolError::Index))
    );
    assert_eq!(
        server.receive().err(),
        Some(Error::Protocol(ProtocolError::Index))
    );
    // The server claims to have taken more than was ever submitted.
    region
        .store_at(Word::SubmitTail.offset(), 3, Relaxed)
        .unwrap();
    assert_eq!(
        client.try_submit(&descriptor(0)).err(),
        Some(Error::Protocol(ProtocolError::Index))
    );
    assert_eq!(
        client.drain().err(),
        Some(Error::Protocol(ProtocolError::Index))
    );
    region
        .store_at(Word::CompleteHead.offset(), u32::MAX, Relaxed)
        .unwrap();
    assert_eq!(
        client.complete().err(),
        Some(Error::Protocol(ProtocolError::Index))
    );
    region
        .store_at(Word::CompleteTail.offset(), 9, Relaxed)
        .unwrap();
    assert_eq!(
        server.try_post(&descriptor(0)).err(),
        Some(Error::Protocol(ProtocolError::Index))
    );
}

#[test]
fn sleeping_is_a_bell_error_not_a_hang() {
    let (_memory, mut client, mut server) = pair(2, 2);
    assert_eq!(server.receive().err(), Some(Error::Bell(())));
    assert_eq!(client.complete().err(), Some(Error::Bell(())));
    client.submit(&descriptor(0)).unwrap();
    client.submit(&descriptor(1)).unwrap();
    assert_eq!(client.submit(&descriptor(2)).err(), Some(Error::Bell(())));
}

fn pool(memory: &mut Memory) -> Pool {
    Pool::new(memory.region())
}

#[test]
fn pool_checks_every_name() {
    let mut memory = Memory::new(256);
    let pool = pool(&mut memory);
    pool.write(10, b"hello").unwrap();
    let named = |pool_id, offset, length| Descriptor {
        pool: pool_id,
        offset,
        length,
        ..Descriptor::default()
    };
    let mut out = [0; 16];
    assert_eq!(pool.copy_out(&named(0, 10, 5), &mut out), Ok(5));
    assert_eq!(&out[..5], b"hello");
    assert_eq!(pool.copy_out(&named(0, 250, 6), &mut out), Ok(6));
    for bad in [
        named(1, 0, 1),
        named(0, 251, 6),
        named(0, 256, 1),
        named(0, u64::MAX, 2),
        named(0, 0, u32::MAX),
        named(0, u64::MAX - 1, u32::MAX),
    ] {
        assert_eq!(
            pool.copy_out(&bad, &mut out),
            Err(ProtocolError::Buffer),
            "{bad:?}"
        );
        assert_eq!(
            pool.stream_untrusted(&bad, |_| {}),
            Err(ProtocolError::Buffer)
        );
    }
    assert_eq!(
        pool.copy_out(&named(0, 0, 17), &mut out),
        Err(ProtocolError::OutputTooSmall)
    );
    assert_eq!(pool.write(250, b"toolong!"), Err(ProtocolError::Buffer));
    assert_eq!(pool.write(u64::MAX, b"x"), Err(ProtocolError::Buffer));
    assert!(memory.canaries_intact());
}

fn named(pool: u32, offset: u64, length: u32) -> Descriptor {
    Descriptor { pool, offset, length, ..Descriptor::default() }
}

#[test]
fn pool_one_has_its_own_bounds_and_is_not_pool_zero() {
    let mut rx = Memory::new(256);
    let mut tx = Memory::new(64);
    let pools = Pools::new(Some(rx.region()), Some(tx.region()));
    pools.write(0, 0, b"receive").unwrap();
    pools.write(1, 0, b"transmit").unwrap();
    let mut out = [0; 16];
    assert_eq!(pools.copy_out(&named(0, 0, 7), &mut out), Ok(7));
    assert_eq!(&out[..7], b"receive");
    assert_eq!(pools.copy_out(&named(1, 0, 8), &mut out), Ok(8));
    assert_eq!(&out[..8], b"transmit");
    // The last byte of each, and one past it. Pool 1 is the short one.
    assert_eq!(pools.copy_out(&named(1, 63, 1), &mut out), Ok(1));
    assert_eq!(pools.copy_out(&named(0, 63, 2), &mut out), Ok(2));
    for bad in [named(1, 64, 1), named(1, 63, 2), named(1, 0, 65), named(1, u64::MAX, 2), named(1, 0, u32::MAX)] {
        assert_eq!(pools.copy_out(&bad, &mut out), Err(ProtocolError::Buffer), "{bad:?}");
        assert_eq!(pools.stream_untrusted(&bad, |_| {}), Err(ProtocolError::Buffer));
    }
    assert_eq!(pools.write(1, 60, b"toolong"), Err(ProtocolError::Buffer));
    assert_eq!(pools.write(1, u64::MAX, b"x"), Err(ProtocolError::Buffer));
    // Bytes written to one pool do not show in the other.
    assert_eq!(pools.copy_out(&named(1, 16, 4), &mut out), Ok(4));
    assert_eq!(&out[..4], &[0; 4]);
    assert!(rx.canaries_intact() && tx.canaries_intact());
}

#[test]
fn a_descriptor_for_a_pool_that_is_not_there_is_refused() {
    let mut rx = Memory::new(128);
    let only_zero = Pools::new(Some(rx.region()), None);
    let mut out = [0; 4];
    assert_eq!(only_zero.copy_out(&named(0, 0, 4), &mut out), Ok(4));
    for number in [1, 2, 3, u32::MAX] {
        assert_eq!(only_zero.copy_out(&named(number, 0, 1), &mut out), Err(ProtocolError::Buffer));
        assert_eq!(only_zero.stream_untrusted(&named(number, 0, 1), |_| {}), Err(ProtocolError::Buffer));
        assert_eq!(only_zero.write(number, 0, b"x"), Err(ProtocolError::Buffer));
    }
    let mut tx = Memory::new(128);
    let only_one = Pools::new(None, Some(tx.region()));
    assert_eq!(only_one.copy_out(&named(0, 0, 1), &mut out), Err(ProtocolError::Buffer));
    assert_eq!(only_one.copy_out(&named(1, 0, 4), &mut out), Ok(4));
}

#[test]
fn a_single_pool_answers_only_to_its_own_number() {
    let mut memory = Memory::new(128);
    let one = Pool::numbered(1, memory.region());
    assert_eq!(one.number(), 1);
    let mut out = [0; 4];
    assert_eq!(one.copy_out(&named(1, 0, 4), &mut out), Ok(4));
    assert_eq!(one.copy_out(&named(0, 0, 4), &mut out), Err(ProtocolError::Buffer));
}

#[test]
fn streaming_hands_over_every_byte_once_in_chunks() {
    let mut memory = Memory::new(512);
    let pool = pool(&mut memory);
    let data: Vec<u8> = (0..300).map(|n| n as u8).collect();
    pool.write(7, &data).unwrap();
    let d = Descriptor {
        offset: 7,
        length: 300,
        ..Descriptor::default()
    };
    let mut seen = Vec::new();
    assert_eq!(
        pool.stream_untrusted(&d, |chunk| seen.extend_from_slice(chunk)),
        Ok(300)
    );
    assert_eq!(seen, data);
}

/// The client sends `count` tagged descriptors and the server completes each
/// from another thread, with tiny rings so both back-pressure paths run.
fn run_threads(count: u64, submit: u32, complete: u32, poll: u32) -> (Stats, Stats) {
    let mut memory = Memory::new(8192);
    let region = memory.region();
    init(region, submit, complete).unwrap();
    let (client_bell, server_bell) = thread_bells();
    let mut client = Client::attach(region, client_bell, poll).unwrap();
    let mut server = Server::attach(region, server_bell, poll).unwrap();
    let handle = std::thread::spawn(move || {
        for tag in 0..count {
            let d = server.receive().unwrap();
            assert_eq!(d.tag, tag);
            server.post(&d).unwrap();
        }
        server.stats()
    });
    let mut completed = 0;
    let mut sent = 0;
    // Sends and reaps in an order that cannot deadlock: reap whenever the
    // submit ring is full.
    while completed < count {
        if sent < count {
            if client.try_submit(&descriptor(sent)).unwrap() {
                sent += 1;
                continue;
            }
        }
        let d = client.complete().unwrap();
        assert_eq!(d, descriptor(completed));
        completed += 1;
    }
    client.drain().unwrap();
    (client.stats(), handle.join().unwrap())
}

#[test]
fn two_threads_exchange_everything() {
    for (submit, complete, poll) in [(1, 1, 0), (2, 1, 0), (4, 4, 0), (4, 8, 50), (1, 2, 1000)] {
        run_threads(2000, submit, complete, poll);
    }
}

#[test]
fn polling_cuts_doorbells() {
    let (client, server) = run_threads(5000, 8, 8, 20_000);
    // Not exact, since it depends on scheduling; but with room to poll, a
    // doorbell per message would mean suppression does nothing.
    assert!(
        client.waits + server.waits < 2 * 5000,
        "{client:?} {server:?}"
    );
}

/// What a test may do between operations, including what only a peer could.
#[derive(Clone, Debug)]
enum Step {
    Submit(u64),
    Receive,
    Post(u64),
    Complete,
    Drain,
    Poke { offset: u16, value: u32 },
    PokeByte { offset: u16, value: u8 },
    Copy { pool: u32, offset: u64, length: u32 },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        any::<u64>().prop_map(Step::Submit),
        Just(Step::Receive),
        any::<u64>().prop_map(Step::Post),
        Just(Step::Complete),
        Just(Step::Drain),
        (
            any::<u16>(),
            prop_oneof![any::<u32>(), 0..16u32, Just(u32::MAX)]
        )
            .prop_map(|(offset, value)| Step::Poke { offset, value }),
        (any::<u16>(), any::<u8>()).prop_map(|(offset, value)| Step::PokeByte { offset, value }),
        (0..3u32, any::<u64>(), any::<u32>()).prop_map(|(pool, offset, length)| Step::Copy {
            pool,
            offset,
            length
        }),
    ]
}

proptest! {
    /// Honest sequences of try_* operations behave like two queues, across
    /// index wraparound, for any ring sizes.
    #[test]
    fn matches_two_queues(
        submit_log in 0..4u32,
        complete_log in 0..4u32,
        start in prop_oneof![Just(0u32), Just(u32::MAX - 3), any::<u32>()],
        ops in prop::collection::vec(0..4u8, 0..300),
    ) {
        use std::collections::VecDeque;
        let (submit, complete) = (1usize << submit_log, 1usize << complete_log);
        let mut memory = Memory::new(8192);
        let region = memory.region();
        init(region, submit as u32, complete as u32).unwrap();
        let mut client = Client::attach(region, NoSleep, 0).unwrap();
        let mut server = Server::attach(region, NoSleep, 0).unwrap();
        for word in [Word::SubmitHead, Word::SubmitTail, Word::CompleteHead, Word::CompleteTail] {
            region.store_at(word.offset(), start, Relaxed).unwrap();
        }
        client.start_at(start);
        server.start_at(start);
        // Descriptors in the submission ring, held by the server, and in the
        // completion ring.
        let (mut submitted, mut held, mut completed) = (VecDeque::new(), VecDeque::new(), VecDeque::new());
        let mut next = 0u64;
        for op in ops {
            match op {
                0 => {
                    let accepted = client.try_submit(&descriptor(next)).unwrap();
                    prop_assert_eq!(accepted, submitted.len() < submit);
                    if accepted { submitted.push_back(next); next += 1; }
                }
                1 => {
                    let got = server.try_receive().unwrap();
                    let expected = submitted.pop_front();
                    prop_assert_eq!(got, expected.map(descriptor));
                    held.extend(expected);
                }
                2 => if let Some(&tag) = held.front() {
                    let accepted = server.try_post(&descriptor(tag)).unwrap();
                    prop_assert_eq!(accepted, completed.len() < complete);
                    if accepted { held.pop_front(); completed.push_back(tag); }
                },
                _ => {
                    let got = client.try_complete().unwrap();
                    prop_assert_eq!(got, completed.pop_front().map(descriptor));
                }
            }
        }
    }

    /// Whatever the peer writes between operations, every operation returns
    /// (an answer or an error), writes nothing outside the region, and every
    /// error is a protocol error or the refused sleep. A panic fails the test.
    #[test]
    fn hostile_peer_gets_errors_not_panics(
        garbage in prop::collection::vec(any::<u8>(), 0..1024),
        steps in prop::collection::vec(step(), 0..200),
    ) {
        let mut memory = Memory::new(4096);
        let region = memory.region();
        init(region, 8, 4).unwrap();
        let mut client = Client::attach(region, NoSleep, 2).unwrap();
        let mut server = Server::attach(region, NoSleep, 2).unwrap();
        let pool = Pool::new(region);
        // Random bytes over the metadata line and the six words, to start.
        region.write_bytes(0, &garbage[..garbage.len().min(448)]).ok();
        let mut out = [0; 128];
        for step in steps {
            match step {
                Step::Submit(tag) => { let _ = client.try_submit(&descriptor(tag)); let _ = client.submit(&descriptor(tag)); }
                Step::Receive => { let _ = server.try_receive(); let _ = server.receive(); }
                Step::Post(tag) => { let _ = server.try_post(&descriptor(tag)); let _ = server.post(&descriptor(tag)); }
                Step::Complete => { let _ = client.try_complete(); let _ = client.complete(); }
                Step::Drain => { let _ = client.drain(); }
                Step::Poke { offset, value } => {
                    let _ = region.store_at((offset as usize & !3) % 5000, value, Relaxed);
                }
                Step::PokeByte { offset, value } => {
                    let _ = region.write_bytes(offset as usize % 5000, &[value]);
                }
                Step::Copy { pool: pool_id, offset, length } => {
                    let d = Descriptor { pool: pool_id, offset, length, ..Descriptor::default() };
                    let _ = pool.copy_out(&d, &mut out);
                    let _ = pool.stream_untrusted(&d, |chunk| { let _ = chunk.len(); });
                }
            }
        }
        // Attaching to the garbage as well.
        let _ = Client::attach(region, NoSleep, 0);
        let _ = Server::attach(region, NoSleep, 0);
        prop_assert!(memory.canaries_intact());
    }

    /// Any header bytes either attach with sane sizes or are refused.
    #[test]
    fn random_headers_attach_or_fail(header in prop::collection::vec(any::<u8>(), 64), submit in any::<u32>(), complete in any::<u32>(), len in 0..64usize) {
        let mut memory = Memory::new(1024 + 64 * len);
        let region = memory.region();
        region.write_bytes(0, &header).unwrap();
        if let Ok(client) = Client::attach(region, NoSleep, 0) {
            prop_assert!(client.geometry().size() <= region.len());
        }
        region.store_at(8, submit, Relaxed).unwrap();
        region.store_at(12, complete, Relaxed).unwrap();
        region.store_at(0, 0x4e52_4e47, Relaxed).unwrap();
        region.store_at(4, 2, Relaxed).unwrap();
        if let Ok(server) = Server::attach(region, NoSleep, 0) {
            let g = server.geometry();
            prop_assert!(g.size() <= region.len());
            prop_assert!(g.submit_entries().is_power_of_two() && g.complete_entries().is_power_of_two());
        }
    }
}
