//! A hostile USB network adapter (`docs/design-usb.md`, stage U10): received
//! blocks and transfers, notifications, NTB parameters and the blocks built
//! under them, strings, and a start against arbitrary answers.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_usb::request::{Setup, class, standard, to};
use nacre_usb::{CONFIGURATION_MAX, Speed};
use nacre_usbnic::{Adapter, FRAME_MAX, FRAME_MIN, Pipe, PipeError, Target, ecm, ncm, notify, strings};

#[path = "../../usb/tests/sets/mod.rs"]
mod sets;

/// Each control request takes the next piece: a length of two bytes, and that
/// many bytes.
struct Answers<'a>(&'a [u8]);

impl Pipe for Answers<'_> {
    fn control(&mut self, setup: Setup, data: &mut [u8], _: u64) -> Result<usize, PipeError> {
        let (head, rest) = self.0.split_at_checked(2).ok_or(PipeError::Gone)?;
        let length = usize::from(u16::from_le_bytes([head[0], head[1]]));
        if length == 0xffff {
            self.0 = rest;
            return Err(PipeError::Stall);
        }
        if !setup.is_in() {
            self.0 = rest;
            return Ok(data.len());
        }
        let (answer, rest) = rest.split_at(length.min(rest.len()));
        self.0 = rest;
        let n = answer.len().min(data.len());
        data[..n].copy_from_slice(&answer[..n]);
        Ok(n)
    }

    fn clear_halt(&mut self, _: u8, _: u64) -> Result<(), PipeError> {
        Ok(())
    }

    fn now_ns(&mut self) -> u64 {
        0
    }
}

fn blocks(data: &[u8]) {
    let mut d = ncm::datagrams(data);
    let (mut count, mut bytes) = (0, 0);
    for frame in d.by_ref() {
        assert!((FRAME_MIN..=FRAME_MAX).contains(&frame.len()));
        count += 1;
        bytes += frame.len();
    }
    assert!(count <= ncm::DATAGRAMS_MAX && bytes <= data.len());
    assert!(d.next().is_none());
}

fn building(data: &[u8]) {
    let Some((head, rest)) = data.split_at_checked(ncm::PARAMETERS_BYTES) else {
        return;
    };
    let Some(with) = ncm::Parameters::parse(head) else {
        return;
    };
    let mut out = [0; ncm::BLOCK_MAX];
    let Some(mut builder) = ncm::Builder::new(&mut out, with) else {
        panic!("the buffer is of the largest size");
    };
    let mut taken = Vec::new();
    let mut at = 0;
    for pair in rest.chunks_exact(2) {
        let length = usize::from(u16::from_le_bytes([pair[0], pair[1]])) % (FRAME_MAX + 2);
        let frame = vec![at as u8; length];
        match builder.push(&frame) {
            ncm::Push::Taken => taken.push(frame),
            ncm::Push::Full => {
                assert!(!taken.is_empty(), "one frame always fits");
                break;
            }
            ncm::Push::Bad => assert!(!(FRAME_MIN..=FRAME_MAX).contains(&length)),
        }
        at += 1;
    }
    let packet = 64 << (data[0] % 5);
    let Some(length) = builder.finish(7, packet) else {
        assert!(taken.is_empty());
        return;
    };
    assert!(length <= with.send_bytes());
    assert!(length % usize::from(packet) != 0 || length == with.out_max as usize);
    let mut d = ncm::datagrams(&out[..length]);
    assert!(d.by_ref().eq(taken.iter().map(Vec::as_slice)));
    assert_eq!(d.fault(), None);
}

fn adapter(data: &[u8]) {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let speed = if first & 1 == 0 { Speed::High } else { Speed::Super };
    let target = Target { interface: first >> 4, configuration: first >> 1 & 7, speed };
    let mut adapter = Adapter::new(Answers(rest), target);
    let mut scratch = [0; CONFIGURATION_MAX];
    let Ok(info) = adapter.start(&mut scratch) else {
        return;
    };
    assert!(info.receive_bytes() <= ncm::BLOCK_MAX && info.send_bytes() <= ncm::BLOCK_MAX);
    let left = adapter.pipe().0;
    let block = &left[..left.len().min(info.receive_bytes())];
    let mut inbound = adapter.receive(block);
    // Also with other bytes than were given.
    if let Some(shorter) = block.get(..block.len() / 2) {
        inbound.next(shorter);
    }
    while inbound.next(block).is_some() {}
    assert!(inbound.is_done());
    adapter.receive_cut(left.len() & 1);
    adapter.receive(block);
    for packet in left.chunks(16) {
        adapter.notification(packet);
    }
    let mut out = [0; ncm::BLOCK_MAX];
    adapter.send(&mut out, left.chunks(600));
    let _ = adapter.recover();
    adapter.stop();
}

/// A SuperSpeed adapter's good answers (`usb/tests/sets`, much of it
/// assumed), so that damage reaches past the descriptors: the device, the two
/// configurations, the MAC string and the NTB parameters.
struct Damaged([Vec<u8>; 5]);

impl Pipe for Damaged {
    fn control(&mut self, setup: Setup, data: &mut [u8], _: u64) -> Result<usize, PipeError> {
        let [device, vendor, ncm, mac, parameters] = &self.0;
        let from: &[u8] = if setup.request_type == to::IN && setup.request == standard::GET_DESCRIPTOR {
            match setup.value.to_le_bytes() {
                [0, 1] => device,
                [0, 2] => vendor,
                [1, 2] => ncm,
                [0, 3] => &[4, 3, 9, 4],
                [_, 3] => mac,
                _ => return Err(PipeError::Stall),
            }
        } else if setup.request == class::GET_NTB_PARAMETERS {
            parameters
        } else {
            return Ok(data.len());
        };
        let n = from.len().min(data.len());
        data[..n].copy_from_slice(&from[..n]);
        Ok(n)
    }

    fn clear_halt(&mut self, _: u8, _: u64) -> Result<(), PipeError> {
        Ok(())
    }

    fn now_ns(&mut self) -> u64 {
        0
    }
}

/// Eight changes of one byte each, then blocks as the damaged adapter sends
/// them.
fn damaged(data: &[u8]) {
    let Some((changes, rest)) = data.split_at_checked(8 * 3) else {
        return;
    };
    let set = sets::net_ax88179b_assumed();
    let mac = [2u8, b'0', b'2', b'A', b'A', b'B', b'B', b'C', b'C', b'D', b'D', b'E', b'E'];
    let mac = [26, 3].into_iter().chain(mac[1..].iter().flat_map(|&c| [c, 0])).collect();
    let mut parameters = vec![28, 0, 3, 0];
    parameters.extend(32768u32.to_le_bytes());
    parameters.extend([4, 0, 0, 0, 4, 0, 0, 0]);
    parameters.extend(16384u32.to_le_bytes());
    parameters.extend([4, 0, 2, 0, 4, 0, 0, 0]);
    let mut parts = [set.device, sets::ax88179b_vendor_assumed(), set.config, mac, parameters];
    for change in changes.chunks_exact(3) {
        let part = &mut parts[usize::from(change[0] % 5)];
        let at = usize::from(change[1]) % part.len();
        part[at] = change[2];
    }
    let target = Target { interface: 0, configuration: 2, speed: Speed::Super };
    let mut adapter = Adapter::new(Damaged(parts), target);
    let Ok(info) = adapter.start(&mut [0; CONFIGURATION_MAX]) else {
        return;
    };
    assert!(info.receive_bytes() <= ncm::BLOCK_MAX && info.send_bytes() <= ncm::BLOCK_MAX);
    let mut out = [0; ncm::BLOCK_MAX];
    for piece in rest.chunks(1024) {
        let mut inbound = adapter.receive(piece);
        while inbound.next(piece).is_some() {}
        adapter.notification(&piece[..piece.len().min(16)]);
        adapter.send(&mut out, piece.chunks(700));
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&which, rest)) = data.split_first() else {
        return;
    };
    if which >= 0xe0 {
        return damaged(rest);
    }
    match which % 4 {
        0 => blocks(rest),
        1 => building(rest),
        2 => adapter(rest),
        _ => {
            let mut reader = notify::Reader::new(which >> 4, 8 << (which >> 2 & 3));
            let mut receiver = ecm::Receiver::default();
            for piece in rest.split(|&b| b == 0x55) {
                reader.feed(piece);
                receiver.receive(piece);
            }
            strings::mac(rest);
            strings::language(rest);
        }
    }
});
