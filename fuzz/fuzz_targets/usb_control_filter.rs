//! Arbitrary setup packets from a class driver, against grants made from
//! arbitrary descriptors. What is allowed reaches only the grant's own
//! interfaces and endpoints, changes nothing of the device as a whole and is
//! no vendor's request.
//!
//! The input is a byte of speed, a byte of the pool's room in 32s, the number
//! of setup packets and those, and the rest as a configuration.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_usb::bind::function;
use nacre_usb::descriptor::{Configuration, Device};
use nacre_usb::filter::Permit;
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
    for number in 0..config.interfaces {
        let Some(grant) = function(&device, &config, number) else {
            continue;
        };
        for bytes in setups.chunks_exact(8) {
            let setup = Setup::from_bytes(bytes.try_into().unwrap());
            let Ok(permit) = grant.permit(setup, room) else {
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
                        // Not the adapter's address.
                        assert!(setup.request != 0x82);
                    } else {
                        assert!(matches!(setup.request, 0 | 11));
                    }
                }
                2 => {
                    assert!(!class && setup.is_in() && setup.request == 0);
                    assert!(grant.endpoint(index.unwrap()).is_some());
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
                }
                Permit::Send => assert!(!(setup.request_type == 1 && setup.request == 11)),
            }
        }
    }
});
