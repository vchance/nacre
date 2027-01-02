//! The bus against hubs of the fake controller, honest and not.

use nacre_usb::bind::{Named, Outcome as Bound, PortPath};

use super::*;
use crate::fake::usb::{ADDRESSES, Hub};
use nacre_usb::request::Setup;

/// A hub's device at `speed_id` with `ports` ports.
fn hub(speed_id: u32, ports: u8) -> Device {
    let (bcd, protocol, packet0) = match speed_id {
        4 => ("0003", "03", "09"),
        3 => ("0002", "01", "40"),
        _ => ("1001", "00", "08"),
    };
    let device = sets::hex(&std::format!(
        "1201{bcd}0900{protocol}{packet0}0904aa55010101020301"
    ));
    let config = if speed_id == 4 {
        "09021f00010100e000 090400000109000000 07058103020008 063000000200"
    } else {
        "09021900010100e000 090400000109000000 0705810302000c"
    };
    Device {
        speed_id,
        descriptor: device,
        configs: vec![sets::hex(config)],
        hub: Some(Box::new(Hub::new(ports, speed_id == 4))),
        ..Device::default()
    }
}

fn stick_full() -> Device {
    from(sets::stick_full(), 1)
}

/// A boot keyboard at full or low speed.
fn keyboard_slow(speed_id: u32) -> Device {
    let mut device = from(sets::keyboard(), speed_id);
    device.descriptor[2..4].copy_from_slice(&[0x10, 0x01]);
    device.descriptor[7] = 8;
    device
}

fn with(mut hub: Device, ports: Vec<(u8, Device)>) -> Device {
    let inside = hub.hub.as_mut().unwrap();
    for (port, device) in ports {
        inside.ports[usize::from(port) - 1].device = Some(device);
    }
    hub
}

fn path(text: &str) -> PortPath {
    PortPath::parse(text).unwrap()
}

/// The controller's port and the route of a written path.
fn split(text: &str) -> (u8, u32) {
    (path(text).root_port(), path(text).route())
}

impl Rig {
    fn found(&self, text: &str) -> Option<DeviceId> {
        let (port, route) = split(text);
        let found = self
            .bus
            .devices()
            .find(|(id, _)| id.port == port && id.route == route);
        found.map(|(id, _)| id)
    }

    fn there(&self, text: &str) -> DeviceId {
        self.found(text)
            .unwrap_or_else(|| panic!("nothing at {text}: {:?}", self.events))
    }

    fn inside(&mut self, text: &str) -> &mut Hub {
        let (port, route) = split(text);
        self.fake.hub(port, route)
    }

    fn pull_at(&mut self, hub: &str, number: u8) {
        let (port, route) = split(hub);
        self.fake.pull_at(port, route, number);
    }

    fn off(&self, text: &str) -> bool {
        self.events.contains(&BusEvent::PortOff(path(text)))
    }

    /// A stick at `text` answers a read.
    fn reads(&mut self, text: &str, n: u32) -> SessionId {
        let id = self.there(text);
        let s = self.bus.open(id, 0, region(n)).expect("open");
        let (port, route) = split(text);
        let device = self.fake.at(port, route).unwrap();
        device.inbox.entry(0x81).or_default().push_back(pattern(9));
        assert_eq!(self.ask(s, input(0x81, 0, 512)), (Status::Ok, 9));
        s
    }

    /// The stick on the controller's own port beside the trouble is served.
    fn neighbour_lives(&mut self) {
        self.fake.attach(SS, stick_super());
        self.run(SEC);
        self.reads("5", 2);
    }
}

#[test]
fn devices_behind_a_full_speed_hub_are_listed_and_served() {
    let mut rig = rig();
    let inside = vec![(1, stick_full()), (3, keyboard_slow(1))];
    rig.fake.attach(HS, with(hub(1, 8), inside));
    rig.run(2 * SEC);
    rig.there("1");
    rig.there("1.1");
    rig.there("1.3");
    assert_eq!(rig.found("1.2"), None);
    assert!(rig.events.contains(&BusEvent::Hub {
        at: path("1"),
        note: HubNote::Ports { used: 8, said: 8 },
    }));
    assert_eq!(rig.bus.listing_port(), None);
    // The hub itself is nobody's.
    let hub = rig.there("1");
    assert_eq!(
        rig.bus.open(hub, 0, region(0)).unwrap_err().0,
        Refused::NotAllowed
    );
    rig.reads("1.1", 0);
    assert_eq!(rig.bus.connections(path("1.1").word()), 1);
}

#[test]
fn a_keyboard_behind_a_hub_has_no_right_of_the_port_above_it() {
    // The options name the controller's port 2.
    let mut rig = rig();
    rig.fake
        .attach(KBD, with(hub(1, 4), vec![(1, keyboard_slow(1))]));
    rig.run(2 * SEC);
    let id = rig.there("2.1");
    let info = rig.bus.device(id).unwrap();
    assert!(
        matches!(
            info.bindings.unwrap().get(0),
            Some(Bound::Listed(nacre_usb::bind::Why::PortNotNamed))
        ),
        "{:?}",
        info.bindings
    );
    assert_eq!(
        rig.bus.open(id, 0, region(0)).unwrap_err().0,
        Refused::NotAllowed
    );
    assert!(rig.bus.grant(id, 0).is_none());
}

#[test]
fn a_keyboard_is_bound_where_the_whole_path_is_named() {
    let named = Named {
        keyboard: Some(path("2.1")),
        net: None,
        mouse: None,
    };
    let mut rig = rig_named(Fake::for_bus(), named);
    let ports = vec![(1, keyboard_slow(1)), (2, keyboard_slow(1))];
    rig.fake.attach(KBD, with(hub(1, 4), ports));
    rig.run(2 * SEC);
    assert!(rig.bus.grant(rig.there("2.1"), 0).is_some());
    assert!(rig.bus.grant(rig.there("2.2"), 0).is_none());
    // Nor does the same path below another port of the controller.
    rig.fake
        .attach(HS, with(hub(1, 4), vec![(1, keyboard_slow(1))]));
    rig.run(2 * SEC);
    assert!(rig.bus.grant(rig.there("1.1"), 0).is_none());
}

#[test]
fn slow_devices_behind_a_high_speed_hub_name_its_translator() {
    let mut rig = rig();
    // A full-speed hub below a high-speed one, with a low-speed keyboard: the
    // translator is the high-speed hub's, at the port towards the full-speed
    // one. The fake checks every slot context for that.
    let below = with(hub(1, 4), vec![(2, keyboard_slow(2))]);
    let ports = vec![(3, below), (1, keyboard_slow(1)), (2, stick_high())];
    rig.fake.attach(HS, with(hub(3, 4), ports));
    rig.run(3 * SEC);
    for at in ["1.1", "1.2", "1.3", "1.3.2"] {
        rig.there(at);
    }
    rig.reads("1.2", 0);
}

#[test]
fn a_usb_3_hub_is_told_its_depth() {
    let mut rig = rig();
    let below = with(hub(4, 4), vec![(2, stick_super())]);
    rig.fake.attach(SS, with(hub(4, 4), vec![(1, below)]));
    rig.run(3 * SEC);
    assert_eq!(rig.inside("5").depth, Some(0));
    assert_eq!(rig.inside("5.1").depth, Some(1));
    rig.reads("5.1.2", 0);
    rig.pull_at("5.1", 2);
    rig.run(SEC);
    assert_eq!(rig.found("5.1.2"), None);
}

#[test]
fn five_hubs_are_walked_and_no_sixth() {
    let mut rig = rig();
    let mut chain = with(hub(1, 2), vec![(1, stick_full())]);
    for _ in 0..5 {
        chain = with(hub(1, 2), vec![(1, chain)]);
    }
    rig.fake.attach(HS, chain);
    rig.run(6 * SEC);
    // Six hubs: at 1 and five below; the sixth is listed and not walked.
    rig.there("1.1.1.1.1.1");
    assert!(rig.events.contains(&BusEvent::Hub {
        at: path("1.1.1.1.1.1"),
        note: HubNote::TooDeep,
    }));
    assert_eq!(rig.bus.devices().count(), 6);
    assert_eq!(rig.bus.listing_port(), None);
}

#[test]
fn a_device_taken_from_a_hub_and_put_back() {
    let mut rig = rig();
    rig.fake
        .attach(HS, with(hub(1, 4), vec![(1, stick_full())]));
    rig.run(2 * SEC);
    let old = rig.there("1.1");
    rig.run(3 * SEC);
    rig.pull_at("1", 1);
    rig.run(SEC);
    assert_eq!(rig.found("1.1"), None);
    assert!(rig.events.contains(&BusEvent::Removed(old)));
    rig.inside("1").attach(1, stick_full());
    rig.run(SEC);
    assert_ne!(rig.there("1.1"), old);
    assert_eq!(rig.bus.connections(path("1.1").word()), 2);
}

#[test]
fn a_hub_pulled_takes_its_branch_and_every_request_is_answered() {
    let mut rig = rig();
    let below = with(hub(1, 4), vec![(2, stick_full())]);
    rig.fake
        .attach(HS, with(hub(1, 4), vec![(1, below), (2, stick_full())]));
    rig.run(3 * SEC);
    let near = rig.reads("1.2", 0);
    let far = rig.reads("1.1.2", 1);
    rig.take();
    rig.submit(near, 1, input(0x81, 0, 8)).unwrap();
    rig.submit(far, 2, input(0x81, 0, 8)).unwrap();
    rig.run(10 * MS);
    rig.fake.pull(HS);
    rig.run(10 * SEC);
    let mut done = rig.done();
    done.sort_by_key(|d| d.0);
    assert_eq!(done, [(1, Status::Gone, 0), (2, Status::Gone, 0)]);
    let events = rig.take();
    assert!(
        events.contains(&BusEvent::Released(region(0))),
        "{events:?}"
    );
    assert!(
        events.contains(&BusEvent::Released(region(1))),
        "{events:?}"
    );
    assert_eq!(rig.bus.devices().count(), 0);
    assert!(rig.fake.slots.is_empty(), "{:?}", rig.fake.slots);
    assert_eq!(rig.bus.listing_port(), None);
    // And again, the same branch.
    let below = with(hub(1, 4), vec![(2, stick_full())]);
    rig.fake.attach(HS, with(hub(1, 4), vec![(1, below)]));
    rig.run(3 * SEC);
    rig.reads("1.1.2", 0);
}

#[test]
fn an_over_current_costs_its_port_and_ends() {
    let mut rig = rig();
    rig.fake.attach(
        HS,
        with(hub(1, 4), vec![(1, stick_full()), (2, stick_full())]),
    );
    rig.run(2 * SEC);
    rig.inside("1").over_current(1, true);
    rig.run(SEC);
    assert_eq!(rig.found("1.1"), None);
    rig.there("1.2");
    assert!(rig.events.contains(&BusEvent::Failed {
        port: path("1.1"),
        why: Failure::Port(crate::PortFault::OverCurrent),
    }));
    // Over: the port is powered again and its device found.
    rig.inside("1").over_current(1, false);
    rig.run(2 * SEC);
    rig.there("1.1");
}

#[test]
fn a_port_of_a_hub_is_turned_off_and_stays_off_when_the_hub_returns() {
    let mut rig = rig();
    rig.fake.attach(
        HS,
        with(hub(1, 4), vec![(1, stick_full()), (2, stick_full())]),
    );
    rig.run(2 * SEC);
    let word = path("1.1").word();
    assert!(rig.bus.port_off(&mut rig.fake, word));
    rig.run(SEC);
    assert_eq!(rig.found("1.1"), None);
    assert!(rig.bus.port_is_off(word));
    rig.there("1.2");
    // The hub is enumerated anew; its port is as it was.
    let hub = rig.there("1");
    rig.bus.reset_device(hub);
    rig.run(2 * SEC);
    rig.there("1.2");
    assert_eq!(rig.found("1.1"), None);
}

#[test]
fn a_port_named_off_before_its_hub_is_there_stays_off() {
    let mut rig = rig();
    assert!(rig.bus.port_off(&mut rig.fake, path("1.1").word()));
    rig.fake.attach(
        HS,
        with(hub(1, 4), vec![(1, stick_full()), (2, stick_full())]),
    );
    rig.run(2 * SEC);
    rig.there("1.2");
    assert_eq!(rig.found("1.1"), None);
}

#[test]
fn a_device_that_fails_behind_a_hub_costs_its_own_port() {
    let mut rig = rig();
    let mut bad = stick_full();
    bad.address_errors = 100;
    rig.fake
        .attach(HS, with(hub(1, 4), vec![(1, bad), (2, stick_full())]));
    rig.run(10 * SEC);
    assert!(rig.events.contains(&BusEvent::Failed {
        port: path("1.1"),
        why: Failure::Command(4),
    }));
    rig.there("1");
    rig.reads("1.2", 0);
    assert!(!rig.off("1"));
}

#[test]
fn a_hub_that_lies_about_its_ports() {
    for (said, ports) in [(255, 15), (16, 15), (2, 2)] {
        let mut rig = rig();
        let mut device = with(hub(1, 4), vec![(1, stick_full())]);
        device.hub.as_mut().unwrap().said = Some(said);
        rig.fake.attach(HS, device);
        rig.run(10 * SEC);
        assert!(
            rig.events.contains(&BusEvent::Hub {
                at: path("1"),
                note: HubNote::Ports { used: ports, said },
            }),
            "{said}: {:?}",
            rig.events
        );
        // Ports it does not have stall: it is restarted, and in the end off.
        assert_eq!(rig.off("1"), ports > 4, "{said}: {:?}", rig.events);
        if ports <= 4 {
            rig.there("1.1");
        }
        rig.neighbour_lives();
    }
}

/// A hub that is restarted again and again is turned off, and only it.
fn costs_its_port(change: impl FnOnce(&mut Hub), why: fn(HubFault) -> bool) {
    let mut rig = rig();
    let mut device = with(hub(1, 4), vec![(1, stick_full())]);
    change(device.hub.as_mut().unwrap());
    rig.fake.attach(HS, device);
    for _ in 0..6 {
        rig.run(10 * SEC);
    }
    let faults = rig
        .events
        .iter()
        .any(|e| matches!(e, BusEvent::Hub { note: HubNote::Failed(f), .. } if why(*f)));
    assert!(faults, "{:?}", rig.events);
    assert!(rig.off("1"), "{:?}", rig.events);
    assert_eq!(rig.found("1"), None);
    assert_eq!(rig.bus.devices().count(), 0);
    assert_eq!(rig.bus.listing_port(), None);
    rig.neighbour_lives();
}

#[test]
fn a_hub_with_a_descriptor_that_is_none() {
    for bytes in [
        vec![],
        vec![9, 0x29, 0, 0, 0, 1, 0, 0, 0xff],
        vec![9, 1, 4, 0, 0, 1, 0, 0, 0],
        vec![9, 0x29, 4],
    ] {
        costs_its_port(
            |h| h.descriptor = Some(bytes),
            |f| matches!(f, HubFault::Descriptor | HubFault::Request(_)),
        );
    }
}

#[test]
fn a_hub_that_never_stops_reporting() {
    costs_its_port(|h| h.restless = true, |f| f == HubFault::Restless);
}

#[test]
fn a_change_that_never_clears_costs_that_port() {
    let mut rig = rig();
    let mut device = with(hub(1, 4), vec![(1, stick_full())]);
    device.hub.as_mut().unwrap().never_clears = true;
    rig.fake.attach(HS, device);
    rig.run(5 * SEC);
    assert!(rig.events.contains(&BusEvent::Failed {
        port: path("1.1"),
        why: Failure::Port(crate::PortFault::Stuck),
    }));
    rig.neighbour_lives();
}

#[test]
fn a_reset_that_never_ends_costs_that_port() {
    let mut rig = rig();
    let mut device = with(hub(1, 4), vec![(1, stick_full())]);
    device.hub.as_mut().unwrap().reset_never_ends = true;
    rig.fake.attach(HS, device);
    rig.run(12 * SEC);
    assert!(rig.events.contains(&BusEvent::Failed {
        port: path("1.1"),
        why: Failure::Port(crate::PortFault::ResetTimeout),
    }));
    assert!(!rig.off("1"));
    rig.there("1");
    assert_eq!(rig.bus.listing_port(), None);
    rig.neighbour_lives();
}

#[test]
fn a_hub_whose_requests_fail_or_go_unanswered() {
    for silent in [false, true] {
        // Its descriptor, its ports' power, their status.
        for request in [(0xa0, 6), (0x23, 3), (0xa3, 0)] {
            let mut rig = rig();
            let mut device = with(hub(1, 4), vec![(1, stick_full())]);
            if silent {
                device.silent.insert(request);
            } else {
                device.stall.insert(request);
            }
            rig.fake.attach(HS, device);
            rig.fake.attach(SS, stick_super());
            rig.run(SEC);
            rig.reads("5", 2);
            for _ in 0..6 {
                rig.run(10 * SEC);
            }
            assert!(rig.off("1"), "{silent} {request:?}: {:?}", rig.events);
            assert_eq!(rig.found("1"), None);
        }
    }
}

#[test]
fn a_hub_pulled_at_every_moment() {
    for after in 0..80 {
        let mut rig = rig();
        let below = with(hub(1, 4), vec![(2, stick_full())]);
        rig.fake
            .attach(HS, with(hub(3, 4), vec![(1, below), (2, keyboard_slow(2))]));
        rig.run(after * 12 * MS);
        rig.fake.pull(HS);
        rig.run(15 * SEC);
        assert_eq!(rig.bus.devices().count(), 0, "after {after}");
        assert!(
            rig.fake.slots.is_empty(),
            "after {after}: {:?}",
            rig.fake.slots
        );
        assert_eq!(rig.bus.listing_port(), None, "after {after}");
    }
}

#[test]
fn hubs_leave_places_for_the_controllers_ports() {
    let mut rig = rig();
    let many = (1..=15).map(|p| (p, stick_full())).collect();
    rig.fake.attach(HS, with(hub(1, 15), many));
    for _ in 0..5 {
        rig.run(10 * SEC);
    }
    let behind = rig.bus.devices().filter(|(id, _)| id.route != 0).count();
    assert_eq!(behind, BEHIND_HUBS);
    rig.neighbour_lives();
}

/// The fake records a second device at the default address as a wrong, which
/// [`Rig::run`] fails on. A disable that is under way counts as one that is to
/// be done: a device that comes on the controller's own port meanwhile waits.
#[test]
fn no_port_is_reset_while_another_is_being_disabled() {
    for (slow, later) in [(150 * MS, 0), (150 * MS, 100 * MS), (400 * MS, 50 * MS)] {
        let mut rig = rig();
        let mut bad = stick_full();
        bad.address_errors = 100;
        let mut h = with(hub(1, 4), vec![(1, bad)]);
        h.slow = slow;
        rig.fake.attach(HS, h);
        let enabled = |rig: &mut Rig| {
            rig.fake
                .at(1, 0)
                .and_then(|d| d.hub.as_ref())
                .is_some_and(|h| h.ports[0].status & 2 != 0)
        };
        for _ in 0..(10 * SEC / MS) {
            if enabled(&mut rig) {
                break;
            }
            rig.run(MS);
        }
        assert!(enabled(&mut rig));
        rig.run(later);
        rig.fake.attach(KBD, keyboard_slow(1));
        rig.run(8 * SEC);
        rig.there("2");
    }
}

/// And while a device waits for one, there is still something to list.
#[test]
fn a_device_that_waits_is_still_to_be_listed() {
    let mut rig = rig();
    let mut bad = stick_full();
    bad.address_errors = 2;
    let mut h = with(hub(1, 4), vec![(1, bad), (2, stick_full())]);
    h.slow = 20 * MS;
    rig.fake.attach(HS, h);
    for _ in 0..(5 * SEC / MS) {
        rig.run(MS);
        if rig.found("1").is_some() && rig.found("1.2").is_none() {
            assert!(rig.bus.listing_port().is_some(), "at {}", rig.fake.time / MS);
        }
    }
    rig.there("1.2");
}

/// A hub that is started again while a device behind it is at the default
/// address takes its own port's enable with it.
#[test]
fn a_hub_started_again_leaves_no_device_at_the_default_address() {
    for after in 0..80u64 {
        let mut rig = rig();
        let inside = vec![(1, stick_full()), (2, stick_full())];
        rig.fake.attach(HS, with(hub(1, 4), inside));
        rig.fake.attach(KBD, keyboard_slow(1));
        rig.run(200 * MS + after * 5 * MS);
        rig.fake.pull(KBD);
        rig.fake.attach(KBD, keyboard_slow(1));
        rig.run(100 * MS);
        if let Some(d) = rig.fake.at(1, 0) {
            d.stall.insert((0xa3, 0));
            d.stall.insert((0x23, 1));
        }
        rig.inside("1").change |= 2;
        rig.run(2 * SEC);
    }
}

/// A port given up because its reset took too long is disabled, also when the
/// reset ends after that.
#[test]
fn a_reset_that_ends_late_leaves_no_enabled_port() {
    let mut rig = rig();
    let mut h = with(hub(1, 4), vec![(1, stick_full())]);
    h.hub.as_mut().unwrap().reset_never_ends = true;
    rig.fake.attach(HS, h);
    rig.run(20 * SEC);
    assert!(rig.found("1.1").is_none());
    // Given up, it is told to be disabled.
    let disable = nacre_usb::hub::clear_feature(1, nacre_usb::hub::feature::PORT_ENABLE).to_bytes();
    assert!(rig.fake.at(1, 0).unwrap().log.contains(&disable));
    let port = &mut rig.inside("1").ports[0];
    // It ends now.
    port.status = port.status & !(1 << 4) | 1 << 1;
    port.change |= 1 << 4;
    rig.run(SEC);
    assert_eq!(rig.inside("1").ports[0].status & 1 << 1, 0);
}

#[test]
fn a_port_turned_off_waits_for_the_hub_to_call_it_empty() {
    // Turned off with the device in, and before its hub was there.
    for before in [false, true] {
        let mut rig = rig();
        let h = || with(hub(1, 4), vec![(1, stick_full())]);
        if before {
            assert!(rig.bus.port_off(&mut rig.fake, path("1.1").word()));
        } else {
            rig.fake.attach(HS, h());
            rig.run(2 * SEC);
            assert!(rig.bus.port_off(&mut rig.fake, path("1.1").word()));
            rig.run(SEC);
            rig.fake.pull(HS);
        }
        rig.run(5 * SEC);
        rig.fake.attach(HS, h());
        rig.run(3 * SEC);
        assert!(rig.bus.port_is_off(path("1.1").word()), "{before}");
        assert!(rig.found("1.1").is_none());
        // Taken out of the hub's port, and put back after a while.
        rig.pull_at("1", 1);
        rig.run(4 * SEC);
        rig.inside("1").attach(1, stick_full());
        rig.run(2 * SEC);
        rig.there("1.1");
    }
}

/// One emptied while its hub was away starts its time when the hub is back.
#[test]
fn a_port_emptied_while_its_hub_was_away_takes_a_later_device() {
    let mut rig = rig();
    rig.fake.attach(HS, with(hub(1, 4), vec![(1, stick_full())]));
    rig.run(2 * SEC);
    assert!(rig.bus.port_off(&mut rig.fake, path("1.1").word()));
    rig.run(SEC);
    rig.fake.pull(HS);
    rig.run(SEC);
    rig.fake.attach(HS, hub(1, 4));
    rig.run(5 * SEC);
    rig.inside("1").attach(1, stick_full());
    rig.run(2 * SEC);
    rig.there("1.1");
}

/// A port that the hub has read as empty when it is turned off.
#[test]
fn an_empty_port_turned_off_takes_a_later_device() {
    let mut rig = rig();
    rig.fake.attach(HS, hub(1, 4));
    rig.run(2 * SEC);
    assert!(rig.bus.port_off(&mut rig.fake, path("1.1").word()));
    rig.run(4 * SEC);
    rig.inside("1").attach(1, stick_full());
    rig.run(2 * SEC);
    rig.there("1.1");
}

#[test]
fn a_hub_that_reports_over_current_without_end_is_turned_off() {
    let mut rig = rig();
    rig.fake.attach(HS, hub(1, 4));
    rig.run(2 * SEC);
    for _ in 0..50 {
        if rig.found("1").is_some() {
            rig.inside("1").change |= 2;
        }
        rig.run(100 * MS);
    }
    assert!(rig.off("1"), "{:?}", rig.events);
    let notes = rig.events.iter().filter(|e| {
        matches!(
            e,
            BusEvent::Hub {
                note: HubNote::OverCurrent,
                ..
            }
        )
    });
    assert!(notes.count() <= 5);
}

#[test]
fn a_port_that_is_off_is_not_said_to_fail_again() {
    let mut rig = rig();
    rig.fake.attach(HS, with(hub(1, 4), vec![(1, stick_full())]));
    rig.run(2 * SEC);
    for k in 0..100 {
        rig.inside("1").over_current(1, k % 2 == 0);
        rig.run(100 * MS);
    }
    assert!(rig.off("1.1"));
    let failed = rig
        .events
        .iter()
        .filter(|e| matches!(e, BusEvent::Failed { .. }));
    assert!(failed.count() <= 5, "{:?}", rig.events);
}

/// 64 places turned off under hubs that are gone do not leave a new hub none;
/// the keyboard's stays, and so does one whose hub is there.
#[test]
fn places_that_are_off_are_given_to_later_hubs_as_a_last_choice() {
    let named = Named {
        keyboard: Some(path("2.1")),
        net: None,
        mouse: None,
    };
    let mut rig = rig_named(Fake::for_bus(), named);
    assert!(rig.bus.port_off(&mut rig.fake, path("2.1").word()));
    rig.fake.attach(SS, hub(4, 4));
    rig.run(2 * SEC);
    // These have the lowest places after the keyboard's: they would go first.
    let there = ["5.1", "5.2", "5.3", "5.4"];
    for at in there {
        assert!(rig.bus.port_off(&mut rig.fake, path(at).word()));
    }
    for k in 0..80 {
        let at = std::format!("{}.{}", 3 + k / 15, 1 + k % 15);
        assert!(rig.bus.port_off(&mut rig.fake, path(&at).word()), "{at}");
    }
    rig.fake.attach(HS, with(hub(1, 4), vec![(1, stick_full())]));
    rig.run(2 * SEC);
    rig.there("1.1");
    assert!(rig.bus.port_is_off(path("2.1").word()));
    for at in there {
        assert!(rig.bus.port_is_off(path(at).word()), "{at}");
    }
}

#[test]
fn a_usb_3_port_with_an_inactive_link_gets_a_warm_reset() {
    let mut rig = rig();
    rig.fake.attach(SS, with(hub(4, 4), vec![(1, stick_super())]));
    rig.run(2 * SEC);
    rig.there("5.1");
    let fall = |rig: &mut Rig| {
        let port = &mut rig.inside("5").ports[0];
        port.status = port.status & !(1 << 1) | 6 << 5;
        port.change |= 1 << 6;
    };
    let was = rig.there("5.1");
    fall(&mut rig);
    rig.run(2 * SEC);
    assert_ne!(rig.there("5.1"), was);
    // One that keeps falling is turned off.
    for _ in 0..10 {
        fall(&mut rig);
        rig.run(2 * SEC);
    }
    assert!(rig.off("5.1"), "{:?}", rig.events);
}

/// A change that says nothing has happened to a device in use does not take
/// it: suspend and over-current leave it, a reset lists it anew.
#[test]
fn a_change_on_the_port_of_a_device_in_use() {
    for (bit, anew) in [(1 << 2, false), (1 << 3, false), (1 << 4, true)] {
        let mut rig = rig();
        rig.fake
            .attach(HS, with(hub(1, 4), vec![(1, stick_full())]));
        rig.run(4 * SEC);
        let was = rig.there("1.1");
        rig.inside("1").ports[0].change |= bit;
        rig.run(2 * SEC);
        assert_eq!(rig.there("1.1") != was, anew, "{bit:#x}: {:?}", rig.events);
        assert_ne!(rig.inside("1").ports[0].status & 2, 0, "{bit:#x}");
        rig.reads("1.1", 0);
        assert!(!rig.off("1.1"), "{bit:#x}");
    }
}

/// Ends a warm reset the fake left under way.
fn end_warm_reset(rig: &mut Rig) {
    let hub = rig.inside("5");
    hub.inactive_on_reset = false;
    let port = &mut hub.ports[0];
    port.status = port.status & !(0xf << 5) & !(1 << 4) | 2;
    port.change |= 1 << 5;
    let device = port.device.as_mut().unwrap();
    device.reset();
    device.fresh = true;
}

/// While a warm reset runs, the link still inactive is not another failure.
#[test]
fn a_warm_reset_that_takes_time_is_one_failure() {
    let mut rig = rig();
    let mut h = with(hub(4, 4), vec![(1, stick_super())]);
    h.hub.as_mut().unwrap().warm_waits = true;
    rig.fake.attach(SS, h);
    rig.run(2 * SEC);
    rig.there("5.1");
    let port = &mut rig.inside("5").ports[0];
    port.status = port.status & !(1 << 1) | 6 << 5;
    port.change |= 1 << 6;
    rig.run(100 * MS);
    for _ in 0..8 {
        assert_ne!(rig.inside("5").ports[0].status & 1 << 4, 0);
        rig.inside("5").ports[0].change |= 1 << 6;
        rig.run(50 * MS);
    }
    end_warm_reset(&mut rig);
    rig.run(2 * SEC);
    assert!(!rig.off("5.1"), "{:?}", rig.events);
    rig.there("5.1");
}

/// The same when it is the enumeration's own reset that leaves the link so.
#[test]
fn a_link_that_goes_inactive_during_a_reset() {
    let mut rig = rig();
    let mut bad = stick_super();
    bad.address_errors = 1;
    let mut h = with(hub(4, 4), vec![(1, bad)]);
    let inside = h.hub.as_mut().unwrap();
    (inside.inactive_on_reset, inside.warm_waits) = (true, true);
    rig.fake.attach(SS, h);
    let mut warm = 0;
    for _ in 0..800 {
        rig.run(10 * MS);
        if rig.found("5").is_some() && rig.inside("5").ports[0].status & 1 << 4 != 0 {
            warm += 1;
            // A second, longer than the port reset it came out of may take.
            if warm == 100 {
                end_warm_reset(&mut rig);
            }
        }
    }
    assert!(warm >= 100);
    let failed = |e: &BusEvent| matches!(e, BusEvent::Failed { .. });
    assert!(!rig.events.iter().any(failed), "{:?}", rig.events);
    assert!(!rig.off("5.1"), "{:?}", rig.events);
    rig.there("5.1");
}

/// A device reset behind `xhci`'s back is listed anew, and its hub port is
/// disabled meanwhile: it is at the default address, where a second device
/// must not be.
#[test]
fn a_reset_nobody_asked_for_leaves_one_at_the_default_address() {
    for after in (0..60u64).step_by(2) {
        let mut rig = rig();
        rig.fake
            .attach(HS, with(hub(1, 4), vec![(1, stick_full())]));
        rig.run(4 * SEC);
        rig.fake.attach(KBD, keyboard_slow(1));
        rig.run(80 * MS + after * MS);
        let port = &mut rig.inside("1").ports[0];
        port.change |= 1 << 4;
        let device = port.device.as_mut().unwrap();
        device.reset();
        device.fresh = true;
        rig.run(3 * SEC);
        rig.there("1.1");
        rig.there("2");
    }
}

/// What `CLEAR_TT_BUFFER` names, taken apart: the endpoint, the address, the
/// type, and whether IN.
fn named(value: u16) -> (u16, u16, u16, bool) {
    (value & 15, value >> 4 & 0x7f, value >> 11 & 3, value >> 15 != 0)
}

/// A full-speed stick and a low-speed keyboard behind a high-speed hub, and a
/// session on the stick.
fn behind_a_translator() -> (Rig, SessionId) {
    let mut rig = rig();
    let ports = vec![(1, stick_full()), (2, keyboard_slow(2))];
    rig.fake.attach(HS, with(hub(3, 4), ports));
    rig.run(3 * SEC);
    let s = rig.reads("1.1", 0);
    (rig, s)
}

/// The address the fake controller gave the device at `text`.
fn address_of(rig: &Rig, text: &str) -> u32 {
    let at = split(text);
    let (slot, _) = rig.fake.usb_slots.iter().find(|(_, s)| (s.port, s.route) == at).unwrap();
    ADDRESSES + u32::from(*slot)
}

fn stick_at(rig: &mut Rig) -> &mut Device {
    let (port, route) = split("1.1");
    rig.fake.at(port, route).unwrap()
}

/// The read after a `Clear`.
fn served(rig: &mut Rig, s: SessionId) {
    stick_at(rig).inbox.entry(0x81).or_default().push_back(pattern(9));
    assert_eq!(rig.ask(s, input(0x81, 0, 512)), (Status::Ok, 9));
}

#[test]
fn a_bulk_error_behind_a_high_speed_hub_clears_the_translator_first() {
    // A transaction error, a babble, a split transaction error.
    for code in [4, 3, 36] {
        let (mut rig, s) = behind_a_translator();
        stick_at(&mut rig).inject.insert(0x81, code);
        assert_ne!(rig.ask(s, input(0x81, 0, 512)).0, Status::Ok);
        rig.run(SEC);
        let cleared = rig.inside("1").tt_cleared.clone();
        assert_eq!(cleared.len(), 1, "{code}: {cleared:?}");
        let (value, port) = cleared[0];
        let (endpoint, address, kind, is_in) = named(value);
        assert_eq!((endpoint, kind, is_in, port), (1, 2, true, 1));
        // The stick's address, not the hub's or the keyboard's.
        assert_eq!(u32::from(address), address_of(&rig, "1.1"));
        assert_eq!(rig.ask(s, Request::Clear { endpoint: 0x81 }), (Status::Ok, 0));
        served(&mut rig, s);
        assert_eq!(rig.inside("1").tt_cleared.len(), 1);
    }
}

#[test]
fn a_transfer_taken_back_clears_the_translator() {
    let (mut rig, s) = behind_a_translator();
    // Nothing to send: the read stays until it is cancelled.
    rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
    rig.run(SEC);
    assert!(rig.inside("1").tt_cleared.is_empty());
    rig.submit(s, 2, Request::Cancel { endpoint: 0x81 }).unwrap();
    rig.run(SEC);
    assert_eq!(rig.inside("1").tt_cleared.len(), 1);
    rig.done();
    served(&mut rig, s);
}

#[test]
fn a_control_endpoint_is_cleared_in_both_directions() {
    // An error, and a request that is never answered.
    for silent in [false, true] {
        let (mut rig, s) = behind_a_translator();
        if silent {
            stick_at(&mut rig).silent.insert((0xa1, 0xfe));
        } else {
            stick_at(&mut rig).inject.insert(0, 4);
        }
        let setup = Setup { request_type: 0xa1, request: 0xfe, value: 0, index: 0, length: 1 };
        rig.submit(s, 1, Request::Control { setup, offset: 0 }).unwrap();
        rig.run(10 * SEC);
        let cleared = rig.inside("1").tt_cleared.clone();
        let names: Vec<_> = cleared.iter().map(|&(v, _)| named(v)).collect();
        assert_eq!(names.len(), 2, "{silent}: {names:?}");
        assert_eq!((names[0].0, names[0].2, names[0].3), (0, 0, false));
        assert_eq!((names[1].0, names[1].2, names[1].3), (0, 0, true));
        assert_eq!(names[0].1, names[1].1);
    }
}

#[test]
fn a_bulk_stall_clears_the_translator_too() {
    let (mut rig, s) = behind_a_translator();
    stick_at(&mut rig).inject.insert(0x81, 6);
    assert_eq!(rig.ask(s, input(0x81, 0, 512)).0, Status::Stall);
    rig.submit(s, 1, Request::Clear { endpoint: 0x81 }).unwrap();
    rig.run(SEC);
    assert_eq!(rig.done(), [(1, Status::Ok, 0)]);
    let cleared = rig.inside("1").tt_cleared.clone();
    assert_eq!(cleared.len(), 1, "{cleared:?}");
    assert_eq!(named(cleared[0].0), (1, address_of(&rig, "1.1") as u16, 2, true));
    served(&mut rig, s);
}

#[test]
fn a_control_stall_or_no_translator_asks_nothing_of_the_hub() {
    // A stall of endpoint 0 is the request's answer.
    let (mut rig, s) = behind_a_translator();
    let setup = Setup { request_type: 0xa1, request: 0xfe, value: 0, index: 0, length: 1 };
    stick_at(&mut rig).stall.insert((0xa1, 0xfe));
    rig.submit(s, 1, Request::Control { setup, offset: 0 }).unwrap();
    rig.run(SEC);
    assert!(rig.inside("1").tt_cleared.is_empty());
    // A full-speed hub translates nothing, and a high-speed stick needs none.
    for (speed, device) in [(1, stick_full()), (3, stick_high())] {
        let mut rig = rig_with_hub(speed, device);
        let s = rig.reads("1.1", 0);
        stick_at(&mut rig).inject.insert(0x81, 4);
        assert_ne!(rig.ask(s, input(0x81, 0, 512)).0, Status::Ok);
        rig.run(SEC);
        assert!(rig.inside("1").tt_cleared.is_empty(), "{speed}");
    }
}

fn rig_with_hub(speed: u32, device: Device) -> Rig {
    let mut rig = rig();
    rig.fake.attach(HS, with(hub(speed, 4), vec![(1, device)]));
    rig.run(3 * SEC);
    rig
}

#[test]
fn a_hub_that_will_not_clear_its_translator_is_asked_once() {
    for silent in [false, true] {
        let (mut rig, s) = behind_a_translator();
        let hub = rig.fake.at(HS, 0).unwrap();
        if silent {
            hub.silent.insert((0x23, 8));
        } else {
            hub.stall.insert((0x23, 8));
        }
        let asked = |rig: &mut Rig| {
            let log = &rig.fake.at(HS, 0).unwrap().log;
            log.iter().any(|s| s[..2] == [0x23, 8])
        };
        for turn in 0..4 {
            stick_at(&mut rig).inject.insert(0x81, 4);
            assert_ne!(rig.ask(s, input(0x81, 0, 512)).0, Status::Ok);
            // The one that is waited for costs half a second at most.
            rig.submit(s, 1, Request::Clear { endpoint: 0x81 }).unwrap();
            rig.run(600 * MS);
            assert_eq!(rig.done(), [(1, Status::Ok, 0)], "{silent} {turn}");
            served(&mut rig, s);
            // Only the first of them.
            assert_eq!(asked(&mut rig), turn == 0, "{silent} {turn}");
            rig.fake.at(HS, 0).unwrap().log.clear();
        }
        // And nothing is counted against the hub: it and its devices stay.
        rig.run(10 * SEC);
        assert!(!rig.events.iter().any(|e| matches!(e, BusEvent::Hub { note: HubNote::Failed(_), .. })));
        rig.there("1.2");
    }
}

#[test]
fn the_endpoint_waits_for_the_translator() {
    let (mut rig, s) = behind_a_translator();
    rig.fake.at(HS, 0).unwrap().slow = 200 * MS;
    stick_at(&mut rig).inject.insert(0x81, 4);
    assert_ne!(rig.ask(s, input(0x81, 0, 512)).0, Status::Ok);
    rig.submit(s, 1, Request::Clear { endpoint: 0x81 }).unwrap();
    rig.run(100 * MS);
    // The hub has not answered: the device has not been told anything.
    assert_eq!(rig.done(), []);
    assert!(!stick_at(&mut rig).log.iter().any(|s| s[..2] == [2, 1]));
    rig.run(300 * MS);
    assert_eq!(rig.done(), [(1, Status::Ok, 0)]);
    assert_eq!(rig.inside("1").tt_cleared.len(), 1);
    served(&mut rig, s);
}

#[test]
fn clearing_takes_turns_with_the_ports() {
    let mut rig = rig();
    let ports = vec![(1, stick_full()), (2, stick_full())];
    rig.fake.attach(HS, with(hub(3, 4), ports));
    rig.run(3 * SEC);
    let first = rig.reads("1.1", 0);
    let second = rig.reads("1.2", 1);
    let hub = rig.fake.at(HS, 0).unwrap();
    hub.slow = 40 * MS;
    hub.log.clear();
    // Four buffers to clear: two control endpoints of two directions.
    for (at, s) in [("1.1", first), ("1.2", second)] {
        let (port, route) = split(at);
        rig.fake.at(port, route).unwrap().inject.insert(0, 4);
        let setup = Setup { request_type: 0xa1, request: 0xfe, value: 0, index: 0, length: 1 };
        rig.submit(s, 1, Request::Control { setup, offset: 0 }).unwrap();
    }
    // Something new on a port once the first is under way.
    rig.run(20 * MS);
    rig.inside("1").attach(3, keyboard_slow(1));
    rig.run(2 * SEC);
    // Each request once, in the order sent (a slow one is logged when answered).
    let sent: Vec<[u8; 2]> = rig.fake.at(HS, 0).unwrap().log.iter().map(|s| [s[0], s[1]]).collect();
    let clears: Vec<usize> = (0..sent.len()).filter(|&k| sent[k] == [0x23, 8]).collect();
    assert_eq!(clears.len(), 4, "{sent:?}");
    let port_status = sent.iter().position(|&s| s == [0xa3, 0]).expect("the port read");
    assert!(port_status < clears[2], "{sent:?}");
    rig.there("1.3");
}
