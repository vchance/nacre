//! The bus against the fake controller and its devices.

extern crate std;

use crate::fake::usb::State;
use std::boxed::Box;
use std::format;
use std::vec;
use std::vec::Vec;

use nacre_usb::bind::{Kind, Named, Outcome as Bound, PortPath};
use nacre_usb::request::Setup;

use crate::fake::usb::Device;
use crate::fake::{BAR, Fake, LOW};
use crate::ring::trb;
use crate::*;

#[path = "../../usb/tests/sets/mod.rs"]
mod sets;

const MS: u64 = 1_000_000;
const SEC: u64 = 1_000 * MS;
const SS: u8 = 5;
const HS: u8 = 1;
const KBD: u8 = 2;
const NET: u8 = 3;
/// A session's region, one per number.
const REGION: u32 = 0x2_0000;

fn from(set: sets::Set, speed_id: u32) -> Device {
    Device {
        speed_id,
        descriptor: set.device,
        configs: vec![set.config],
        ..Device::default()
    }
}

fn stick_super() -> Device {
    from(sets::stick_super(), 4)
}
fn stick_high() -> Device {
    from(sets::stick_high(), 3)
}
fn keyboard() -> Device {
    from(sets::keyboard(), 3)
}
fn net() -> Device {
    let mut device = from(sets::net_rndis(), 1);
    device.configs.push(sets::net_ecm().config);
    device
}

/// A port of the controller, as events name it.
fn at(port: u8) -> PortPath {
    PortPath::root(port).unwrap()
}

fn region_base(n: u32) -> u64 {
    // At a 64 KiB line, so that an offset says where the next one is.
    LOW + (BUS_MEMORY_BYTES as u64).next_multiple_of(0x1_0000) + u64::from(n * REGION)
}

fn region(n: u32) -> Region {
    Region::new(region_base(n), REGION).unwrap()
}

struct Rig {
    fake: Fake,
    bus: Bus<'static>,
    events: Vec<BusEvent>,
}

fn controller(fake: &mut Fake) -> Controller {
    let caps = probe(fake, BAR).expect("probe");
    hand_off(fake, &caps).expect("hand-off");
    let halted = halt(fake, &caps).expect("halt");
    let done = reset(fake, &caps, halted).expect("reset");
    start(fake, &caps, done, LOW, 32).expect("start")
}

fn rig_with(fake: Fake) -> Rig {
    let named = Named {
        keyboard: PortPath::root(KBD),
        net: PortPath::root(NET),
        mouse: None,
    };
    rig_named(fake, named)
}

fn rig_named(mut fake: Fake, named: Named) -> Rig {
    let controller = controller(&mut fake);
    let store = Box::leak(Box::new(Store::new()));
    let bus = Bus::new(controller, store, named).ok().expect("low memory");
    Rig {
        fake,
        bus,
        events: Vec::new(),
    }
}

fn rig() -> Rig {
    rig_with(Fake::for_bus())
}

impl Rig {
    fn poll(&mut self) {
        for _ in 0..8 {
            let events = &mut self.events;
            let more = self
                .bus
                .poll(&mut self.fake, |e| events.push(e))
                .expect("the controller lives");
            if !more {
                return;
            }
        }
        panic!("events without an end");
    }

    /// Runs `ns` as a program would: polls only after an interrupt or at a
    /// deadline, so that nothing waits for a poll that would not come.
    fn run(&mut self, ns: u64) {
        let until = self.fake.time + ns;
        let mut idle = 0;
        while self.fake.time < until {
            let raised = self.fake.iman & crate::regs::IMAN_IP != 0;
            let due = self.bus.next_deadline();
            let due = due.is_some_and(|d| d <= self.fake.time);
            if raised || due {
                idle = if raised { 0 } else { idle + 1 };
                let at = self.fake.time;
                assert!(idle < 1000, "a deadline that does not move at {at}");
                self.poll();
            } else {
                self.fake.time += MS / 4;
                let _ = crate::Hw::now(&mut self.fake);
            }
        }
        assert!(self.fake.wrongs.is_empty(), "{:?}", self.fake.wrongs);
    }

    fn take(&mut self) -> Vec<BusEvent> {
        core::mem::take(&mut self.events)
    }

    fn id(&self, port: u8) -> DeviceId {
        let found = self.bus.devices().find(|(id, _)| id.port == port);
        found
            .unwrap_or_else(|| panic!("no device at {port}: {:?}", self.events))
            .0
    }

    /// Plugs in, waits and opens interface 0.
    fn session(&mut self, port: u8, device: Device, n: u32) -> SessionId {
        self.fake.attach(port, device);
        self.run(SEC);
        let id = self.id(port);
        self.take();
        self.bus.open(id, 0, region(n)).expect("open")
    }

    fn submit(&mut self, s: SessionId, tag: u64, request: Request) -> Result<(), Refused> {
        self.bus.submit(&mut self.fake, s, tag, request)
    }

    /// The answers so far.
    fn done(&mut self) -> Vec<(u64, Status, u32)> {
        let mut out = Vec::new();
        self.events.retain(|e| match e {
            BusEvent::Done {
                tag, status, bytes, ..
            } => {
                out.push((*tag, *status, *bytes));
                false
            }
            _ => true,
        });
        out
    }

    fn ask(&mut self, s: SessionId, request: Request) -> (Status, u32) {
        self.submit(s, 99, request).expect("taken");
        self.run(20 * MS);
        let done = self.done();
        assert_eq!(done.len(), 1, "{done:?}");
        (done[0].1, done[0].2)
    }
}

fn lun() -> Request {
    let setup = Setup::get_max_lun(0);
    Request::Control { setup, offset: 0 }
}

fn input(endpoint: u8, offset: u32, length: u32) -> Request {
    Request::In {
        endpoint,
        offset,
        length,
        limit_ns: None,
    }
}

fn output(endpoint: u8, offset: u32, length: u32) -> Request {
    Request::Out {
        endpoint,
        offset,
        length,
        limit_ns: SEC,
    }
}

fn pattern(length: usize) -> Vec<u8> {
    (0..length).map(|k| (k * 7 + 3) as u8).collect()
}

fn all_four(rig: &mut Rig) {
    rig.fake.attach(SS, stick_super());
    rig.fake.attach(HS, stick_high());
    rig.fake.attach(KBD, keyboard());
    rig.fake.attach(NET, net());
    rig.run(3 * SEC);
}

#[test]
fn what_is_plugged_in_is_listed_and_configured() {
    for wide in [false, true] {
        let mut fake = Fake::for_bus();
        if wide {
            *fake.rom.get_mut(&crate::regs::HCCPARAMS1).unwrap() |= crate::regs::HCC_CSZ;
        }
        let mut rig = rig_with(fake);
        all_four(&mut rig);
        let added = rig
            .events
            .iter()
            .filter(|e| matches!(e, BusEvent::Added(_)));
        assert_eq!(added.count(), 4, "{:?}", rig.events);
        for (port, kind, configuration) in [
            (SS, Kind::Storage, 1),
            (HS, Kind::Storage, 1),
            (KBD, Kind::Keyboard, 1),
            (NET, Kind::Ecm, 1),
        ] {
            let id = rig.id(port);
            let info = *rig.bus.device(id).unwrap();
            assert_eq!(info.configuration, configuration, "port {port}");
            let Some(Bound::Bound(grant)) = info.bindings.unwrap().get(0) else {
                panic!("port {port}: {info:?}");
            };
            assert_eq!(grant.kind(), kind);
            assert_eq!(rig.fake.dev(port).configuration, configuration);
        }
    }
}

#[test]
fn a_device_that_is_not_served_is_listed_and_left_alone() {
    let mut rig = rig();
    // A keyboard on a port that was not named.
    rig.fake.attach(HS, keyboard());
    rig.run(SEC);
    let id = rig.id(HS);
    assert_eq!(rig.bus.device(id).unwrap().configuration, 0);
    assert!(rig.fake.dev(HS).log.iter().all(|s| s[1] != 9));
    assert_eq!(
        rig.bus.open(id, 0, region(0)).unwrap_err().0,
        Refused::NotAllowed
    );
}

#[test]
fn an_alternate_setting_is_selected_before_a_session() {
    let mut rig = rig();
    let mut device = stick_high();
    // Setting 0 is another protocol with no endpoints; bulk-only is setting 1.
    device.configs[0] = sets::hex(
        "09022900010100c000 0904000000ff000000 090400010208065000
         07058102000200 07050202000200",
    );
    let s = rig.session(HS, device, 0);
    assert_eq!(rig.fake.dev(HS).alternate[&0], 1);
    assert_eq!(rig.ask(s, output(2, 0, 31)), (Status::Ok, 31));
}

#[test]
fn a_control_read() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let setup = Setup::get_descriptor(2, 0, 0, 64);
    // Fewer than asked, across a 64 KiB line.
    let got = rig.ask(
        s,
        Request::Control {
            setup,
            offset: 0xfff0,
        },
    );
    assert_eq!(got, (Status::Ok, 44));
    let want = sets::stick_super().config;
    assert_eq!(rig.fake.bytes(region_base(0) + 0xfff0, 44), want);
}

#[test]
fn bulk_in_both_directions() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let sent = pattern(31);
    rig.fake.write_bytes(region_base(0), &sent);
    assert_eq!(rig.ask(s, output(2, 0, 31)), (Status::Ok, 31));
    assert_eq!(rig.fake.dev(SS).outbox[&2], sent);
    // A buffer across a 64 KiB line, filled and not.
    for (given, asked) in [(0x400, 0x400), (100, 0x400), (0x300, 0x400), (13, 512)] {
        let data = pattern(given);
        rig.fake
            .dev(SS)
            .inbox
            .entry(0x81)
            .or_default()
            .push_back(data.clone());
        let got = rig.ask(s, input(0x81, 0xff00, asked));
        assert_eq!(got, (Status::Ok, given as u32));
        assert_eq!(rig.fake.bytes(region_base(0) + 0xff00, given), data);
    }
    // Round the ring more than once.
    for k in 0..600u32 {
        rig.fake
            .dev(SS)
            .inbox
            .entry(0x81)
            .or_default()
            .push_back(pattern(8));
        assert_eq!(rig.ask(s, input(0x81, k, 8)), (Status::Ok, 8), "{k}");
        // The ring's cycle state is carried into Set TR Dequeue, whichever
        // it is by then.
        if k % 150 == 0 {
            rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
            let cancel = Request::Cancel { endpoint: 0x81 };
            rig.submit(s, 2, cancel).unwrap();
            rig.run(10 * MS);
            assert_eq!(rig.done().len(), 2);
        }
    }
}

#[test]
fn memory_at_4_gib_or_above_is_not_taken() {
    assert!(Region::new(0xffff_f000, 0x1000).is_some());
    assert!(Region::new(0xffff_f000, 0x1001).is_none());
    assert!(Region::new(1 << 32, 8).is_none());
    assert!(Region::new(0x1000, 0).is_none());
    // The fake of the other tests has its memory high.
    let mut fake = Fake::new();
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    let done = reset(&mut fake, &caps, halted).unwrap();
    let controller = start(&mut fake, &caps, done, crate::fake::MEMORY, 8).unwrap();
    let store = Box::leak(Box::new(Store::new()));
    assert!(Bus::new(controller, store, Named::default()).is_err());
}

#[test]
fn what_a_context_says_of_an_interrupt_endpoint() {
    use nacre_usb::Speed;
    use nacre_usb::descriptor::{Endpoint, Transfer};
    let endpoint = |interval, additional, max_burst, bytes_per_interval| Endpoint {
        address: 0x81,
        transfer: Transfer::Interrupt,
        packet_size: 64,
        additional,
        interval,
        max_burst,
        bytes_per_interval,
    };
    let words = |speed, e: Endpoint| crate::context::transfer(speed, &e, 0x1000 | 1).unwrap();
    // The exponent, the burst and the time's bytes (table 6-12).
    let said = |speed, e| {
        let w = words(speed, e);
        (w[0] >> 16 & 0xff, w[1] >> 8 & 0xff, w[4] >> 16)
    };
    assert_eq!(said(Speed::Full, endpoint(10, 0, 0, 0)), (6, 0, 64));
    assert_eq!(said(Speed::Low, endpoint(255, 0, 0, 0)), (10, 0, 64));
    assert_eq!(said(Speed::Full, endpoint(0, 0, 0, 0)), (3, 0, 64));
    assert_eq!(said(Speed::High, endpoint(7, 0, 0, 0)), (6, 0, 64));
    assert_eq!(said(Speed::High, endpoint(1, 2, 0, 0)), (0, 2, 192));
    assert_eq!(said(Speed::Super, endpoint(4, 0, 3, 100)), (3, 3, 100));
    // No companion: the packet size.
    assert_eq!(said(Speed::Super, endpoint(4, 0, 0, 0)), (3, 0, 64));
    let w = words(Speed::High, endpoint(7, 0, 0, 0));
    assert_eq!(w[1] >> 3 & 7, 7);
    assert_eq!(w[1] >> 16, 64);
    assert_eq!(w[2], 0x1001);
}

#[test]
fn what_is_refused() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    assert_eq!(
        rig.submit(s, 1, input(0x83, 0, 8)),
        Err(Refused::NotAllowed)
    );
    assert_eq!(
        rig.submit(s, 1, output(0x81, 0, 8)),
        Err(Refused::NotAllowed)
    );
    assert_eq!(rig.submit(s, 1, input(2, 0, 8)), Err(Refused::NotAllowed));
    assert_eq!(
        rig.submit(s, 1, input(0x81, REGION - 4, 8)),
        Err(Refused::Range)
    );
    assert_eq!(
        rig.submit(s, 1, input(0x81, u32::MAX, 8)),
        Err(Refused::Range)
    );
    assert_eq!(
        rig.submit(s, 1, input(0x81, 0, 0x1_0001)),
        Err(Refused::Range)
    );
    let setup = Setup::set_configuration(1);
    let request = Request::Control { setup, offset: 0 };
    assert_eq!(rig.submit(s, 1, request), Err(Refused::NotAllowed));
    let setup = Setup::get_descriptor(2, 0, 0, 200);
    let request = Request::Control {
        setup,
        offset: REGION - 100,
    };
    assert!(rig.submit(s, 1, request).is_err());
    let id = rig.id(SS);
    assert_eq!(rig.bus.open(id, 0, region(1)).unwrap_err().0, Refused::Busy);
    rig.run(10 * MS);
    assert_eq!(rig.done(), []);
}

#[test]
fn a_stall_and_its_recovery() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.fake.dev(SS).inject.insert(0x81, 6);
    rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
    rig.submit(s, 2, input(0x81, 512, 512)).unwrap();
    rig.run(20 * MS);
    let done = rig.done();
    assert_eq!(done, [(1, Status::Stall, 0), (2, Status::Cancelled, 0)]);
    assert_eq!(rig.submit(s, 3, input(0x81, 0, 8)), Err(Refused::Halted));
    assert_eq!(
        rig.ask(s, Request::Clear { endpoint: 0x81 }),
        (Status::Ok, 0)
    );
    assert!(rig.fake.dev(SS).halted.is_empty());
    assert!(rig.fake.dev(SS).log.iter().any(|p| p[..2] == [2, 1]));
    rig.fake
        .dev(SS)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(5));
    assert_eq!(rig.ask(s, input(0x81, 0, 512)), (Status::Ok, 5));
    // A clear of an endpoint that is not halted, with work on it.
    rig.submit(s, 4, input(0x81, 0, 512)).unwrap();
    rig.submit(s, 5, Request::Clear { endpoint: 0x81 }).unwrap();
    rig.run(20 * MS);
    assert_eq!(rig.done(), [(4, Status::Cancelled, 0), (5, Status::Ok, 0)]);
    rig.fake
        .dev(SS)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(9));
    assert_eq!(rig.ask(s, input(0x81, 0, 512)), (Status::Ok, 9));
}

#[test]
fn other_errors_halt_too() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    for (code, status) in [
        (4, Status::Transaction),
        (3, Status::Babble),
        (2, Status::Failed(2)),
    ] {
        rig.fake.dev(SS).inject.insert(2, code);
        assert_eq!(rig.ask(s, output(2, 0, 31)).0, status);
        assert_eq!(rig.submit(s, 1, output(2, 0, 31)), Err(Refused::Halted));
        assert_eq!(rig.ask(s, Request::Clear { endpoint: 2 }).0, Status::Ok);
        assert_eq!(rig.ask(s, output(2, 0, 31)), (Status::Ok, 31));
    }
}

#[test]
fn a_stall_of_endpoint_0_is_recovered_at_once() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.fake.dev(SS).stall.insert((0xa1, 0xfe));
    let max_lun = Request::Control {
        setup: Setup::get_max_lun(0),
        offset: 0,
    };
    assert_eq!(rig.ask(s, max_lun), (Status::Stall, 0));
    rig.fake.dev(SS).stall.clear();
    assert_eq!(rig.ask(s, max_lun), (Status::Ok, 1));
}

#[test]
fn a_transfer_that_takes_too_long() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let slow = Request::In {
        endpoint: 0x81,
        offset: 0,
        length: 512,
        limit_ns: Some(200 * MS),
    };
    rig.submit(s, 1, slow).unwrap();
    rig.submit(s, 2, input(0x81, 512, 512)).unwrap();
    rig.run(150 * MS);
    assert_eq!(rig.done(), []);
    rig.run(100 * MS);
    let done = rig.done();
    assert_eq!(done, [(1, Status::Timeout, 0), (2, Status::Cancelled, 0)]);
    rig.fake
        .dev(SS)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(9));
    assert_eq!(rig.ask(s, input(0x81, 0, 512)), (Status::Ok, 9));
    // And of endpoint 0.
    rig.fake.dev(SS).silent.insert((0xa1, 0xfe));
    let max_lun = Request::Control {
        setup: Setup::get_max_lun(0),
        offset: 0,
    };
    rig.submit(s, 3, max_lun).unwrap();
    rig.run(4 * SEC);
    assert_eq!(rig.done(), []);
    rig.run(2 * SEC);
    assert_eq!(rig.done(), [(3, Status::Timeout, 0)]);
    rig.fake.dev(SS).silent.clear();
    assert_eq!(rig.ask(s, max_lun), (Status::Ok, 1));
}

#[test]
fn cancel() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
    rig.submit(s, 2, input(0x81, 512, 512)).unwrap();
    rig.run(10 * MS);
    rig.submit(s, 3, Request::Cancel { endpoint: 0x81 })
        .unwrap();
    assert_eq!(rig.bus.next_deadline(), Some(0));
    // While the endpoint is being stopped it takes nothing.
    rig.poll();
    assert_eq!(rig.submit(s, 9, input(0x81, 0, 8)), Err(Refused::Busy));
    rig.run(10 * MS);
    let done = rig.done();
    assert_eq!(
        done,
        [
            (1, Status::Cancelled, 0),
            (2, Status::Cancelled, 0),
            (3, Status::Ok, 0)
        ]
    );
    // Nothing to cancel.
    assert_eq!(
        rig.ask(s, Request::Cancel { endpoint: 0x81 }),
        (Status::Ok, 0)
    );
    assert_eq!(rig.ask(s, Request::Cancel { endpoint: 0 }), (Status::Ok, 0));
    rig.fake
        .dev(SS)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(9));
    assert_eq!(rig.ask(s, input(0x81, 0, 512)), (Status::Ok, 9));
    rig.fake.dev(SS).silent.insert((0xa1, 0xfe));
    let max_lun = Request::Control {
        setup: Setup::get_max_lun(0),
        offset: 0,
    };
    rig.submit(s, 4, max_lun).unwrap();
    rig.submit(s, 5, max_lun).unwrap();
    rig.run(10 * MS);
    rig.submit(s, 6, Request::Cancel { endpoint: 0 }).unwrap();
    rig.run(10 * MS);
    let done = rig.done();
    assert_eq!(
        done,
        [
            (4, Status::Cancelled, 0),
            (5, Status::Cancelled, 0),
            (6, Status::Ok, 0)
        ]
    );
}

#[test]
fn thirty_two_requests_of_a_session() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    for tag in 0..32 {
        rig.submit(s, tag, input(0x81, 0, 8)).unwrap();
    }
    assert_eq!(rig.submit(s, 32, input(0x81, 0, 8)), Err(Refused::Full));
    assert_eq!(rig.submit(s, 32, output(2, 0, 8)), Err(Refused::Full));
    rig.fake
        .dev(SS)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(8));
    rig.run(20 * MS);
    assert_eq!(rig.done(), [(0, Status::Ok, 8)]);
    rig.submit(s, 32, input(0x81, 0, 8)).unwrap();
}

#[test]
fn a_session_that_is_closed() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
    rig.submit(s, 2, Request::Clear { endpoint: 2 }).unwrap();
    rig.fake.dev(SS).silent.insert((0xa1, 0xfe));
    let setup = Setup::get_max_lun(0);
    rig.submit(s, 3, Request::Control { setup, offset: 0 })
        .unwrap();
    rig.bus.close(s);
    assert_eq!(rig.submit(s, 4, input(0x81, 0, 8)), Err(Refused::NoSession));
    rig.run(7 * SEC);
    let mut done = rig.done();
    done.sort_by_key(|d| d.0);
    assert_eq!(done.len(), 3, "{done:?}");
    assert_eq!(
        rig.take(),
        [BusEvent::Released(region(0)), BusEvent::SessionGone(s)]
    );
    let id = rig.id(SS);
    // The grant was used: the device is reset before it opens again.
    let refused = rig.bus.open(id, 0, region(0)).unwrap_err();
    assert_eq!(refused.0, Refused::NoSession);
    rig.run(SEC);
    assert_eq!(rig.take().first(), Some(&BusEvent::Removed(id)));
    let new = rig.id(SS);
    assert_ne!(new, id);
    let again = rig.bus.open(new, 0, refused.1).expect("open");
    assert_ne!(again, s);
}

#[test]
fn a_device_pulled_with_work_on_it() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let id = rig.id(SS);
    rig.fake.dev(SS).silent.insert((0xa1, 0xfe));
    rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
    rig.submit(s, 2, output(2, 0, 8)).unwrap();
    rig.run(10 * MS);
    let setup = Setup::get_max_lun(0);
    rig.submit(s, 3, Request::Control { setup, offset: 0 })
        .unwrap();
    rig.submit(s, 4, Request::Control { setup, offset: 0 })
        .unwrap();
    rig.submit(s, 5, Request::Clear { endpoint: 0x81 }).unwrap();
    rig.run(10 * MS);
    // The clear cancels what was on its endpoint, and then waits.
    assert_eq!(rig.done(), [(2, Status::Ok, 8), (1, Status::Cancelled, 0)]);
    rig.fake.pull(SS);
    rig.run(10 * SEC);
    let mut done = rig.done();
    done.sort_by_key(|d| d.0);
    let gone = [3, 4, 5].map(|tag| (tag, Status::Gone, 0));
    assert_eq!(done, gone);
    assert_eq!(
        rig.take(),
        [
            BusEvent::Released(region(0)),
            BusEvent::SessionGone(s),
            BusEvent::Removed(id)
        ]
    );
    assert!(rig.fake.slots.is_empty(), "{:?}", rig.fake.slots);
    // Its entry of the context array is cleared.
    let entry = rig.fake.dcbaap + 8;
    assert_eq!(rig.fake.bytes(entry, 8), [0; 8]);

    // The same port again: another device, under other names.
    rig.fake.attach(SS, stick_super());
    rig.run(SEC);
    let new = rig.id(SS);
    assert_ne!(new, id);
    assert_eq!(rig.submit(s, 6, input(0x81, 0, 8)), Err(Refused::NoSession));
    assert_eq!(
        rig.bus.open(id, 0, region(0)).unwrap_err().0,
        Refused::NoSession
    );
    let t = rig.bus.open(new, 0, region(0)).expect("open");
    rig.bus.close(s);
    rig.fake
        .dev(SS)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(9));
    assert_eq!(rig.ask(t, input(0x81, 0, 512)), (Status::Ok, 9));
}

#[test]
fn pulled_at_every_moment_of_enumeration() {
    for device in [stick_high, net, keyboard] {
        let port = match device().speed_id {
            1 => NET,
            _ => KBD,
        };
        let mut moment = 0;
        loop {
            let mut rig = rig();
            rig.fake.attach(port, device());
            // Each poll answers what the one before asked.
            let mut polls = 0;
            while polls < moment && rig.bus.devices().count() == 0 {
                rig.poll();
                let next = rig.bus.next_deadline();
                let next = next.unwrap_or(rig.fake.time + 5 * MS);
                rig.fake.time = next.clamp(rig.fake.time + MS / 2, rig.fake.time + 5 * MS);
                polls += 1;
            }
            let listed = rig.bus.devices().count() == 1;
            rig.fake.pull(port);
            rig.run(SEC);
            assert_eq!(rig.bus.devices().count(), 0);
            assert!(rig.fake.slots.is_empty(), "{moment}: {:?}", rig.fake.slots);
            let events = rig.take();
            let count = |f: fn(&BusEvent) -> bool| events.iter().filter(|e| f(e)).count();
            assert_eq!(
                count(|e| matches!(e, BusEvent::Added(_))),
                count(|e| matches!(e, BusEvent::Removed(_))),
                "{moment}: {events:?}"
            );
            rig.fake.attach(port, device());
            rig.run(SEC);
            assert_eq!(rig.bus.devices().count(), 1, "{moment}: {:?}", rig.events);
            if listed {
                break;
            }
            moment += 1;
            assert!(moment < 500);
        }
        assert!(moment > 20, "{moment}");
    }
}

#[test]
fn an_address_that_fails_once_and_always() {
    let mut rig = rig();
    let mut device = stick_high();
    device.address_errors = 1;
    rig.fake.attach(HS, device.clone());
    rig.run(SEC);
    assert_eq!(rig.bus.devices().count(), 1, "{:?}", rig.events);
    assert_eq!(rig.fake.slots.len(), 1);
    rig.fake.pull(HS);
    rig.run(SEC);
    rig.take();
    device.address_errors = 100;
    rig.fake.attach(HS, device);
    rig.fake.attach(SS, stick_super());
    rig.run(3 * SEC);
    let failed = BusEvent::Failed {
        port: at(HS),
        why: Failure::Command(4),
    };
    assert!(rig.events.contains(&failed), "{:?}", rig.events);
    assert_eq!(rig.fake.dev(HS).address_errors, 97, "tried three times");
    assert_eq!(rig.bus.devices().count(), 1);
    assert_eq!(rig.fake.slots.len(), 1);
    assert_eq!(rig.fake.ports[0].sc & crate::regs::PORT_PED, 0, "disabled");
}

#[test]
fn an_address_that_is_not_answered_is_not_asked_again() {
    let mut rig = rig();
    rig.fake.hang.insert(trb::ADDRESS_DEVICE);
    rig.fake.attach(HS, stick_high());
    rig.run(4 * SEC);
    assert_eq!(rig.fake.slots.iter().collect::<Vec<_>>(), [&1]);
    let executed = rig.fake.executed;
    rig.fake.hang.clear();
    rig.run(3 * SEC);
    assert_eq!(rig.bus.devices().count(), 1, "{:?}", rig.events);
    // Disable, Enable, Address, Configure: not the old Address again.
    assert_eq!(rig.fake.executed - executed, 4);
}

#[test]
fn a_device_that_does_not_answer_does_not_stop_the_others() {
    let mut rig = rig();
    let mut mute = stick_high();
    mute.silent.insert((0x80, 6));
    rig.fake.attach(HS, mute);
    rig.fake.attach(SS, stick_super());
    rig.fake.attach(KBD, keyboard());
    rig.run(20 * SEC);
    let failed = BusEvent::Failed {
        port: at(HS),
        why: Failure::Transfer(Status::Timeout),
    };
    assert!(rig.events.contains(&failed), "{:?}", rig.events);
    assert_eq!(rig.bus.devices().count(), 2);
}

#[test]
fn descriptors_that_are_refused() {
    let mut rig = rig();
    let mut bad = stick_high();
    bad.configs[0].truncate(12);
    rig.fake.attach(HS, bad);
    rig.run(3 * SEC);
    assert!(
        rig.events.iter().any(|e| matches!(
            e,
            BusEvent::Failed {
                why: Failure::Descriptors(_),
                ..
            }
        )),
        "{:?}",
        rig.events
    );
    assert!(rig.fake.slots.is_empty());
}

#[test]
fn a_value_that_a_refused_configuration_has_is_not_set() {
    let mut rig = rig();
    let mut device = stick_high();
    let good = device.configs[0].clone();
    let mut bad = good.clone();
    // An interface descriptor that is too short.
    bad[9] = 3;
    device.configs = vec![bad.clone(), good.clone()];
    device.descriptor[17] = 2;
    rig.fake.attach(HS, device.clone());
    rig.run(3 * SEC);
    assert_eq!(rig.bus.devices().count(), 0, "{:?}", rig.events);
    assert!(rig.fake.dev(HS).log.iter().all(|s| s[1] != 9));
    // With another value it is served.
    rig.fake.pull(HS);
    rig.run(SEC);
    device.configs[1][5] = 2;
    rig.fake.attach(HS, device);
    rig.run(3 * SEC);
    let id = rig.id(HS);
    assert_eq!(rig.bus.device(id).unwrap().configuration, 2);
    assert_eq!(rig.bus.device(id).unwrap().faults, 1);
}

#[test]
fn a_slot_nobody_was_told_of_is_disabled() {
    let mut rig = rig();
    rig.run(SEC);
    // An Enable Slot answered with a slot there is not.
    rig.fake.slot_answer = Some(40);
    rig.fake.attach(SS, stick_super());
    rig.poll();
    let before = rig.fake.executed;
    rig.run(150 * MS);
    rig.fake.slot_answer = None;
    rig.run(SEC);
    assert_eq!(rig.bus.devices().count(), 1, "{:?}", rig.events);
    // Every slot the controller was not given is disabled.
    assert!(rig.fake.executed - before > 30);
}

#[test]
fn a_port_reset_that_the_program_asks_for() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let id = rig.id(SS);
    rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
    assert!(rig.bus.reset_device(id));
    rig.run(SEC);
    assert_eq!(rig.done(), [(1, Status::Gone, 0)]);
    let new = rig.id(SS);
    assert_ne!(new, id);
    assert!(!rig.bus.device(new).unwrap().changed);
    // A device that says something else after a reset is said to.
    rig.fake.dev(SS).descriptor[12] = 2;
    assert!(rig.bus.reset_device(new));
    rig.run(SEC);
    let other = rig.id(SS);
    assert!(rig.bus.device(other).unwrap().changed);
    assert_eq!(rig.bus.device(other).unwrap().descriptor.release, 2);
    assert!(rig.events.contains(&BusEvent::Removed(id)));
    assert!(rig.events.contains(&BusEvent::Released(region(0))));
    assert!(!rig.bus.reset_device(id));
}

#[test]
fn a_network_adapter_selects_its_data_interface() {
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    // Setting 0 has no endpoints.
    assert_eq!(
        rig.submit(s, 1, input(0x82, 0, 64)),
        Err(Refused::NotAllowed)
    );
    let select = |alternate| Request::Control {
        setup: Setup::set_interface(1, alternate),
        offset: 0,
    };
    rig.submit(s, 2, input(0x81, 0, 16)).unwrap();
    assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
    assert_eq!(rig.fake.dev(NET).alternate[&1], 1);
    rig.fake
        .dev(NET)
        .inbox
        .entry(0x82)
        .or_default()
        .push_back(pattern(60));
    assert_eq!(rig.ask(s, input(0x82, 0, 2048)), (Status::Ok, 60));
    assert_eq!(rig.ask(s, output(2, 0, 100)), (Status::Ok, 100));
    // Work on the data interface is stopped by the next selection.
    rig.submit(s, 3, input(0x82, 0, 64)).unwrap();
    rig.submit(s, 4, select(0)).unwrap();
    rig.run(20 * MS);
    assert_eq!(rig.done(), [(3, Status::Cancelled, 0), (4, Status::Ok, 0)]);
    assert_eq!(
        rig.submit(s, 5, input(0x82, 0, 64)),
        Err(Refused::NotAllowed)
    );
    // The interrupt endpoint of the other interface was left alone.
    rig.fake
        .dev(NET)
        .inbox
        .entry(0x81)
        .or_default()
        .push_back(pattern(8));
    rig.run(20 * MS);
    assert_eq!(rig.done(), [(2, Status::Ok, 8)]);
    assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
}

/// Shaped like the ASIX AX88179B; what of it is assumed is said at its
/// descriptors.
#[test]
fn an_ncm_adapter_at_superspeed() {
    let named = Named {
        net: PortPath::root(SS),
        ..Named::default()
    };
    let mut rig = rig_named(Fake::for_bus(), named);
    let set = sets::net_ax88179b_assumed();
    let device = Device {
        speed_id: 4,
        descriptor: set.device,
        configs: vec![sets::ax88179b_vendor_assumed(), set.config],
        ..Device::default()
    };
    let s = rig.session(SS, device, 0);
    assert_eq!(rig.fake.dev(SS).configuration, 2);
    let info = *rig.bus.device(rig.id(SS)).unwrap();
    let Some(Bound::Bound(grant)) = info.bindings.unwrap().get(0) else {
        panic!("{info:?}");
    };
    assert_eq!(grant.kind(), Kind::Ncm);
    let select = Request::Control {
        setup: Setup::set_interface(1, 1),
        offset: 0,
    };
    assert_eq!(rig.ask(s, select), (Status::Ok, 0));
    // A short block, a packet of no bytes, and one of the largest size.
    for length in [2048, 0, 16384] {
        rig.fake.dev(SS).inbox.entry(0x82).or_default().push_back(pattern(length));
        assert_eq!(rig.ask(s, input(0x82, 0, 16384)), (Status::Ok, length as u32));
    }
    for length in [1025, 16384, 0] {
        assert_eq!(rig.ask(s, output(0x03, 0, length)), (Status::Ok, length));
    }
    assert_eq!(rig.fake.dev(SS).sent[&3], [1025, 16384, 0]);
    // A notification of a speed fills the interrupt packet.
    rig.fake.dev(SS).inbox.entry(0x81).or_default().push_back(pattern(16));
    assert_eq!(rig.ask(s, input(0x81, 0, 16)), (Status::Ok, 16));
}

#[test]
fn a_selection_stops_an_endpoint_a_failed_clear_left_halted() {
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let select = |alternate| Request::Control {
        setup: Setup::set_interface(1, alternate),
        offset: 0,
    };
    assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
    // Configure Endpoint of the clear makes the endpoint run; then the device
    // stalls CLEAR_FEATURE, and the pipe is kept as halted.
    rig.fake.dev(NET).stall.insert((2, 1));
    assert_eq!(rig.ask(s, Request::Clear { endpoint: 0x82 }), (Status::Stall, 0));
    // The fake records a drop of an endpoint that runs as a wrong.
    assert_eq!(rig.ask(s, select(0)), (Status::Ok, 0));
    assert!(rig.fake.wrongs.is_empty(), "{:?}", rig.fake.wrongs);
}

#[test]
fn a_selection_that_stalls_ends_the_session() {
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let id = rig.id(NET);
    rig.fake.dev(NET).stall.insert((1, 11));
    let setup = Setup::set_interface(1, 1);
    rig.submit(s, 1, Request::Control { setup, offset: 0 })
        .unwrap();
    rig.run(SEC);
    assert_eq!(rig.done(), [(1, Status::Stall, 0)]);
    assert!(
        rig.events.contains(&BusEvent::SessionGone(s)),
        "{:?}",
        rig.events
    );
    assert_ne!(rig.id(NET), id);
}

#[test]
fn a_port_that_keeps_returning_is_turned_off() {
    let mut rig = rig();
    for _ in 0..5 {
        rig.fake.attach(HS, stick_high());
        rig.run(500 * MS);
        rig.fake.pull(HS);
        rig.run(500 * MS);
    }
    assert!(
        rig.events.contains(&BusEvent::PortOff(at(HS))),
        "{:?}",
        rig.events
    );
    rig.fake.attach(HS, stick_high());
    rig.run(SEC);
    assert_eq!(rig.bus.devices().count(), 0);
    rig.bus.allow_port(HS);
    rig.run(SEC);
    assert_eq!(rig.bus.devices().count(), 1);
}

#[test]
fn a_slot_that_cannot_be_disabled_keeps_its_memory() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let id = rig.id(SS);
    rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
    rig.fake.hang.insert(trb::DISABLE_SLOT);
    rig.fake.pull(SS);
    rig.run(3 * SEC);
    // The program ends itself on this, and the controller is reset.
    assert_eq!(rig.bus.quarantined(), 1 << (SS - 1));
    assert_eq!(rig.done(), [(1, Status::Gone, 0)]);
    assert_eq!(
        rig.take(),
        [BusEvent::SessionGone(s), BusEvent::Removed(id)]
    );
    // Its pages are not used again, and others work.
    rig.fake.hang.clear();
    rig.fake.attach(HS, stick_high());
    rig.run(SEC);
    assert_eq!(rig.bus.devices().count(), 1);
    rig.take();
    let Rig { mut fake, bus, .. } = rig;
    let mut events = Vec::new();
    bus.stop(&mut fake, |e| events.push(e))
        .ok()
        .expect("halted");
    assert!(
        events.contains(&BusEvent::Released(region(0))),
        "{events:?}"
    );
}

#[test]
fn stopping_gives_everything_back() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let id = rig.id(SS);
    rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
    let Rig { mut fake, bus, .. } = rig;
    let mut events = Vec::new();
    bus.stop(&mut fake, |e| events.push(e))
        .ok()
        .expect("halted");
    let done = BusEvent::Done {
        session: s,
        tag: 1,
        status: Status::Cancelled,
        bytes: 0,
    };
    assert_eq!(
        events,
        [
            done,
            BusEvent::SessionGone(s),
            BusEvent::Removed(id),
            BusEvent::Released(region(0))
        ]
    );
}

#[test]
fn a_controller_that_dies_gives_nothing_back_before_a_halt() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 8)).unwrap();
    rig.fake.usbsts |= crate::regs::STS_HSE;
    let Rig {
        mut fake, mut bus, ..
    } = rig;
    assert_eq!(bus.poll(&mut fake, |_| {}), Err(Dead::HostSystemError));
    assert_eq!(bus.next_deadline(), None);
    assert_eq!(
        bus.submit(&mut fake, s, 2, input(0x81, 0, 8)),
        Err(Refused::Dead)
    );
    let mut events = Vec::new();
    let stopped = bus.abandon(|e| events.push(e));
    assert!(matches!(
        events[0],
        BusEvent::Done {
            status: Status::Lost,
            ..
        }
    ));
    assert!(!events.iter().any(|e| matches!(e, BusEvent::Released(_))));
    let caps = probe(&mut fake, BAR).unwrap();
    let halted = halt(&mut fake, &caps).unwrap();
    stopped.release(&halted, |e| events.push(e));
    assert_eq!(events.last(), Some(&BusEvent::Released(region(0))));
}

#[test]
fn events_that_name_nothing_of_the_drivers() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 16)).unwrap();
    rig.submit(s, 2, output(2, 0, 16)).unwrap();
    rig.run(10 * MS);
    rig.take();
    let ring = rig.fake.usb_slots[&1].endpoints[&3].dequeue;
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..3000 {
        let slot = (random() % 4) as u8;
        let dci = (random() % 33) as u8;
        let at = match random() % 3 {
            0 => random(),
            // Near a ring, but not the transfer that is on it.
            1 => ring + 16 * (1 + random() % 300),
            _ => ring - 16 * (random() % 8) - 8,
        };
        let code = (random() % 40) as u8;
        rig.fake
            .transfer_event(slot, dci, at, code, random() as u32);
        rig.poll();
    }
    assert_eq!(rig.done(), []);
    // A residual of more than was asked moves nothing.
    rig.fake.transfer_event(1, 3, ring, 13, 0xff_ffff);
    rig.poll();
    assert_eq!(rig.done(), [(1, Status::Ok, 0)]);
    // And a second event for it says nothing.
    rig.fake.transfer_event(1, 3, ring, 1, 0);
    rig.poll();
    assert_eq!(rig.done(), []);
    let _ = format!("{s:?}");
}

/// Once a region is back, nothing that the device still sends lands in it.
fn assert_quiet(rig: &mut Rig, port: u8) {
    let before = rig.fake.bytes(region_base(0), 64);
    let inbox = &mut rig.fake.dev(port).inbox;
    inbox.entry(0x81).or_default().push_back(pattern(64));
    rig.run(20 * MS);
    let after = rig.fake.bytes(region_base(0), 64);
    assert_eq!(before, after, "written after Released");
}

fn released(rig: &Rig) -> bool {
    let events = rig.events.iter();
    events
        .into_iter()
        .any(|e| matches!(e, BusEvent::Released(_)))
}

#[test]
fn a_stop_that_is_refused_while_the_endpoint_runs() {
    // Once, and always: then only Disable Slot ends it.
    for refusals in [1, 100] {
        let mut rig = rig();
        let s = rig.session(SS, stick_super(), 0);
        let id = rig.id(SS);
        rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
        rig.fake.stop_refused = refusals;
        rig.bus.close(s);
        rig.run(100 * MS);
        assert!(released(&rig), "{:?}", rig.events);
        assert_eq!(rig.events.contains(&BusEvent::Removed(id)), refusals > 1);
        assert_quiet(&mut rig, SS);
    }
}

#[test]
fn a_cancel_a_clear_and_a_selection_whose_stop_is_refused() {
    for request in [
        Request::Cancel { endpoint: 0x81 },
        Request::Clear { endpoint: 0x81 },
    ] {
        let mut rig = rig();
        let s = rig.session(SS, stick_super(), 0);
        rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
        rig.fake.stop_refused = 1;
        rig.submit(s, 2, request).unwrap();
        rig.run(100 * MS);
        let done = rig.done();
        assert_eq!(done, [(1, Status::Cancelled, 0), (2, Status::Ok, 0)]);
        assert_quiet(&mut rig, SS);
        rig.fake.dev(SS).inbox.clear();
        rig.submit(s, 3, input(0x81, 0, 8)).unwrap();
        rig.fake
            .dev(SS)
            .inbox
            .entry(0x81)
            .or_default()
            .push_back(pattern(8));
        rig.run(20 * MS);
        assert_eq!(rig.done(), [(3, Status::Ok, 8)]);
    }
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let select = |alternate| Request::Control {
        setup: Setup::set_interface(1, alternate),
        offset: 0,
    };
    assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
    rig.submit(s, 1, input(0x82, 0, 512)).unwrap();
    rig.fake.stop_refused = 1;
    rig.submit(s, 2, select(0)).unwrap();
    rig.run(100 * MS);
    assert_eq!(rig.done(), [(1, Status::Cancelled, 0), (2, Status::Ok, 0)]);
}

#[test]
fn an_endpoint_that_halted_unseen_is_reset_and_stays_halted() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
    let ep = rig.fake.usb_slots.get_mut(&1).unwrap();
    ep.endpoints.get_mut(&3).unwrap().state = State::Halted;
    // The context says so only once the fake has looked.
    rig.run(10 * MS);
    rig.submit(s, 2, Request::Cancel { endpoint: 0x81 })
        .unwrap();
    rig.run(100 * MS);
    assert_eq!(rig.done(), [(1, Status::Cancelled, 0), (2, Status::Ok, 0)]);
    assert_eq!(rig.submit(s, 3, input(0x81, 0, 8)), Err(Refused::Halted));
}

#[test]
fn a_clear_answers_after_the_endpoint_is_configured_anew() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
    rig.fake.hang.insert(trb::CONFIGURE_ENDPOINT);
    rig.submit(s, 2, Request::Clear { endpoint: 0x81 }).unwrap();
    rig.run(500 * MS);
    assert_eq!(rig.done(), []);
}

#[test]
fn an_error_that_does_not_halt_takes_the_device() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let id = rig.id(SS);
    rig.submit(s, 1, input(0x81, 0, 16)).unwrap();
    rig.submit(s, 2, input(0x81, 16, 16)).unwrap();
    rig.run(10 * MS);
    let ring = rig.fake.usb_slots[&1].endpoints[&3].dequeue;
    rig.fake.transfer_event(1, 3, ring, 200, 0);
    rig.fake.hang.insert(trb::DISABLE_SLOT);
    rig.run(100 * MS);
    // The endpoint runs still: nothing is answered, nothing given back.
    assert_eq!(rig.done(), []);
    assert!(!released(&rig));
    rig.fake.hang.clear();
    rig.bus.close(s);
    rig.run(30 * SEC);
    assert!(rig.events.contains(&BusEvent::Removed(id)));
}

#[test]
fn an_endpoint_0_that_no_command_recovers() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let id = rig.id(SS);
    rig.fake.dev(SS).silent.insert((0xa1, 0xfe));
    rig.submit(s, 1, lun()).unwrap();
    // It runs, and every Stop Endpoint says that it does not.
    rig.fake.stop_refused = u32::MAX;
    rig.run(6 * SEC);
    assert_eq!(rig.done(), [(1, Status::Gone, 0)]);
    assert!(
        rig.events.contains(&BusEvent::Removed(id)),
        "{:?}",
        rig.events
    );
    assert!(released(&rig));
    assert!(rig.fake.executed < 100);
}

#[test]
fn an_endpoint_0_in_the_error_state() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.fake.dev(SS).silent.insert((0xa1, 0xfe));
    rig.submit(s, 1, lun()).unwrap();
    rig.run(10 * MS);
    let slot = rig.fake.usb_slots.get_mut(&1).unwrap();
    let ep = slot.endpoints.get_mut(&1).unwrap();
    ep.state = State::Error;
    let at = ep.dequeue;
    rig.fake.transfer_event(1, 1, at, 5, 0);
    rig.run(100 * MS);
    assert_eq!(rig.done(), [(1, Status::Failed(5), 0)]);
    rig.fake.dev(SS).silent.clear();
    assert_eq!(rig.ask(s, lun()), (Status::Ok, 1));
}

#[test]
fn every_cancel_is_answered() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    for tag in 0..10 {
        let endpoint = [0x81, 2, 0][tag as usize % 3];
        rig.submit(s, tag, Request::Cancel { endpoint }).unwrap();
    }
    rig.run(10 * MS);
    assert_eq!(rig.done().len(), 10);
}

#[test]
fn a_control_transfer_stopped_before_its_data_reports_nothing() {
    for stop_at_setup in [false, true] {
        let mut rig = rig();
        let s = rig.session(SS, stick_super(), 0);
        rig.fake.dev(SS).silent.insert((0x80, 6));
        rig.fake.stop_at_setup = stop_at_setup;
        let setup = Setup::get_descriptor(2, 0, 0, 64);
        let request = Request::Control { setup, offset: 0 };
        rig.submit(s, 1, request).unwrap();
        rig.run(6 * SEC);
        assert_eq!(rig.done(), [(1, Status::Timeout, 0)]);
    }
}

#[test]
fn a_cancel_of_endpoint_0_waits_for_the_sessions_own_selection() {
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let select = Request::Control {
        setup: Setup::set_interface(1, 1),
        offset: 0,
    };
    rig.fake.dev(NET).slow = 100 * MS;
    rig.submit(s, 1, select).unwrap();
    rig.run(10 * MS);
    rig.submit(s, 2, Request::Cancel { endpoint: 0 }).unwrap();
    rig.run(20 * MS);
    assert_eq!(rig.done(), []);
    rig.run(200 * MS);
    assert_eq!(rig.done(), [(1, Status::Ok, 0), (2, Status::Ok, 0)]);
}

#[test]
fn a_try_has_one_time_limit_and_a_failed_port_waits_its_turn() {
    let mut rig = rig();
    // Every answer comes within the 5 s of a control transfer.
    let mut slow = stick_high();
    slow.slow = 4 * SEC;
    rig.fake.attach(HS, slow);
    rig.run(SEC);
    rig.fake.attach(SS, stick_super());
    rig.run(10 * SEC);
    // The other was listed after one try of the slow one, not after all.
    assert_eq!(
        rig.bus.devices().map(|d| d.0.port).collect::<Vec<_>>(),
        [SS]
    );
    rig.run(25 * SEC);
    let why = Failure::Transfer(Status::Timeout);
    let failed = BusEvent::Failed { port: at(HS), why };
    assert!(rig.events.contains(&failed), "{:?}", rig.events);
    // Three tries count three times: two more turn the port off.
    rig.take();
    rig.fake.pull(HS);
    rig.run(500 * MS);
    let mut mute = stick_high();
    mute.address_errors = 100;
    rig.fake.attach(HS, mute);
    rig.run(SEC);
    assert!(
        rig.events.contains(&BusEvent::PortOff(at(HS))),
        "{:?}",
        rig.events
    );
}

#[test]
fn a_reset_whose_slot_cannot_be_disabled_is_reported() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    rig.run(SEC);
    let id = rig.id(SS);
    rig.take();
    rig.fake.hang.insert(trb::DISABLE_SLOT);
    rig.bus.reset_device(id);
    rig.run(5 * SEC);
    let why = Failure::Command(0);
    assert_eq!(
        rig.take(),
        [BusEvent::Removed(id), BusEvent::Failed { port: at(SS), why }]
    );
}

#[test]
fn a_port_that_was_turned_off_is_reset_when_allowed() {
    for port in [HS, SS] {
        let mut rig = rig();
        let device = || {
            if port == HS {
                stick_high()
            } else {
                stick_super()
            }
        };
        for _ in 0..8 {
            rig.fake.attach(port, device());
            rig.run(500 * MS);
            if rig.events.contains(&BusEvent::PortOff(at(port))) {
                break;
            }
            rig.fake.pull(port);
            rig.run(500 * MS);
        }
        assert!(rig.events.contains(&BusEvent::PortOff(at(port))));
        rig.bus.allow_port(port);
        rig.run(SEC);
        assert_eq!(rig.bus.devices().count(), 1, "{:?}", rig.events);
    }
}

#[test]
fn a_usb_3_port_turned_off_with_its_device_still_there() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    for _ in 0..5 {
        rig.run(SEC);
        let id = rig.id(SS);
        let s = rig.bus.open(id, 0, region(0)).unwrap();
        rig.submit(s, 1, input(0x81, 0, 16)).unwrap();
        rig.run(10 * MS);
        let (&slot, state) = rig.fake.usb_slots.iter().next().unwrap();
        let ring = state.endpoints[&3].dequeue;
        // An error that does not halt: the device is taken and enumerated anew.
        rig.fake.transfer_event(slot, 3, ring, 200, 0);
        rig.run(100 * MS);
    }
    assert!(
        rig.events.contains(&BusEvent::PortOff(at(SS))),
        "{:?}",
        rig.events
    );
    rig.bus.allow_port(SS);
    rig.run(SEC);
    assert_eq!(rig.bus.devices().count(), 1, "{:?}", rig.events);
}

#[test]
fn a_long_control_transfer_across_a_64_kib_line() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    let setup = Setup::get_descriptor(2, 0, 0, 600);
    let request = Request::Control {
        setup,
        offset: 0xfff0,
    };
    let (status, bytes) = rig.ask(s, request);
    assert_eq!(status, Status::Ok);
    assert!(bytes > 16);
}

#[test]
fn a_port_that_failed_does_not_answer_beside_the_next() {
    let mut rig = rig();
    let mut mute = stick_high();
    mute.address_errors = 100;
    rig.fake.attach(HS, mute);
    rig.fake.attach(KBD, keyboard());
    // The fake refuses two devices at the default address.
    rig.run(2 * SEC);
    assert_eq!(
        rig.bus.devices().map(|d| d.0.port).collect::<Vec<_>>(),
        [KBD]
    );
}

#[test]
fn a_ring_is_zeroed_only_after_set_tr_dequeue_has_succeeded() {
    let mut rig = rig();
    let s = rig.session(SS, stick_super(), 0);
    rig.submit(s, 1, input(0x81, 0, 512)).unwrap();
    // The output context says stopped of an endpoint that runs. The fake
    // refuses a drop of an endpoint with work.
    rig.fake.stop_lies = 1;
    let clear = Request::Clear { endpoint: 0x81 };
    rig.submit(s, 2, clear).unwrap();
    rig.run(100 * MS);
    assert_eq!(rig.done(), [(1, Status::Cancelled, 0), (2, Status::Ok, 0)]);

    let mut rig = rig_with(Fake::for_bus());
    let s = rig.session(NET, net(), 0);
    let select = |alternate| Request::Control {
        setup: Setup::set_interface(1, alternate),
        offset: 0,
    };
    assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
    rig.submit(s, 1, input(0x82, 0, 512)).unwrap();
    rig.fake.stop_lies = 1;
    rig.submit(s, 2, select(0)).unwrap();
    rig.run(100 * MS);
    assert_eq!(rig.done(), [(1, Status::Cancelled, 0), (2, Status::Ok, 0)]);
}

/// Opens, asks something that needs no answer of the device, closes.
fn use_and_close(rig: &mut Rig, id: DeviceId, interface: u8, n: u32) {
    let s = rig.bus.open(id, interface, region(n)).expect("open");
    let cancel = Request::Cancel { endpoint: 0 };
    rig.submit(s, 1, cancel).unwrap();
    rig.run(10 * MS);
    rig.bus.close(s);
    rig.run(10 * MS);
}

fn refusal(rig: &mut Rig, id: DeviceId, interface: u8) -> Refused {
    let refused = rig.bus.open(id, interface, region(3)).unwrap_err().0;
    rig.run(500 * MS);
    refused
}

#[test]
fn opening_again_does_not_end_another_session_of_the_device() {
    let mut rig = rig();
    rig.fake.attach(KBD, two_functions());
    rig.run(SEC);
    let id = rig.id(KBD);
    let b = rig.bus.open(id, 1, region(1)).expect("b");
    rig.submit(b, 7, input(0x83, 0, 8)).unwrap();
    use_and_close(&mut rig, id, 0, 0);
    rig.take();
    assert_eq!(refusal(&mut rig, id, 0), Refused::Busy);
    assert_eq!(rig.take(), []);
    // When that one has ended too, the reset comes.
    rig.bus.close(b);
    rig.run(10 * MS);
    assert_eq!(refusal(&mut rig, id, 0), Refused::NoSession);
    assert_ne!(rig.id(KBD), id);
}

#[test]
fn opening_again_resets_a_port_five_times_a_minute_at_most() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    rig.run(SEC);
    for round in 0..7 {
        let id = rig.id(SS);
        use_and_close(&mut rig, id, 0, 0);
        let want = if round < 5 {
            Refused::NoSession
        } else {
            Refused::Busy
        };
        assert_eq!(refusal(&mut rig, id, 0), want, "{round}");
        if round >= 5 {
            break;
        }
    }
    let id = rig.id(SS);
    assert!(!rig.events.contains(&BusEvent::PortOff(at(SS))));
    // The limit ends by itself, with nothing else to wake the bus.
    rig.run(61 * SEC);
    assert_eq!(refusal(&mut rig, id, 0), Refused::NoSession);
}

#[test]
fn an_open_with_no_session_place_resets_nothing() {
    let mut rig = rig();
    // Seven places are held by slots that could not be disabled.
    for _ in 0..7 {
        rig.fake.attach(SS, stick_super());
        rig.run(SEC);
        let id = rig.id(SS);
        rig.bus.open(id, 0, region(0)).expect("open");
        rig.fake.hang.insert(trb::DISABLE_SLOT);
        rig.bus.reset_device(id);
        rig.run(5 * SEC);
        rig.fake.hang.clear();
        rig.fake.pull(SS);
        rig.run(10 * SEC);
    }
    rig.fake.attach(SS, stick_super());
    rig.run(SEC);
    let id = rig.id(SS);
    use_and_close(&mut rig, id, 0, 0);
    rig.fake.attach(HS, stick_high());
    rig.run(SEC);
    let other = rig.id(HS);
    rig.bus.open(other, 0, region(1)).expect("the last place");
    rig.take();
    assert_eq!(refusal(&mut rig, id, 0), Refused::Full);
    assert_eq!(rig.take(), []);
}

fn two_functions() -> Device {
    // A disk (interface 0) and a boot keyboard (interface 1).
    let mut device = stick_high();
    device.configs[0] = sets::hex(
        "09023900020100c032 0904000002080650000705810200020007050202000200
         0904010001030101000921110100012240000705830308000a",
    );
    device.configs[0][2] = device.configs[0].len() as u8;
    device
}

/// The program keeps the store in a static and the bus on its stack.
#[test]
fn the_sizes() {
    let (bus, store) = (size_of::<Bus>(), size_of::<Store>());
    std::println!("bus {bus}, store {store}, memory {BUS_MEMORY_BYTES}");
    assert!(bus <= 5 * 1024, "{bus}");
    assert!(store <= 80 * 1024, "{store}");
}

#[test]
fn a_device_taken_out_after_a_while_is_no_failure() {
    let mut rig = rig();
    for _ in 0..10 {
        rig.fake.attach(HS, stick_high());
        rig.run(3 * SEC);
        assert_eq!(rig.bus.devices().count(), 1);
        rig.fake.pull(HS);
        rig.run(500 * MS);
    }
    assert!(!rig.events.contains(&BusEvent::PortOff(at(HS))), "{:?}", rig.events);
}

#[test]
fn a_port_that_is_off_is_taken_up_by_a_connection_after_it_was_empty() {
    for port in [HS, SS] {
        let device = || if port == HS { stick_high() } else { stick_super() };
        let mut rig = rig();
        rig.fake.attach(port, device());
        rig.run(SEC);
        assert!(rig.bus.port_off(&mut rig.fake, port));
        rig.run(SEC);
        assert_eq!(rig.bus.devices().count(), 0, "{:?}", rig.events);
        assert!(rig.bus.port_is_off(port));
        // Back at once: as a device that drops off by itself would be.
        rig.fake.pull(port);
        rig.run(500 * MS);
        rig.fake.attach(port, device());
        rig.run(SEC);
        assert_eq!(rig.bus.devices().count(), 0);
        assert!(!rig.events.contains(&BusEvent::PortOn(at(port))));
        rig.fake.pull(port);
        rig.run(4 * SEC);
        rig.fake.attach(port, device());
        rig.run(SEC);
        assert!(rig.events.contains(&BusEvent::PortOn(at(port))), "{:?}", rig.events);
        assert_eq!(rig.bus.devices().count(), 1, "{:?}", rig.events);
    }
}

#[test]
fn a_port_turned_off_before_its_device_was_seen_stays_off() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    assert!(rig.bus.port_off(&mut rig.fake, SS));
    rig.run(10 * SEC);
    assert_eq!(rig.bus.devices().count(), 0, "{:?}", rig.events);
    assert!(rig.bus.port_is_off(SS));
    assert!(!rig.bus.port_off(&mut rig.fake, 0u8));
}

#[test]
fn off_by_a_departure_then_empty_is_taken_up() {
    for port in [HS, SS] {
        let device = || if port == HS { stick_high() } else { stick_super() };
        let mut rig = rig();
        for _ in 0..5 {
            rig.fake.attach(port, device());
            rig.run(SEC);
            rig.fake.pull(port);
            rig.run(SEC);
        }
        assert!(rig.events.contains(&BusEvent::PortOff(at(port))), "{:?}", rig.events);
        rig.run(20 * SEC);
        rig.fake.attach(port, device());
        rig.run(3 * SEC);
        let first = rig.bus.devices().count();
        rig.fake.pull(port);
        rig.run(4 * SEC);
        rig.fake.attach(port, device());
        rig.run(3 * SEC);
        assert_eq!(first, 1);
    }
}

#[test]
fn resets_by_the_program_are_counted() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    rig.run(SEC);
    for n in 0..100 {
        let Some((id, _)) = rig.bus.devices().next() else {
            assert!(n >= 5, "no device at {n}");
            break;
        };
        assert!(rig.bus.reset_device(id));
        rig.run(SEC / 2);
    }
    assert!(rig.bus.port_is_off(SS));
}

#[test]
fn a_device_that_stays_two_seconds_does_not_go_on_for_ever() {
    let mut rig = rig();
    for _ in 0..200 {
        rig.fake.attach(SS, stick_super());
        rig.run(2500 * MS);
        rig.fake.pull(SS);
        rig.run(200 * MS);
    }
    assert!(rig.bus.port_is_off(SS));
}

#[test]
fn a_long_empty_port_turned_off_takes_a_stick_put_in_soon() {
    let mut rig = rig();
    assert!(rig.bus.port_off(&mut rig.fake, SS));
    rig.run(4 * SEC);
    rig.fake.attach(SS, stick_super());
    rig.run(5 * SEC);
    assert_eq!(rig.bus.devices().count(), 1);
}

#[test]
fn a_stick_that_connects_late_after_a_start_does_not_turn_an_off_port_on() {
    // What a new instance finds: told that the port is off before anything on
    // it was seen, and its device there only after warm resets.
    let mut rig = rig();
    assert!(rig.bus.port_off(&mut rig.fake, SS));
    rig.run(2 * SEC);
    rig.fake.attach(SS, stick_super());
    rig.run(5 * SEC);
    assert_eq!(rig.bus.devices().count(), 0, "{:?}", rig.events);
    assert!(rig.bus.port_is_off(SS));
}

#[test]
fn a_link_that_is_warm_reset_keeps_its_connection() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    rig.run(3 * SEC);
    let (first, connections) = (rig.id(SS), rig.bus.connections(SS));
    rig.fake.link_error(SS);
    rig.run(3 * SEC);
    assert_ne!(rig.id(SS), first, "{:?}", rig.events);
    assert_eq!(rig.bus.connections(SS), connections);
    // Taken out and put back is another one.
    rig.fake.pull(SS);
    rig.run(SEC);
    rig.fake.attach(SS, stick_super());
    rig.run(3 * SEC);
    assert_eq!(rig.bus.connections(SS), connections + 1);
}

#[test]
fn a_link_that_never_holds_is_bounded() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    for _ in 0..40 {
        rig.run(3 * SEC);
        if rig.bus.port_is_off(SS) {
            break;
        }
        rig.fake.link_error(SS);
    }
    assert!(rig.bus.port_is_off(SS), "{:?}", rig.events);
    assert_eq!(rig.bus.connections(SS), 1);
}

#[test]
fn a_stick_after_a_link_that_died_is_another_connection() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    rig.run(3 * SEC);
    let at = usize::from(SS) - 1;
    let connections = rig.bus.connections(SS);
    // Every warm reset fails, and then the stick is taken out.
    rig.fake.ports[at].broken = true;
    rig.fake.link_error(SS);
    rig.run(5 * SEC);
    rig.fake.pull(SS);
    rig.run(10 * SEC);
    rig.fake.ports[at].broken = false;
    rig.fake.ports[at].inactive = false;
    rig.fake.attach(SS, stick_super());
    rig.run(3 * SEC);
    assert_eq!(rig.bus.connections(SS), connections + 1);
}

#[test]
fn a_new_stick_turns_on_a_port_that_was_off_over_a_dead_link() {
    let mut rig = rig();
    rig.fake.attach(SS, stick_super());
    rig.run(3 * SEC);
    let at = usize::from(SS) - 1;
    rig.fake.ports[at].broken = true;
    rig.fake.link_error(SS);
    rig.run(5 * SEC);
    assert!(rig.bus.port_off(&mut rig.fake, SS));
    rig.fake.pull(SS);
    rig.run(10 * SEC);
    rig.fake.ports[at].broken = false;
    rig.fake.ports[at].inactive = false;
    rig.fake.attach(SS, stick_super());
    rig.run(5 * SEC);
    assert!(!rig.bus.port_is_off(SS), "{:?}", rig.events);
    assert_eq!(rig.bus.devices().count(), 1);
}

/// What the report waits for: a device that answers nothing holds up the
/// others, and the bus says where it is.
#[test]
fn a_mute_device_is_said_to_be_listed_while_another_waits() {
    let mut rig = rig();
    let mut mute = stick_high();
    mute.silent.insert((0x80, 6));
    rig.fake.attach(HS, mute);
    rig.fake.attach(SS, stick_super());
    let mut waited = false;
    for _ in 0..600 {
        rig.run(100 * MS);
        let listed = rig.bus.devices().any(|(id, _)| id.port == SS);
        if !listed && rig.bus.listing_port().is_some() {
            waited = true;
        }
        if listed && waited {
            break;
        }
    }
    assert!(waited && rig.bus.devices().any(|(id, _)| id.port == SS), "{:?}", rig.events);
    rig.run(60 * SEC);
    assert_eq!(rig.bus.listing_port(), None, "{:?}", rig.events);
}

#[test]
fn ports_turned_off_while_the_first_look_is_awaited_stay_off() {
    // `NAME_NET` holds the first look back; root's `PORT_OFF` comes before it.
    for wait in [1u64, 2, 4, 5] {
        let mut fake = Fake::for_bus();
        fake.attach(HS, stick_high());
        let mut rig = rig_named(fake, Named::default());
        assert!(rig.bus.port_off(&mut rig.fake, HS));
        rig.fake.time += wait * SEC;
        rig.bus.name_net(None);
        rig.poll();
        rig.run(2 * SEC);
        assert!(rig.bus.port_is_off(HS), "held {wait} s");
        assert_eq!(rig.bus.devices().count(), 0, "held {wait} s");
    }
}

#[test]
fn an_empty_port_off_before_the_first_look_starts_its_time_at_it() {
    for (empty, taken) in [(SEC, false), (4 * SEC, true)] {
        let mut rig = rig_named(Fake::for_bus(), Named::default());
        assert!(rig.bus.port_off(&mut rig.fake, HS));
        rig.fake.time += 5 * SEC;
        rig.poll();
        rig.run(empty);
        rig.fake.attach(HS, stick_high());
        rig.run(2 * SEC);
        assert_eq!(!rig.bus.port_is_off(HS), taken, "empty for {empty}");
        assert_eq!(rig.bus.devices().count(), usize::from(taken), "empty for {empty}");
    }
}

#[test]
fn an_adapter_is_recovered_with_all_its_transfers_waiting() {
    // What `usbnet` does: 7 receives and the interrupt transfer with no limit;
    // on a failed transfer it cancels each endpoint in turn, clears, selects
    // the setting again and posts anew.
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let select = |alternate| Request::Control { setup: Setup::set_interface(1, alternate), offset: 0 };
    assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
    let waiting = |endpoint, offset, length| Request::In { endpoint, offset, length, limit_ns: None };
    let post = |rig: &mut Rig| {
        for slot in 0..7 {
            rig.submit(s, slot, waiting(0x82, slot as u32 * 2048, 2048)).unwrap();
        }
        rig.submit(s, 7, waiting(0x81, 0x4000, 16)).unwrap();
    };
    for which in [2u8, 0x82, 0x81] {
        post(&mut rig);
        rig.fake.dev(NET).inject.insert(which, 6);
        if which == 2 {
            rig.submit(s, 8, output(2, 0x5000, 60)).unwrap();
        } else {
            rig.fake.dev(NET).inbox.entry(which).or_default().push_back(pattern(8));
        }
        rig.run(50 * MS);
        assert!(!rig.done().is_empty(), "{which:#x} failed");
        for (tag, endpoint) in [(20, 0x81), (21, 0x82), (22, 2)] {
            rig.submit(s, tag, Request::Cancel { endpoint }).unwrap();
            rig.run(50 * MS);
            let done = rig.done();
            assert!(done.contains(&(tag, Status::Ok, 0)), "{which:#x}: cancel of {endpoint:#x}: {done:?}");
        }
        assert_eq!(rig.ask(s, Request::Clear { endpoint: 0x81 }), (Status::Ok, 0));
        assert_eq!(rig.ask(s, select(0)), (Status::Ok, 0));
        assert_eq!(rig.ask(s, select(1)), (Status::Ok, 0));
        assert_eq!(rig.ask(s, Request::Clear { endpoint: 0x82 }), (Status::Ok, 0));
        assert_eq!(rig.ask(s, Request::Clear { endpoint: 2 }), (Status::Ok, 0));
        rig.fake.dev(NET).inbox.clear();
        post(&mut rig);
        rig.fake.dev(NET).inbox.entry(0x82).or_default().push_back(pattern(60));
        rig.run(50 * MS);
        let done = rig.done();
        assert!(done.iter().any(|d| (d.1, d.2) == (Status::Ok, 60)), "{which:#x}: {done:?}");
        rig.submit(s, 23, Request::Cancel { endpoint: 0x82 }).unwrap();
        rig.submit(s, 24, Request::Cancel { endpoint: 0x81 }).unwrap();
        rig.run(50 * MS);
        rig.done();
    }
}

#[test]
fn a_transfer_is_taken_again_at_once_after_a_time_out() {
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let select = Request::Control { setup: Setup::set_interface(1, 1), offset: 0 };
    assert_eq!(rig.ask(s, select), (Status::Ok, 0));
    // An endpoint that takes nothing: an IN stands for it, the same code.
    let one = Request::In { endpoint: 0x82, offset: 0, length: 2048, limit_ns: Some(100 * MS) };
    rig.submit(s, 1, one).unwrap();
    let end = rig.fake.time + SEC;
    while rig.fake.time < end {
        let raised = rig.fake.iman & crate::regs::IMAN_IP != 0;
        let due = rig.bus.next_deadline().is_some_and(|d| d <= rig.fake.time);
        if raised || due {
            // One look, then the program serves its rings.
            let events = &mut rig.events;
            let _ = rig.bus.poll(&mut rig.fake, |e| events.push(e));
            let done = rig.done();
            if !done.is_empty() {
                assert_eq!(done, [(1, Status::Timeout, 0)]);
                assert_eq!(rig.submit(s, 2, one), Ok(()));
                return;
            }
        } else {
            rig.fake.time += MS / 4;
            let _ = crate::Hw::now(&mut rig.fake);
        }
    }
    panic!("no time-out");
}

#[path = "hub_tests.rs"]
mod hubs;

/// What `usbnet` posts: every receive slot and the interrupt transfer with no
/// limit, sends beside them, and a transfer of no bytes after one.
#[test]
fn an_adapters_three_endpoints_in_one_session() {
    let mut rig = rig();
    let s = rig.session(NET, net(), 0);
    let select = Request::Control {
        setup: Setup::set_interface(1, 1),
        offset: 0,
    };
    assert_eq!(rig.ask(s, select), (Status::Ok, 0));
    let waiting = |endpoint, offset, length| Request::In {
        endpoint,
        offset,
        length,
        limit_ns: None,
    };
    for slot in 0..7 {
        rig.submit(s, slot, waiting(0x82, slot as u32 * 2048, 2048))
            .unwrap();
    }
    rig.submit(s, 7, waiting(0x81, 0x4000, 16)).unwrap();
    // Nothing ends them, however long.
    rig.run(120 * SEC);
    assert_eq!(rig.done(), []);
    for frame in 0..3u64 {
        rig.submit(s, 10 + 2 * frame, output(2, 0x5000, 512))
            .unwrap();
        rig.submit(s, 11 + 2 * frame, output(2, 0x5000, 0)).unwrap();
    }
    rig.run(20 * MS);
    let done = rig.done();
    assert_eq!(done.len(), 6, "{done:?}");
    assert!(done.iter().all(|&(_, status, _)| status == Status::Ok));
    assert_eq!(rig.fake.dev(NET).sent[&2], [512, 0, 512, 0, 512, 0]);
    // A frame arrives in the first slot posted, a notification beside it.
    let device = rig.fake.dev(NET);
    device.inbox.entry(0x82).or_default().push_back(pattern(60));
    device.inbox.entry(0x81).or_default().push_back(pattern(8));
    rig.run(20 * MS);
    let done = rig.done();
    assert!(done.contains(&(0, Status::Ok, 60)), "{done:?}");
    assert!(done.contains(&(7, Status::Ok, 8)), "{done:?}");
    assert_eq!(done.len(), 2);
    // A cancel ends what has no limit, oldest first.
    rig.submit(s, 20, Request::Cancel { endpoint: 0x82 })
        .unwrap();
    rig.run(20 * MS);
    let done: Vec<u64> = rig.done().iter().map(|d| d.0).collect();
    assert_eq!(done, [1, 2, 3, 4, 5, 6, 20]);
}

#[test]
fn a_receive_with_no_limit_ends_with_the_session_or_the_device() {
    let waiting = Request::In {
        endpoint: 0x82,
        offset: 0,
        length: 2048,
        limit_ns: None,
    };
    let select = Request::Control {
        setup: Setup::set_interface(1, 1),
        offset: 0,
    };
    for reset in [false, true] {
        let mut rig = rig();
        let s = rig.session(NET, net(), 0);
        assert_eq!(rig.ask(s, select), (Status::Ok, 0));
        rig.submit(s, 1, waiting).unwrap();
        rig.run(60 * SEC);
        if reset {
            assert!(rig.bus.reset_device(rig.id(NET)));
        } else {
            rig.bus.close(s);
        }
        rig.run(SEC);
        let how = if reset { Status::Gone } else { Status::Cancelled };
        assert_eq!(rig.done(), [(1, how, 0)]);
        assert!(rig.events.contains(&BusEvent::SessionGone(s)));
    }
}

/// The adapter's port is named after the bus is made, and may be a hub's.
#[test]
fn the_network_port_named_later() {
    for named in [None, PortPath::root(NET), PortPath::root(HS)] {
        let mut rig = rig_named(Fake::for_bus(), Named::default());
        rig.bus.name_net(named);
        rig.fake.attach(NET, net());
        rig.run(SEC);
        let id = rig.id(NET);
        let bound = matches!(
            rig.bus.device(id).unwrap().bindings.unwrap().get(0),
            Some(Bound::Bound(_))
        );
        assert_eq!(bound, named == PortPath::root(NET), "{named:?}");
    }
}

/// A receiver that carries a wireless keyboard and mouse: one device with a boot keyboard and a boot mouse, on the port that
/// both options name. Each interface is bound and has its own session, side by side. One of them that is ended cannot be
/// opened again while the other is open and has been used: the device is not reset under its feet.
#[test]
fn a_keyboard_and_a_mouse_in_one_receiver_are_both_served() {
    let named = Named {
        keyboard: PortPath::root(KBD),
        net: None,
        mouse: PortPath::root(KBD),
    };
    let mut rig = rig_named(Fake::for_bus(), named);
    let mut device = keyboard();
    device.configs[0] = sets::hex(
        "09023b00020108a032
         090400000103010100 092111010001223f00 07058103080007
         090401000103010200 092111010001223f00 07058203080007",
    );
    rig.fake.attach(KBD, device);
    rig.run(SEC);
    let id = rig.id(KBD);
    let bindings = rig.bus.device(id).unwrap().bindings.unwrap();
    let kinds: Vec<Kind> = bindings
        .iter()
        .filter_map(|(_, outcome)| match outcome {
            Bound::Bound(grant) => Some(grant.kind()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, [Kind::Keyboard, Kind::Mouse]);
    let keys = rig.bus.open(id, 0, region(0)).expect("the keyboard's");
    let pointer = rig.bus.open(id, 1, region(1)).expect("the mouse's beside it");
    assert_eq!(rig.submit(keys, 1, input(0x81, 0, 8)), Ok(()));
    assert_eq!(rig.submit(pointer, 2, input(0x82, 0, 8)), Ok(()));
    // The mouse's driver ends and is started again.
    rig.bus.close(pointer);
    rig.run(SEC);
    assert_eq!(
        rig.bus.open(id, 1, region(2)).unwrap_err().0,
        Refused::Busy
    );
}
