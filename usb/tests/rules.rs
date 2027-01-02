//! What is bound, and what a bound driver may send.

mod sets;

use nacre_usb::Speed;
use nacre_usb::bind::{Grant, Kind, Named, Outcome, PortPath, Why, bind, choose, function};
use nacre_usb::descriptor::{Configuration, Endpoint, Error};
use nacre_usb::filter::{Permit, Refused, Session};
use nacre_usb::request::Setup;
use sets::{Set, hex};

fn port() -> PortPath {
    PortPath::parse("2").unwrap()
}

fn named() -> Named {
    Named {
        keyboard: Some(port()),
        net: Some(port()),
        mouse: None,
    }
}

fn outcomes(set: &Set, port: PortPath, named: &Named) -> Vec<Outcome> {
    let config = set.configuration();
    let out = bind(&set.device(), &config, port, named);
    assert_eq!(out.iter().count(), usize::from(config.interfaces));
    out.iter().map(|(_, outcome)| outcome).collect()
}

fn kind(outcome: Outcome) -> Option<Kind> {
    match outcome {
        Outcome::Bound(grant) => Some(grant.kind()),
        _ => None,
    }
}

fn grant(set: &Set) -> Grant {
    // An adapter is bound only on a named port, a disk only on another.
    let tried = [named(), Named::default()].map(|named| outcomes(set, port(), &named)[0]);
    match tried {
        [Outcome::Bound(grant), _] | [_, Outcome::Bound(grant)] => grant,
        other => panic!("{}: {other:?}", set.name),
    }
}

#[test]
fn what_is_bound() {
    let not = Outcome::Listed(Why::NotServed);
    let unnamed = Outcome::Listed(Why::PortNotNamed);
    let nothing = Named::default();
    let other = PortPath::parse("3").unwrap();

    for stick in [sets::stick_super(), sets::stick_high(), sets::stick_full()] {
        assert_eq!(
            kind(outcomes(&stick, port(), &nothing)[0]),
            Some(Kind::Storage)
        );
    }
    assert_eq!(
        kind(outcomes(&sets::hub(), port(), &nothing)[0]),
        Some(Kind::Hub)
    );
    assert_eq!(outcomes(&sets::uas(), port(), &named()), [not]);
    assert_eq!(outcomes(&sets::net_rndis(), port(), &named()), [not, not]);
    assert_eq!(outcomes(&sets::audio(), port(), &named()), [not, not]);

    for set in [sets::keyboard(), sets::posing()] {
        assert_eq!(outcomes(&set, port(), &nothing), [unnamed]);
        assert_eq!(outcomes(&set, other, &named()), [unnamed]);
        assert_eq!(
            kind(outcomes(&set, port(), &named())[0]),
            Some(Kind::Keyboard)
        );
        // The name for the adapter is not the name for a keyboard.
        let net_only = Named {
            keyboard: None,
            ..named()
        };
        assert_eq!(outcomes(&set, port(), &net_only), [unnamed]);
    }
    for (set, what) in [(sets::net_ecm(), Kind::Ecm), (sets::net_ncm(), Kind::Ncm)] {
        assert_eq!(outcomes(&set, port(), &nothing), [unnamed, not]);
        let bound = outcomes(&set, port(), &named());
        assert_eq!(kind(bound[0]), Some(what));
        assert_eq!(bound[1], Outcome::PartOf(0));
        let keyboard_only = Named {
            net: None,
            ..named()
        };
        assert_eq!(outcomes(&set, port(), &keyboard_only), [unnamed, not]);
    }

    let both = sets::composite();
    let out = outcomes(&both, port(), &nothing);
    assert_eq!((kind(out[0]), out[1]), (Some(Kind::Storage), unnamed));
    let out = outcomes(&both, port(), &named());
    let adapters = Outcome::Listed(Why::AdaptersPort);
    assert_eq!((out[0], kind(out[1])), (adapters, Some(Kind::Keyboard)));
    let keys = Named {
        net: None,
        ..named()
    };
    let out = outcomes(&both, port(), &keys);
    assert_eq!(
        (kind(out[0]), kind(out[1])),
        (Some(Kind::Storage), Some(Kind::Keyboard))
    );
}

#[test]
fn what_each_grant_reaches() {
    let stick = grant(&sets::stick_super());
    assert_eq!(stick.bulk_in().unwrap().address, 0x81);
    assert_eq!(stick.bulk_out().unwrap().address, 0x02);
    assert_eq!((stick.interrupt_in(), stick.data()), (None, None));
    assert_eq!((stick.configuration(), stick.speed()), (1, Speed::Super));
    assert!(stick.owns(0) && !stick.owns(1));
    assert!(stick.may_select(0, 0) && !stick.may_select(0, 1));
    assert_eq!(addresses(stick.endpoints_in(0, 0)), [0x81, 0x02]);
    assert_eq!(addresses(stick.endpoints_in(0, 1)), []);
    assert_eq!(addresses(stick.endpoints_in(1, 0)), []);

    let kbd = grant(&sets::keyboard());
    assert_eq!(kbd.interrupt_in().unwrap().address, 0x81);
    assert_eq!((kbd.bulk_in(), kbd.bulk_out()), (None, None));
    assert_eq!(addresses(kbd.endpoints_in(0, 0)), [0x81]);

    let ecm = grant(&sets::net_ecm());
    assert_eq!(ecm.data(), Some((1, 1)));
    assert_eq!(ecm.mac_string(), 3);
    assert_eq!(addresses(ecm.endpoints_in(0, 0)), [0x81]);
    assert_eq!(addresses(ecm.endpoints_in(1, 0)), []);
    assert_eq!(addresses(ecm.endpoints_in(1, 1)), [0x82, 0x02]);
    assert!(ecm.may_select(1, 0) && ecm.may_select(1, 1) && ecm.may_select(0, 0));
    assert!(!ecm.may_select(1, 2) && !ecm.may_select(0, 1) && !ecm.may_select(2, 0));
}

fn addresses<'a>(endpoints: impl Iterator<Item = &'a Endpoint>) -> Vec<u8> {
    endpoints.map(|e| e.address).collect()
}

#[test]
fn endpoints_of_a_setting_not_selected_are_refused() {
    let status = |address: u16| Setup {
        request_type: 0x82,
        request: 0,
        value: 0,
        index: address,
        length: 2,
    };
    let mut ecm = Session::new(grant(&sets::net_ecm()));
    for (selected, data) in [(None, false), (Some(1), true), (Some(0), false)] {
        if let Some(alternate) = selected {
            assert!(ecm.select(1, alternate));
        }
        assert!(ecm.endpoint(0x81).is_some());
        for address in [0x82u8, 0x02] {
            assert_eq!(ecm.endpoint(address).is_some(), data, "{selected:?}");
            assert_eq!(ecm.permit(status(address.into()), 2).is_ok(), data);
        }
        for address in [0x00, 0x80, 0x01, 0x83, 0x03] {
            assert!(ecm.endpoint(address).is_none());
        }
    }
    // What the grant does not allow changes nothing.
    assert!(ecm.select(1, 1));
    assert!(!ecm.select(1, 2) && !ecm.select(0, 1) && !ecm.select(7, 0));
    assert!(ecm.endpoint(0x82).is_some());
    // The other interface's selection is not the data interface's.
    assert!(ecm.select(0, 0));
    assert!(ecm.endpoint(0x82).is_some());
}

#[test]
fn an_adapter_with_its_bulk_endpoints_in_setting_0() {
    let mut set = sets::net_ecm();
    set.config = hex("09024200020101c032 090400000102060000 0524060001
         0d240f0300000000ea05000000 07058103100020
         09040100020a000000 07058202400000 07050202400000");
    let grant = grant(&set);
    assert_eq!(grant.data(), Some((1, 0)));
    assert!(Session::new(grant).endpoint(0x82).is_some());
}

#[test]
fn what_serving_needs() {
    // Each change takes away something a driver needs; the function at
    // interface 0 is then not served.
    let serves = |set: &Set, change: &dyn Fn(&mut Vec<u8>)| {
        let mut config = set.config.clone();
        change(&mut config);
        let config = Configuration::parse(&config, set.speed).unwrap();
        function(&set.device(), &config, 0).is_some()
    };
    let find = |config: &[u8], pattern: &str| {
        let pattern = hex(pattern);
        config
            .windows(pattern.len())
            .position(|w| w == pattern)
            .unwrap()
    };
    let replace = |from: &'static str, to: &'static str| {
        move |config: &mut Vec<u8>| {
            let at = find(config, from);
            let to = hex(to);
            config[at..at + to.len()].copy_from_slice(&to);
        }
    };
    let stick = sets::stick_high();
    assert!(serves(&stick, &|_| ()));
    for (from, to) in [
        ("08065000", "08055000"),
        ("08065000", "08060000"),
        ("08065000", "07065000"),
        ("07058102", "07058103"),
        ("07050202", "07058302"),
    ] {
        // An interrupt endpoint needs an interval.
        let change = |c: &mut Vec<u8>| {
            replace(from, to)(c);
            let last = c.len() - 1;
            if from.starts_with("070581") {
                c[last - 7] = 1;
            }
        };
        assert!(!serves(&stick, &change), "{from} {to}");
    }
    let kbd = sets::keyboard();
    assert!(serves(&kbd, &|_| ()));
    for (from, to) in [
        ("03010100", "03000100"),
        // No such boot protocol (2 is a mouse's).
        ("03010100", "03010300"),
        ("07058103080007", "07058103070007"),
        ("07058103", "07050103"),
    ] {
        assert!(!serves(&kbd, &replace(from, to)), "{from} {to}");
    }
    let ecm = sets::net_ecm();
    assert!(serves(&ecm, &|_| ()));
    for (from, to) in [
        // The union names another controller, itself, or none.
        ("0524060001", "0524060101"),
        ("0524060001", "0524060000"),
        ("0524060001", "0524060007"),
        ("0524060001", "0524070001"),
        // No MAC address string, no Ethernet descriptor.
        ("0d240f03", "0d240f00"),
        ("0d240f03", "0d241f03"),
        // The data interface is something else, in one setting or both.
        ("09040100000a", "090401000003"),
        ("09040101020a", "090401010203"),
        ("07050202", "07058302"),
    ] {
        assert!(!serves(&ecm, &replace(from, to)), "{from} {to}");
    }
}

#[test]
fn the_union_cannot_take_a_keyboard() {
    let mut ncm = sets::net_ncm();
    // A third interface, a keyboard, and the union names it.
    ncm.config.extend(hex("090402000103010100 07058403080007"));
    let total = ncm.config.len() as u16;
    ncm.config[2..4].copy_from_slice(&total.to_le_bytes());
    ncm.config[4] = 3;
    let at = ncm
        .config
        .windows(5)
        .position(|w| w == hex("0524060001"))
        .unwrap();
    ncm.config[at + 4] = 2;
    let out = outcomes(&ncm, port(), &named());
    assert_eq!(out[0], Outcome::Listed(Why::NotServed));
    assert_eq!(kind(out[2]), Some(Kind::Keyboard));
}

#[test]
fn a_hub_is_a_hub_and_nothing_else() {
    let mut set = sets::composite();
    set.device[4] = 9;
    assert_eq!(
        outcomes(&set, port(), &named()),
        [Outcome::Listed(Why::NotServed); 2]
    );
    // And an interface of class hub on a device that is none is not walked.
    let mut set = sets::hub();
    set.device[4] = 0;
    assert_eq!(
        outcomes(&set, port(), &named()),
        [Outcome::Listed(Why::NotServed)]
    );
}

#[test]
fn one_of_each_kind() {
    let mut set = sets::composite();
    set.config.extend(hex(
        "090402000208065000 07058402000200 07050402000200 090403000103010100 07058503080007",
    ));
    let total = set.config.len() as u16;
    set.config[2..4].copy_from_slice(&total.to_le_bytes());
    set.config[4] = 4;
    let keys = Named {
        net: None,
        ..named()
    };
    let out = outcomes(&set, port(), &keys);
    assert_eq!(kind(out[0]), Some(Kind::Storage));
    assert_eq!(kind(out[1]), Some(Kind::Keyboard));
    assert_eq!(out[2], Outcome::Listed(Why::Second));
    assert_eq!(out[3], Outcome::Listed(Why::Second));
}

#[test]
fn a_disk_with_uas_gets_its_bulk_only_setting() {
    let mut set = sets::stick_high();
    // Setting 0 speaks UAS, setting 1 bulk-only.
    set.config = hex("09023700010100c000
         090400000208066200 07058102000200 07050202000200
         090400010208065000 07058302000200 07050402000200");
    let grant = grant(&set);
    assert_eq!(
        (grant.alternate(), grant.bulk_in().unwrap().address),
        (1, 0x83)
    );
    assert!(grant.may_select(0, 1) && !grant.may_select(0, 0));
}

/// A set's configuration with another value.
fn valued(set: &Set, value: u8) -> Result<Configuration, Error> {
    let mut config = set.config.clone();
    config[5] = value;
    Configuration::parse(&config, set.speed)
}

/// The index chosen and why each was refused.
type Picked = (u8, Vec<Option<Error>>);

fn pick(
    configurations: &[Result<Configuration, Error>],
    named: &Named,
) -> Result<Option<Picked>, Error> {
    let mut set = sets::stick_high();
    set.device[17] = 8;
    let chosen = choose(&set.device(), port(), named, configurations.iter().copied())?;
    Ok(chosen.map(|c| {
        assert_eq!(Ok(c.configuration), configurations[usize::from(c.index)]);
        (c.index, c.refused[..configurations.len()].to_vec())
    }))
}

#[test]
fn which_configuration() {
    let rndis = sets::net_rndis();
    let ecm = sets::net_ecm();
    let nothing = Named::default();
    let index = |c: &[_], named: Named| pick(c, &named).unwrap().unwrap().0;
    // QEMU's adapter: the second, value 1.
    let both = [Ok(rndis.configuration()), Ok(ecm.configuration())];
    assert_eq!(index(&both, named()), 1);
    assert_eq!(index(&both, nothing), 1);
    // None served: the first.
    let neither = [valued(&rndis, 1), valued(&rndis, 2)];
    assert_eq!(index(&neither, named()), 0);
    // Two bound: the first.
    let two = [valued(&ecm, 1), valued(&ecm, 2)];
    assert_eq!(index(&two, named()), 0);
    // A keyboard first and a disk second: the disk, unless the port is named.
    let keyboard = valued(&sets::keyboard(), 1);
    let disk = valued(&sets::stick_high(), 2);
    let pair = [keyboard, disk];
    assert_eq!(index(&pair, nothing), 1);
    assert_eq!(index(&pair, named()), 0);
}

#[test]
fn storage_on_the_adapters_port_is_not_bound_and_hides_no_adapter() {
    let disk = sets::stick_high();
    assert_eq!(
        outcomes(&disk, port(), &named())[0],
        Outcome::Listed(Why::AdaptersPort)
    );
    // Named for an adapter elsewhere, or for nothing: a disk as ever.
    for net in [None, PortPath::parse("2.1")] {
        let named = Named { net, ..named() };
        assert_eq!(
            kind(outcomes(&disk, port(), &named)[0]),
            Some(Kind::Storage)
        );
    }
    // A driver disk as the first configuration, the adapter in the second.
    let both = [valued(&disk, 1), valued(&sets::net_ecm(), 2)];
    assert_eq!(pick(&both, &named()).unwrap().unwrap().0, 1);
    assert_eq!(pick(&both, &Named::default()).unwrap().unwrap().0, 0);
}

#[test]
fn a_refused_configuration_is_passed_over() {
    let ecm = sets::net_ecm();
    let nothing = Named::default();
    let bad = [Err(Error::Short), valued(&ecm, 1), Err(Error::Length)];
    assert_eq!(
        pick(&bad, &nothing),
        Ok(Some((
            1,
            vec![Some(Error::Short), None, Some(Error::Length)]
        )))
    );
    let all = [Err(Error::Type), Err(Error::Short)];
    assert_eq!(pick(&all, &nothing), Err(Error::Type));
    assert_eq!(pick(&[], &nothing), Ok(None));
    // Two of one value: only the first, though the second would be preferred.
    let twice = [valued(&sets::keyboard(), 1), valued(&sets::stick_high(), 1)];
    assert_eq!(
        pick(&twice, &nothing),
        Ok(Some((0, vec![None, Some(Error::ConfigurationValue)])))
    );
    // No more are looked at than the device has.
    let one = sets::stick_high().device();
    let more = [valued(&ecm, 1), Err(Error::Short)];
    let chosen = choose(&one, port(), &nothing, more).unwrap().unwrap();
    assert_eq!((chosen.index, chosen.refused[1]), (0, None));
}

#[test]
fn port_paths() {
    let p = PortPath::parse("3.1.15").unwrap();
    assert_eq!((p.root_port(), p.hub_ports()), (3, &[1, 15][..]));
    assert_eq!(p.route(), 0xf1);
    assert_eq!(
        PortPath::root(3).unwrap().child(1).unwrap().child(15),
        Some(p)
    );
    assert_eq!(PortPath::parse("255").unwrap().route(), 0);
    assert_eq!(PortPath::parse("1.1.2.3.4.5").unwrap().route(), 0x5_4321);
    for bad in [
        "",
        "0",
        "256",
        "3.",
        ".3",
        "3..1",
        "3.0",
        "3.16",
        "1.1.1.1.1.1.1",
        "03",
        "3.01",
        "+3",
        "-3",
        " 3",
        "3 ",
        "3,1",
        "a",
    ] {
        assert_eq!(PortPath::parse(bad), None, "{bad:?}");
    }
    assert_eq!(PortPath::root(0), None);
    assert_ne!(PortPath::parse("3"), PortPath::parse("3.1"));
}

/// A stick, a keyboard and the two adapters, their data interfaces selected.
fn grants() -> [Session; 4] {
    [
        sets::stick_high(),
        sets::keyboard(),
        sets::net_ecm(),
        sets::net_ncm(),
    ]
    .map(|set| {
        let mut session = Session::new(grant(&set));
        if let Some((n, a)) = session.grant().data() {
            assert!(session.select(n, a));
        }
        session
    })
}

#[test]
fn what_the_drivers_send_is_allowed_to_its_kind_only() {
    let [stick, kbd, ecm, ncm] = grants();
    let cases: &[(Setup, &[&Session])] = &[
        (Setup::bulk_only_reset(0), &[&stick]),
        (Setup::get_max_lun(0), &[&stick]),
        (Setup::set_boot_protocol(0), &[&kbd]),
        (Setup::set_idle(0, 0), &[&kbd]),
        (Setup::set_idle(0, 125), &[&kbd]),
        (Setup::set_lamps(0), &[&kbd]),
        (Setup::set_packet_filter(0, 0x1f), &[&ecm, &ncm]),
        (Setup::get_ntb_parameters(0), &[&ncm]),
        (Setup::set_ntb_format(0, 1), &[&ncm]),
        (Setup::get_ntb_input_size(0, 8), &[&ncm]),
        (Setup::set_ntb_input_size(0, 4), &[&ncm]),
        (Setup::get_max_datagram_size(0), &[&ncm]),
        (Setup::set_max_datagram_size(0), &[&ncm]),
        (Setup::get_status(), &[&stick, &kbd, &ecm, &ncm]),
        (
            Setup::get_descriptor(1, 0, 0, 18),
            &[&stick, &kbd, &ecm, &ncm],
        ),
        (
            Setup::get_descriptor(2, 0, 0, 4096),
            &[&stick, &kbd, &ecm, &ncm],
        ),
        (
            Setup::get_descriptor(3, 9, 0x409, 255),
            &[&stick, &kbd, &ecm, &ncm],
        ),
    ];
    for &(setup, allowed) in cases {
        for g in [&stick, &kbd, &ecm, &ncm] {
            let expect = if allowed.iter().any(|a| a.grant().kind() == g.grant().kind()) {
                Ok(Permit::Send)
            } else {
                Err(Refused)
            };
            assert_eq!(
                g.permit(setup, 4096),
                expect,
                "{:?} {setup:?}",
                g.grant().kind()
            );
        }
    }
    assert_eq!(
        ecm.permit(Setup::set_interface(1, 1), 0),
        Ok(Permit::Select {
            interface: 1,
            alternate: 1
        })
    );
    // Only `xhci` sends these.
    for g in grants() {
        assert_eq!(g.permit(Setup::set_configuration(1), 0), Err(Refused));
        for e in [0x81, 0x02, 0x82] {
            assert_eq!(g.permit(Setup::clear_halt(e), 0), Err(Refused));
        }
    }
    let hub = Session::new(grant(&sets::hub()));
    assert_eq!(hub.permit(Setup::get_status(), 64), Err(Refused));
}

#[test]
fn one_wrong_value_is_refused() {
    let [stick, kbd, ecm, ncm] = grants();
    let change = |mut s: Setup, f: &dyn Fn(&mut Setup)| {
        f(&mut s);
        s
    };
    let refused = |g: &Session, s: Setup| assert_eq!(g.permit(s, 4096), Err(Refused), "{s:?}");
    for (g, s) in [
        (&stick, Setup::bulk_only_reset(0)),
        (&stick, Setup::get_max_lun(0)),
        (&kbd, Setup::set_boot_protocol(0)),
        (&kbd, Setup::set_idle(0, 0)),
        (&kbd, Setup::set_lamps(0)),
        (&ecm, Setup::set_packet_filter(0, 0)),
        (&ncm, Setup::get_ntb_parameters(0)),
        (&ncm, Setup::set_ntb_format(0, 0)),
        (&ncm, Setup::get_ntb_input_size(0, 4)),
        (&ncm, Setup::set_ntb_input_size(0, 8)),
        (&ncm, Setup::get_max_datagram_size(0)),
        (&ncm, Setup::set_max_datagram_size(0)),
    ] {
        assert!(g.permit(s, 4096).is_ok());
        // Another interface, the high byte of the index, the direction,
        // another length, and the recipient.
        for index in [1, 2, 0x100, 0x8000] {
            refused(g, change(s, &|s| s.index = index));
        }
        refused(g, change(s, &|s| s.request_type ^= 0x80));
        refused(g, change(s, &|s| s.length += 1));
        for recipient in [0, 2, 3] {
            refused(
                g,
                change(s, &|s| s.request_type = s.request_type & !0x1f | recipient),
            );
        }
        refused(g, change(s, &|s| s.request_type ^= 0x60));
        // More data than there is room for.
        if s.length > 0 {
            assert_eq!(g.permit(s, usize::from(s.length) - 1), Err(Refused));
            assert!(g.permit(s, usize::from(s.length)).is_ok());
        }
    }
    refused(&stick, change(Setup::bulk_only_reset(0), &|s| s.value = 1));
    refused(&stick, change(Setup::get_max_lun(0), &|s| s.value = 1));
    // The report protocol, a report id, a feature or input report.
    refused(&kbd, change(Setup::set_boot_protocol(0), &|s| s.value = 1));
    refused(&kbd, change(Setup::set_idle(0, 0), &|s| s.value = 1));
    for value in [0x0100, 0x0300, 0x0201] {
        refused(&kbd, change(Setup::set_lamps(0), &|s| s.value = value));
    }
    for filter in [0x20, 0x8000] {
        refused(&ecm, Setup::set_packet_filter(0, filter));
    }
    refused(&ncm, Setup::set_ntb_format(0, 2));
    refused(&ncm, Setup::get_ntb_input_size(0, 6));
    refused(&ncm, change(Setup::get_ntb_parameters(0), &|s| s.value = 1));

    let device = Setup::get_descriptor(1, 0, 0, 18);
    refused(&stick, change(device, &|s| s.length = 19));
    refused(&stick, change(device, &|s| s.index = 1));
    refused(&stick, change(device, &|s| s.value |= 1));
    refused(&stick, Setup::get_descriptor(2, 1, 0, 9));
    refused(&stick, Setup::get_descriptor(2, 0, 1, 9));
    refused(&stick, Setup::get_descriptor(2, 0, 0, 4097));
    assert!(stick.permit(Setup::get_descriptor(2, 0, 0, 9), 9).is_ok());
    refused(&stick, Setup::get_descriptor(3, 0, 0, 256));
    for kind in [0, 4, 5, 6, 7, 0x21, 0x22, 0x29] {
        refused(&stick, Setup::get_descriptor(kind, 0, 0, 8));
    }
    // A configuration index past the device's count.
    let mut set = sets::stick_high();
    set.device[17] = 2;
    let two = Session::new(grant(&set));
    assert!(two.permit(Setup::get_descriptor(2, 1, 0, 9), 9).is_ok());
    refused(&two, Setup::get_descriptor(2, 2, 0, 9));

    // GET_STATUS with a value, or of the device with an index.
    let status = |request_type, value, index| Setup {
        request_type,
        request: 0,
        value,
        index,
        length: 2,
    };
    for (request_type, index) in [(0x80, 0), (0x81, 0), (0x82, 0x81)] {
        assert!(stick.permit(status(request_type, 0, index), 2).is_ok());
        refused(&stick, status(request_type, 1, index));
        refused(&stick, status(request_type, 0x100, index));
    }
    refused(&stick, status(0x80, 0, 1));
    refused(&stick, status(0x80, 0, 0x81));
    // An alternate setting with a high byte.
    let mut select = Setup::set_interface(1, 1);
    assert!(ecm.permit(select, 0).is_ok());
    select.value = 0x101;
    refused(&ecm, select);
    // The two NCM sizes with a value.
    for setup in [
        Setup::get_ntb_input_size(0, 4),
        Setup::set_ntb_input_size(0, 4),
        Setup::get_max_datagram_size(0),
        Setup::set_max_datagram_size(0),
    ] {
        refused(&ncm, change(setup, &|s| s.value = 1));
    }
}

/// Every type and request, with values, indices and lengths that are the
/// interesting ones: the pairs that are ever allowed are exactly these.
#[test]
fn nothing_else_is_allowed() {
    let [stick, kbd, ecm, ncm] = grants();
    let common = [(0x80, 0), (0x80, 6), (0x81, 0), (0x82, 0), (0x01, 11)];
    let own: [&[(u8, u8)]; 4] = [
        &[(0x21, 0xff), (0xa1, 0xfe)],
        &[(0x21, 0x09), (0x21, 0x0a), (0x21, 0x0b)],
        &[(0x21, 0x43)],
        &[
            (0x21, 0x43),
            (0xa1, 0x80),
            (0x21, 0x84),
            (0xa1, 0x85),
            (0x21, 0x86),
            (0xa1, 0x87),
            (0x21, 0x88),
        ],
    ];
    let values = [0, 1, 0x80, 0xff, 0x0100, 0x0200, 0x0201, 0x0300];
    let indices = [0, 1, 2, 0x02, 0x81, 0x82, 0x83, 0x100, 0x0181, 0xffff];
    let lengths = [0, 1, 2, 4, 8, 18, 28, 255, 4096, 4097, 0xffff];
    for (g, own) in [stick, kbd, ecm, ncm].iter().zip(own) {
        let mut seen = std::collections::BTreeSet::new();
        for request_type in 0..=255 {
            for request in 0..=255 {
                for value in values {
                    for index in indices {
                        for length in lengths {
                            let setup = Setup {
                                request_type,
                                request,
                                value,
                                index,
                                length,
                            };
                            let Ok(permit) = g.permit(setup, 65535) else {
                                continue;
                            };
                            seen.insert((request_type, request));
                            assert!(length <= 4096);
                            assert_eq!(setup, Setup::from_bytes(setup.to_bytes()));
                            match request_type & 0x1f {
                                // To the device: reads only.
                                0 => assert!(request_type == 0x80),
                                1 => assert!(u8::try_from(index).is_ok_and(|i| g.grant().owns(i))),
                                2 => {
                                    assert!(request_type == 0x82);
                                    assert!(
                                        u8::try_from(index).is_ok_and(|e| g.endpoint(e).is_some())
                                    );
                                }
                                _ => panic!("{setup:?}"),
                            }
                            if let Permit::Select {
                                interface,
                                alternate,
                            } = permit
                            {
                                assert!(g.grant().may_select(interface, alternate));
                            }
                        }
                    }
                }
            }
        }
        let expect: std::collections::BTreeSet<_> = common.iter().chain(own).copied().collect();
        assert_eq!(seen, expect, "{:?}", g.grant().kind());
    }
}

/// A configuration of these bytes, with the total made to fit.
fn with(set: &Set, parts: &str) -> Set {
    let mut config = set.config.clone();
    config.extend(hex(parts));
    let total = config.len() as u16;
    config[2..4].copy_from_slice(&total.to_le_bytes());
    Set {
        config,
        device: set.device.clone(),
        ..*set
    }
}

#[test]
fn two_of_an_endpoint_leave_it_unclear_which() {
    // A second bulk-in, a second bulk-out, a second interrupt-in: the last
    // interface's count is raised with it.
    for (set, count_at, extra) in [
        (sets::stick_high(), 13, "07058302000200"),
        (sets::stick_high(), 13, "07050302000200"),
        (sets::keyboard(), 13, "07058203080007"),
    ] {
        let mut two = with(&set, extra);
        two.config[count_at] += 1;
        assert_eq!(
            function(&two.device(), &two.configuration(), 0),
            None,
            "{} {extra}",
            set.name
        );
    }
}

#[test]
fn a_union_or_address_descriptor_said_twice_serves_nothing() {
    for twice in ["0524060001", "0d240f0300000000ea05000000"] {
        let mut set = sets::net_ecm();
        let at = set
            .config
            .windows(5)
            .position(|w| w == hex("0524060001"))
            .unwrap();
        set.config.splice(at..at, hex(twice));
        let set = with(&set, "");
        assert!(set.configuration().cdc(0).broken);
        assert_eq!(function(&set.device(), &set.configuration(), 0), None);
    }
}
