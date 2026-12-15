//! Arbitrary bytes as an `MCFG` table, as a device tree and as configuration
//! space. Nothing may panic or run long, no function is listed twice, and BAR
//! sizing leaves every register as it found it.
#![no_main]

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use libfuzzer_sys::fuzz_target;
use pci::*;

/// Registers from records of bus, devfn, dword number and value, kept as
/// written. Everything else of a function that has a record reads zero.
struct Table {
    registers: HashMap<(Address, u16), u32>,
    present: HashSet<Address>,
    /// Some bits that will not take a write.
    fixed: u32,
}

impl ConfigRead for Table {
    fn read(&self, at: Address, offset: u16) -> u32 {
        assert!(offset < 4096 && offset % 4 == 0);
        if !self.present.contains(&at) {
            return u32::MAX;
        }
        *self.registers.get(&(at, offset)).unwrap_or(&0)
    }
}

impl ConfigWrite for Table {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        let old = self.read(at, offset);
        // The status half of the command register ignores the zeros written.
        let fixed = if offset == 4 {
            0xffff_0000
        } else if value == u32::MAX {
            self.fixed
        } else {
            0
        };
        self.registers
            .insert((at, offset), old & fixed | value & !fixed);
    }
}

/// A device that answers differently every time.
struct Stream<'a>(&'a [u8], Cell<usize>);

impl ConfigRead for Stream<'_> {
    fn read(&self, _: Address, _: u16) -> u32 {
        let i = self.1.get();
        self.1.set(i.wrapping_add(1));
        let mut word = [0; 4];
        for (j, b) in word.iter_mut().enumerate() {
            *b = self.0[(i.wrapping_mul(4) + j) % self.0.len()];
        }
        u32::from_le_bytes(word)
    }
}

impl ConfigWrite for Stream<'_> {
    fn write(&mut self, _: Address, _: u16, _: u32) {}
}

fn everything(config: &impl ConfigRead, function: &Function) {
    read_bars(config, function);
    for cap in capabilities(config, function) {
        msi(config, function, cap);
        msix(config, function, cap);
        express(config, function, cap);
        virtio(config, function, cap);
    }
    extended_capabilities(config, function).count();
}

fn found(config: &impl ConfigRead, ecam: &Ecam, every: bool) -> Vec<Function> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |f: Function| {
        assert!(seen.insert(f.address));
        found.push(f);
    };
    if every {
        enumerate_every_bus(config, ecam, &mut add);
    } else {
        enumerate(config, ecam, &mut add);
    }
    found
}

fuzz_target!(|data: &[u8]| {
    if let Some(windows) = mcfg(data) {
        windows.take(64).for_each(drop);
    }
    device_tree_hosts(data, |host| assert!(host.ecam.size() <= 256 << 20));

    let Some((&[mode, first, last, fixed], rest)) = data.split_first_chunk() else {
        return;
    };
    let Some(ecam) = Ecam::new(0, 0, first.min(last), first.max(last)) else {
        return;
    };
    if mode & 1 != 0 {
        if rest.is_empty() {
            return;
        }
        let mut stream = Stream(rest, Cell::new(0));
        for function in found(&stream, &ecam, false).iter().take(16) {
            everything(&stream, function);
            size_bars(&mut stream, function);
        }
        return;
    }
    let mut table = Table {
        registers: HashMap::new(),
        present: HashSet::new(),
        fixed: u32::MAX.checked_shr(u32::from(fixed % 33)).unwrap_or(0),
    };
    for record in rest.as_chunks::<8>().0 {
        let [bus, devfn, low, high, value @ ..] = *record;
        let at = Address::new(0, bus, devfn >> 3, devfn & 7).unwrap();
        let offset = (u16::from_le_bytes([low, high]) % 1024) * 4;
        table.present.insert(at);
        table
            .registers
            .insert((at, offset), u32::from_le_bytes(value));
    }
    let before = table.registers.clone();
    for function in found(&table, &ecam, mode & 2 != 0) {
        everything(&table, &function);
        for bar in size_bars(&mut table, &function).into_iter().flatten() {
            assert!(bar.size.unwrap().is_power_of_two());
        }
    }
    for (key, value) in &table.registers {
        assert_eq!(before.get(key).copied().unwrap_or(0), *value, "{key:?}");
    }
});
