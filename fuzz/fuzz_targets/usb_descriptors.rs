//! Arbitrary bytes as what a USB device sends: its device descriptor, a
//! configuration and a string. Nothing may panic, what is accepted keeps the
//! limits, and nothing is bound that the rule does not allow.
//!
//! The input is a byte of speed, 18 bytes of device descriptor, and the rest
//! as the configuration (and again as a string).
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_usb::bind::{Kind, Named, Outcome, PortPath, bind, choose};
use nacre_usb::descriptor::{Configuration, Device, Name, total_length};
use nacre_usb::{CONFIGURATION_MAX, ENDPOINTS_MAX, INTERFACES_MAX, SETTINGS_MAX, Speed};

fuzz_target!(|data: &[u8]| {
    let Some((&speed, rest)) = data.split_first() else {
        return;
    };
    let speed = [Speed::Low, Speed::Full, Speed::High, Speed::Super][usize::from(speed % 4)];
    let Some((device, rest)) = rest.split_at_checked(18) else {
        return;
    };
    if let Ok(name) = Name::parse(rest) {
        assert!(name.as_str().len() <= Name::MAX);
        assert!(name.as_str().bytes().all(|b| (0x20..0x7f).contains(&b)));
    }
    let _ = total_length(rest);
    let first = device[..8].try_into().unwrap();
    let device = Device::parse(device, &first, speed);
    let Ok(config) = Configuration::parse(rest, speed) else {
        return;
    };
    assert!(usize::from(total_length(rest).unwrap()) <= CONFIGURATION_MAX.min(rest.len()));
    assert!((1..=INTERFACES_MAX).contains(&usize::from(config.interfaces)));
    assert!(config.settings().len() <= SETTINGS_MAX);
    let endpoints: usize = config
        .settings()
        .iter()
        .map(|s| config.endpoints(s).len())
        .sum();
    assert!(endpoints <= ENDPOINTS_MAX);
    for s in config.settings() {
        assert!(s.number < config.interfaces);
        for e in config.endpoints(s) {
            assert!(e.address & 0x70 == 0 && e.address & 0x0f != 0);
            assert!(e.packet_size <= 1024 && e.max_burst <= 15);
            // No address is in two interfaces.
            for other in config.settings() {
                if other.number != s.number {
                    assert!(
                        config
                            .endpoints(other)
                            .iter()
                            .all(|o| o.address != e.address)
                    );
                }
            }
        }
    }
    let Ok(device) = device else { return };
    let _ = choose(&device, [Ok(config)]);
    let port = PortPath::root(1).unwrap();
    for named in [
        Named::default(),
        Named {
            keyboard: Some(port),
            net: Some(port),
        },
    ] {
        let mut bound = [0; 4];
        for outcome in bind(&device, &config, port, &named).into_iter().flatten() {
            let Outcome::Bound(grant) = outcome else {
                continue;
            };
            let slot = match grant.kind {
                Kind::Hub => 0,
                Kind::Storage => 1,
                Kind::Keyboard => {
                    assert!(named.keyboard == Some(port));
                    2
                }
                Kind::Ecm | Kind::Ncm => {
                    assert!(named.net == Some(port));
                    3
                }
            };
            bound[slot] += 1;
            assert!(bound[slot] == 1);
            assert!((grant.kind == Kind::Hub) == (device.class == 9));
            assert!(grant.interface < config.interfaces);
            if let Some((data, _)) = grant.data {
                assert!(data != grant.interface);
                assert!(config.settings_of(data).all(|s| s.class == 0x0a));
            }
            for e in [grant.bulk_in, grant.bulk_out, grant.interrupt_in]
                .into_iter()
                .flatten()
            {
                assert!(
                    config
                        .settings()
                        .iter()
                        .any(|s| grant.owns(s.number) && config.endpoints(s).contains(&e))
                );
            }
        }
    }
});
