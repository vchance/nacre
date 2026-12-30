//! The rings of text, both sides, over memory the tests can change under them.
#![cfg(not(loom))]

use std::cell::{Cell, RefCell};

use console::stream::{CLAIM, CLOSED, HEAD, IDLE, LOOKS, Lost, RING, Shared, Step, Streams, TAIL, TURN, Turns, Writer};

struct Memory {
    words: [Cell<u32>; 4],
    ring: RefCell<Vec<u8>>,
    gone: Cell<bool>,
}

impl Memory {
    fn new() -> &'static Memory {
        Box::leak(Box::new(Memory {
            words: Default::default(),
            ring: RefCell::new(vec![0; RING]),
            gone: Cell::new(false),
        }))
    }

    fn there(&self) -> Result<(), Lost> {
        if self.gone.get() { Err(Lost) } else { Ok(()) }
    }

    fn set(&self, at: usize, value: u32) {
        self.words[at / 64].set(value);
    }

    fn get(&self, at: usize) -> u32 {
        self.words[at / 64].get()
    }
}

impl Shared for &'static Memory {
    fn load(&self, at: usize) -> Result<u32, Lost> {
        self.there().map(|()| self.get(at))
    }

    fn store(&self, at: usize, value: u32) -> Result<(), Lost> {
        self.there().map(|()| self.set(at, value))
    }

    fn fence(&self) {}

    fn read(&self, at: usize, into: &mut [u8]) -> Result<(), Lost> {
        self.there()?;
        into.copy_from_slice(&self.ring.borrow()[at..at + into.len()]);
        Ok(())
    }

    fn write(&self, at: usize, from: &[u8]) -> Result<(), Lost> {
        self.there()?;
        self.ring.borrow_mut()[at..at + from.len()].copy_from_slice(from);
        Ok(())
    }
}

type Table = Streams<&'static Memory, 4>;

/// Takes all that is marked, into `out`.
fn all(table: &mut Table, out: &mut Vec<u8>) {
    let mut buffer = [0; 256];
    while table.step(None, &mut buffer, &mut |b| {
        out.extend_from_slice(b);
        b.len()
    }) != Step::Done
    {}
}

/// A writer and the table that has its ring, at place 0.
fn pair(lent: bool) -> (Writer<&'static Memory>, Table, &'static Memory) {
    let memory = Memory::new();
    let mut table = Table::new();
    table.insert(0, memory, lent).unwrap();
    (Writer::new(memory), table, memory)
}

#[test]
fn text_far_longer_than_the_ring_arrives_whole() {
    let (mut writer, mut table, _) = pair(true);
    let text: Vec<u8> = (0..5 * RING + 123).map(|n| (n % 251) as u8).collect();
    let mut out = Vec::new();
    let mut calls = 0;
    for piece in text.chunks(1000) {
        writer
            .write::<()>(piece, &mut || {
                calls += 1;
                table.mark();
                all(&mut table, &mut out);
                Ok(())
            })
            .unwrap();
    }
    table.mark();
    all(&mut table, &mut out);
    assert_eq!(out, text);
    assert!(writer.is_taken());
    // The first write finds the console not looking, and then one a ring.
    assert!(calls <= 1 + text.len() / (RING - 1000), "{calls}");
}

#[test]
fn a_console_that_looks_is_not_called_and_stops_after_nothing() {
    let (mut writer, mut table, memory) = pair(true);
    let mut calls = 0;
    let mut call = || -> Result<(), ()> {
        calls += 1;
        Ok(())
    };
    writer.write(b"a", &mut call).unwrap();
    table.mark();
    assert_eq!(memory.get(IDLE), 0);
    writer.write(b"b", &mut call).unwrap();
    assert_eq!(calls, 1);
    let mut out = Vec::new();
    table.mark();
    all(&mut table, &mut out);
    for _ in 0..LOOKS {
        assert!(table.is_awake());
        table.mark();
        table.looked();
    }
    assert!(!table.is_awake());
    assert_eq!(memory.get(IDLE), 1);
    assert_eq!(out, b"ab");
}

#[test]
fn a_head_more_than_a_ring_ahead_drops_the_stream() {
    for head in [RING as u32 + 1, u32::MAX] {
        let (_, mut table, memory) = pair(true);
        memory.set(HEAD, head);
        table.mark();
        assert_eq!(table.pending(), 0);
        assert_eq!(table.reap(), Some(0));
        assert_eq!(memory.get(CLOSED), 1);
        assert_eq!(table.free(), Some(0));
    }
}

#[test]
fn the_console_keeps_its_own_place() {
    let (mut writer, mut table, memory) = pair(true);
    writer.write::<()>(b"once", &mut || Ok(())).unwrap();
    let mut out = Vec::new();
    table.mark();
    all(&mut table, &mut out);
    memory.set(TAIL, 0);
    table.mark();
    all(&mut table, &mut out);
    assert_eq!(out, b"once");
}

#[test]
fn memory_that_goes_drops_only_its_stream() {
    let (mut writer, mut table, memory) = pair(true);
    let other = Memory::new();
    table.insert(1, other, true).unwrap();
    writer.write::<()>(b"lost", &mut || Ok(())).unwrap();
    Writer::new(other)
        .write::<()>(b"kept", &mut || Ok(()))
        .unwrap();
    table.mark();
    memory.gone.set(true);
    let mut out = Vec::new();
    all(&mut table, &mut out);
    assert_eq!(out, b"kept");
    assert_eq!(table.reap(), Some(0));
    assert_eq!(table.reap(), None);
}

#[test]
fn a_sink_with_no_room_loses_nothing() {
    let (mut writer, mut table, _) = pair(false);
    writer.write::<()>(b"abcdef", &mut || Ok(())).unwrap();
    table.mark();
    let mut buffer = [0; 256];
    let mut out = Vec::new();
    let step = table.step(None, &mut buffer, &mut |b| {
        out.extend_from_slice(&b[..2]);
        2
    });
    assert_eq!(step, Step::Blocked(2));
    assert_eq!(table.pending(), 4);
    all(&mut table, &mut out);
    assert_eq!(out, b"abcdef");
}

#[test]
fn closing_takes_what_is_there_and_no_more() {
    let (mut writer, mut table, memory) = pair(true);
    let mine = Memory::new();
    table.insert(1, mine, false).unwrap();
    writer.write::<()>(b"before", &mut || Ok(())).unwrap();
    table.close_lent();
    writer.write::<()>(b" after", &mut || Ok(())).unwrap();
    table.mark();
    let mut out = Vec::new();
    all(&mut table, &mut out);
    assert_eq!(out, b"before");
    assert_eq!(table.reap(), Some(0));
    assert_eq!(table.reap(), None, "the lender's own stays");
    let stopped = writer.write::<()>(b"x", &mut || Ok(())).unwrap_err();
    assert_eq!((stopped.done, stopped.error), (0, None));
    assert_eq!(memory.get(CLOSED), 1);
}

#[test]
fn a_reset_drops_the_lent_streams() {
    let (_, mut table, _) = pair(true);
    table.insert(1, Memory::new(), false).unwrap();
    table.drop_lent();
    assert_eq!(table.reap(), Some(0));
    assert_eq!(table.reap(), None);
}

#[test]
fn a_call_that_fails_stops_a_full_writer() {
    let (mut writer, _, _) = pair(true);
    let stopped = writer.write(&[0; RING + 1], &mut || Err(7)).unwrap_err();
    assert_eq!((stopped.done, stopped.error), (RING, Some(7)));
}

/// A serial port that holds 512 bytes and sends a few between two looks.
struct Port {
    queued: usize,
}

impl Port {
    const HOLDS: usize = 512;

    fn put(&mut self, bytes: &[u8]) -> usize {
        let n = bytes.len().min(Port::HOLDS - self.queued);
        self.queued += n;
        n
    }
}

/// A console as the program runs it: a lent program floods its ring without
/// end, and the lender sends write messages of 24 bytes, again and again when
/// refused. Returns, for each message taken, the ring bytes put out from its
/// first sending to its being taken, and all the ring bytes.
fn flood_and_messages(messages: usize) -> (Vec<usize>, usize) {
    let (mut writer, mut table, _) = pair(true);
    let mut turns = Turns::new();
    let mut port = Port { queued: 0 };
    let (mut now, mut ring, mut waited, mut since) = (0, 0, Vec::new(), 0);
    let mut buffer = [0; 256];
    while waited.len() < messages {
        // The flood: the ring is as full as it can be.
        let _ = writer.write(&[b'f'; RING], &mut || Err(()));
        table.mark();
        now += 100_000;
        port.queued = port.queued.saturating_sub(16);
        while let Step::Took(n) | Step::Blocked(n) =
            turns.step(&mut table, None, now, &mut buffer, &mut |b| port.put(b))
        {
            ring += n;
            since += n;
            if n == 0 {
                break;
            }
        }
        let (before, others) = (table.pending_of(false), table.pending_of(true));
        if turns.message_may(now, before, others) {
            if port.put(&[b'm'; 24]) == 0 {
                turns.refused(now);
            } else {
                turns.taken();
                waited.push(since);
                since = 0;
            }
        }
        assert!(now < 60_000_000_000, "a message is never taken: {}", waited.len());
    }
    (waited, ring)
}

#[test]
fn a_flood_holds_a_message_up_by_one_turn_at_most_and_is_not_stopped() {
    let (waited, ring) = flood_and_messages(100);
    // The first finds the port as the flood left it; after each, the flood may
    // fill the port once before the next is refused and its turn begins.
    for (n, &bytes) in waited.iter().enumerate() {
        assert!(bytes <= Port::HOLDS + TURN, "message {n} waited for {bytes} bytes");
    }
    assert!(ring >= 99 * TURN, "messages stopped the flood: {ring}");
}

#[test]
fn a_message_that_is_gone_is_not_waited_for() {
    let (mut writer, mut table, _) = pair(true);
    let mut turns = Turns::new();
    let _ = writer.write(&[0; RING], &mut || Err(()));
    table.mark();
    let mut buffer = [0; 256];
    turns.refused(0);
    let step = |turns: &mut Turns, table: &mut Table, now| {
        turns.step(table, None, now, &mut [0; 256], &mut |b| b.len())
    };
    assert_eq!(step(&mut turns, &mut table, 1), Step::Took(TURN));
    assert_eq!(step(&mut turns, &mut table, 2), Step::Done);
    // Its own side is not held back.
    assert_eq!(turns.step(&mut table, Some(true), 3, &mut buffer, &mut |b| b.len()), Step::Took(256));
    assert_eq!(step(&mut turns, &mut table, CLAIM + 1), Step::Took(256));
}

#[test]
fn a_message_waits_for_its_own_side() {
    let mut turns = Turns::new();
    assert!(turns.message_may(0, 0, 0));
    assert!(!turns.message_may(0, 1, 0));
    assert!(!turns.message_may(0, 0, 1), "the other side has not had its turn");
}
