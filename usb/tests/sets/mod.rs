//! Descriptor sets for the tests.
//!
//! Those marked QEMU are the bytes QEMU 11.2.0's devices returned to a script
//! that enumerated them on `qemu-xhci`, with no guest, on 2026-12-25. The rest
//! were written by hand from the specifications.

#![allow(dead_code)]

use nacre_usb::Speed;
use nacre_usb::descriptor::{Configuration, Device};

pub fn hex(text: &str) -> Vec<u8> {
    let text: String = text.split_whitespace().collect();
    assert!(text.len().is_multiple_of(2));
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

pub struct Set {
    pub name: &'static str,
    pub speed: Speed,
    pub device: Vec<u8>,
    pub config: Vec<u8>,
}

fn set(name: &'static str, speed: Speed, device: &str, config: &str) -> Set {
    Set {
        name,
        speed,
        device: hex(device),
        config: hex(config),
    }
}

impl Set {
    pub fn device(&self) -> Device {
        let first = self.device[..8].try_into().unwrap();
        Device::parse(&self.device, &first, self.speed).unwrap()
    }

    pub fn configuration(&self) -> Configuration {
        Configuration::parse(&self.config, self.speed)
            .unwrap_or_else(|e| panic!("{}: {e:?}", self.name))
    }
}

/// QEMU `usb-storage`.
pub fn stick_super() -> Set {
    set(
        "stick, SuperSpeed",
        Speed::Super,
        "1201000300000009f4460100000001020301",
        "09022c00010106c000 090400000208065000
         07058102000400 06300f000000 07050202000400 06300f000000",
    )
}

/// QEMU `usb-storage` on a controller with USB 2 ports only.
pub fn stick_high() -> Set {
    set(
        "stick, high speed",
        Speed::High,
        "1201000200000040f4460100000001020301",
        "09022000010105c000 090400000208065000 07058102000200 07050202000200",
    )
}

/// QEMU `usb-storage` behind `usb-hub`.
pub fn stick_full() -> Set {
    set(
        "stick, full speed",
        Speed::Full,
        "1201000200000008f4460100000001020301",
        "09022000010104c000 090400000208065000 07058102400000 07050202400000",
    )
}

/// QEMU `usb-uas`: SCSI over streams, which is not served.
pub fn uas() -> Set {
    set(
        "UAS",
        Speed::Super,
        "1201000300000009f4460300000001020301",
        "09025600010105c000 090400000408066200
         07050102000400 06300f000000 04240100
         07058202000400 06300f040000 04240200
         07058302000400 06300f040000 04240300
         07050402000400 06300f040000 04240400",
    )
}

/// QEMU `usb-kbd`.
pub fn keyboard() -> Set {
    set(
        "keyboard",
        Speed::High,
        "120100020000004027060100000001040b01",
        "09022200010108a032 090400000103010100 092111010001223f00 07058103080007",
    )
}

/// QEMU `usb-net`, first configuration: RNDIS.
pub fn net_rndis() -> Set {
    set(
        "RNDIS",
        Speed::Full,
        "12010002020000402505a2a4000001020a02",
        "09024300020209c032 09040000010202ff06 0524001001 0524010001 04240200 0524060001
         07058103100020 09040100020a000004 07058202400000 07050202400000",
    )
}

/// QEMU `usb-net`, second configuration: CDC ECM.
pub fn net_ecm() -> Set {
    set(
        "ECM",
        Speed::Full,
        "12010002020000402505a2a4000001020a02",
        "09025000020107c032 090400000102060005 0524001001 0524060001
         0d240f0300000000ea05000000 07058103100020
         09040100000a000000 09040101020a000004 07058202400000 07050202400000",
    )
}

/// QEMU `usb-hub`.
pub fn hub() -> Set {
    set(
        "hub",
        Speed::Full,
        "12011001090000080904aa55010101020301",
        "09021900010100e000 090400000109000000 070581030200ff",
    )
}

/// QEMU `usb-audio`: a composite device with alternate settings
/// and nine-byte endpoint descriptors.
pub fn audio() -> Set {
    set(
        "audio",
        Speed::Full,
        "1201000100000040f4460200000001020301",
        "0902d300020104c0320904000000010100050924010001370001010c24020101010008
         3f06000619240602010201000200020002000200020002000200020007092403030103
         00020809040100000102000909040101010102000a072401010001000b240201020210
         0180bb000905010dc0000100000725010000000009040102010102000a072401010001
         000b2402010602100180bb000905010d40020100000725010000000009040103010102
         000a072401010001000b2402010802100180bb000905010d0003010000072501000000
         00",
    )
}

/// A CDC NCM adapter at high speed, by hand (NCM 7).
pub fn net_ncm() -> Set {
    set(
        "NCM",
        Speed::High,
        "12010002020000405e0b01100001010203 01",
        "09025600020100a032
         0904000001020d0000
         0524001001
         0524060001
         0d240f0400000000ea05000000
         06241a000100
         07058303100009
         09040100000a000100
         09040101020a000100
         07058102000200
         07050202000200",
    )
}

/// A configuration of value `value` with `interfaces` interfaces: the
/// descriptors of `body` after a header that says their length.
fn whole(value: u8, interfaces: u8, body: &str) -> Vec<u8> {
    let body = hex(body);
    let [low, high] = (9 + body.len() as u16).to_le_bytes();
    let mut out = vec![9, 2, low, high, interfaces, value, 0, 0xa0, 0x3e];
    out.extend(body);
    out
}

/// A SuperSpeed adapter shaped like the ASIX AX88179B, in its second
/// configuration, CDC NCM. **Only this much is from the real device's
/// descriptors:** the ids 0b95:1790, SuperSpeed, and CDC NCM in the
/// configuration of value 2. **All else is assumed**, by hand from USB3 9.6
/// and NCM 5: class 0 in the device descriptor, the release and string
/// numbers, that there are two configurations, the interface association,
/// interfaces 0 and 1, the endpoint addresses 0x81, 0x82 and 0x03, an
/// interrupt endpoint of 16 bytes, bursts of 16 packets, data setting 0 with
/// no endpoint, the MAC in string 3, a largest segment of 1514, and
/// `bmNetworkCapabilities` of 0.
pub fn net_ax88179b_assumed() -> Set {
    Set {
        name: "NCM at SuperSpeed, shaped like the AX88179B",
        speed: Speed::Super,
        device: hex("12010003 00000009 950b9017 0001 010203 02"),
        config: whole(
            2,
            2,
            "080b0002020d0000
             0904000001020d0000
             0524001001
             0524060001
             0d240f0300000000ea05000000
             06241a000100
             0705810310000b 063000001000
             09040100000a000100
             09040101020a000100
             07058202000400 06300f000000
             07050302000400 06300f000000",
        ),
    }
}

/// The first configuration of [`net_ax88179b_assumed`], of value 1. **All of
/// it is assumed**: that it is vendor-specific is what the datasheet of the
/// AX88179A suggests, and its endpoints are a guess.
pub fn ax88179b_vendor_assumed() -> Vec<u8> {
    whole(
        1,
        1,
        "0904000003ffff0000
         0705810308000b 063000000800
         07058202000400 06300f000000
         07050302000400 06300f000000",
    )
}

/// A disk and a keyboard in one device, by hand.
pub fn composite() -> Set {
    set(
        "disk and keyboard",
        Speed::High,
        "12010002000000405e0b02100001010203 01",
        "09023900020100a032
         090400000208065000 07058102000200 07050202000200
         090401000103010100 092111010001223f00 07058303080007",
    )
}

/// A stick's ids on a device that is a keyboard.
pub fn posing() -> Set {
    Set {
        name: "a stick posing as a keyboard",
        device: stick_high().device,
        ..keyboard()
    }
}

pub fn all() -> Vec<Set> {
    vec![
        stick_super(),
        stick_high(),
        stick_full(),
        uas(),
        keyboard(),
        net_rndis(),
        net_ecm(),
        net_ncm(),
        hub(),
        audio(),
        composite(),
        posing(),
    ]
}
