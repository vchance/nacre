//! Arbitrary setup packets from a class driver, against grants made from
//! arbitrary descriptors. What is allowed reaches only the grant's own
//! interfaces and endpoints, changes nothing of the device as a whole and is
//! no vendor's request.
//!
//! The input is a byte of speed, a byte of the pool's room in 32s, the number
//! of setup packets and those, and the rest as a configuration. Each allowed
//! `SET_INTERFACE` is carried out.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_usb::bind::{Kind, function};
use nacre_usb::descriptor::{Configuration, Device};
use nacre_usb::filter::{Permit, Session};
use nacre_usb::request::Setup;
use nacre_usb::{CONFIGURATION_MAX, Speed};

fuzz_target!(|data: &[u8]| {
    let [speed, room, count, rest @ ..] = data else {
        return;
    };
    let speed = [Speed::Low, Speed::Full, Speed::High, Speed::Super][usize::from(speed % 4)];
    let room = usize::from(*room) * 32;
    let Some((setups, rest)) = rest.split_at_checked(usize::from(*count % 32) * 8) else {
        return;
    };
    let Ok(config) = Configuration::parse(rest, speed) else {
        return;
    };
    // A device descriptor of no class, with eight configurations.
    let mut descriptor = [18, 1, 0, 2, 0, 0, 0, 64, 1, 0, 1, 0, 0, 1, 0, 0, 0, 8];
    descriptor[7] = match speed {
        Speed::Low => 8,
        Speed::Super => 9,
        _ => 64,
    };
    let first = descriptor[..8].try_into().unwrap();
    let device = Device::parse(&descriptor, &first, speed).unwrap();
    for &number in config.numbers() {
        let Some(grant) = function(&device, &config, number) else {
            continue;
        };
        let kind = grant.kind();
        let mut session = Session::new(grant);
        // The data interface's setting, followed here as the session does.
        let mut selected = 0;
        for bytes in setups.chunks_exact(8) {
            let setup = Setup::from_bytes(bytes.try_into().unwrap());
            let Ok(permit) = session.permit(setup, room) else {
                continue;
            };
            assert!(usize::from(setup.length) <= room.min(CONFIGURATION_MAX));
            assert!(setup.request_type & 0x60 != 0x40, "a vendor's request");
            let index = u8::try_from(setup.index);
            let class = setup.request_type & 0x60 == 0x20;
            match setup.request_type & 0x1f {
                // The device: read a descriptor or the status.
                0 => {
                    assert!(setup.is_in() && !class);
                    assert!(matches!(setup.request, 0 | 6));
                }
                1 => {
                    let index = index.unwrap();
                    assert!(grant.owns(index));
                    if class {
                        assert!(index == number);
                        assert!(named(kind, setup.request_type, setup.request), "{setup:?}");
                    } else {
                        assert!(matches!(setup.request, 0 | 11));
                    }
                }
                2 => {
                    assert!(!class && setup.is_in() && setup.request == 0);
                    let address = index.unwrap();
                    assert!(session.endpoint(address).is_some());
                    assert!(
                        grant
                            .endpoints_in(number, grant.alternate())
                            .chain(
                                grant
                                    .data()
                                    .into_iter()
                                    .flat_map(|(n, _)| grant.endpoints_in(n, selected))
                            )
                            .any(|e| e.address == address)
                    );
                }
                _ => panic!("{setup:?}"),
            }
            match permit {
                Permit::Select {
                    interface,
                    alternate,
                } => {
                    assert!(grant.may_select(interface, alternate));
                    assert!(setup == Setup::set_interface(interface, alternate));
                    assert!(session.select(interface, alternate));
                    if grant.data().is_some_and(|(n, _)| n == interface) {
                        selected = alternate;
                    }
                }
                Permit::Send => assert!(!(setup.request_type == 1 && setup.request == 11)),
            }
        }
    }
});

/// The class requests of each kind, written out again.
fn named(kind: Kind, request_type: u8, request: u8) -> bool {
    let list: &[(u8, u8)] = match kind {
        Kind::Hub => &[],
        Kind::Storage => &[(0x21, 0xff), (0xa1, 0xfe)],
        Kind::Keyboard => &[(0x21, 0x09), (0x21, 0x0a), (0x21, 0x0b)],
        Kind::Mouse => &[(0x21, 0x0b)],
        Kind::Ecm => &[(0x21, 0x43)],
        Kind::Ncm => &[
            (0x21, 0x43),
            (0xa1, 0x80),
            (0x21, 0x84),
            (0xa1, 0x85),
            (0x21, 0x86),
            (0xa1, 0x87),
            (0x21, 0x88),
        ],
    };
    list.contains(&(request_type, request))
}
