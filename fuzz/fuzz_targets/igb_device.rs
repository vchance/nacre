//! A hostile I210 or 82576 against `igb`'s stop and bring-up: every register
//! read gives what the input says. Nothing may panic or reach past what is
//! mapped of the BAR; every wait ends; `stop` says stopped only when the last
//! status it read had no master request pending; and `start` follows only a
//! reset that was seen to end, and never gives an address that is no station's.
//!
//! Run with `cargo +nightly fuzz run igb_device` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_igb::device::*;
use nacre_igb::regs::*;
use nacre_igb::{Hw, Ring};

/// Far longer than a stop and a bring-up take together, by the machine's clock.
const BOUND_NS: u64 = 3_000_000_000;

/// The input, as the answers to reads: five bytes each, a choice and a value.
/// When it runs out every register reads the last answer of its kind, or 0.
struct Machine<'a> {
    input: &'a [u8],
    /// What a register reads until the input changes it.
    registers: std::collections::HashMap<usize, u32>,
    now: u64,
    status: u32,
}

impl Hw for Machine<'_> {
    fn read32(&mut self, register: usize) -> u32 {
        assert!(register < REGISTER_BYTES && register % 4 == 0);
        // A read takes time, so that no loop of reads alone is endless.
        self.now += 1_000;
        assert!(self.now < BOUND_NS, "a wait without a bound");
        if let Some((&choice, rest)) = self.input.split_first() {
            self.input = rest;
            if choice & 3 != 0 {
                if let Some((bytes, rest)) = rest.split_at_checked(4) {
                    self.input = rest;
                    let mut value = u32::from_le_bytes(bytes.try_into().unwrap());
                    if choice & 3 == 2 {
                        value = u32::MAX;
                    }
                    self.registers.insert(register, value);
                }
            }
        }
        let value = self.registers.get(&register).copied().unwrap_or(0);
        if register == STATUS {
            self.status = value;
        }
        value
    }

    fn write32(&mut self, register: usize, value: u32) {
        assert!(register < REGISTER_BYTES && register % 4 == 0);
        // What is written reads back until the input says otherwise; the reset
        // and the MDIO command clear or set nothing by themselves.
        self.registers.insert(register, value);
    }

    fn load(&mut self, _: Ring, _: usize) -> u32 {
        unreachable!("no ring is read here")
    }
    fn store(&mut self, _: Ring, _: usize, _: u32) {
        unreachable!("no ring is written here")
    }
    fn notify(&mut self, _: usize, _: u32) {
        unreachable!("no tail is told here")
    }
    fn now(&mut self) -> u64 {
        self.now
    }
    fn idle(&mut self, deadline: u64, _: u32) {
        assert!(self.now < deadline, "idle past a deadline");
        self.now = deadline.min(self.now + 5_000_000);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&first, input)) = data.split_first() else { return };
    let chip = if first & 1 == 0 { Chip::I82576 } else { Chip::I210 };
    let mut machine = Machine { input, registers: Default::default(), now: 0, status: 0 };
    let mut stale = StaleSemaphore::default();
    for _ in 0..2 {
        let Ok(stopped) = stop(&mut machine, chip) else { continue };
        assert!(machine.status != u32::MAX && machine.status & STATUS_GIO_MASTER_ENABLE == 0);
        let reset = stopped.reset();
        let began = machine.now;
        let rings = Rings { rx: 0x1000, tx: 0x3000 };
        match start(&mut machine, chip, stopped, rings, &mut stale) {
            Ok(up) => assert!(reset && up.mac[0] & 1 == 0 && up.mac != [0; 6]),
            Err(Failed::NotReset) => assert!(!reset && machine.now == began),
            Err(_) => assert!(reset),
        }
        let _ = (link_up(&mut machine), link_changed(&mut machine));
        machine.now = 0;
    }
});
