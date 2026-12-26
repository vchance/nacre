//! What a hub says.

use nacre_usb::bind::PortPath;
use nacre_usb::hub::{Hub, PortSpeed, PortStatus, changed, feature, hub_status};

#[test]
fn the_descriptor() {
    // QEMU's `usb-hub`: eight ports and one byte of the old power mask.
    let qemu = [0x0a, 0x29, 8, 0x0a, 0, 1, 0, 0, 0, 0xff];
    let hub = Hub::parse(&qemu, false).unwrap();
    assert_eq!(
        (hub.ports, hub.said, hub.power_good_ms, hub.think_time),
        (8, 8, 2, 0)
    );
    // A think time of 32 bit times, 100 ms of power.
    let high = [9, 0x29, 4, 0x60, 0, 50, 0, 0, 0xff];
    let hub = Hub::parse(&high, false).unwrap();
    assert_eq!((hub.ports, hub.think_time, hub.power_good_ms), (4, 3, 100));
    let ss = [12, 0x2a, 255, 0, 0, 255, 0, 0, 0, 0, 0, 0];
    let hub = Hub::parse(&ss, true).unwrap();
    assert_eq!((hub.ports, hub.said, hub.power_good_ms), (15, 255, 510));
    // The other speed's type, no port, cut short, a short length.
    assert_eq!(Hub::parse(&ss, false), None);
    assert_eq!(Hub::parse(&high, true), None);
    assert_eq!(Hub::parse(&[9, 0x29, 0, 0, 0, 1, 0], false), None);
    assert_eq!(Hub::parse(&high[..6], false), None);
    assert_eq!(Hub::parse(&[6, 0x29, 4, 0, 0, 1, 0], false), None);
    assert_eq!(Hub::parse(&[], false), None);
}

#[test]
fn a_ports_status() {
    let status = PortStatus::parse(&[0x03, 0x03, 0x11, 0], false).unwrap();
    assert!(
        status.connected() && status.enabled() && !status.resetting() && !status.over_current()
    );
    assert_eq!(status.speed(), PortSpeed::Low);
    assert!(status.connection_changed() && status.reset_done() && !status.enable_changed());
    let clears: Vec<u16> = status.changes().collect();
    assert_eq!(clears, [feature::C_PORT_CONNECTION, feature::C_PORT_RESET]);
    let high = PortStatus::parse(&[0x0b, 0x05, 0x0a, 0], false).unwrap();
    assert_eq!(high.speed(), PortSpeed::High);
    assert!(high.over_current() && high.enable_changed() && high.over_current_changed());
    // A USB 3 port: other bits.
    let ss = PortStatus::parse(&[0x03, 0x06, 0xe0, 0], true).unwrap();
    assert_eq!(ss.speed(), PortSpeed::Super);
    assert!(ss.reset_done() && !ss.enable_changed());
    let clears: Vec<u16> = ss.changes().collect();
    assert_eq!(
        clears,
        [
            feature::C_BH_PORT_RESET,
            feature::C_PORT_LINK_STATE,
            feature::C_PORT_CONFIG_ERROR
        ]
    );
    assert_eq!(PortStatus::parse(&[1, 1, 1], false), None);
}

#[test]
fn the_hubs_status_and_its_report() {
    assert_eq!(hub_status(&[2, 0, 3, 0]), Some((true, true, true)));
    assert_eq!(hub_status(&[2, 0, 3]), None);
    assert_eq!(changed(&[0xff, 0xff], 4), 0x1f);
    assert_eq!(changed(&[0x04], 15), 0x04);
    assert_eq!(changed(&[0xff, 0xff], 255), 0xffff);
    assert_eq!(changed(&[], 15), 0);
}

#[test]
fn a_path_as_one_number() {
    for text in ["1", "26", "2.1", "3.1.4", "255.15.15.15.15.15"] {
        let path = PortPath::parse(text).unwrap();
        assert_eq!(PortPath::from_word(path.word()), Some(path));
        assert_eq!(path.to_string(), text);
    }
    // Port 0, a hole in the route, a sixth hub.
    for word in [0, 0x100, 1 | 0x10 << 8, 1 | 0x111111 << 8, 0xffff_ffff] {
        assert_eq!(PortPath::from_word(word), None, "{word:#x}");
    }
    let path = PortPath::parse("2.1.3").unwrap();
    assert_eq!(path.parent(), PortPath::parse("2.1"));
    assert!(path.is_under(&PortPath::parse("2").unwrap()));
    assert!(!path.is_under(&PortPath::parse("2.3").unwrap()));
    assert!(!path.is_under(&path));
    assert!(!path.is_under(&PortPath::parse("3").unwrap()));
    assert_eq!(PortPath::parse("2").unwrap().parent(), None);
}
