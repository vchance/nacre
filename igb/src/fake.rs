//! A register file and two rings in memory, for the tests: it behaves as the
//! datasheets say the chip does, and can be told to misbehave.

extern crate std;

use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

use crate::device::{Chip, RESET_SETTLE_NS};
use crate::regs::*;
use crate::rings::RING_BYTES;
use crate::{Hw, Ring};

pub const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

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
            master_blocked_at: None,
            reset_at: None,
            early: 0,
        };
        // As firmware may leave it: running.
        fake.regs.insert(RCTL, RCTL_RXEN);
        fake.regs.insert(TCTL, TCTL_EN);
        fake.regs.insert(RXDCTL0, DCTL_ENABLE);
        fake.regs.insert(TXDCTL0, DCTL_ENABLE);
        fake.regs.insert(CTRL, CTRL_FRCSPD | CTRL_RFCE);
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
        for register in [RCTL, TCTL, RXDCTL0, TXDCTL0, CTRL, RDT0, TDT0, RDBAL0, TDBAL0, SW_FW_SYNC] {
            self.regs.insert(register, 0);
        }
        if self.chip == Chip::I82576 {
            self.regs.insert(RXDCTL0, DCTL_ENABLE);
            self.regs.insert(TXDCTL0, DCTL_ENABLE);
        }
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
            let stuck = self.master_stuck_after_reset && self.reset_at.is_some();
            if !stuck && self.time >= at.saturating_add(self.master_pending_ns) {
                status &= !STATUS_GIO_MASTER_ENABLE;
            }
        }
        if self.reset_at.is_some() && !self.reset_hangs {
            status |= STATUS_PF_RST_DONE;
        }
        status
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
            return if self.reset_hangs { 0 } else { EEC_AUTO_RD };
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
            }
            MDIC => {
                if self.mdio_dead {
                    value &= !MDIC_READY;
                } else {
                    assert_eq!(value >> MDIC_PHY_SHIFT & 0x1f, u32::from(self.chip == Chip::I82576));
                    assert_eq!(value >> MDIC_REG_SHIFT & 0x1f, PHY_CONTROL);
                    if value & MDIC_READ != 0 {
                        value = value & !0xffff | u32::from(self.phy_control);
                    } else {
                        self.phy_control = value as u16;
                    }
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
