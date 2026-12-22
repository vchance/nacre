//! The reset comes first and is waited for: a device left by a previous
//! instance holds ring addresses until its status reads 0.

use nacre_blk::{
    bring_up, reset_first, Bar, Mark, Offer, Queue, Regs, ResetStuck, ACCESS_PLATFORM, LOGICAL_512, VERSION_1,
};

const STATUS: usize = 0x14;

/// A BAR that records every access in order.
struct Log {
    bar: Bar,
    ops: Vec<(char, usize, u64)>,
}

impl Regs for Log {
    fn read32(&self, o: usize) -> u32 { self.bar.read32(o) }
    fn write32(&mut self, o: usize, v: u32) { self.ops.push(('w', o, v.into())); self.bar.write32(o, v) }
    fn read16(&self, o: usize) -> u16 { self.bar.read16(o) }
    fn write16(&mut self, o: usize, v: u16) { self.ops.push(('w', o, v.into())); self.bar.write16(o, v) }
    fn read8(&self, o: usize) -> u8 { self.bar.read8(o) }
    fn write8(&mut self, o: usize, v: u8) { self.ops.push(('w', o, v.into())); self.bar.write8(o, v) }
    fn read64(&self, o: usize) -> u64 { self.bar.read64(o) }
    fn write64(&mut self, o: usize, v: u64) { self.ops.push(('w', o, v)); self.bar.write64(o, v) }
}

fn log(bar: Bar) -> Log {
    Log { bar, ops: Vec::new() }
}

#[test]
fn the_reset_is_the_first_write_and_finishes_before_any_queue_address() {
    let mut regs = log(Bar::new(VERSION_1 | ACCESS_PLATFORM, 16));
    regs.bar.write8(STATUS, 0x0f); // left by a previous instance
    reset_first(&mut regs, || panic!("the fake resets at once")).unwrap();
    assert_eq!(regs.ops, vec![('w', STATUS, 0)], "only the reset was written");
    assert_eq!(regs.bar.status(), 0);
    // Queue setup comes after, and writes the ring addresses only then.
    let queue = Queue { desc: 0x1000, driver: 0x2000, device: 0x3000, size: 8 };
    let offer = Offer { features: 0, logical: LOGICAL_512, writeback: 0 };
    bring_up(&mut regs, Mark::Confined, offer, queue).unwrap();
    let reset_at = regs.ops.iter().position(|o| *o == ('w', STATUS, 0)).unwrap();
    let first_address = regs.ops.iter().position(|o| o.1 == 0x20).unwrap();
    assert_eq!(reset_at, 0);
    assert!(reset_at < first_address);
}

#[test]
fn a_device_that_never_reports_zero_is_an_error_not_a_hang() {
    let mut bar = Bar::new(VERSION_1 | ACCESS_PLATFORM, 16);
    bar.write8(STATUS, 0x0f);
    bar.never_reset();
    let mut regs = log(bar);
    let mut looks = 0;
    let err = reset_first(&mut regs, || {
        looks += 1;
        looks == 5
    });
    assert_eq!(err, Err(ResetStuck));
    assert_eq!(looks, 5, "the wait is bounded by give_up");
    assert!(regs.ops.iter().all(|o| o.1 == STATUS), "no ring address was written");
}
