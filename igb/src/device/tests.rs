extern crate std;

use nacre_virtio::net::RESET_PATIENCE_NS;

use super::*;
use crate::fake::{Fake, Seen, MAC};

const BOTH: [Chip; 2] = [Chip::I82576, Chip::I210];
const RINGS: Rings = Rings { rx: 0x1_2000_0000, tx: 0x2000_2000 };

fn started(chip: Chip) -> (Fake, Up) {
    let mut fake = Fake::new(chip);
    stop(&mut fake, chip).expect("stop");
    let up = start(&mut fake, chip, RINGS).expect("start");
    (fake, up)
}

#[test]
fn identifiers() {
    assert_eq!(identify(0x8086, 0x1533), Ok(Chip::I210));
    assert_eq!(identify(0x8086, 0x10c9), Ok(Chip::I82576));
    assert_eq!(identify(0x8086, 0x1531), Err(Refuse::Blank));
    // Fiber and SerDes variants, another Intel function, another vendor.
    for (vendor, device) in [(0x8086, 0x1536), (0x8086, 0x1537), (0x8086, 0x1538), (0x8086, 0x10e6), (0x8086, 0x15f9), (0x1af4, 0x1533)] {
        assert_eq!(identify(vendor, device), Err(Refuse::NotSupported), "{vendor:x}:{device:x}");
    }
}

#[test]
fn every_register_is_below_what_is_mapped() {
    for chip in BOTH {
        assert!(chip.eec() < REGISTER_BYTES && chip.eemngctl() < REGISTER_BYTES);
    }
    // The fake refuses any access past it, so a bring-up shows the rest.
    for chip in BOTH {
        started(chip);
    }
}

#[test]
fn a_stop_turns_queues_off_blocks_master_requests_and_resets() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.master_pending_ns = 5_000_000;
        assert_eq!(stop(&mut fake, chip), Ok(Stopped { reset: true }));
        assert_eq!(fake.early, 0, "a register was touched while the reset settled");
        assert_eq!(fake.read32(STATUS) & STATUS_GIO_MASTER_ENABLE, 0, "master requests are left blocked");
        let writes: std::vec::Vec<_> = fake.seen.iter().filter_map(|s| if let Seen::Write(r, v) = *s { Some((r, v)) } else { None }).collect();
        let at = |want: &dyn Fn(usize, u32) -> bool| writes.iter().position(|&(r, v)| want(r, v)).expect("written");
        let masked = at(&|r, _| r == EIMC);
        let receiver = at(&|r, v| r == RCTL && v == 0);
        let queue = at(&|r, v| r == RXDCTL0 && v & DCTL_ENABLE == 0);
        let block = at(&|r, v| r == CTRL && v & CTRL_GIO_MASTER_DISABLE != 0);
        let reset = at(&|r, v| r == CTRL && v & CTRL_RST != 0);
        assert!(masked < receiver && receiver < queue && queue < block && block < reset);
        // And again after the reset, which cleared it.
        assert!(writes[reset + 1..].iter().any(|&(r, v)| r == CTRL && v & CTRL_GIO_MASTER_DISABLE != 0));
        // The frames under way get their wait before the reset.
        let mut fake = Fake::new(chip);
        let began = fake.time;
        stop(&mut fake, chip).unwrap();
        assert!(fake.reset_at.unwrap() - began >= DRAIN_NS);
    }
}

#[test]
fn a_device_that_does_not_drain_is_stuck() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.master_pending_ns = u64::MAX;
        assert_eq!(stop(&mut fake, chip), Err(Stuck));
        assert!(fake.time < 4 * RESET_PATIENCE_NS, "bounded");
        let mut fake = Fake::new(chip);
        fake.master_stuck_after_reset = true;
        assert_eq!(stop(&mut fake, chip), Err(Stuck));
        let mut fake = Fake::new(chip);
        fake.gone = true;
        assert_eq!(stop(&mut fake, chip), Err(Stuck));
        assert!(fake.seen.is_empty(), "nothing is written to a device that reads all ones");
    }
}

#[test]
fn master_requests_off_is_what_stops_it() {
    for chip in BOTH {
        // Queues that stay enabled do not make it stuck.
        let mut fake = Fake::new(chip);
        fake.queues_never_disable = true;
        assert_eq!(stop(&mut fake, chip), Ok(Stopped { reset: true }));
        assert!(fake.time < 3 * RESET_PATIENCE_NS);
        // A reset that never reports does not either, and is said.
        let mut fake = Fake::new(chip);
        fake.reset_hangs = true;
        assert_eq!(stop(&mut fake, chip), Ok(Stopped { reset: false }));
    }
}

#[test]
fn a_bring_up_sets_one_queue_each_way_without_long_packets_or_promiscuity() {
    for chip in BOTH {
        let (fake, up) = started(chip);
        assert_eq!(up, Up { mac: MAC, phy: Phy::Ready });
        assert_eq!(fake.reg(RCTL), RCTL_RXEN | RCTL_BAM | RCTL_DPF | RCTL_SECRC);
        assert_eq!(fake.reg(TCTL), TCTL_EN | TCTL_PSP | TCTL_COLLISION);
        assert_eq!(fake.reg(CTRL), CTRL_SLU, "not forced, no flow control, master requests allowed");
        assert_eq!((fake.reg(RDBAL0), fake.reg(RDBAH0), fake.reg(RDLEN0)), (0x2000_0000, 1, 8192));
        assert_eq!((fake.reg(TDBAL0), fake.reg(TDBAH0), fake.reg(TDLEN0)), (0x2000_2000, 0, 8192));
        assert_eq!(fake.reg(SRRCTL0), 2 | 1 << 25 | 1 << 31);
        assert_ne!(fake.reg(RXDCTL0) & DCTL_ENABLE, 0);
        assert_ne!(fake.reg(TXDCTL0) & DCTL_ENABLE, 0);
        assert_eq!((fake.reg(RDT0), fake.reg(TDT0)), (0, 0));
        assert_eq!(fake.reg(GPIE), GPIE_NSICR | GPIE_MULTIPLE_MSIX | GPIE_PBA_SUPPORT);
        assert_eq!((fake.reg(IVAR0), fake.reg(IVAR_MISC)), (0x8080, 0x8000));
        assert_eq!((fake.reg(EIMS), fake.reg(EIAC), fake.reg(IMS)), (1, 1, ICR_LSC));
        assert_eq!(fake.reg(EITR0), 200);
        assert_eq!((fake.reg(MRQC), fake.reg(RXCSUM)), (0, 0));
        assert_eq!(fake.wrote(MTA + 4 * 127), [0]);
        assert_eq!(fake.wrote(UTA + 4 * 127).len(), usize::from(chip == Chip::I82576), "only the 82576 has UTA");
        // The receiver is turned on after its queue.
        let position = |want: Seen| fake.seen.iter().rposition(|&s| s == want).expect("written");
        assert!(position(Seen::Write(RDLEN0, 8192)) < position(Seen::Write(RCTL, fake.reg(RCTL))));
    }
}

#[test]
fn a_queue_that_does_not_enable_fails_the_bring_up() {
    let mut fake = Fake::new(Chip::I210);
    fake.queues_never_enable = true;
    let began = fake.time;
    assert_eq!(start(&mut fake, Chip::I210, RINGS), Err(Failed::Queue));
    assert!(fake.time - began <= RESET_PATIENCE_NS + PHY_PATIENCE_NS);
    assert!(fake.wrote(RCTL).iter().all(|&v| v & RCTL_RXEN == 0), "no receiver without a queue");
}

#[test]
fn an_address_that_is_no_address_is_refused() {
    let refused = |set: &dyn Fn(&mut Fake)| {
        let mut fake = Fake::new(Chip::I82576);
        set(&mut fake);
        stop(&mut fake, Chip::I82576).unwrap();
        start(&mut fake, Chip::I82576, RINGS)
    };
    assert_eq!(refused(&|f| f.rah_valid = false), Err(Failed::Refused(Refuse::NoMac)));
    assert_eq!(refused(&|f| f.mac = [0; 6]), Err(Failed::Refused(Refuse::BadMac)));
    assert_eq!(refused(&|f| f.mac = [1, 0, 0x5e, 0, 0, 1]), Err(Failed::Refused(Refuse::BadMac)));
    let mut fake = Fake::new(Chip::I82576);
    fake.gone = true;
    assert_eq!(start(&mut fake, Chip::I82576, RINGS), Err(Failed::Gone));
}

#[test]
fn the_phy_is_woken_only_when_it_is_off() {
    for chip in BOTH {
        for (control, after) in [(PHY_AUTONEG | PHY_POWER_DOWN, PHY_AUTONEG | PHY_RESTART), (0x0100, 0x0100 | PHY_AUTONEG | PHY_RESTART)] {
            let mut fake = Fake::new(chip);
            fake.phy_control = control;
            assert_eq!(start(&mut fake, chip, RINGS).unwrap().phy, Phy::Woken);
            assert_eq!(fake.phy_control, after);
            assert_eq!(fake.reg(SW_FW_SYNC), 0, "given back");
            assert_eq!(fake.reg(SWSM), 0);
        }
        let (fake, _) = started(chip);
        assert_eq!(fake.wrote(MDIC).len(), 1, "read, and left alone");
        assert_eq!(fake.reg(SW_FW_SYNC), 0);
    }
}

#[test]
fn a_phy_that_cannot_be_had_does_not_stop_the_bring_up() {
    let phy = |set: &dyn Fn(&mut Fake)| {
        let mut fake = Fake::new(Chip::I210);
        set(&mut fake);
        let began = fake.time;
        let up = start(&mut fake, Chip::I210, RINGS).unwrap();
        assert!(fake.time - began <= 3 * PHY_PATIENCE_NS, "bounded");
        (up.phy, fake)
    };
    assert_eq!(phy(&|f| f.cfg_done = false).0, Phy::NotReady);
    assert_eq!(phy(&|f| f.mdio_dead = true).0, Phy::Failed);
    assert_eq!(phy(&|f| f.mdio_error = true).0, Phy::Failed);
    let (outcome, fake) = phy(&|f| f.firmware_has_swsm = true);
    assert_eq!(outcome, Phy::Busy);
    assert!(fake.wrote(MDIC).is_empty(), "the PHY is not touched without the semaphore");
    assert!(fake.wrote(SW_FW_SYNC).is_empty());
    // The firmware owns the PHY itself, and another driver holds SMBI.
    let (outcome, fake) = phy(&|f| {
        f.regs.insert(SW_FW_SYNC, SYNC_PHY0 << SYNC_FIRMWARE_SHIFT);
    });
    assert_eq!(outcome, Phy::Busy);
    assert_eq!(fake.reg(SW_FW_SYNC), SYNC_PHY0 << SYNC_FIRMWARE_SHIFT);
    assert_eq!(fake.reg(SWSM), 0, "the semaphores are not kept while waiting");
    let (outcome, fake) = phy(&|f| {
        f.regs.insert(SWSM, SWSM_SMBI);
    });
    assert_eq!(outcome, Phy::Busy);
    assert_eq!(fake.reg(SWSM), SWSM_SMBI, "another's is not taken away");
}

#[test]
fn the_second_port_of_an_82576_has_its_own_bits() {
    let mut fake = Fake::new(Chip::I82576);
    fake.regs.insert(STATUS, 1 << STATUS_LAN_ID_SHIFT);
    start(&mut fake, Chip::I82576, RINGS).unwrap();
    assert_eq!(fake.wrote(SW_FW_SYNC), [SYNC_PHY1, 0]);
    let mut fake = Fake::new(Chip::I82576);
    start(&mut fake, Chip::I82576, RINGS).unwrap();
    assert_eq!(fake.wrote(SW_FW_SYNC), [SYNC_PHY0, 0]);
}

#[test]
fn link_and_interrupt() {
    let mut fake = Fake::new(Chip::I210);
    assert_eq!(link_up(&mut fake), Some(false));
    fake.regs.insert(STATUS, STATUS_LU);
    assert_eq!(link_up(&mut fake), Some(true));
    fake.regs.insert(ICR, ICR_LSC);
    assert!(link_changed(&mut fake));
    assert!(!link_changed(&mut fake), "reading cleared it");
    mask(&mut fake);
    unmask(&mut fake);
    assert_eq!((fake.wrote(EIMC), fake.wrote(EIMS)), (std::vec![1], std::vec![1]));
    fake.gone = true;
    assert_eq!(link_up(&mut fake), None);
}
