use std::vec;
use std::vec::Vec;

use nacre_usb::CONFIGURATION_MAX;
use nacre_usb::bind::Kind;
use nacre_usb::request::{Setup, class, standard};

use crate::fake::{CLEAR, ECM, Fake, MAC, NCM, Shape, parameters};
use crate::ncm::{self, Builder, Fault, Parameters, Push, datagrams};
use crate::notify::{Event, Reader};
use crate::{Adapter, Error, FRAME_MAX, PipeError, RECOVERY_NS, RECOVERY_WINDOW_NS, Target, ecm, strings};

fn frame(length: usize, seed: u8) -> Vec<u8> {
    (0..length).map(|n| seed.wrapping_add(n as u8)).collect()
}

fn adapter(fake: Fake) -> Adapter<Fake> {
    let target = Target { interface: 0, configuration: 1, speed: fake.speed };
    Adapter::new(fake, target)
}

fn start(adapter: &mut Adapter<Fake>) -> Result<crate::Info, Error> {
    let mut scratch = [0; CONFIGURATION_MAX];
    adapter.start(&mut scratch)
}

fn started(shape: Shape) -> Adapter<Fake> {
    let mut a = adapter(Fake::new(shape));
    start(&mut a).expect("starts");
    a
}

/// The frames of a transfer, and what was said of it.
fn frames_of(a: &mut Adapter<Fake>, transfer: &[u8]) -> (Vec<Vec<u8>>, usize, Option<Fault>) {
    let mut inbound = a.receive(transfer);
    let mut got = Vec::new();
    while let Some(f) = inbound.next(transfer) {
        got.push(f.to_vec());
    }
    assert!(inbound.is_done());
    (got, inbound.dropped(), inbound.fault())
}

fn codes(log: &[(u8, u16, u16, Vec<u8>)]) -> Vec<(u8, u16, u16)> {
    log.iter().map(|(r, v, i, _)| (*r, *v, *i)).collect()
}

const SET_INTERFACE: u8 = standard::SET_INTERFACE;
const FILTER: u8 = class::SET_ETHERNET_PACKET_FILTER;

// The adapter.

#[test]
fn ecm_start() {
    let mut a = adapter(Fake::new(ECM));
    let info = start(&mut a).unwrap();
    assert_eq!(info.grant.kind(), Kind::Ecm);
    assert_eq!(info.mac, MAC);
    assert_eq!(info.ncm, None);
    assert!(info.filtered && !info.only_setting);
    assert_eq!((info.bulk_in(), info.bulk_out(), info.interrupt()), ((0x82, 512), (0x03, 512), Some((0x81, 16))));
    assert_eq!((info.receive_bytes(), info.send_bytes()), (ecm::RECEIVE_BYTES, FRAME_MAX));
    assert_eq!(codes(&a.pipe().log), [(SET_INTERFACE, 0, 1), (SET_INTERFACE, 1, 1), (FILTER, 0x0c, 0)]);
    assert!(a.link());
}

#[test]
fn ncm_start() {
    let mut a = adapter(Fake::new(NCM));
    let info = start(&mut a).unwrap();
    assert_eq!(info.grant.kind(), Kind::Ncm);
    assert_eq!((info.receive_bytes(), info.send_bytes()), (ncm::BLOCK_MAX, ncm::BLOCK_MAX));
    let log = a.pipe().take_log();
    assert_eq!(
        codes(&log),
        [
            (SET_INTERFACE, 0, 1),
            (class::GET_NTB_PARAMETERS, 0, 0),
            (SET_INTERFACE, 0, 1),
            (class::SET_NTB_INPUT_SIZE, 0, 0),
            (SET_INTERFACE, 1, 1),
            (FILTER, 0x0c, 0),
        ]
    );
    assert_eq!(log[3].3, (ncm::BLOCK_MAX as u32).to_le_bytes());
}

#[test]
fn ncm_format_is_set_only_where_there_are_two() {
    let mut fake = Fake::new(NCM);
    fake.parameters[2] = 3;
    let mut a = adapter(fake);
    start(&mut a).unwrap();
    assert!(codes(&a.pipe().log).contains(&(class::SET_NTB_FORMAT, 0, 0)));
}

#[test]
fn a_single_setting_is_never_selected() {
    let shape = Shape { only_setting: true, ..ECM };
    let mut a = adapter(Fake::new(shape));
    let info = start(&mut a).unwrap();
    assert!(info.only_setting);
    a.recover().unwrap();
    a.stop();
    assert!(a.pipe().log.iter().all(|l| l.0 != SET_INTERFACE));
}

#[test]
fn a_refused_filter_is_passed_over() {
    let mut fake = Fake::new(NCM);
    fake.fails.push((FILTER, PipeError::Stall));
    let mut a = adapter(fake);
    assert!(!start(&mut a).unwrap().filtered);
}

/// Changes byte `at` of the descriptor of the adapter's configuration that
/// starts with `head`.
fn patch(f: &mut Fake, head: &[u8], at: usize, value: u8) {
    let config = &mut f.configurations[1];
    let found = config.windows(head.len()).position(|w| w == head).unwrap();
    config[found + at] = value;
}

#[test]
fn the_largest_datagram_is_set_where_it_can_be() {
    // `bmNetworkCapabilities`, bit 3.
    let capable = || {
        let mut fake = Fake::new(NCM);
        patch(&mut fake, &[6, 0x24, 0x1a], 5, 1 << 3);
        fake
    };
    let mut a = adapter(capable());
    assert!(start(&mut a).unwrap().sets_datagram_size);
    let log = a.pipe().take_log();
    let at = log.iter().position(|l| l.0 == class::SET_MAX_DATAGRAM_SIZE).unwrap();
    assert_eq!(log[at].3, (FRAME_MAX as u16).to_le_bytes());
    assert_eq!(codes(&log[at + 1..at + 2]), [(SET_INTERFACE, 1, 1)], "in setting 0");
    a.recover().unwrap();
    assert!(codes(&a.pipe().log).iter().any(|l| l.0 == class::SET_MAX_DATAGRAM_SIZE));
    for (error, ok) in [(PipeError::Stall, true), (PipeError::Timeout, false)] {
        let mut fake = capable();
        fake.fails.push((class::SET_MAX_DATAGRAM_SIZE, error));
        assert_eq!(start(&mut adapter(fake)).is_ok(), ok, "{error:?}");
    }
    assert!(!codes(&started(NCM).pipe().log).iter().any(|l| l.0 == class::SET_MAX_DATAGRAM_SIZE));
}

#[test]
fn what_stops_a_start() {
    type Change = fn(&mut Fake);
    let cases: [(Change, Error); 9] = [
        (|f| f.mac[2] = b'G', Error::Mac),
        (|f| patch(f, &[13, 0x24, 0x0f], 8, 0xe9), Error::Segment),
        (|f| f.parameters[2] = 2, Error::Parameters),
        (|f| f.parameters.truncate(27), Error::Parameters),
        (|f| f.device[0] = 17, Error::Descriptors),
        (|f| f.configurations[1][5] = 7, Error::Descriptors),
        (|f| f.configurations[1][14] = 0xff, Error::NotAdapter),
        (|f| f.fails.push((SET_INTERFACE, PipeError::Stall)), Error::Control(PipeError::Stall)),
        (|f| f.fails.push((class::SET_NTB_INPUT_SIZE, PipeError::Timeout)), Error::Control(PipeError::Timeout)),
    ];
    for (number, (change, error)) in cases.into_iter().enumerate() {
        let mut fake = Fake::new(NCM);
        change(&mut fake);
        let mut a = adapter(fake);
        assert_eq!(start(&mut a), Err(error), "case {number}");
        assert!(a.info().is_none() && !a.link() && a.ended().is_none(), "case {number}");
    }
}

#[test]
fn a_removal_at_any_step_ends_the_adapter() {
    for shape in [ECM, NCM] {
        let mut after = 0;
        loop {
            let mut fake = Fake::new(shape);
            fake.leaves_after = Some(after);
            let mut a = adapter(fake);
            match start(&mut a) {
                Ok(_) => break,
                Err(error) => assert_eq!(error, Error::Removed, "after {after}"),
            }
            assert_eq!(a.ended(), Some(Error::Removed));
            assert_eq!(start(&mut a), Err(Error::Removed));
            assert_eq!(a.recover(), Err(Error::Removed));
            after += 1;
        }
        assert!(after >= 8);
    }
}

#[test]
fn stop_leaves_the_data_interface_without_traffic() {
    let mut a = started(ECM);
    a.pipe().take_log();
    a.stop();
    assert_eq!(codes(&a.pipe().log), [(FILTER, 0, 0), (SET_INTERFACE, 0, 1)]);
    assert!(!a.link() && a.info().is_none());
    assert_eq!(a.recover(), Err(Error::NotStarted));
    let mut out = [0; FRAME_MAX];
    assert_eq!(a.send(&mut out, [&frame(60, 0)[..]]), None);
    assert!(a.receive(&frame(60, 0)).is_done());
}

#[test]
fn recovery_sets_the_adapter_up_again() {
    let mut a = started(NCM);
    assert_eq!(a.notification(&notification(0, 0, &[])), Some(Event::Link(false)));
    let mut out = [0; ncm::BLOCK_MAX];
    let one = frame(60, 1);
    a.send(&mut out, [&one[..]]).unwrap();
    a.pipe().take_log();
    a.recover().unwrap();
    assert!(a.link(), "unknown again, so up");
    let log = codes(&a.pipe().log);
    // The interrupt endpoint is cleared before the working setting is
    // selected, the others after.
    assert_eq!(log[..2], [(CLEAR, 0, 0x81), (SET_INTERFACE, 0, 1)]);
    assert_eq!(log[log.len() - 2..], [(CLEAR, 0, 0x82), (CLEAR, 0, 0x03)]);
    a.send(&mut out, [&one[..]]).unwrap();
    assert_eq!(out[6..8], [0, 0], "the sequence starts again");
}

#[test]
fn recoveries_are_counted() {
    let mut a = started(ECM);
    for _ in 0..3 {
        a.recover().unwrap();
    }
    // Quiet for long enough since the last one ended: they are forgotten.
    a.pipe().now += RECOVERY_WINDOW_NS;
    for _ in 0..3 {
        a.recover().unwrap();
        a.pipe().now += RECOVERY_WINDOW_NS - 1;
    }
    // Not quiet since the last one, however far back the first of the three
    // is.
    a.pipe().take_log();
    assert_eq!(a.recover(), Err(Error::Failed));
    assert!(a.pipe().log.is_empty());
    assert_eq!(a.ended(), Some(Error::Failed));
}

#[test]
fn a_recovery_has_one_time_limit() {
    for (shape, slow) in [(ECM, 2), (NCM, 2), (ECM, 10), (NCM, 1)] {
        let mut a = started(shape);
        a.pipe().slow = slow * 1_000_000_000;
        let before = a.pipe().now;
        assert_eq!(a.recover(), Err(Error::Failed), "{slow} s a request");
        assert!(a.pipe().now - before <= RECOVERY_NS, "{slow}: {}", a.pipe().now - before);
    }
}

#[test]
fn a_recovery_that_fails_ends_the_adapter() {
    let mut a = started(ECM);
    a.pipe().fails.push((CLEAR, PipeError::Timeout));
    assert_eq!(a.recover(), Err(Error::Failed));
    let mut a = started(ECM);
    a.pipe().leaves_after = Some(1);
    assert_eq!(a.recover(), Err(Error::Removed));
}

// Sending and receiving through the adapter.

#[test]
fn a_cut_ecm_receive_drops_the_rest_of_its_frame() {
    for shape in [ECM, Shape { only_setting: true, ..ECM }] {
        let mut a = started(shape);
        a.receive_cut(0);
        assert_eq!(frames_of(&mut a, &frame(490, 1)).0.len(), 1, "nothing had moved");
        // Stopped after 1024 of 1514 bytes.
        a.receive_cut(1024);
        a.receive_cut(0);
        assert_eq!(frames_of(&mut a, &frame(490, 1)), (vec![], 1, None));
        assert_eq!(frames_of(&mut a, &frame(490, 1)).0.len(), 1);
        // A recovery that selects no setting flushes nothing.
        a.receive_cut(1024);
        a.recover().unwrap();
        assert_eq!(frames_of(&mut a, &frame(490, 1)).0.len(), usize::from(!shape.only_setting));
    }
}

#[test]
fn a_frame_can_wait() {
    let mut a = started(NCM);
    let frames = [frame(60, 1), frame(70, 2), frame(80, 3)];
    let mut out = [0; ncm::BLOCK_MAX];
    let length = a.send(&mut out, frames.iter().map(Vec::as_slice)).unwrap().length;
    let mut inbound = a.receive(&out[..length]);
    for f in &frames {
        assert!(!inbound.is_done());
        // Other transfers and notifications come in between.
        assert!(!a.receive(&out[..length]).is_done());
        assert_eq!(inbound.next(&out[..length]), Some(&f[..]));
    }
    assert!(inbound.is_done());
    assert_eq!(inbound.next(&out[..length]), None);
    // Other bytes than were given: nothing is read outside them.
    let mut inbound = a.receive(&out[..length]);
    assert_eq!(inbound.next(&out[..20]), None);
    assert!(inbound.is_done());
    assert_eq!(inbound.fault(), Some(Fault::BlockLength));
}

#[test]
fn ecm_data() {
    let mut a = started(ECM);
    let (short, round, bad) = (frame(60, 1), frame(1024, 2), frame(FRAME_MAX + 1, 3));
    let mut out = [0; FRAME_MAX];
    let send = a.send(&mut out, [&short[..], &round[..]]).unwrap();
    assert_eq!((send.length, send.zero_packet, send.frames), (60, false, 1));
    assert_eq!(out[..60], short[..]);
    let send = a.send(&mut out, [&bad[..], &round[..]]).unwrap();
    assert_eq!((send.length, send.zero_packet, send.frames), (1024, true, 2));
    assert_eq!(a.send(&mut out, [&bad[..]]).map(|s| (s.length, s.frames)), Some((0, 1)));
    assert_eq!(a.send(&mut out, core::iter::empty()), None);
    assert_eq!(a.send(&mut out[..100], [&short[..]]), None);

    let mut got = Vec::new();
    for length in [60, FRAME_MAX, 0, 13, FRAME_MAX + 1] {
        got.extend(frames_of(&mut a, &frame(length, 4)).0.iter().map(Vec::len));
    }
    assert_eq!(got, [60, FRAME_MAX]);
}

#[test]
fn an_ecm_segment_that_is_too_long_is_dropped_whole() {
    let mut r = ecm::Receiver::default();
    let full = vec![1; ecm::RECEIVE_BYTES];
    let piece = frame(100, 0);
    assert_eq!(r.receive(&full), ecm::Received::Dropped);
    assert_eq!(r.receive(&full), ecm::Received::Dropped);
    assert_eq!(r.receive(&piece), ecm::Received::Dropped, "its end");
    assert_eq!(r.receive(&piece), ecm::Received::Frame(&piece));
}

#[test]
fn ncm_data_both_ways() {
    let mut a = started(NCM);
    let frames = [frame(14, 1), frame(60, 2), frame(FRAME_MAX, 3)];
    let mut out = [0; ncm::BLOCK_MAX];
    let send = a.send(&mut out, frames.iter().map(Vec::as_slice)).unwrap();
    assert_eq!((send.frames, send.zero_packet), (3, false));
    let (got, dropped, fault) = frames_of(&mut a, &out[..send.length]);
    assert_eq!((got.as_slice(), dropped, fault), (&frames[..], 0, None));
    assert_eq!(frames_of(&mut a, &[]), (vec![], 0, None));
    let long = vec![0; ncm::BLOCK_MAX + 1];
    assert_eq!(frames_of(&mut a, &long), (vec![], 0, Some(Fault::BlockLength)));
}

#[test]
fn ncm_blocks_hold_what_fits() {
    let mut a = started(NCM);
    let big = frame(FRAME_MAX, 7);
    let mut out = [0; ncm::BLOCK_MAX];
    let send = a.send(&mut out, core::iter::repeat_n(&big[..], 100)).unwrap();
    assert_eq!(send.frames, 10);
    assert_eq!(datagrams(&out[..send.length]).count(), 10);
    let small = frame(60, 7);
    let send = a.send(&mut out, core::iter::repeat_n(&small[..], 100)).unwrap();
    assert_eq!(send.frames, ncm::SEND_MAX);
    assert_eq!(out[6..8], [1, 0]);
}

// Notifications.

fn notification(code: u8, value: u16, data: &[u8]) -> Vec<u8> {
    let [v0, v1] = value.to_le_bytes();
    let mut out = vec![0xa1, code, v0, v1, 0, 0, data.len() as u8, 0];
    out.extend(data);
    out
}

fn speed() -> Vec<u8> {
    notification(0x2a, 0, &[0x00, 0xca, 0x9a, 0x3b, 0x00, 0xc2, 0xeb, 0x0b])
}

const SPEED: Event = Event::Speed { down: 1_000_000_000, up: 200_000_000 };

#[test]
fn notifications_in_one_packet_or_several() {
    for packet in [8u16, 16, 64] {
        let mut r = Reader::new(0, packet);
        for (bytes, event) in [(speed(), SPEED), (notification(0, 1, &[]), Event::Link(true))] {
            let mut said: Vec<_> = bytes.chunks(usize::from(packet)).filter_map(|p| r.feed(p)).collect();
            // A transfer of a multiple of the packet size ends with a packet
            // of no bytes, or does not; both are read.
            said.extend(r.feed(&[]));
            assert_eq!(said, [event], "packets of {packet}");
        }
    }
}

#[test]
fn what_is_no_notification() {
    let mut r = Reader::new(0, 16);
    let mut other_interface = notification(0, 0, &[]);
    other_interface[4] = 1;
    let mut not_ours = notification(0, 0, &[]);
    not_ours[0] = 0x21;
    let mut long = notification(0, 0, &[]);
    long[6] = 9;
    for bytes in [other_interface, not_ours, long, notification(0, 2, &[]), notification(1, 0, &[]), vec![0xa1, 0]] {
        assert_eq!(r.feed(&bytes), None, "{bytes:?}");
    }
    // Half of one, cut off by a short packet, does not join the next.
    let mut r = Reader::new(0, 16);
    assert_eq!(r.feed(&speed()[..10]), None);
    assert_eq!(r.feed(&notification(0, 1, &[])), Some(Event::Link(true)));
}

#[test]
fn a_long_notification_is_skipped_to_its_end() {
    let mut r = Reader::new(0, 8);
    let mut long = notification(0, 0, &[]);
    long[6] = 32;
    assert_eq!(r.feed(&long), None);
    // Its data looks like a notification.
    assert_eq!(r.feed(&notification(0, 0, &[])), None);
    assert_eq!(r.feed(&[0; 3]), None);
    assert_eq!(r.feed(&notification(0, 1, &[])), Some(Event::Link(true)));
}

#[test]
fn an_unknown_long_notification_is_passed_over_by_its_length() {
    // 24 bytes of data in full packets, and no packet of no bytes after.
    for packet in [8usize, 16] {
        let mut r = Reader::new(0, packet as u16);
        let long = notification(0x77, 0, &[0xa1; 24]);
        assert_eq!(long.len() % packet, 0);
        assert!(long.chunks(packet).all(|p| r.feed(p).is_none()));
        let said: Vec<_> = notification(0, 0, &[]).chunks(packet).filter_map(|p| r.feed(p)).collect();
        assert_eq!(said, [Event::Link(false)], "packets of {packet}");
    }
}

#[test]
fn the_link_is_reported_when_it_changes() {
    let mut a = started(ECM);
    assert_eq!(a.notification(&notification(0, 1, &[])), None);
    assert_eq!(a.notification(&notification(0, 0, &[])), Some(Event::Link(false)));
    assert!(!a.link());
    assert_eq!(a.notification(&speed()[..16]), Some(SPEED));
    assert_eq!(a.speed(), Some((1_000_000_000, 200_000_000)));
    assert_eq!(a.notification(&speed()[..16]), None, "said before");
}

// Strings.

#[test]
fn strings() {
    let fake = Fake::new(ECM);
    assert_eq!(strings::mac(&fake.mac), Some(MAC));
    let lower = |text: &str| {
        let mut out = vec![26, 3];
        out.extend(text.bytes().flat_map(|b| [b, 0]));
        strings::mac(&out)
    };
    assert_eq!(lower("02aabbccddee"), Some(MAC));
    for text in ["000000000000", "01AABBCCDDEE", "02AABBCCDDEG", "+2AABBCCDDEE"] {
        assert_eq!(lower(text), None, "{text}");
    }
    let mut short = fake.mac.clone();
    short[0] = 24;
    assert_eq!(strings::mac(&short), None);
    assert_eq!(strings::mac(&fake.mac[..25]), None);
    let mut high = fake.mac.clone();
    high[3] = 1;
    assert_eq!(strings::mac(&high), None);
    assert_eq!(strings::language(&[4, 3, 9, 4]), Some(0x0409));
    assert_eq!(strings::language(&[2, 3, 9, 4]), None);
    assert_eq!(strings::language(&[4, 2, 9, 4]), None);
}

// Blocks from the device.

fn words(out: &mut [u8], at: usize, words: &[u16]) {
    for (n, word) in words.iter().enumerate() {
        out[at + 2 * n..at + 2 * n + 2].copy_from_slice(&word.to_le_bytes());
    }
}

/// A block of `length` bytes whose first table is at `first`.
fn block(length: usize, first: u16) -> Vec<u8> {
    let mut out = vec![0; length];
    out[..4].copy_from_slice(b"NCMH");
    words(&mut out, 4, &[12, 0, length as u16, first]);
    out
}

/// A table at `at` with these entries and the empty one.
fn table(out: &mut [u8], at: usize, next: u16, entries: &[(u16, u16)]) {
    out[at..at + 4].copy_from_slice(b"NCM0");
    let length = (8 + 4 * (entries.len() + 1)).max(16);
    words(out, at + 4, &[length as u16, next]);
    for (n, &(index, size)) in entries.iter().enumerate() {
        words(out, at + 8 + 4 * n, &[index, size]);
    }
}

fn read(bytes: &[u8]) -> (Vec<usize>, Option<Fault>) {
    let mut d = datagrams(bytes);
    let lengths = d.by_ref().map(<[u8]>::len).collect();
    (lengths, d.fault())
}

#[test]
fn a_good_block_with_two_tables_in_any_order() {
    let mut b = block(256, 64);
    table(&mut b, 64, 12, &[(100, 60)]);
    table(&mut b, 12, 0, &[(160, 20), (180, 14)]);
    assert_eq!(read(&b), (vec![60, 20, 14], None));
    // A block length of 0 is the transfer's.
    words(&mut b, 8, &[0]);
    assert_eq!(read(&b), (vec![60, 20, 14], None));
    // Bytes after the block are not looked at.
    words(&mut b, 8, &[256]);
    b.extend([0xff; 16]);
    assert_eq!(read(&b), (vec![60, 20, 14], None));
}

#[test]
fn hostile_blocks() {
    let good = || {
        let mut b = block(128, 12);
        table(&mut b, 12, 0, &[(32, 60)]);
        b
    };
    assert_eq!(read(&good()), (vec![60], None));
    let with = |at: usize, word: u16| {
        let mut b = good();
        words(&mut b, at, &[word]);
        read(&b)
    };
    assert_eq!(read(&[]), (vec![], Some(Fault::Header)));
    assert_eq!(read(&good()[..11]), (vec![], Some(Fault::Header)));
    assert_eq!(with(0, 0), (vec![], Some(Fault::Header)));
    assert_eq!(with(4, 16), (vec![], Some(Fault::Header)));
    assert_eq!(with(8, 129), (vec![], Some(Fault::BlockLength)));
    assert_eq!(with(8, 11), (vec![], Some(Fault::BlockLength)));
    for index in [0, 8, 14, 116, 128, 0xfffc] {
        assert_eq!(with(10, index), (vec![], Some(Fault::Index)), "table at {index}");
    }
    for (at, word) in [(12, 0), (16, 12), (16, 18), (16, 120), (16, 0xfffc)] {
        assert_eq!(with(at, word), (vec![], Some(Fault::Table)), "word {word} at {at}");
    }
    // The next table's index.
    assert_eq!(with(18, 0xfffc), (vec![60], Some(Fault::Index)));
    assert_eq!(with(18, 6), (vec![60], Some(Fault::Index)));
    // The datagram.
    assert_eq!(with(20, 8), (vec![], Some(Fault::Datagram)));
    assert_eq!(with(20, 69), (vec![], Some(Fault::Datagram)));
    assert_eq!(with(20, 0xffff), (vec![], Some(Fault::Datagram)));
    assert_eq!(with(22, 0xffff), (vec![], Some(Fault::Datagram)));
}

#[test]
fn a_table_must_end_with_an_empty_entry() {
    let mut b = block(128, 12);
    table(&mut b, 12, 0, &[(32, 20), (52, 20)]);
    words(&mut b, 16, &[16]);
    assert_eq!(read(&b), (vec![20, 20], Some(Fault::Table)));
}

#[test]
fn frames_of_the_wrong_length_are_dropped() {
    let mut b = block(4096, 12);
    table(&mut b, 12, 0, &[(100, 13), (200, FRAME_MAX as u16 + 1), (2000, 14)]);
    let mut d = datagrams(&b);
    assert_eq!(d.by_ref().map(<[u8]>::len).collect::<Vec<_>>(), [14]);
    assert_eq!((d.dropped(), d.fault()), (2, None));
}

#[test]
fn a_chain_that_loops_ends() {
    // To itself, with no datagram: only the tables' lengths end it.
    let mut b = block(2048, 12);
    table(&mut b, 12, 12, &[]);
    assert_eq!(read(&b), (vec![], Some(Fault::Chain)));
    let mut b = block(64, 12);
    table(&mut b, 12, 12, &[]);
    assert_eq!(read(&b), (vec![], Some(Fault::Chain)));
}

#[test]
fn a_block_with_forty_tables_is_read_whole() {
    let mut b = block(4096, 12);
    for n in 0..40u16 {
        let next = if n == 39 { 0 } else { 12 + 16 * (n + 1) };
        table(&mut b, usize::from(12 + 16 * n), next, &[(1000 + 20 * n, 14)]);
    }
    assert_eq!(read(&b), (vec![14; 40], None));
}

#[test]
fn datagrams_over_each_other_are_limited() {
    // Eight entries that all name the same 100 bytes of a block of 300.
    let mut b = block(300, 12);
    table(&mut b, 12, 0, &[(100, 100); 8]);
    assert_eq!(read(&b), (vec![100; 3], Some(Fault::Excess)));
    // More of them than the count allows.
    let mut b = block(60_000, 12);
    table(&mut b, 12, 0, &[(30_000, 14); ncm::DATAGRAMS_MAX + 1]);
    assert_eq!(read(&b), (vec![14; ncm::DATAGRAMS_MAX], Some(Fault::Excess)));
}

#[test]
fn every_cut_and_every_changed_byte_is_read_without_a_panic() {
    let mut a = started(NCM);
    let frames = [frame(60, 1), frame(70, 2)];
    let mut out = [0; ncm::BLOCK_MAX];
    let length = a.send(&mut out, frames.iter().map(Vec::as_slice)).unwrap().length;
    let good = out[..length].to_vec();
    for cut in 0..length {
        read(&good[..cut]);
    }
    for at in 0..length {
        for value in [0, 1, 4, 12, 0x7f, 0xff] {
            let mut b = good.clone();
            b[at] = value;
            assert!(read(&b).0.len() <= ncm::DATAGRAMS_MAX);
        }
    }
}

// Blocks to the device.

fn built(with: Parameters, lengths: &[usize], packet: u16) -> Vec<u8> {
    let mut out = vec![0xee; ncm::BLOCK_MAX];
    let mut b = Builder::new(&mut out, with).unwrap();
    for &n in lengths {
        assert_eq!(b.push(&frame(n, 9)), Push::Taken);
    }
    let length = b.finish(0x1234, packet).unwrap();
    out.truncate(length);
    out
}

fn entries(block: &[u8]) -> Vec<(usize, usize)> {
    let at = usize::from(u16::from_le_bytes([block[10], block[11]]));
    let word = |n| usize::from(u16::from_le_bytes([block[n], block[n + 1]]));
    (0..).map(|n| (word(at + 8 + 4 * n), word(at + 10 + 4 * n))).take_while(|&(i, _)| i != 0).collect()
}

#[test]
fn frames_and_the_table_are_aligned_as_the_device_asks() {
    for (divisor, remainder, alignment) in
        [(1, 0, 4), (4, 0, 4), (32, 0, 16), (512, 2, 8), (2048, 14, 2048), (3, 1, 4), (4096, 0, 4096)]
    {
        let with = Parameters::parse(&parameters(16384, 16384, divisor, remainder, alignment, 0)).unwrap();
        assert_eq!((with.divisor, with.remainder, with.alignment), (divisor, remainder, alignment));
        // A divisor of 4096 leaves room for two frames and the table.
        let lengths: &[usize] = if divisor == 4096 { &[60, 61] } else { &[60, 61, 62] };
        let b = built(with, lengths, 512);
        let at = usize::from(u16::from_le_bytes([b[10], b[11]]));
        assert_eq!(at % usize::from(alignment), 0);
        assert_eq!(b[..10], [b'N', b'C', b'M', b'H', 12, 0, 0x34, 0x12, b.len() as u8, (b.len() >> 8) as u8]);
        for (index, length) in entries(&b) {
            assert_eq!((index + 14) % usize::from(divisor), usize::from(remainder));
            assert_eq!(b[index..index + length], frame(length, 9)[..]);
        }
        assert_eq!(entries(&b).len(), lengths.len());
        assert_eq!(read(&b), (lengths.to_vec(), None));
    }
}

#[test]
fn bad_alignments_are_replaced() {
    for (divisor, remainder, alignment) in [(0, 0, 0), (4, 4, 3), (8, 100, 12)] {
        let p = Parameters::parse(&parameters(16384, 16384, divisor, remainder, alignment, 0)).unwrap();
        assert_eq!((p.divisor, p.remainder, p.alignment), (4, 2, 4), "{divisor} {remainder} {alignment}");
    }
}

#[test]
fn lawful_values_that_cannot_be_met_refuse_the_adapter() {
    for (out_max, divisor, remainder, alignment) in
        [(2048, 2048, 0, 4), (16384, 32768, 0, 4), (16384, 4, 2, 32768), (1543, 4, 2, 4)]
    {
        let bytes = parameters(16384, out_max, divisor, remainder, alignment, 0);
        assert_eq!(Parameters::parse(&bytes), None, "{out_max} {divisor} {alignment}");
    }
    // What holds one full frame is enough.
    let p = Parameters::parse(&parameters(16384, 1600, 4, 2, 4, 0)).unwrap();
    assert_eq!(p.send_bytes(), 1600);
    assert_eq!(read(&built(p, &[FRAME_MAX], 64)).0, [FRAME_MAX]);
}

#[test]
fn parameters_are_limited_or_refused() {
    let p = |in_max, out_max, datagrams| Parameters::parse(&parameters(in_max, out_max, 4, 2, 4, datagrams));
    assert_eq!(p(2047, 16384, 0), None);
    assert_eq!(p(16384, 0, 0), None);
    let big = p(u32::MAX, u32::MAX, u16::MAX).unwrap();
    assert_eq!((big.receive_bytes(), big.send_bytes(), big.datagrams), (ncm::BLOCK_MAX, ncm::BLOCK_MAX, 32));
    let small = p(2048, 2048, 2).unwrap();
    assert_eq!((small.receive_bytes(), small.send_bytes(), small.datagrams), (2048, 2048, 2));
    let mut out = [0; 2048];
    let mut b = Builder::new(&mut out, small).unwrap();
    let f = frame(14, 0);
    assert_eq!((b.push(&f), b.push(&f), b.push(&f)), (Push::Taken, Push::Taken, Push::Full));
    assert!(Builder::new(&mut out[..2047], small).is_none());
    let mut b = Builder::new(&mut out, small).unwrap();
    assert_eq!((b.push(&frame(13, 0)), b.push(&frame(FRAME_MAX + 1, 0))), (Push::Bad, Push::Bad));
    assert_eq!(b.finish(0, 512), None);
}

#[test]
fn a_block_filled_to_the_last_byte_keeps_room_for_its_end() {
    // Ten full frames and one that would end the block at exactly its largest
    // size, under a device that takes more: that one does not go in.
    let with = Parameters::parse(&parameters(16384, 20_000, 4, 2, 4, 0)).unwrap();
    let mut out = [0; ncm::BLOCK_MAX];
    let mut b = Builder::new(&mut out, with).unwrap();
    for _ in 0..10 {
        assert_eq!(b.push(&frame(FRAME_MAX, 0)), Push::Taken);
    }
    assert_eq!(b.push(&frame(1156, 0)), Push::Full);
    assert_eq!(b.push(&frame(1152, 0)), Push::Taken);
    assert_eq!(b.finish(0, 512), Some(16380));
}

#[test]
fn a_block_ends_with_a_short_packet() {
    // Frames of every length: no block shorter than the device's largest is a
    // multiple of the packet size, and none is over its room.
    for out_max in [1600u32, 2048, 3000, 16384, 32768] {
        let with = Parameters::parse(&parameters(16384, out_max, 4, 2, 4, 0)).unwrap();
        for packet in [64u16, 512, 1024] {
            for n in 14..=FRAME_MAX {
                let b = built(with, &[n], packet);
                assert!(b.len() % usize::from(packet) != 0 || b.len() == out_max as usize, "{n} {packet}");
                assert!(b.len() <= with.send_bytes());
            }
        }
    }
    // A block filled to the last byte, under a device that takes more and one
    // that does not.
    for out_max in [2048u32, 20_000, 16384] {
        let with = Parameters::parse(&parameters(16384, out_max, 4, 2, 4, 0)).unwrap();
        for last in 14..200 {
            let mut out = vec![0; with.send_bytes()];
            let mut b = Builder::new(&mut out, with).unwrap();
            while b.push(&frame(last, 0)) == Push::Taken {}
            let length = b.finish(0, 64).unwrap();
            assert!(length <= with.send_bytes());
            assert!(length % 64 != 0 || length == out_max as usize, "{out_max} {last} {length}");
        }
    }
}

#[test]
fn every_request_is_one_xhci_allows() {
    use nacre_usb::bind::{PortPath, Named, bind, Outcome};
    use nacre_usb::descriptor::{Configuration, Device};
    use nacre_usb::filter::Session;
    for shape in [ECM, NCM] {
        let mut fake = Fake::new(shape);
        fake.parameters[2] = 3;
        if shape.ncm {
            patch(&mut fake, &[6, 0x24, 0x1a], 5, 1 << 3);
        }
        let device = Device::parse(&fake.device, fake.device[..8].try_into().unwrap(), fake.speed).unwrap();
        let config = Configuration::parse(&fake.configurations[1], fake.speed).unwrap();
        let port = PortPath::root(1).unwrap();
        let named = Named { keyboard: None, net: Some(port), mouse: None };
        let Some(Outcome::Bound(grant)) = bind(&device, &config, port, &named).get(0) else {
            panic!("not bound");
        };
        let session = Session::new(grant);
        let mut a = adapter(fake);
        start(&mut a).unwrap();
        a.recover().unwrap();
        a.stop();
        let interfaces = a.pipe().take_log();
        assert!(!interfaces.is_empty());
        for (request, value, index, data) in interfaces {
            if request == CLEAR {
                assert!(data.is_empty());
                continue;
            }
            let length = match request {
                class::GET_NTB_PARAMETERS => 28,
                _ => data.len() as u16,
            };
            let request_type = match request {
                SET_INTERFACE => 0x01,
                class::GET_NTB_PARAMETERS => 0xa1,
                _ => 0x21,
            };
            let setup = Setup { request_type, request, value, index, length };
            assert!(session.permit(setup, 4096).is_ok(), "{setup:?}");
        }
    }
}
