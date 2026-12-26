//! The block session, against a driver in memory.

use nacre_blk::op;
use nacre_fat::{Device, MAX_TRANSFER};
use nacre_report::{Disk, Session, Wire};

#[derive(Default)]
struct Driver {
    block: u64,
    blocks: u64,
    largest: u64,
    /// The next `DERIVE` is done and its answer lost.
    lose_derive: bool,
    /// The `OPEN`s of these numbers are not answered.
    lost_opens: Vec<u32>,
    opens: u32,
    narrowed: bool,
    /// The next `WRITE` is not answered in time.
    late_write: bool,
    late: bool,
    /// `FLUSH` is refused, as unsupported or as failed.
    refuses_flush: Option<bool>,
    unsupported: bool,
    /// Times the buffer was written to.
    filled: u32,
    calls: Vec<(u32, u64, u64)>,
}

impl Wire for &mut Driver {
    fn open(&mut self) -> bool {
        self.opens += 1;
        if self.lost_opens.contains(&(self.opens - 1)) {
            return false;
        }
        self.narrowed = false;
        true
    }
    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        self.calls.push((label, words[0], words[1]));
        self.unsupported = false;
        match label {
            op::FLUSH if self.refuses_flush.is_some() => {
                self.unsupported = self.refuses_flush == Some(true);
                None
            }
            op::INFO => Some([self.block, self.blocks, self.largest, 0]),
            op::DERIVE => {
                self.narrowed = true;
                (!std::mem::take(&mut self.lose_derive)).then_some([0; 4])
            }
            op::WRITE if std::mem::take(&mut self.late_write) => {
                self.late = true;
                None
            }
            _ => Some([0; 4]),
        }
    }
    fn copy_in(&mut self, _: &mut [u8]) {}
    fn copy_out(&mut self, _: &[u8]) {
        self.filled += 1;
    }
    fn unanswered(&mut self) -> bool {
        std::mem::take(&mut self.late)
    }
    fn unsupported(&self) -> bool {
        self.unsupported
    }
}

fn driver(largest: u64) -> Driver {
    Driver { block: 512, blocks: 100_000, largest, ..Driver::default() }
}

/// The block counts of one read and one write of `blocks` blocks.
fn counts(largest: u64, blocks: usize) -> Vec<u64> {
    let mut d = driver(largest);
    let mut s = Session::new(&mut d).unwrap();
    s.read(0, &mut vec![0; blocks * 512]).unwrap();
    s.write(0, &vec![0; blocks * 512]).unwrap();
    d.calls.iter().filter(|c| c.0 == op::READ || c.0 == op::WRITE).map(|c| c.2).collect()
}

#[test]
fn transfers_are_no_larger_than_the_driver_or_the_buffer_takes() {
    assert_eq!(counts(32 * 1024 + 100, 128), [64, 64, 64, 64]);
    let most = MAX_TRANSFER as u64 / 512;
    assert_eq!(counts(1 << 30, most as usize + 1), [most, 1, most, 1]);
    for none in [0, 511] {
        assert!(Session::new(&mut driver(none)).is_err(), "{none}");
    }
}

#[test]
fn another_disk_stops_the_session() {
    for (block, blocks) in [(512, 99_999), (4096, 100_000)] {
        let mut d = driver(65536);
        let mut s = Session::new(&mut d).unwrap();
        s.refresh().unwrap();
        drop(s);
        let mut s = Session::new(Shift { d, to: (block, blocks), after: 1 }).unwrap();
        assert!(s.widen().is_err());
        assert!(s.changed());
        assert!(s.read(0, &mut [0; 512]).is_err());
        assert!(s.flush().is_err());
    }
}

/// A driver whose disk is another after `after` answers to `INFO`.
struct Shift {
    d: Driver,
    to: (u64, u64),
    after: u32,
}

impl Wire for Shift {
    fn open(&mut self) -> bool {
        true
    }
    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        if label == op::INFO {
            if self.after == 0 {
                (self.d.block, self.d.blocks) = self.to;
            } else {
                self.after -= 1;
            }
        }
        (&mut &mut self.d).call(label, words)
    }
    fn copy_in(&mut self, _: &mut [u8]) {}
    fn copy_out(&mut self, _: &[u8]) {}
}

#[test]
fn a_session_that_could_not_be_widened_is_opened_again() {
    // The first opens the session; the next two are lost.
    let mut d = Driver { lost_opens: vec![1, 2], ..driver(65536) };
    let mut s = Session::new(&mut d).unwrap();
    s.narrow(0, 10).unwrap();
    assert!(s.widen().is_err());
    assert!(s.refresh().is_err());
    s.refresh().unwrap();
    s.refresh().unwrap();
    drop(s);
    assert!(!d.narrowed);
    assert_eq!(d.opens, 4);
}

#[test]
fn after_a_call_that_was_not_answered_the_buffer_waits_for_an_open() {
    // The second `OPEN` is not answered either.
    let mut d = Driver { late_write: true, lost_opens: vec![1], ..driver(65536) };
    let mut s = Session::new(&mut d).unwrap();
    assert!(s.write(0, &[1; 512]).is_err());
    // Nothing is put in the buffer or asked of the disk.
    assert!(s.write(1, &[2; 512]).is_err());
    assert!(s.read(0, &mut [0; 512]).is_err());
    assert!(s.flush().is_err());
    assert!(s.refresh().is_err());
    assert!(s.write(1, &[2; 512]).is_err());
    s.refresh().unwrap();
    s.write(1, &[2; 512]).unwrap();
    drop(s);
    assert_eq!((d.filled, d.opens), (2, 3));
    assert_eq!(d.calls.iter().filter(|c| c.0 != op::INFO).count(), 2);
}

#[test]
fn a_disk_has_no_flush_only_if_the_driver_says_so() {
    for unsupported in [false, true] {
        let mut d = Driver { refuses_flush: Some(unsupported), ..driver(65536) };
        let mut s = Session::new(&mut d).unwrap();
        assert!(s.flush().is_err());
        assert_eq!(s.cannot_flush(), unsupported);
    }
}
