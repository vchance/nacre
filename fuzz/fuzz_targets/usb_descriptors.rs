//! Arbitrary bytes as what a USB device sends: its device descriptor, a
//! configuration and a string. Nothing may panic, what is accepted keeps the
//! limits, and nothing is bound that the rule does not allow.
//!
//! The input is a byte of speed, 18 bytes of device descriptor, and the rest
//! as configurations, one after another by the total lengths they give (and
//! the first again as a string). The rest is also read as what a hub says:
//! its class descriptor, a port's status and a report of changes.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_usb::bind::{Kind, Named, Outcome, PortPath, bind, choose, function};
use nacre_usb::descriptor::{Configuration, Device, Error, Name, total_length};
use nacre_usb::hub::{Hub, PORTS_MAX, PortStatus, changed, hub_status};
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
    check_hub(rest);
    let first = device[..8].try_into().unwrap();
    let device = Device::parse(device, &first, speed);
    // Up to eight configurations.
    let mut configs = Vec::new();
    let mut left = rest;
    while !left.is_empty() && configs.len() < 8 {
        let n = total_length(left).map_or(left.len(), |n| usize::from(n).min(left.len()));
        configs.push(Configuration::parse(&left[..n.max(1)], speed));
        left = &left[n.max(1)..];
    }
    if let Ok(device) = device {
        check_choice(&device, &configs);
    }
    let Ok(config) = Configuration::parse(rest, speed) else {
        return;
    };
    assert!(usize::from(total_length(rest).unwrap()) <= CONFIGURATION_MAX);
    assert!((1..=INTERFACES_MAX).contains(&usize::from(config.interfaces)));
    assert!(config.settings().len() <= SETTINGS_MAX);
    let endpoints: usize = config
        .settings()
        .iter()
        .map(|s| config.endpoints(s).len())
        .sum();
    assert!(endpoints <= ENDPOINTS_MAX);
    for s in config.settings() {
        assert!(config.numbers().contains(&s.number));
        assert!(s.fault().is_none() || config.endpoints(s).is_empty());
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
    let port = PortPath::root(1).unwrap();
    for named in [
        Named::default(),
        Named {
            keyboard: Some(port),
            net: Some(port),
            mouse: Some(port),
        },
    ] {
        let mut bound = [0; 5];
        for (number, outcome) in bind(&device, &config, port, &named).iter() {
            let Outcome::Bound(grant) = outcome else {
                continue;
            };
            assert!(grant.interface() == number && grant.configuration() == config.value);
            let slot = match grant.kind() {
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
                Kind::Mouse => {
                    assert!(named.mouse == Some(port));
                    4
                }
            };
            bound[slot] += 1;
            assert!(bound[slot] == 1);
            assert!((grant.kind() == Kind::Hub) == (device.class == 9));
            if let Some((data, _)) = grant.data() {
                assert!(data != grant.interface());
                assert!(config.settings_of(data).all(|s| s.class == 0x0a));
            }
            for e in [grant.bulk_in(), grant.bulk_out(), grant.interrupt_in()]
                .into_iter()
                .flatten()
            {
                assert!(
                    config
                        .settings()
                        .iter()
                        .any(|s| grant.owns(s.number) && config.endpoints(s).contains(e))
                );
            }
        }
    }
});

/// What is chosen is one of those given, and nothing bound in an earlier one
/// was passed over.
fn check_choice(device: &Device, configs: &[Result<Configuration, Error>]) {
    let port = PortPath::root(1).unwrap();
    let named = Named {
        keyboard: Some(port),
        net: None,
        mouse: None,
    };
    let looked = configs.len().min(usize::from(device.configurations));
    let usable = |i: usize| {
        configs[i].ok().filter(|c| {
            !configs[..i]
                .iter()
                .any(|e| e.is_ok_and(|e| e.value == c.value))
        })
    };
    let bound = |c: &Configuration| bind(device, c, port, &named).any_bound();
    let served = |c: &Configuration| {
        c.numbers()
            .iter()
            .any(|&n| function(device, c, n).is_some())
    };
    match choose(device, port, &named, configs.iter().copied()) {
        Ok(Some(chosen)) => {
            let at = usize::from(chosen.index);
            assert!(at < looked && usable(at) == Some(chosen.configuration));
            for i in 0..looked {
                assert_eq!(chosen.refused[i].is_some(), usable(i).is_none());
                let Some(other) = usable(i) else { continue };
                let rank = |c: &Configuration| (bound(c), served(c));
                let (mine, theirs) = (rank(&chosen.configuration), rank(&other));
                assert!(mine >= theirs && (i >= at || mine > theirs));
            }
        }
        Ok(None) => assert!(looked == 0),
        Err(_) => assert!((0..looked).all(|i| usable(i).is_none())),
    }
}

/// What a hub says: nothing of it takes a port number out of the route
/// string's range.
fn check_hub(bytes: &[u8]) {
    for super_speed in [false, true] {
        if let Some(hub) = Hub::parse(bytes, super_speed) {
            assert!((1..=PORTS_MAX).contains(&hub.ports) && hub.ports <= hub.said);
            assert!(hub.power_good_ms <= 510 && hub.think_time < 4);
            let map = changed(bytes, hub.ports);
            assert!(u32::from(map) < 2 << hub.ports);
        }
        if let Some(status) = PortStatus::parse(bytes, super_speed) {
            assert!(status.changes().count() <= 6);
        }
    }
    let _ = hub_status(bytes);
}
