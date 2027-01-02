//! Against a fake shaped like the ASIX AX88179B, the adapter the owner has.
//! **Of the real device only this is known:** its ids, that it runs at
//! SuperSpeed, and that it is CDC NCM in the configuration of value 2. Every
//! other number here is assumed (the descriptors: `usb/tests/sets`,
//! `net_ax88179b_assumed`). These tests show that a device so made is served
//! and that one that answers wrongly ends in an error; they do not show what
//! the real chip answers.

use std::vec;
use std::vec::Vec;

use nacre_usb::bind::{self, Kind, Named, Outcome, PortPath, Why};
use nacre_usb::descriptor::Configuration;
use nacre_usb::request::{class, standard};
use nacre_usb::{CONFIGURATION_MAX, Speed};

use crate::fake::{CLEAR, Fake, NCM};
use crate::ncm::{self, Fault};
use crate::{Adapter, Error, FRAME_MAX, FRAME_MIN, Info, PipeError, Target};

#[path = "../../usb/tests/sets/mod.rs"]
mod sets;

/// The fake adapter.
pub(crate) fn ax() -> Fake {
    let set = sets::net_ax88179b_assumed();
    let mut fake = Fake::new(NCM);
    fake.speed = Speed::Super;
    fake.device = set.device;
    fake.configurations = vec![sets::ax88179b_vendor_assumed(), set.config];
    // Assumed: 16- and 32-bit blocks, 32 KiB to the host and 16 KiB from it,
    // frames aligned so that the payload is on 4 bytes, no limit of datagrams.
    fake.parameters = crate::fake::parameters(32768, 16384, 4, 2, 4, 0);
    fake.parameters[2] = 3;
    fake
}

/// A block as a device may write it (assumed): the header, the table, then
/// the frames, each with its payload on 4 bytes.
pub(crate) fn device_block(sequence: u16, frames: &[Vec<u8>]) -> Vec<u8> {
    let table = (8 + 4 * (frames.len() + 1)).max(16);
    let mut out = vec![0; 12 + table];
    let mut entries = Vec::new();
    for frame in frames {
        while out.len() % 4 != 2 {
            out.push(0);
        }
        entries.push((out.len() as u16, frame.len() as u16));
        out.extend(frame);
    }
    let length = out.len() as u16;
    out[..4].copy_from_slice(b"NCMH");
    for (at, word) in [(4, 12), (6, sequence), (8, length), (10, 12), (16, table as u16)] {
        out[at..at + 2].copy_from_slice(&u16::to_le_bytes(word));
    }
    out[12..16].copy_from_slice(b"NCM0");
    for (n, (index, size)) in entries.into_iter().enumerate() {
        out[20 + 4 * n..22 + 4 * n].copy_from_slice(&index.to_le_bytes());
        out[22 + 4 * n..24 + 4 * n].copy_from_slice(&size.to_le_bytes());
    }
    out
}

fn frame(length: usize, seed: u8) -> Vec<u8> {
    (0..length).map(|n| seed.wrapping_add(n as u8)).collect()
}

fn adapter(fake: Fake) -> Adapter<Fake> {
    let target = Target { interface: 0, configuration: 2, speed: Speed::Super };
    Adapter::new(fake, target)
}

fn start(adapter: &mut Adapter<Fake>) -> Result<Info, Error> {
    adapter.start(&mut [0; CONFIGURATION_MAX])
}

fn started() -> Adapter<Fake> {
    let mut a = adapter(ax());
    start(&mut a).expect("starts");
    a
}

fn frames_of(a: &mut Adapter<Fake>, transfer: &[u8]) -> (Vec<Vec<u8>>, Option<Fault>) {
    let mut inbound = a.receive(transfer);
    let mut got = Vec::new();
    while let Some(f) = inbound.next(transfer) {
        got.push(f.to_vec());
    }
    (got, inbound.fault())
}

#[test]
fn the_second_configuration_is_the_one_set() {
    let set = sets::net_ax88179b_assumed();
    let (device, ncm_configuration) = (set.device(), set.configuration());
    let vendor = || Configuration::parse(&sets::ax88179b_vendor_assumed(), Speed::Super);
    let port = PortPath::root(9).unwrap();
    // With the port named or not: a vendor's function is nothing served.
    for named in [Named::default(), Named { net: Some(port), ..Named::default() }] {
        let chosen = bind::choose(&device, port, &named, [vendor(), Ok(ncm_configuration)]).unwrap().unwrap();
        assert_eq!((chosen.index, chosen.configuration.value), (1, 2));
        let bound = bind::bind(&device, &chosen.configuration, port, &named);
        match named.net {
            Some(_) => {
                assert!(matches!(bound.get(0), Some(Outcome::Bound(g)) if g.kind() == Kind::Ncm));
                assert_eq!(bound.get(1), Some(Outcome::PartOf(0)));
            }
            None => {
                assert_eq!(bound.get(0), Some(Outcome::Listed(Why::PortNotNamed)));
                assert_eq!(bound.unnamed(0), Some(Kind::Ncm));
                assert!(!bound.any_bound());
            }
        }
    }
    // Also where the vendor's configuration cannot be read.
    let mut long = sets::ax88179b_vendor_assumed();
    long[2..4].copy_from_slice(&(CONFIGURATION_MAX as u16 + 1).to_le_bytes());
    let refused = Configuration::parse(&long, Speed::Super);
    assert!(refused.is_err());
    let chosen = bind::choose(&device, port, &Named::default(), [refused, Ok(ncm_configuration)]);
    assert_eq!(chosen.unwrap().unwrap().configuration.value, 2);
}

#[test]
fn it_starts() {
    let mut a = adapter(ax());
    let info = start(&mut a).unwrap();
    assert_eq!(info.grant.kind(), Kind::Ncm);
    assert_eq!((info.bulk_in(), info.bulk_out(), info.interrupt()), ((0x82, 1024), (0x03, 1024), Some((0x81, 16))));
    assert_eq!((info.receive_bytes(), info.send_bytes()), (ncm::BLOCK_MAX, ncm::BLOCK_MAX));
    let log = a.pipe().take_log();
    let said: Vec<_> = log.iter().map(|(r, v, i, _)| (*r, *v, *i)).collect();
    assert_eq!(
        said,
        [
            (standard::SET_INTERFACE, 0, 1),
            (class::GET_NTB_PARAMETERS, 0, 0),
            (standard::SET_INTERFACE, 0, 1),
            // It says it has 32-bit blocks: 16-bit ones are asked for.
            (class::SET_NTB_FORMAT, 0, 0),
            (class::SET_NTB_INPUT_SIZE, 0, 0),
            (standard::SET_INTERFACE, 1, 1),
            (class::SET_ETHERNET_PACKET_FILTER, 0x0c, 0),
        ]
    );
    assert_eq!(log[4].3, (ncm::BLOCK_MAX as u32).to_le_bytes());
}

#[test]
fn which_requests_it_may_refuse() {
    // The two it may stall and still run.
    for code in [class::SET_ETHERNET_PACKET_FILTER] {
        let mut fake = ax();
        fake.fails.push((code, PipeError::Stall));
        assert!(start(&mut adapter(fake)).is_ok(), "{code:#x}");
    }
    // The others end the start, with the request's error. A chip that does
    // this would need a change here.
    for code in
        [class::GET_NTB_PARAMETERS, class::SET_NTB_FORMAT, class::SET_NTB_INPUT_SIZE, standard::SET_INTERFACE]
    {
        let mut fake = ax();
        fake.fails.push((code, PipeError::Stall));
        assert_eq!(start(&mut adapter(fake)), Err(Error::Control(PipeError::Stall)), "{code:#x}");
    }
}

#[test]
fn several_frames_in_one_block() {
    let mut a = started();
    let frames: Vec<_> = (0..10).map(|n| frame(FRAME_MAX, n)).collect();
    let block = device_block(0, &frames);
    assert!(block.len() <= ncm::BLOCK_MAX);
    assert_eq!(frames_of(&mut a, &block), (frames, None));
    let small: Vec<_> = (0..40).map(|n| frame(FRAME_MIN + usize::from(n), n)).collect();
    assert_eq!(frames_of(&mut a, &device_block(1, &small)), (small, None));
}

#[test]
fn a_32_bit_block_gives_no_frame() {
    // 16-bit blocks were asked for. A device that sends the other kind all
    // the same has them dropped, and counted.
    let mut a = started();
    let mut block = vec![0; 128];
    block[..4].copy_from_slice(b"ncmh");
    block[4] = 16;
    assert_eq!(frames_of(&mut a, &block), (vec![], Some(Fault::Header)));
}

#[test]
fn blocks_that_end_at_a_packet_boundary() {
    // At SuperSpeed a packet has 1024 bytes. A block of a multiple of that,
    // under the largest, is followed by a packet of no bytes; the largest is
    // not (`NCM` Table 3-1).
    let mut a = started();
    for packets in 1..=ncm::BLOCK_MAX / 1024 {
        let mut block = device_block(0, &[frame(60, packets as u8)]);
        block.resize(packets * 1024, 0);
        let length = block.len() as u16;
        block[8..10].copy_from_slice(&length.to_le_bytes());
        assert_eq!(frames_of(&mut a, &block), (vec![frame(60, packets as u8)], None), "{packets}");
        assert_eq!(frames_of(&mut a, &[]), (vec![], None));
        // A block length of 0: the transfer's end is the block's.
        block[8..10].copy_from_slice(&[0, 0]);
        assert_eq!(frames_of(&mut a, &block).0.len(), 1);
    }
    // A block cut short by a transfer that ended early.
    let block = device_block(0, &[frame(1500, 1), frame(1500, 2)]);
    for cut in (0..block.len()).step_by(1024) {
        let (got, fault) = frames_of(&mut a, &block[..cut]);
        assert!(got.is_empty() && fault == (cut > 0).then_some(Fault::BlockLength), "{cut}: {fault:?}");
    }
}

#[test]
fn no_block_to_the_device_ends_on_a_full_packet_but_the_largest() {
    for out_max in [2048, 4096, 16384, 32768] {
        let mut fake = ax();
        fake.parameters = crate::fake::parameters(16384, out_max, 4, 2, 4, 0);
        let mut a = adapter(fake);
        start(&mut a).unwrap();
        let mut out = [0; ncm::BLOCK_MAX];
        for length in FRAME_MIN..=FRAME_MAX {
            let sent = a.send(&mut out, [&frame(length, 3)[..]]).unwrap();
            assert!(!sent.zero_packet);
            assert!(sent.length % 1024 != 0 || sent.length == out_max as usize, "{length}: {}", sent.length);
        }
    }
}

/// `NETWORK_CONNECTION` of `interface`.
fn connection(interface: u8, up: bool) -> Vec<u8> {
    vec![0xa1, 0x00, u8::from(up), 0, interface, 0, 0, 0]
}

/// `CONNECTION_SPEED_CHANGE` of interface 0: 16 bytes, which fill the
/// assumed endpoint's packet exactly.
fn speed(bits: u32) -> Vec<u8> {
    let mut out = vec![0xa1, 0x2a, 0, 0, 0, 0, 8, 0];
    out.extend(bits.to_le_bytes());
    out.extend(bits.to_le_bytes());
    out
}

#[test]
fn link_and_speed_notifications() {
    let mut a = started();
    assert!(a.link(), "up until it says otherwise");
    a.notification(&connection(0, false));
    assert!(!a.link());
    a.notification(&speed(1_000_000_000));
    assert_eq!(a.speed(), Some((1_000_000_000, 1_000_000_000)));
    // A packet of no bytes after it changes nothing.
    assert_eq!(a.notification(&[]), None);
    a.notification(&connection(0, true));
    assert!(a.link());
    // Of another interface, such as the data one: not ours, and so a chip
    // that sends this would leave the link as it was.
    a.notification(&connection(1, false));
    assert!(a.link());
}

#[test]
fn a_pull_at_any_request_ends_it() {
    let mut whole = started();
    let requests = (0..)
        .find(|&n| {
            let mut fake = ax();
            fake.leaves_after = Some(n);
            let done = start(&mut adapter(fake));
            assert!(matches!(done, Ok(_) | Err(Error::Removed)), "{n}: {done:?}");
            done.is_ok()
        })
        .unwrap();
    assert!(requests > 8);
    // And at any request of a recovery, which clears three endpoints and
    // sets the parameters again.
    whole.pipe().take_log();
    whole.recover().unwrap();
    let steps = whole.pipe().log.len();
    assert_eq!(whole.pipe().log.iter().filter(|e| e.0 == CLEAR).count(), 3);
    for n in 0..steps {
        let mut a = started();
        a.pipe().leaves_after = Some(n);
        assert_eq!(a.recover(), Err(Error::Removed), "{n}");
        assert_eq!(a.ended(), Some(Error::Removed));
    }
}

/// Whatever started is within what the driver and `xhci` can do.
fn sane(a: &mut Adapter<Fake>) {
    if let Ok(info) = start(a) {
        assert!((ncm::BLOCK_MIN..=ncm::BLOCK_MAX).contains(&info.receive_bytes()) || info.ncm.is_none());
        assert!(info.send_bytes() <= ncm::BLOCK_MAX);
        assert_eq!((info.bulk_in().1, info.bulk_out().1), (1024, 1024));
    }
}

#[test]
fn every_damaged_and_cut_answer_is_taken_without_a_panic() {
    let values = |old: u8| [0, 1, 2, 7, 0x40, 0x7f, 0x80, 0xff, old.wrapping_add(1), old.wrapping_sub(1)];
    type Part = fn(&mut Fake) -> &mut Vec<u8>;
    let parts: [Part; 4] =
        [|f| &mut f.device, |f| &mut f.configurations[1], |f| &mut f.parameters, |f| &mut f.mac];
    for part in parts {
        let length = part(&mut ax()).len();
        for at in 0..length {
            for value in values(part(&mut ax())[at]) {
                let mut fake = ax();
                part(&mut fake)[at] = value;
                sane(&mut adapter(fake));
            }
            let mut fake = ax();
            part(&mut fake).truncate(at);
            sane(&mut adapter(fake));
        }
    }
}
