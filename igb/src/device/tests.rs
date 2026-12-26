extern crate std;

use nacre_virtio::net::RESET_PATIENCE_NS;

use super::*;
use crate::fake::{Fake, Seen, MAC, TCTL_RESET};

const BOTH: [Chip; 2] = [Chip::I82576, Chip::I210];
const RINGS: Rings = Rings { rx: 0x1_2000_0000, tx: 0x2000_2000 };

/// Stop, then bring up, as a program's first start does.
fn bring_up(fake: &mut Fake, chip: Chip) -> Result<Up, Failed> {
    let stopped = stop(fake, chip).expect("stop");
    start(fake, chip, stopped, RINGS, &mut StaleSemaphore::default())
}

fn started(chip: Chip) -> (Fake, Up) {
    let mut fake = Fake::new(chip);
    let up = bring_up(&mut fake, chip).expect("start");
    (fake, up)
}

fn writes(fake: &Fake) -> std::vec::Vec<(usize, u32)> {
    let written = |s: &Seen| if let Seen::Write(r, v) = *s { Some((r, v)) } else { None };
    fake.seen.iter().filter_map(written).collect()
}

fn at(writes: &[(usize, u32)], want: impl Fn(usize, u32) -> bool) -> usize {
    writes.iter().position(|&(r, v)| want(r, v)).expect("written")
}

fn stopped(reset: bool, pending: bool) -> Result<Stopped, Stuck> {
    Ok(Stopped { reset, pending })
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
fn the_interrupt_registers_are_at_the_addresses_both_chips_keep() {
    assert_eq!((ICR, IMS, IMC), (0xc0, 0xd0, 0xd8));
}

#[test]
fn a_stop_turns_queues_off_then_the_mac_blocks_master_requests_and_resets() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.master_pending_ns = 5_000_000;
        assert_eq!(stop(&mut fake, chip), stopped(true, false));
        assert_eq!(fake.early, 0, "a register was touched while the reset settled");
        assert_eq!(fake.read32(STATUS) & STATUS_GIO_MASTER_ENABLE, 0, "master requests are left blocked");
        let writes = writes(&fake);
        let masked = at(&writes, |r, _| r == EIMC);
        let receive = at(&writes, |r, v| r == RXDCTL0 && v & DCTL_ENABLE == 0);
        let transmit = at(&writes, |r, v| r == TXDCTL0 && v & DCTL_ENABLE == 0);
        let receiver = at(&writes, |r, v| r == RCTL && v == 0);
        let transmitter = at(&writes, |r, v| r == TCTL && v & TCTL_EN == 0);
        let block = at(&writes, |r, v| r == CTRL && v & CTRL_GIO_MASTER_DISABLE != 0);
        let reset = at(&writes, |r, v| r == CTRL && v & CTRL_RST != 0);
        assert!(masked < receive && receive < receiver && transmit < transmitter);
        assert!(receiver < block && transmitter < block && block < reset);
        // And again after the reset, which cleared both.
        let after = &writes[reset + 1..];
        assert!(after.iter().any(|&(r, v)| r == CTRL && v & CTRL_GIO_MASTER_DISABLE != 0));
        assert!(after.iter().any(|&(r, v)| r == EIMC && v == u32::MAX), "masked again");
        assert!(after.iter().any(|&(r, v)| r == IMC && v == u32::MAX));
        // The reserved bits of `TCTL` are as they were.
        assert_eq!(writes[transmitter].1, TCTL_RESET);
        // The frames under way get their wait before the reset.
        let mut fake = Fake::new(chip);
        let began = fake.time;
        stop(&mut fake, chip).unwrap();
        assert!(fake.reset_at.unwrap() - began >= DRAIN_NS);
    }
}

#[test]
fn the_mac_is_turned_off_only_after_the_queues_report_off() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.queues_never_disable = true;
        let began = fake.time;
        assert_eq!(stop(&mut fake, chip), stopped(true, false));
        assert!(fake.time - began >= RESET_PATIENCE_NS, "the queues were waited for");
        assert!(fake.time - began < 3 * RESET_PATIENCE_NS);
    }
}

#[test]
fn a_device_that_does_not_drain_is_stuck() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.master_pending_ns = u64::MAX;
        assert_eq!(stop(&mut fake, chip), Err(Stuck));
        assert!(fake.time < 5 * RESET_PATIENCE_NS, "bounded");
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
fn requests_still_pending_at_the_reset_are_said() {
    for chip in BOTH {
        // The queues use up their wait; the requests have their own, and
        // drain within it.
        let mut fake = Fake::new(chip);
        fake.queues_never_disable = true;
        fake.master_pending_ns = RESET_PATIENCE_NS / 2;
        assert_eq!(stop(&mut fake, chip), stopped(true, false));
        let mut fake = Fake::new(chip);
        fake.master_pending_until_reset = true;
        assert_eq!(stop(&mut fake, chip), stopped(true, true));
        
    }
}

#[test]
fn a_reset_that_is_not_seen_to_end_is_not_brought_up() {
    let unfinished = |chip, set: &dyn Fn(&mut Fake)| {
        let mut fake = Fake::new(chip);
        set(&mut fake);
        let stopped = stop(&mut fake, chip).expect("the DMA has ended all the same");
        if stopped.reset() {
            return false;
        }
        fake.seen.clear();
        let up = start(&mut fake, chip, stopped, RINGS, &mut StaleSemaphore::default());
        assert_eq!(up, Err(Failed::NotReset));
        assert!(fake.seen.is_empty());
        true
    };
    for chip in BOTH {
        assert!(unfinished(chip, &|f| f.reset_hangs = true), "CTRL.RST stays set");
    }
    assert!(unfinished(Chip::I210, &|f| f.no_auto_rd = true));
    assert!(unfinished(Chip::I210, &|f| f.no_pf_rst_done = true));
    // The 82576 is done when `CTRL.RST` reads 0: QEMU never shows `Auto_RD`.
    assert!(!unfinished(Chip::I82576, &|f| f.no_auto_rd = true));
    assert!(!unfinished(Chip::I82576, &|f| f.no_pf_rst_done = true));
    let mut fake = Fake::new(Chip::I82576);
    fake.no_auto_rd = true;
    let began = fake.time;
    stop(&mut fake, Chip::I82576).unwrap();
    assert!(fake.time - began >= DRAIN_NS + RELOAD_PATIENCE_NS, "it is waited for first");
}

#[test]
fn a_bring_up_sets_one_queue_each_way_without_long_packets_or_promiscuity() {
    for chip in BOTH {
        let (fake, up) = started(chip);
        assert_eq!(up, Up { mac: MAC, phy: Phy::Up, configured: true });
        assert_eq!(fake.reg(RCTL), RCTL_RXEN | RCTL_BAM | RCTL_DPF | RCTL_SECRC);
        assert_eq!(fake.reg(TCTL), TCTL_RESET | TCTL_EN, "reserved bits kept");
        assert_eq!(fake.reg(CTRL), CTRL_SLU, "not forced, no flow control, master requests allowed");
        assert_eq!((fake.reg(RDBAL0), fake.reg(RDBAH0), fake.reg(RDLEN0)), (0x2000_0000, 1, 8192));
        assert_eq!((fake.reg(TDBAL0), fake.reg(TDBAH0), fake.reg(TDLEN0)), (0x2000_2000, 0, 8192));
        assert_eq!(fake.reg(SRRCTL0), 2 | 1 << 25 | 1 << 31);
        assert_eq!(fake.reg(RXDCTL0), DCTL_ENABLE | 8 | 8 << 8 | 1 << 16, "written back one by one");
        assert_eq!(fake.reg(TXDCTL0), DCTL_ENABLE);
        assert_eq!((fake.reg(RDT0), fake.reg(TDT0)), (0, 0));
        assert_eq!((fake.wrote(RDT0), fake.wrote(TDT0)), (std::vec![0], std::vec![0]));
        assert_eq!(fake.early_tail, 0);
        assert_eq!(fake.reg(GPIE), GPIE_NSICR | GPIE_MULTIPLE_MSIX | GPIE_PBA_SUPPORT);
        assert_eq!((fake.reg(IVAR0), fake.reg(IVAR_MISC)), (0x8080, 0x8000));
        assert_eq!((fake.reg(EIMS), fake.reg(EIAC), fake.reg(IMS)), (1, 1, ICR_LSC));
        assert_eq!(fake.reg(EITR0), 200);
        for (register, value) in [(MRQC, 0), (RXCSUM, 0), (EIAM, 0)] {
            assert_eq!(fake.wrote(register), [value], "{register:#x}");
        }
        for word in 0..TABLE_WORDS {
            assert_eq!(fake.wrote(MTA + 4 * word), [0]);
            assert_eq!(fake.wrote(UTA + 4 * word).len(), usize::from(chip == Chip::I82576), "only the 82576 has UTA");
        }
        let writes = writes(&fake);
        // The mode of the interrupt is set before its other registers.
        let mode = at(&writes, |r, _| r == GPIE);
        for register in [IVAR0, IVAR_MISC, EITR0, EIAC, EIAM, IMS, EIMS] {
            assert!(mode < at(&writes, |r, _| r == register), "{register:#x}");
        }
        // Masked before anything.
        assert_eq!(writes[writes.iter().rposition(|&(r, v)| r == CTRL && v & CTRL_SLU != 0).unwrap() - 1].0, IMC);
    }
}

#[test]
fn a_queue_bit_hidden_while_the_mac_is_off_does_not_fail_the_bring_up() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.enable_hidden_while_off = true;
        bring_up(&mut fake, chip).expect("start");
        assert_eq!(fake.early_tail, 0);
    }
}

#[test]
fn a_queue_that_does_not_enable_fails_the_bring_up() {
    let mut fake = Fake::new(Chip::I210);
    let stopped = stop(&mut fake, Chip::I210).unwrap();
    fake.queues_never_enable = true;
    fake.seen.clear();
    let began = fake.time;
    let up = start(&mut fake, Chip::I210, stopped, RINGS, &mut StaleSemaphore::default());
    assert_eq!(up, Err(Failed::Queue));
    assert!(fake.time - began <= RESET_PATIENCE_NS + PHY_PATIENCE_NS);
    assert!(fake.wrote(RDT0).is_empty() && fake.wrote(TDT0).is_empty(), "no tail without a queue");
}

#[test]
fn an_address_that_is_no_address_is_refused() {
    let refused = |set: &dyn Fn(&mut Fake)| {
        let mut fake = Fake::new(Chip::I82576);
        set(&mut fake);
        bring_up(&mut fake, Chip::I82576)
    };
    assert_eq!(refused(&|f| f.rah_valid = false), Err(Failed::Refused(Refuse::NoMac)));
    assert_eq!(refused(&|f| f.mac = [0; 6]), Err(Failed::Refused(Refuse::BadMac)));
    assert_eq!(refused(&|f| f.mac = [1, 0, 0x5e, 0, 0, 1]), Err(Failed::Refused(Refuse::BadMac)));
    let mut fake = Fake::new(Chip::I82576);
    let stopped = stop(&mut fake, Chip::I82576).unwrap();
    fake.gone = true;
    let up = start(&mut fake, Chip::I82576, stopped, RINGS, &mut StaleSemaphore::default());
    assert_eq!(up, Err(Failed::Gone));
}

#[test]
fn a_link_that_is_up_is_left_alone() {
    for chip in BOTH {
        let (fake, up) = started(chip);
        assert_eq!(up.phy, Phy::Up);
        assert!(fake.wrote(MDIC).is_empty() && fake.wrote(SWSM).is_empty());
    }
}

#[test]
fn a_phy_whose_link_is_down_is_started() {
    for chip in BOTH {
        for (control, want) in [
            (PHY_AUTONEG, Phy::Restarted),
            (PHY_AUTONEG | PHY_POWER_DOWN, Phy::Woken),
            (0x0100, Phy::Woken),
        ] {
            let mut fake = Fake::new(chip);
            fake.phy_control = control;
            // As QEMU's model: no link until a restart, and no `CFG_DONE`.
            fake.link_needs_restart = true;
            fake.cfg_done = false;
            fake.page = 2;
            let up = bring_up(&mut fake, chip).unwrap();
            assert_eq!((up.phy, up.configured), (want, false), "{control:#x}");
            assert_eq!(link_up(&mut fake), Some(true));
            assert_eq!(fake.phy_control & PHY_POWER_DOWN, 0);
            assert_eq!(fake.reg(SW_FW_SYNC), 0, "given back");
            assert_eq!(fake.reg(SWSM), 0);
        }
    }
    // The I210's other power-down bit, on its own.
    let mut fake = Fake::new(Chip::I210);
    fake.copper_control = PHY_COPPER_POWER_DOWN | 1;
    fake.page = 3;
    assert_eq!(bring_up(&mut fake, Chip::I210).unwrap().phy, Phy::Woken);
    assert_eq!((fake.page, fake.copper_control), (0, 1));
    // No cable: restarted all the same, and no harm.
    let mut fake = Fake::new(Chip::I210);
    fake.cable = false;
    assert_eq!(bring_up(&mut fake, Chip::I210).unwrap().phy, Phy::Restarted);
}

#[test]
fn a_phy_that_cannot_be_had_does_not_stop_the_bring_up() {
    let phy = |set: &dyn Fn(&mut Fake)| {
        let mut fake = Fake::new(Chip::I210);
        fake.cable = false;
        set(&mut fake);
        let stopped = stop(&mut fake, Chip::I210).unwrap();
        fake.seen.clear();
        let began = fake.time;
        let up = start(&mut fake, Chip::I210, stopped, RINGS, &mut StaleSemaphore::default()).unwrap();
        assert!(fake.time - began <= LINK_PATIENCE_NS + 5 * PHY_PATIENCE_NS, "bounded");
        (up.phy, fake)
    };
    assert_eq!(phy(&|f| f.mdio_dead = true).0, Phy::Failed);
    assert_eq!(phy(&|f| f.mdio_error = true).0, Phy::Failed);
    let (outcome, fake) = phy(&|f| f.firmware_has_swsm = true);
    assert_eq!(outcome, Phy::Busy);
    assert!(fake.wrote(MDIC).is_empty(), "the PHY is not touched without the semaphore");
    assert!(fake.wrote(SW_FW_SYNC).is_empty());
    // The firmware owns the PHY itself.
    let (outcome, fake) = phy(&|f| {
        f.regs.insert(SW_FW_SYNC, SYNC_PHY0 << SYNC_FIRMWARE_SHIFT);
    });
    assert_eq!(outcome, Phy::Busy);
    assert!(fake.wrote(MDIC).is_empty());
    assert_eq!(fake.reg(SW_FW_SYNC), SYNC_PHY0 << SYNC_FIRMWARE_SHIFT);
    assert_eq!(fake.reg(SWSM), 0, "the semaphores are not kept while waiting");
}

#[test]
fn a_stale_software_semaphore_is_taken_once_by_a_program() {
    for chip in BOTH {
        let mut fake = Fake::new(chip);
        fake.cable = false;
        fake.regs.insert(SWSM, SWSM_SMBI);
        let mut stale = StaleSemaphore::default();
        let stopped = stop(&mut fake, chip).unwrap();
        let began = fake.time;
        let up = start(&mut fake, chip, stopped, RINGS, &mut stale).unwrap();
        assert_eq!(up.phy, Phy::Restarted);
        assert!(fake.time - began >= LINK_PATIENCE_NS + PHY_PATIENCE_NS, "waited for first");
        assert_eq!(fake.reg(SWSM), 0);
        // Held again: not taken a second time.
        fake.regs.insert(SWSM, SWSM_SMBI);
        let stopped = stop(&mut fake, chip).unwrap();
        let up = start(&mut fake, chip, stopped, RINGS, &mut stale).unwrap();
        assert_eq!(up.phy, Phy::Busy);
        assert_eq!(fake.reg(SWSM), SWSM_SMBI);
    }
    // The firmware's refusal is no reason to take it.
    let mut fake = Fake::new(Chip::I210);
    fake.cable = false;
    fake.firmware_has_swsm = true;
    let mut stale = StaleSemaphore::default();
    let stopped = stop(&mut fake, Chip::I210).unwrap();
    start(&mut fake, Chip::I210, stopped, RINGS, &mut stale).unwrap();
    assert_eq!(stale, StaleSemaphore::default());
}

#[test]
fn the_bit_is_not_given_back_while_another_holds_the_semaphore() {
    let mut fake = Fake::new(Chip::I210);
    fake.cable = false;
    fake.other_takes_smbi = true;
    bring_up(&mut fake, Chip::I210).unwrap();
    assert_eq!(fake.wrote(SW_FW_SYNC), [SYNC_PHY0]);
}

#[test]
fn the_second_port_of_an_82576_has_its_own_bits() {
    for (status, bit) in [(1 << STATUS_LAN_ID_SHIFT, SYNC_PHY1), (0, SYNC_PHY0)] {
        let mut fake = Fake::new(Chip::I82576);
        fake.cable = false;
        fake.regs.insert(STATUS, status);
        bring_up(&mut fake, Chip::I82576).unwrap();
        assert_eq!(fake.wrote(SW_FW_SYNC), [bit, 0]);
    }
}

#[test]
fn link_and_interrupt() {
    let mut fake = Fake::new(Chip::I210);
    fake.cable = false;
    assert_eq!(link_up(&mut fake), Some(false));
    fake.cable = true;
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

#[test]
fn a_kernel_with_both_drivers_runs_the_one_whose_card_is_there() {
    let virtio = (nacre_virtio::VENDOR, nacre_virtio::net::DEVICE_MODERN);
    let transitional = (nacre_virtio::VENDOR, nacre_virtio::net::DEVICE_TRANSITIONAL);
    let (igb, blank, other) = ((VENDOR, DEVICE_I210), (VENDOR, DEVICE_I210_BLANK), (VENDOR, 0x100e));
    let pick = |functions: &[(u16, u16)]| driver_for(functions.iter().map(|&(v, d)| (v, d, true)));
    // With whether each may be handed out.
    let of = |functions: &[((u16, u16), bool)]| driver_for(functions.iter().map(|&((v, d), may)| (v, d, may)));
    assert_eq!(pick(&[]), "vnet");
    assert_eq!(pick(&[other]), "vnet");
    assert_eq!(pick(&[other, igb]), "igb");
    assert_eq!(pick(&[(VENDOR, DEVICE_82576)]), "igb");
    // A blank I210 is named by `igb`'s claim.
    assert_eq!(pick(&[blank]), "igb");
    // virtio first, in either order.
    assert_eq!(pick(&[igb, virtio]), "vnet");
    assert_eq!(pick(&[virtio, igb]), "vnet");
    // One that `vnet` refuses does not keep a card `igb` serves out.
    assert_eq!(pick(&[transitional, igb]), "igb");
    assert_eq!(pick(&[transitional]), "vnet");
    // Nor does one that may not be handed out, whichever it is.
    assert_eq!(of(&[(virtio, false), (igb, true)]), "igb");
    assert_eq!(of(&[(igb, false), (virtio, true)]), "vnet");
    assert_eq!(of(&[(virtio, true), (igb, false)]), "vnet");
    // With none that may, the claim of the card that is there refuses it.
    assert_eq!(of(&[(virtio, false)]), "vnet");
    assert_eq!(of(&[(igb, false), (other, true)]), "igb");
    assert_eq!(of(&[(virtio, false), (igb, false)]), "vnet");
}
