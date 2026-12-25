//! A register file and two rings in memory, for the tests: it behaves as the
//! datasheets say the chip does, and can be told to do as QEMU's model does, as
//! a chip left by a killed driver does, or to misbehave.

extern crate std;

use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

use crate::device::{Chip, RESET_SETTLE_NS};
use crate::regs::*;
use crate::rings::RING_BYTES;
use crate::{Hw, Ring};

pub const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
/// `TCTL` after a reset, reserved bits and all, as QEMU's model has it.
pub const TCTL_RESET: u32 = 0xa404_00f8;
/// Every bit of `CTRL` that a bring-up must clear. The fake has them set as
/// found, and again after a reset, as a flash could have them loaded.
const CTRL_LEFT: u32 =
    CTRL_ILOS | CTRL_FRCSPD | CTRL_FRCDPLX | CTRL_RFCE | CTRL_TFCE | CTRL_VME | CTRL_PHY_RST;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    Write(usize, u32),
    Notify(usize, u32),
    Store(Ring, usize),
    Load(Ring, usize),
}

#[derive(Debug)]
pub struct Fake {
    pub chip: Chip,
    pub regs: BTreeMap<usize, u32>,
    pub rings: [Vec<u32>; 2],
    pub seen: Vec<Seen>,
    pub time: u64,
    pub mac: [u8; 6],
    /// Every register reads all ones.
    pub gone: bool,
    /// Master requests stay pending this long after they are blocked.
    pub master_pending_ns: u64,
    /// Master requests stay pending until the reset.
    pub master_pending_until_reset: bool,
    /// After a reset they can never be drained again.
    pub master_stuck_after_reset: bool,
    pub reset_hangs: bool,
    pub queues_never_disable: bool,
    pub queues_never_enable: bool,
    pub rah_valid: bool,
    pub phy_control: u16,
    pub mdio_dead: bool,
    pub mdio_error: bool,
    pub cfg_done: bool,
    /// The firmware keeps `SWESMBI` from being set.
    pub firmware_has_swsm: bool,
    /// Another driver takes `SMBI` as soon as we give it back with a bit of
    /// `SW_FW_SYNC` ours, and keeps it.
    pub other_takes_smbi: bool,
    /// `EEC.Auto_RD` never shows.
    pub no_auto_rd: bool,
    /// `STATUS.PF_RST_DONE` never shows.
    pub no_pf_rst_done: bool,
    /// A cable with a partner is in.
    pub cable: bool,
    /// The link comes only once auto-negotiation has been restarted.
    pub link_needs_restart: bool,
    restarted: bool,
    /// The I210's second power-down bit, register 16 of page 0.
    pub copper_control: u16,
    /// The I210's selected PHY page.
    pub page: u16,
    /// A queue's enable bit reads 0 while the MAC's side of it is off.
    pub enable_hidden_while_off: bool,
    /// Tails written to a queue that did not read as enabled.
    pub early_tail: usize,
    master_blocked_at: Option<u64>,
    pub reset_at: Option<u64>,
    /// Registers touched while a reset was settling.
    pub early: usize,
}

impl Fake {
    pub fn new(chip: Chip) -> Self {
        let mut fake = Fake {
            chip,
            regs: BTreeMap::new(),
            rings: [vec![0; RING_BYTES / 4], vec![0; RING_BYTES / 4]],
            seen: Vec::new(),
            time: 1,
            mac: MAC,
            gone: false,
            master_pending_ns: 0,
            master_pending_until_reset: false,
            master_stuck_after_reset: false,
            reset_hangs: false,
            queues_never_disable: false,
            queues_never_enable: false,
            rah_valid: true,
            phy_control: PHY_AUTONEG,
            mdio_dead: false,
            mdio_error: false,
            cfg_done: true,
            firmware_has_swsm: false,
            other_takes_smbi: false,
            no_auto_rd: false,
            no_pf_rst_done: false,
            cable: true,
            link_needs_restart: false,
            restarted: false,
            copper_control: 0,
            page: 0,
            enable_hidden_while_off: false,
            early_tail: 0,
            master_blocked_at: None,
            reset_at: None,
            early: 0,
        };
        // As firmware may leave it: running.
        fake.regs.insert(RCTL, RCTL_RXEN);
        fake.regs.insert(TCTL, TCTL_RESET | TCTL_EN);
        fake.regs.insert(RXDCTL0, DCTL_ENABLE);
        fake.regs.insert(TXDCTL0, DCTL_ENABLE);
        fake.regs.insert(CTRL, CTRL_LEFT);
        fake.load_mac();
        fake
    }

    pub fn reg(&self, register: usize) -> u32 {
        self.regs.get(&register).copied().unwrap_or(0)
    }

    pub fn wrote(&self, register: usize) -> Vec<u32> {
        self.seen
            .iter()
            .filter_map(|seen| match *seen {
                Seen::Write(at, value) if at == register => Some(value),
                _ => None,
            })
            .collect()
    }

    fn load_mac(&mut self) {
        let m = self.mac;
        self.regs.insert(RAL0, u32::from_le_bytes([m[0], m[1], m[2], m[3]]));
        let valid = if self.rah_valid { RAH_AV } else { 0 };
        self.regs.insert(RAH0, u32::from_le_bytes([m[4], m[5], 0, 0]) | valid);
    }

    fn reset(&mut self) {
        for register in [RCTL, TCTL, RXDCTL0, TXDCTL0, CTRL, RDT0, TDT0, RDBAL0, TDBAL0] {
            self.regs.insert(register, 0);
        }
        // Software's bits; the firmware's stay (`I210` 8.7.3).
        let sync = self.reg(SW_FW_SYNC) & 0xffff_0000;
        self.regs.insert(SW_FW_SYNC, sync);
        if self.chip == Chip::I82576 {
            self.regs.insert(RXDCTL0, DCTL_ENABLE);
            self.regs.insert(TXDCTL0, DCTL_ENABLE);
        }
        self.regs.insert(TCTL, TCTL_RESET);
        // `CTRL.RST` clears itself, unless the reset hangs.
        let hung = if self.reset_hangs { CTRL_RST } else { 0 };
        self.regs.insert(CTRL, CTRL_LEFT | hung);
        self.restarted = false;
        self.master_blocked_at = None;
        self.reset_at = Some(self.time);
        self.load_mac();
    }

    fn touched(&mut self) {
        if self.reset_at.is_some_and(|at| self.time < at + RESET_SETTLE_NS) {
            self.early += 1;
        }
    }

    fn status(&self) -> u32 {
        let mut status = self.reg(STATUS) | STATUS_GIO_MASTER_ENABLE;
        if let Some(at) = self.master_blocked_at {
            let stuck = self.master_stuck_after_reset && self.reset_at.is_some()
                || self.master_pending_until_reset && self.reset_at.is_none();
            if !stuck && self.time >= at.saturating_add(self.master_pending_ns) {
                status &= !STATUS_GIO_MASTER_ENABLE;
            }
        }
        if self.link() {
            status |= STATUS_LU;
        }
        if self.reset_at.is_some() && !self.reset_hangs && !self.no_pf_rst_done {
            status |= STATUS_PF_RST_DONE;
        }
        status
    }

    fn link(&self) -> bool {
        self.cable
            && self.phy_control & PHY_POWER_DOWN == 0
            && self.phy_control & PHY_AUTONEG != 0
            && self.copper_control & PHY_COPPER_POWER_DOWN == 0
            && (self.restarted || !self.link_needs_restart)
    }

    fn enabled(&self, queue: usize) -> bool {
        let side = if queue == RXDCTL0 { (RCTL, RCTL_RXEN) } else { (TCTL, TCTL_EN) };
        self.reg(queue) & DCTL_ENABLE != 0 && (!self.enable_hidden_while_off || self.reg(side.0) & side.1 != 0)
    }

    fn tail(&mut self, register: usize) {
        let queue = match register {
            RDT0 => RXDCTL0,
            TDT0 => TXDCTL0,
            _ => return,
        };
        if !self.enabled(queue) {
            self.early_tail += 1;
        }
    }

    /// One MDIO transaction with the PHY.
    fn phy(&mut self, value: &mut u32) {
        let register = *value >> MDIC_REG_SHIFT & 0x1f;
        let paged = self.chip == Chip::I210;
        let read = *value & MDIC_READ != 0;
        let data = *value as u16;
        let held = match register {
            PHY_PAGE if paged => &mut self.page,
            // Another page's registers: not the ones meant.
            _ if paged && self.page != 0 => {
                *value &= !0xffff;
                return;
            }
            PHY_CONTROL => &mut self.phy_control,
            PHY_COPPER_CONTROL if paged => &mut self.copper_control,
            _ => panic!("PHY register {register}"),
        };
        if read {
            *value = *value & !0xffff | u32::from(*held);
        } else {
            *held = data;
            if register == PHY_CONTROL && data & PHY_RESTART != 0 {
                *held &= !PHY_RESTART;
                self.restarted = true;
            }
        }
    }

    /// The device writes a word of a ring.
    pub fn put(&mut self, ring: Ring, slot: usize, word: usize, value: u32) {
        self.rings[ring as usize][slot * 4 + word] = value;
    }

    pub fn word(&self, ring: Ring, slot: usize, word: usize) -> u32 {
        self.rings[ring as usize][slot * 4 + word]
    }

    /// A receive write-back: done, end of packet and `length` bytes.
    pub fn complete_rx(&mut self, slot: usize, length: u32) {
        self.put(Ring::Rx, slot, 3, length);
        self.put(Ring::Rx, slot, 2, 0b11);
    }

    pub fn complete_tx(&mut self, slot: usize) {
        self.put(Ring::Tx, slot, 3, 1);
    }
}

impl Hw for Fake {
    fn read32(&mut self, reg: usize) -> u32 {
        assert!(reg < REGISTER_BYTES && reg % 4 == 0, "register {reg:#x}");
        if self.gone {
            return u32::MAX;
        }
        self.touched();
        if reg == STATUS {
            return self.status();
        }
        if reg == self.chip.eec() {
            return if self.reset_hangs || self.no_auto_rd { 0 } else { EEC_AUTO_RD };
        }
        if reg == self.chip.eemngctl() {
            return if self.cfg_done { CFG_DONE_PORT0 | CFG_DONE_PORT0 << 1 } else { 0 };
        }
        let value = self.reg(reg);
        match reg {
            SWSM => {
                self.regs.insert(SWSM, value | SWSM_SMBI);
            }
            ICR => {
                self.regs.insert(ICR, 0);
            }
            RXDCTL0 | TXDCTL0 if !self.enabled(reg) => return value & !DCTL_ENABLE,
            _ => {}
        }
        value
    }

    fn write32(&mut self, reg: usize, value: u32) {
        assert!(reg < REGISTER_BYTES && reg % 4 == 0, "register {reg:#x}");
        self.seen.push(Seen::Write(reg, value));
        if self.gone {
            return;
        }
        self.touched();
        self.tail(reg);
        let mut value = value;
        match reg {
            CTRL => {
                if value & CTRL_RST != 0 {
                    self.reset();
                    return;
                }
                if value & CTRL_GIO_MASTER_DISABLE == 0 {
                    self.master_blocked_at = None;
                } else if self.master_blocked_at.is_none() {
                    self.master_blocked_at = Some(self.time);
                }
            }
            RXDCTL0 | TXDCTL0 => {
                if value & DCTL_ENABLE == 0 && self.queues_never_disable {
                    value |= self.reg(reg) & DCTL_ENABLE;
                }
                if self.queues_never_enable {
                    value &= !DCTL_ENABLE;
                }
            }
            SWSM => {
                if self.firmware_has_swsm {
                    value &= !SWSM_SWESMBI;
                }
                if value == 0 && self.other_takes_smbi && self.reg(SW_FW_SYNC) != 0 {
                    value = SWSM_SMBI;
                }
            }
            MDIC => {
                if self.mdio_dead {
                    value &= !MDIC_READY;
                } else {
                    assert_eq!(value >> MDIC_PHY_SHIFT & 0x1f, u32::from(self.chip == Chip::I82576));
                    self.phy(&mut value);
                    value |= MDIC_READY;
                    if self.mdio_error {
                        value |= MDIC_ERROR;
                    }
                }
            }
            _ => {}
        }
        self.regs.insert(reg, value);
    }

    fn load(&mut self, ring: Ring, at: usize) -> u32 {
        assert!(at < RING_BYTES && at % 4 == 0);
        self.seen.push(Seen::Load(ring, at));
        self.rings[ring as usize][at / 4]
    }

    fn store(&mut self, ring: Ring, at: usize, value: u32) {
        assert!(at < RING_BYTES && at % 4 == 0);
        self.seen.push(Seen::Store(ring, at));
        self.rings[ring as usize][at / 4] = value;
    }

    fn notify(&mut self, reg: usize, value: u32) {
        self.seen.push(Seen::Notify(reg, value));
        self.tail(reg);
        self.regs.insert(reg, value);
    }

    fn now(&mut self) -> u64 {
        self.time
    }

    fn idle(&mut self, deadline: u64, _turn: u32) {
        assert!(self.time < deadline, "idle past a deadline");
        self.time = deadline.min(self.time + 100_000);
    }
}
