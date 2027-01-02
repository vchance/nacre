extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

use crate::fake::{Fake, Fault, INTERFACE, Lun, MaxLun};
use crate::scsi::{self, Cdb, Inquiry, Sense, opcode};
use crate::*;

fn started(fake: Fake) -> Disk<Fake> {
    let mut disk = Disk::new(fake, INTERFACE);
    disk.start().expect("the fake starts");
    disk
}

fn disk() -> Disk<Fake> {
    started(Fake::one(512, 64))
}

#[test]
fn a_read_with_part_of_a_budget_ends_in_it_and_sends_nothing_without_one() {
    let mut d = disk();
    let mut block = [0; 512];
    let sent = d.pipe().clock;
    for budget in [0, RECOVERY_RESERVE_NS] {
        assert_eq!(d.read_within(0, &mut block, budget), Err(Error::TimedOut), "{budget}");
        assert_eq!(d.pipe().clock, sent, "a command was sent with no time for it");
    }
    d.read_within(0, &mut block, RECOVERY_RESERVE_NS + 1_000_000_000).unwrap();
    // More than a call's budget is that budget.
    d.read_within(1, &mut block, u64::MAX).unwrap();
}

/// Reads `blocks` blocks from `block` and compares them with the medium.
fn reads(disk: &mut Disk<Fake>, block: u64, blocks: usize) {
    let size = disk.info().unwrap().block_size as usize;
    let mut buffer = vec![0xaa; blocks * size];
    disk.read(block, &mut buffer).unwrap();
    let at = block as usize * size;
    assert_eq!(buffer, disk.pipe().view(0)[at..at + buffer.len()]);
}

/// A read of one block that fails leaves zeros.
fn fails(disk: &mut Disk<Fake>, block: u64) -> Error {
    let mut buffer = [0xaa; 512];
    let error = disk.read(block, &mut buffer).unwrap_err();
    assert!(buffer.iter().all(|b| *b == 0), "stale bytes after {error:?}");
    error
}

fn count(disk: &mut Disk<Fake>, op: u8) -> usize {
    disk.pipe().ran.iter().filter(|o| **o == op).count()
}

fn clear(disk: &mut Disk<Fake>) {
    disk.pipe().ran.clear();
    disk.pipe().recovery.clear();
}

#[test]
fn wrappers_have_the_layout_of_the_specification() {
    let w = bot::cbw(0x0403_0201, 512, true, 2, &Cdb::read(0x0a0b_0c0d, 1));
    assert_eq!(&w[..15], [0x55, 0x53, 0x42, 0x43, 1, 2, 3, 4, 0, 2, 0, 0, 0x80, 2, 10]);
    assert_eq!(&w[15..25], [0x28, 0, 0x0a, 0x0b, 0x0c, 0x0d, 0, 0, 1, 0]);
    assert_eq!(&w[25..], [0; 6]);
    assert_eq!(bot::cbw(1, 0, false, 0, &Cdb::test_unit_ready())[12], 0);
    assert_eq!(bot::reset_setup(4), [0x21, 0xff, 0, 0, 4, 0, 0, 0]);
    assert_eq!(bot::max_lun_setup(4), [0xa1, 0xfe, 0, 0, 4, 0, 1, 0]);
}

#[test]
fn a_status_must_be_valid_and_meaningful() {
    let good = [0x55, 0x53, 0x42, 0x53, 7, 0, 0, 0, 16, 0, 0, 0, 1];
    let done = |passed, residue| Some(bot::Status::Done { passed, residue });
    assert_eq!(bot::csw(&good, 7), done(false, 16));
    assert_eq!(bot::csw(&good, 8), None, "tag");
    assert_eq!(bot::csw(&good[..12], 7), None, "short");
    let mut long = good.to_vec();
    long.push(0);
    assert_eq!(bot::csw(&long, 7), None, "long");
    let mut w = good;
    w[3] = 0x43;
    assert_eq!(bot::csw(&w, 7), None, "signature");
    let mut w = good;
    w[12] = 2;
    assert_eq!(bot::csw(&w, 7), Some(bot::Status::Phase));
    w[12] = 3;
    assert_eq!(bot::csw(&w, 7), None, "reserved status");
    w[12] = 0;
    assert_eq!(bot::csw(&w, 7), done(true, 16));
}

#[test]
fn long_block_numbers_take_the_long_commands() {
    assert_eq!(Cdb::read(u64::from(u32::MAX), 1).bytes()[0], opcode::READ_10);
    let long = Cdb::read(u64::from(u32::MAX), 2);
    assert_eq!(
        long.bytes(),
        [0x88, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 2, 0, 0]
    );
    assert_eq!(Cdb::read(0, 0x1_0000).bytes()[0], opcode::READ_16);
    assert_eq!(Cdb::read(u64::MAX, 1).bytes()[0], opcode::READ_16);
}

#[test]
fn sense_and_inquiry_of_any_length() {
    let mut fixed = [0; 18];
    fixed[0] = 0xf0;
    fixed[2] = 0xe6;
    fixed[12] = 0x28;
    fixed[13] = 1;
    let got = Sense {
        key: 6,
        asc: 0x28,
        ascq: 1,
        deferred: false,
    };
    assert_eq!(Sense::parse(&fixed), got);
    assert_eq!(Sense::parse(&[0x72, 6, 0x28, 1]), got);
    let late = Sense { deferred: true, ..got };
    assert_eq!(Sense::parse(&[0x73, 6, 0x28, 1]), late);
    fixed[0] = 0x71;
    assert_eq!(Sense::parse(&fixed), late);
    fixed[0] = 0xf0;
    assert_eq!(Sense::parse(&[0x33, 6, 0x28, 1]), Sense::default());
    for n in 0..18 {
        let _ = Sense::parse(&fixed[..n]);
    }
    assert_eq!(Inquiry::parse(&[0]), None);
    let short = Inquiry::parse(&[0x0e, 0]).unwrap();
    assert!(short.disk && !short.removable);
    assert_eq!(&short.vendor, b"        ");
    assert!(!Inquiry::parse(&[5, 0x80]).unwrap().disk);
    assert!(!Inquiry::parse(&[0x20, 0]).unwrap().disk, "qualifier");
    assert_eq!(scsi::capacity_10(&[0; 7]), None);
    assert_eq!(scsi::capacity_16(&[0; 11]), None);
    assert_eq!(scsi::write_protected(&[0; 3]), None);
}

#[test]
fn a_stick_starts_and_reads() {
    for block in [512, 4096] {
        let mut d = started(Fake::one(block, 64));
        let info = *d.info().unwrap();
        assert_eq!((info.lun, info.units, info.block_size, info.blocks), (0, 1, block, 64));
        assert_eq!(info.protect, Protect::No);
        assert!(info.removable);
        assert_eq!(&info.vendor, b"Nacre   ");
        assert_eq!(&info.product, b"Fake stick?     ");
        assert_eq!(&info.revision, b"1.00");
        assert_eq!(info.notes, Notes::default());
        assert_eq!(d.units()[0], Unit::Chosen);
        reads(&mut d, 0, 64);
        reads(&mut d, 63, 1);
        reads(&mut d, 5, 0);
        assert!(d.pipe().recovery.is_empty());
    }
}

#[test]
fn what_is_outside_the_disk_is_not_sent() {
    let mut d = disk();
    clear(&mut d);
    assert_eq!(fails(&mut d, 64), Error::OutOfRange);
    assert_eq!(fails(&mut d, u64::MAX), Error::OutOfRange);
    assert_eq!(d.read(63, &mut [0; 1024]), Err(Error::OutOfRange));
    assert_eq!(d.read(0, &mut [0; 100]), Err(Error::BadBuffer));
    assert!(d.pipe().ran.is_empty());
}

#[test]
fn reads_are_split_at_the_pipe_and_at_the_command_limit() {
    for (max, commands) in [(4096, 40), (6000, 30), (1 << 20, 3)] {
        let mut fake = Fake::one(512, 320);
        fake.max = max;
        let mut d = started(fake);
        clear(&mut d);
        reads(&mut d, 0, 320);
        assert_eq!(count(&mut d, opcode::READ_10), commands, "{max}");
    }
    let mut fake = Fake::one(512, 8);
    fake.max = 4095;
    assert_eq!(Disk::new(fake, INTERFACE).start(), Err(Error::Pipe));
}

#[test]
fn units() {
    let mut cd = Lun::disk(512, 4);
    cd.kind = 5;
    let mut odd = Lun::disk(512, 4);
    odd.says = Some((3, 2048));
    let mut d = started(Fake::new(vec![
        cd,
        Lun::empty(),
        odd,
        Lun::disk(512, 8),
        Lun::disk(512, 4),
    ]));
    let info = *d.info().unwrap();
    assert_eq!((info.lun, info.units, info.blocks), (3, 5, 8));
    assert_eq!(
        d.units()[..6],
        [
            Unit::NotDisk,
            Unit::NoMedium,
            Unit::Unsupported,
            Unit::Chosen,
            Unit::NotTried,
            Unit::NotTried
        ]
    );
    let mut buffer = [0; 512];
    d.read(7, &mut buffer).unwrap();
    assert_eq!(buffer[..], d.pipe().medium(3)[7 * 512..]);

    let mut d = Disk::new(Fake::new(vec![Lun::empty(), Lun::empty()]), INTERFACE);
    assert_eq!(d.start(), Err(Error::NoMedium));
    assert_eq!(d.read(0, &mut []), Err(Error::NotStarted));
    let mut kind = Lun::disk(512, 4);
    kind.kind = 5;
    assert_eq!(Disk::new(Fake::new(vec![kind]), INTERFACE).start(), Err(Error::NoDisk));
}

#[test]
fn a_card_put_in_is_found_by_the_next_start() {
    let mut d = Disk::new(Fake::new(vec![Lun::empty()]), INTERFACE);
    assert_eq!(d.start(), Err(Error::NoMedium));
    d.pipe().luns[0] = Lun::disk(512, 8);
    assert_eq!(d.start().map(|i| i.blocks), Ok(8));
}

#[test]
fn a_silent_or_wrong_unit_count_is_one_unit() {
    for answer in [MaxLun::Stall, MaxLun::NoByte, MaxLun::Says(16), MaxLun::Says(255)] {
        let mut fake = Fake::one(512, 8);
        fake.max_lun = answer;
        let mut d = started(fake);
        assert!(d.info().unwrap().notes.no_max_lun, "{answer:?}");
        reads(&mut d, 0, 8);
    }
    let mut fake = Fake::one(512, 8);
    fake.max_lun = MaxLun::Gone;
    let mut d = Disk::new(fake, INTERFACE);
    assert_eq!(d.start(), Err(Error::Removed));
    assert_eq!(d.check(), Err(Error::Removed));
}

#[test]
fn the_unit_attention_and_the_spin_up_of_the_start() {
    let mut fake = Fake::one(512, 8);
    fake.attention.extend([0x29, 0x28]);
    fake.not_ready = 20;
    let before = fake.clock;
    let mut d = started(fake);
    assert!(d.pipe().clock - before >= 20 * READY_PAUSE_NS);
    reads(&mut d, 0, 1);

    let mut fake = Fake::one(512, 8);
    fake.not_ready = u32::MAX;
    let mut d = Disk::new(fake, INTERFACE);
    assert_eq!(d.start(), Err(Error::NoDisk));
    assert_eq!(d.units()[0], Unit::NotReady);
    assert!(d.pipe().clock < 2 * READY_PATIENCE_NS);
}

#[test]
fn sixteen_units_that_never_get_ready_end_within_the_budget() {
    let mut fake = Fake::new((0..16).map(|_| Lun::disk(512, 4)).collect());
    fake.not_ready = u32::MAX;
    let before = fake.clock;
    let mut d = Disk::new(fake, INTERFACE);
    assert!(d.start().is_err());
    assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
}

#[test]
fn a_capacity_one_too_large_is_corrected() {
    let mut fake = Fake::one(512, 8);
    fake.luns[0].too_many = 1;
    let mut d = started(fake);
    assert_eq!(d.info().unwrap().blocks, 8);
    assert!(d.info().unwrap().notes.one_too_many);
    reads(&mut d, 7, 1);
    assert_eq!(fails(&mut d, 8), Error::OutOfRange);
    // A bad last block is not a wrong capacity.
    let mut fake = Fake::one(512, 8);
    fake.fault(opcode::READ_10, Fault::Sense(3, 0x11, 0));
    assert_eq!(started(fake).info().unwrap().blocks, 8);
}

#[test]
fn a_medium_changed_during_the_start_is_not_used() {
    let mut fake = Fake::one(512, 8);
    fake.fault(opcode::READ_10, Fault::Sense(6, 0x28, 0));
    let mut d = Disk::new(fake, INTERFACE);
    assert_eq!(d.start(), Err(Error::NoDisk));
    assert!(d.start().is_ok());
}

#[test]
fn a_capacity_that_needs_sixteen_bytes() {
    let mut fake = Fake::one(4096, 8);
    fake.luns[0].says = Some((1 << 33, 4096));
    let d = started(fake);
    assert_eq!(d.info().unwrap().blocks, (1 << 33) + 1);
    // Without READ CAPACITY (16) such a disk is not used.
    let mut fake = Fake::one(512, 8);
    fake.luns[0].says = Some((u64::from(u32::MAX), 512));
    for _ in 0..TRIES {
        fake.fault(opcode::SERVICE_ACTION_IN_16, Fault::Sense(5, 0x20, 0));
    }
    assert_eq!(Disk::new(fake, INTERFACE).start(), Err(Error::NoDisk));
}

#[test]
fn capacities_that_cannot_be() {
    for says in [(u64::MAX, 512), (1 << 60, 4096), (7, 0), (7, 511), (7, 513), (7, 8192)] {
        let mut fake = Fake::one(512, 8);
        fake.luns[0].says = Some(says);
        let mut d = Disk::new(fake, INTERFACE);
        assert_eq!(d.start(), Err(Error::NoDisk), "{says:?}");
        assert_eq!(d.units()[0], Unit::Unsupported, "{says:?}");
    }
}

#[test]
fn write_protection() {
    let mut fake = Fake::one(512, 8);
    fake.protected = true;
    assert_eq!(started(fake).info().unwrap().protect, Protect::Yes);
    let mut fake = Fake::one(512, 8);
    fake.mode_sense = false;
    let mut d = started(fake);
    assert_eq!(d.info().unwrap().protect, Protect::Unknown);
    reads(&mut d, 0, 8);
}

/// Every fault of one command is recovered from and the read succeeds, with
/// reset recovery where the specification asks for it.
#[test]
fn one_fault_of_a_read_is_recovered() {
    let reset = [
        Fault::CbwStall,
        Fault::CbwShort,
        Fault::CbwHang,
        Fault::DataHang,
        Fault::Babble,
        Fault::CswHang,
        Fault::CswStall(2),
        Fault::CswEmpty(2),
        Fault::CswSignature,
        Fault::CswTag,
        Fault::CswLength(0),
        Fault::CswLength(12),
        Fault::CswStatus(2),
        Fault::CswStatus(3),
        Fault::Residue(513),
        Fault::Residue(u32::MAX),
        Fault::Late,
        Fault::OverCount,
    ];
    let without = [
        Fault::Short(100),
        Fault::DataStall(0),
        Fault::DataStall(100),
        Fault::DataStall(512),
        Fault::DataStallNoResidue(100),
        Fault::ShortNoResidue(100),
        Fault::Residue(1),
        Fault::Residue(512),
        Fault::CswStall(1),
        Fault::CswEmpty(1),
        Fault::Sense(3, 0x11, 0),
        Fault::Sense(2, 4, 1),
        Fault::Sense(1, 0x18, 0),
        Fault::Deferred(3, 0x0c),
        Fault::Deferred(5, 0x21),
    ];
    let all = reset
        .iter()
        .map(|f| (f, true))
        .chain(without.iter().map(|f| (f, false)));
    for (&fault, resets) in all {
        let mut d = disk();
        clear(&mut d);
        d.pipe().fault(opcode::READ_10, fault);
        reads(&mut d, 3, 1);
        let recovery = &d.pipe().recovery;
        if resets {
            let at = recovery
                .iter()
                .position(|r| *r == 0)
                .unwrap_or_else(|| panic!("{fault:?}"));
            assert_eq!(recovery[at..at + 3], [0, 1, 2], "{fault:?}");
        } else {
            assert!(!recovery.contains(&0), "{fault:?} {recovery:?}");
        }
        reads(&mut d, 0, 64);
    }
}

#[test]
fn a_read_that_keeps_failing_is_tried_three_times() {
    for (fault, error) in [
        (Fault::Short(100), Error::Short),
        (Fault::DataStall(100), Error::Short),
        (Fault::CswTag, Error::Transport),
        (Fault::Sense(3, 0x11, 0), Error::Medium(3)),
        (
            Fault::Sense(4, 0, 0),
            Error::Command(Sense {
                key: 4,
                ..Sense::default()
            }),
        ),
    ] {
        let mut d = disk();
        clear(&mut d);
        for _ in 0..5 {
            d.pipe().fault(opcode::READ_10, fault);
        }
        assert_eq!(fails(&mut d, 3), error, "{fault:?}");
        // Only the medium's own word is one that the data is damaged.
        assert_eq!(error.unread(), matches!(fault, Fault::Sense(3, ..)), "{fault:?}");
        assert_eq!(count(&mut d, opcode::READ_10), 3, "{fault:?}");
        d.pipe().faults.clear();
        reads(&mut d, 3, 1);
    }
}

#[test]
fn a_read_that_cannot_help_is_tried_once() {
    for (fault, error) in [
        (Fault::Sense(5, 0x21, 0), Error::OutOfRange),
        (
            Fault::Sense(5, 0x24, 0),
            Error::Command(Sense {
                key: 5,
                asc: 0x24,
                ..Sense::default()
            }),
        ),
    ] {
        let mut d = disk();
        clear(&mut d);
        d.pipe().fault(opcode::READ_10, fault);
        assert_eq!(fails(&mut d, 3), error);
        assert_eq!(count(&mut d, opcode::READ_10), 1);
    }
}

#[test]
fn a_later_part_that_fails_leaves_no_part_of_the_read() {
    let mut fake = Fake::one(512, 64);
    fake.max = 4096;
    let mut d = started(fake);
    d.pipe().fault(opcode::READ_10, Fault::Short(4096));
    for _ in 0..3 {
        d.pipe().fault(opcode::READ_10, Fault::Sense(3, 0x11, 0));
    }
    let mut buffer = vec![0xaa; 16 * 512];
    assert_eq!(d.read(0, &mut buffer), Err(Error::Medium(8)));
    assert!(buffer.iter().all(|b| *b == 0));
}

#[test]
fn two_commands_not_answered_end_the_disk() {
    let mut d = disk();
    d.pipe().fault(opcode::READ_10, Fault::DataHang);
    d.pipe().fault(opcode::READ_10, Fault::CswHang);
    let before = d.pipe().clock;
    assert_eq!(fails(&mut d, 0), Error::Failed);
    assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
    clear(&mut d);
    assert_eq!(fails(&mut d, 0), Error::Failed);
    assert_eq!(d.check(), Err(Error::Failed));
    assert!(d.info().is_none() && d.pipe().ran.is_empty());
    assert!(d.start().is_ok());
    reads(&mut d, 0, 1);
}

#[test]
fn time_outs_apart_do_not_end_the_disk() {
    let mut d = disk();
    for block in 0..4 {
        d.pipe().fault(opcode::READ_10, Fault::DataHang);
        reads(&mut d, block, 1);
    }
}

#[test]
fn a_reset_that_fails_ends_the_disk() {
    let mut d = disk();
    d.pipe().reset_fails = true;
    d.pipe().fault(opcode::READ_10, Fault::CswTag);
    clear(&mut d);
    assert_eq!(fails(&mut d, 0), Error::Failed);
    assert_eq!(d.pipe().recovery, [0, 1, 2, 0, 1, 2], "the next command decides");
    assert_eq!(fails(&mut d, 0), Error::Failed);
}

/// A recovery that takes all the time left is not followed by a pause.
#[test]
fn a_slow_recovery_ends_within_the_budget() {
    for slow in (1000..12_000).step_by(25) {
        let mut fake = Fake::one(512, 8);
        fake.slow = slow * 1_000_000;
        for _ in 0..20 {
            fake.fault(opcode::TEST_UNIT_READY, Fault::CswTag);
        }
        let mut d = Disk::new(fake, INTERFACE);
        let before = d.pipe().clock;
        let _ = d.start();
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS, "{slow}");
    }
}

#[test]
fn a_call_ends_within_its_budget() {
    let mut fake = Fake::one(512, 320);
    fake.max = 4096;
    let mut d = started(fake);
    // Every part answers only after one time-out.
    for _ in 0..40 {
        d.pipe().fault(opcode::READ_10, Fault::DataHang);
        d.pipe().fault(opcode::READ_10, Fault::Short(4096));
    }
    let before = d.pipe().clock;
    let mut buffer = vec![0; 320 * 512];
    assert_eq!(d.read(0, &mut buffer), Err(Error::TimedOut));
    assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
    d.pipe().faults.clear();
    reads(&mut d, 0, 1);
}

fn ended(d: &mut Disk<Fake>, error: Error) {
    clear(d);
    assert_eq!(fails(d, 0), error);
    assert_eq!(d.check(), Err(error));
    assert!(d.info().is_none());
    assert!(d.pipe().ran.is_empty(), "sent after the end");
}

#[test]
fn removal_ends_the_disk() {
    for fault in [Fault::GoneAtData, Fault::GoneAtStatus] {
        let mut d = disk();
        d.pipe().fault(opcode::READ_10, fault);
        assert_eq!(fails(&mut d, 0), Error::Removed);
        assert_eq!(d.pipe().after_gone, 0, "nothing follows a removal");
        d.pipe().gone = false;
        ended(&mut d, Error::Removed);
    }
}

#[test]
fn a_changed_or_missing_medium_ends_the_disk() {
    for code in [0x28, 0x29, 0x2a] {
        let mut d = disk();
        d.pipe().attention.push_back(code);
        assert_eq!(fails(&mut d, 0), Error::Changed, "{code:#x}");
        ended(&mut d, Error::Changed);
        assert!(d.start().is_ok());
        reads(&mut d, 0, 1);
    }
    let mut d = disk();
    d.pipe().luns[0].medium = None;
    assert_eq!(d.check(), Err(Error::NoMedium));
    ended(&mut d, Error::NoMedium);
    let mut d = disk();
    d.pipe().attention.push_back(0x28);
    assert_eq!(d.check(), Err(Error::Changed));
}

#[test]
#[cfg(not(feature = "strict-attention"))]
fn the_reset_this_driver_asked_for_may_be_told_once() {
    let mut d = disk();
    d.pipe().reset_attention = true;
    d.pipe().fault(opcode::READ_10, Fault::CswTag);
    reads(&mut d, 0, 1);
    reads(&mut d, 1, 1);
    // Later it is the device's own.
    d.pipe().attention.push_back(0x29);
    assert_eq!(fails(&mut d, 0), Error::Changed);
    // And a changed medium is not the reset.
    let mut d = disk();
    d.pipe().fault(opcode::READ_10, Fault::CswTag);
    d.pipe().fault(opcode::READ_10, Fault::Sense(6, 0x28, 0));
    assert_eq!(fails(&mut d, 0), Error::Changed);
}

/// The Pearl write build (`strict-attention`): the reset this driver asked for is not passed once; its attention ends the disk like any other, so a
/// medium changed in a reader that does not re-enumerate cannot come back under the same pin. Run by name in CI (`ci-parts.py`).
#[cfg(feature = "strict-attention")]
#[test]
fn in_the_strict_build_the_reset_this_driver_asked_for_ends_the_disk_too() {
    let mut d = disk();
    d.pipe().reset_attention = true;
    d.pipe().fault(opcode::READ_10, Fault::CswTag);
    assert_eq!(fails(&mut d, 0), Error::Changed);
    // And what follows stays ended.
    assert!(d.info().is_none());
}

#[test]
fn tags_differ() {
    let mut d = disk();
    reads(&mut d, 0, 1);
    reads(&mut d, 0, 1);
    let tags = &d.pipe().tags;
    assert!(tags.windows(2).all(|w| w[0] != w[1]), "{tags:?}");
}

#[cfg(not(feature = "write"))]
#[test]
fn this_build_sends_no_command_that_changes_the_medium() {
    let mut d = disk();
    let before: Vec<u8> = d.pipe().medium(0).to_vec();
    reads(&mut d, 0, 64);
    let _ = d.check();
    for op in &d.pipe().ran {
        assert!(
            [0x00, 0x03, 0x12, 0x1a, 0x1b, 0x25, 0x28, 0x88, 0x9e].contains(op),
            "{op:#x}"
        );
    }
    assert_eq!(d.pipe().medium(0), before);
}

/// Any faults in any order: every answer is right or an error, nothing
/// panics, and no call outlasts its budget.
#[test]
fn faults_in_any_order() {
    let faults = [
        Fault::CbwStall,
        Fault::CbwHang,
        Fault::Short(7),
        Fault::DataStall(9),
        Fault::DataStallNoResidue(9),
        Fault::Residue(3),
        Fault::DataHang,
        Fault::Babble,
        Fault::CswHang,
        Fault::CswStall(1),
        Fault::CswStall(2),
        Fault::CswEmpty(1),
        Fault::CswTag,
        Fault::CswStatus(2),
        Fault::Sense(3, 0, 0),
        Fault::Sense(6, 0x29, 0),
        Fault::Sense(6, 0x28, 0),
        Fault::Sense(2, 0x3a, 0),
    ];
    let ops = [
        opcode::INQUIRY,
        opcode::TEST_UNIT_READY,
        opcode::READ_CAPACITY_10,
        opcode::MODE_SENSE_6,
        opcode::READ_10,
        opcode::REQUEST_SENSE,
    ];
    let mut state = 1u64;
    let mut random = |limit: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 16) as usize % limit
    };
    for _ in 0..3000 {
        let mut fake = Fake::one(512, 16);
        fake.max = 4096;
        for _ in 0..random(8) {
            fake.fault(ops[random(ops.len())], faults[random(faults.len())]);
        }
        let mut d = Disk::new(fake, INTERFACE);
        let before = d.pipe().clock;
        let started = d.start();
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
        if started.is_err() {
            continue;
        }
        for _ in 0..3 {
            let before = d.pipe().clock;
            let mut buffer = vec![0xaa; 16 * 512];
            let n = d.info().map_or(0, |i| i.blocks.min(16)) as usize;
            match d.read(0, &mut buffer[..n * 512]) {
                Ok(()) => assert_eq!(buffer[..n * 512], d.pipe().medium(0)[..n * 512]),
                Err(_) => assert!(buffer[..n * 512].iter().all(|b| *b == 0)),
            }
            assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
        }
    }
}

#[test]
fn a_wrong_residue_does_not_refuse_an_ordinary_stick() {
    for (all, inn) in [
        (Some(1), None),
        (Some(512), None),
        (None, Some(u32::MAX)),
        (None, Some(1)),
    ] {
        let mut fake = Fake::one(512, 8);
        (fake.residue_all, fake.residue_in) = (all, inn);
        let mut d = started(fake);
        assert!(d.info().unwrap().notes.wrong_residue, "{all:?} {inn:?}");
        assert_eq!(d.info().unwrap().blocks, 8);
        assert_eq!(d.info().unwrap().protect, Protect::No);
        reads(&mut d, 0, 8);
        assert!(d.pipe().recovery.is_empty());
        // A short transfer is still short.
        d.pipe().fault(opcode::READ_10, Fault::ShortNoResidue(100));
        reads(&mut d, 0, 1);
        for _ in 0..3 {
            d.pipe().fault(opcode::READ_10, Fault::Short(100));
        }
        assert_eq!(fails(&mut d, 0), Error::Short);
    }
    // Nor is a short one excused: a residue past the transfer stays wrong.
    let mut fake = Fake::one(512, 8);
    fake.residue_all = Some(u32::MAX);
    let mut d = started(fake);
    d.pipe().fault(opcode::READ_10, Fault::Short(100));
    reads(&mut d, 0, 1);
    assert!(d.pipe().recovery.contains(&0));
    // A stick whose capacity came with none is held to its residue.
    let mut d = disk();
    d.pipe().residue_in = Some(512);
    assert_eq!(fails(&mut d, 0), Error::Short);
}

#[test]
fn any_failure_of_the_unit_count_is_one_unit() {
    for error in [PipeError::Timeout, PipeError::Transaction, PipeError::Babble] {
        let mut fake = Fake::one(512, 8);
        fake.max_lun = MaxLun::Fails(error);
        assert!(started(fake).info().unwrap().notes.no_max_lun, "{error:?}");
    }
}

#[test]
fn a_last_block_that_fails_once_is_still_there() {
    for fault in [
        Fault::CswTag,
        Fault::DataHang,
        Fault::Sense(0xb, 0, 0),
        Fault::Sense(4, 0, 0),
        Fault::Sense(3, 0x11, 0),
        Fault::Sense(2, 4, 1),
        Fault::Short(100),
        Fault::Deferred(5, 0x21),
    ] {
        let mut fake = Fake::one(512, 8);
        fake.fault(opcode::READ_10, fault);
        assert_eq!(started(fake).info().unwrap().blocks, 8, "{fault:?}");
    }
}

/// "Out of range" is believed only as the first answer.
#[test]
fn a_last_block_out_of_range_after_another_failure_is_tried_again() {
    let mut fake = Fake::one(512, 8);
    fake.fault(opcode::READ_10, Fault::CswTag);
    fake.fault(opcode::READ_10, Fault::Sense(5, 0x21, 0));
    assert_eq!(started(fake).info().unwrap().blocks, 8);
}

#[test]
fn a_last_block_that_fails_every_time_is_not_there() {
    for fault in [Fault::CswTag, Fault::DataHang, Fault::Short(100)] {
        let mut fake = Fake::one(512, 8);
        for _ in 0..TRIES {
            fake.fault(opcode::READ_10, fault);
        }
        let d = started(fake);
        assert_eq!(d.info().unwrap().blocks, 7, "{fault:?}");
    }
}

#[test]
fn a_stalled_reset_that_is_obeyed() {
    let mut d = disk();
    d.pipe().reset_stalls = true;
    for block in 0..3 {
        d.pipe().fault(opcode::READ_10, Fault::CswTag);
        reads(&mut d, block, 1);
    }
}

#[test]
fn a_clock_that_jumps_does_not_end_the_disk() {
    let mut d = disk();
    d.pipe().jump = 60_000_000_000;
    let _ = d.read(0, &mut [0; 512]);
    reads(&mut d, 0, 1);
}

#[test]
fn a_running_disk_that_spins_up_is_waited_for() {
    let mut d = disk();
    for _ in 0..20 {
        d.pipe().fault(opcode::READ_10, Fault::Sense(2, 4, 1));
    }
    let before = d.pipe().clock;
    reads(&mut d, 0, 1);
    assert!(d.pipe().clock - before >= 20 * READY_PAUSE_NS);
    d.pipe().not_ready = 20;
    assert_eq!(d.check(), Ok(()));
    d.pipe().not_ready = u32::MAX;
    let before = d.pipe().clock;
    assert!(d.check().is_err());
    let took = d.pipe().clock - before;
    assert!(
        (READY_PATIENCE_NS - READY_PAUSE_NS..2 * READY_PATIENCE_NS).contains(&took),
        "{took}"
    );
}

#[test]
fn a_stopped_unit_is_started() {
    let mut fake = Fake::one(512, 8);
    fake.stopped = true;
    let mut d = started(fake);
    assert_eq!(count(&mut d, opcode::START_STOP_UNIT), 1);
    reads(&mut d, 0, 8);
    // A running disk does not start it again.
    d.pipe().stopped = true;
    assert!(d.check().is_err());
    assert_eq!(count(&mut d, opcode::START_STOP_UNIT), 1);
}

#[test]
fn a_unit_that_hangs_or_fails_does_not_keep_the_next_from_being_tried() {
    for (fault, times) in [(Fault::DataHang, 2), (Fault::CswTag, 3), (Fault::Sense(4, 0, 0), 3)] {
        let mut fake = Fake::new(vec![Lun::disk(512, 4), Lun::disk(512, 8)]);
        for _ in 0..times {
            fake.fault(opcode::INQUIRY, fault);
        }
        let mut d = Disk::new(fake, INTERFACE);
        let before = d.pipe().clock;
        assert_eq!(d.start().map(|i| i.lun), Ok(1), "{fault:?}");
        assert_eq!(d.units()[0], Unit::Broken);
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
        let mut buffer = [0; 8 * 512];
        d.read(0, &mut buffer).unwrap();
        assert_eq!(buffer[..], d.pipe().view(1));
    }
    // A single unit whose transport cannot be recovered fails the start.
    let mut fake = Fake::one(512, 8);
    fake.reset_fails = true;
    fake.fault(opcode::INQUIRY, Fault::CswTag);
    assert_eq!(Disk::new(fake, INTERFACE).start(), Err(Error::Failed));
}

/// Sixteen units that are slow to be ready share the time, and the last, a
/// good one, is reached.
#[test]
fn every_slot_of_a_reader_is_reached() {
    let mut luns: Vec<Lun> = (0..15).map(|_| Lun::disk(512, 4)).collect();
    for l in &mut luns {
        l.busy = true;
    }
    luns.push(Lun::disk(512, 8));
    let mut d = Disk::new(Fake::new(luns), INTERFACE);
    let before = d.pipe().clock;
    assert_eq!(d.start().map(|i| i.lun), Ok(15), "{:?}", d.units());
    assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
}

#[test]
fn unit_attentions_are_not_tries_of_the_start() {
    let mut fake = Fake::one(512, 8);
    fake.attention.extend([0x29, 0x28, 0x29, 0x28, 0x3f]);
    assert_eq!(started(fake).info().unwrap().blocks, 8);
    for (n, ok) in [(3, true), (ATTENTIONS, true), (ATTENTIONS + TRIES, false)] {
        let mut fake = Fake::one(512, 8);
        for _ in 0..n {
            fake.fault(opcode::READ_CAPACITY_10, Fault::Sense(6, 0x29, 0));
        }
        assert_eq!(Disk::new(fake, INTERFACE).start().is_ok(), ok, "{n}");
    }
}

/// A failed command has its sense fetched whatever its residue says: here the
/// one that says the card is another one.
#[test]
fn a_failed_status_with_an_impossible_residue_is_a_failure() {
    let mut d = disk();
    d.pipe().failed_residue = Some(u32::MAX);
    d.pipe().attention.push_back(0x28);
    assert_eq!(fails(&mut d, 0), Error::Changed);
}

#[test]
fn a_last_block_the_medium_has_lost_is_kept() {
    let mut fake = Fake::one(512, 8);
    for _ in 0..TRIES {
        fake.fault(opcode::READ_10, Fault::Sense(3, 0x11, 0));
    }
    let d = started(fake);
    assert_eq!(d.info().unwrap().blocks, 8);
    assert!(!d.info().unwrap().notes.one_too_many);
}

#[test]
fn waiting_to_be_ready_is_counted_not_only_timed() {
    let mut d = disk();
    clear(&mut d);
    d.pipe().frozen_sleep = true;
    for _ in 0..1000 {
        d.pipe().fault(opcode::READ_10, Fault::Sense(2, 4, 1));
    }
    d.read(0, &mut [0; 512]).unwrap_err();
    assert!(count(&mut d, opcode::READ_10) <= 200 + TRIES as usize);
}

#[cfg(feature = "write")]
mod writes {
    use super::*;

    fn pattern(blocks: usize) -> Vec<u8> {
        (0..blocks * 512).map(|i| (i % 251) as u8).collect()
    }

    /// The stick has the data, in its cache or on the medium.
    fn written(d: &mut Disk<Fake>, block: usize, data: &[u8]) -> bool {
        d.pipe().view(0)[block * 512..block * 512 + data.len()] == *data
    }

    fn durable(d: &mut Disk<Fake>, block: usize, data: &[u8]) -> bool {
        d.pipe().medium(0)[block * 512..block * 512 + data.len()] == *data
    }

    fn small() -> Disk<Fake> {
        let mut fake = Fake::one(512, 64);
        fake.max = 4096;
        let mut d = started(fake);
        clear(&mut d);
        d
    }

    #[test]
    fn writes_and_flushes() {
        let mut d = small();
        let data = pattern(20);
        d.write(3, &data).unwrap();
        assert!(written(&mut d, 3, &data));
        assert_eq!(count(&mut d, opcode::WRITE_10), 3);
        assert_eq!(d.pipe().cache.len(), 3);
        assert!(!durable(&mut d, 3, &data));
        assert_eq!(d.flush(), Ok(Flushed::Done));
        assert!(durable(&mut d, 3, &data));
        reads(&mut d, 0, 64);
    }

    #[test]
    fn what_is_refused_is_not_sent() {
        let mut d = small();
        let not = |e| {
            Err(WriteError {
                done: 0,
                outcome: Outcome::NotDone,
                error: e,
            })
        };
        assert_eq!(d.write(64, &pattern(1)), not(Error::OutOfRange));
        assert_eq!(d.write(63, &pattern(2)), not(Error::OutOfRange));
        assert_eq!(d.write(0, &[0; 3]), not(Error::BadBuffer));
        assert!(d.pipe().ran.is_empty());
        let mut fake = Fake::one(512, 8);
        fake.protected = true;
        let mut d = started(fake);
        clear(&mut d);
        assert_eq!(d.write(0, &pattern(1)), not(Error::WriteProtected));
        assert!(d.pipe().ran.is_empty());
    }

    #[test]
    fn a_protected_stick_that_did_not_say_refuses_itself() {
        let mut fake = Fake::one(512, 8);
        fake.protected = true;
        fake.mode_sense = false;
        let mut d = started(fake);
        let e = d.write(0, &pattern(1)).unwrap_err();
        assert_eq!((e.outcome, e.error), (Outcome::NotDone, Error::WriteProtected));
    }

    /// A write is sent once, whatever happens, and says what it knows.
    #[test]
    fn a_write_that_fails_is_not_sent_again() {
        use Outcome::{NotDone, Unknown};
        for (fault, outcome) in [
            (Fault::CbwStall, NotDone),
            (Fault::CbwShort, NotDone),
            (Fault::CbwHang, NotDone),
            (Fault::DataHang, Unknown),
            (Fault::DataStall(100), Unknown),
            (Fault::DataStallNoResidue(100), Unknown),
            (Fault::Short(100), Unknown),
            (Fault::ShortNoResidue(100), Unknown),
            (Fault::Residue(1), Unknown),
            (Fault::Residue(u32::MAX), Unknown),
            (Fault::CswHang, Unknown),
            (Fault::CswStall(2), Unknown),
            (Fault::CswTag, Unknown),
            (Fault::CswSignature, Unknown),
            (Fault::CswStatus(1), Unknown),
            (Fault::CswStatus(2), Unknown),
            (Fault::Partial(100, 3, 0x0c), Unknown),
            (Fault::Partial(100, 2, 0x3a), Unknown),
            (Fault::Sense(3, 0x0c, 0), Unknown),
            (Fault::Sense(5, 0x21, 0), NotDone),
            (Fault::Sense(7, 0x27, 0), NotDone),
            (Fault::Sense(6, 0x28, 0), NotDone),
            (Fault::GoneAtData, Unknown),
            (Fault::GoneAtStatus, Unknown),
        ] {
            let mut d = small();
            let data = pattern(24);
            // The second of three commands.
            d.pipe().fault(opcode::WRITE_10, Fault::CswEmpty(0));
            d.pipe().fault(opcode::WRITE_10, fault);
            let e = d.write(0, &data).unwrap_err();
            assert_eq!((e.done, e.outcome), (8, outcome), "{fault:?} {:?}", e.error);
            assert_eq!(count(&mut d, opcode::WRITE_10), 2, "{fault:?}");
            // A stick that was reset may have dropped the first: then it is said.
            assert!(written(&mut d, 0, &data[..4096]) || d.lost_writes(), "{fault:?}");
        }
    }

    #[test]
    fn a_write_with_the_medium_gone_or_changed_ends_the_disk() {
        for (fault, error) in [
            (Fault::GoneAtData, Error::Removed),
            (Fault::Sense(6, 0x28, 0), Error::Changed),
            (Fault::Sense(2, 0x3a, 0), Error::NoMedium),
        ] {
            let mut d = small();
            d.pipe().fault(opcode::WRITE_10, fault);
            assert_eq!(d.write(0, &pattern(1)).unwrap_err().error, error);
            clear(&mut d);
            let e = d.write(0, &pattern(1)).unwrap_err();
            assert_eq!((e.outcome, e.error), (Outcome::NotDone, error));
            assert_eq!(d.flush(), Err(error));
            assert!(d.pipe().ran.is_empty());
        }
    }

    #[test]
    fn a_card_exchanged_under_a_writing_disk_gets_no_write() {
        // Before the first write, after writes, and after a flush: the card
        // that comes in is told by the unit attention, and nothing of the
        // disk that was started on the old one reaches it.
        for before in 0..3 {
            let mut d = small();
            if before >= 1 {
                d.write(0, &pattern(1)).unwrap();
            }
            if before == 2 {
                assert_eq!(d.flush(), Ok(Flushed::Done));
            }
            d.pipe().luns[0] = Lun::disk(512, 64);
            // The old card left with what it had not stored.
            d.pipe().cache.clear();
            d.pipe().attention.push_back(0x28);
            let new = d.pipe().view(0).to_vec();
            let e = d.write(5, &pattern(2)).unwrap_err();
            assert_eq!((e.done, e.outcome, e.error), (0, Outcome::NotDone, Error::Changed), "{before}");
            assert_eq!(d.lost_writes(), before == 1);
            clear(&mut d);
            assert_eq!(d.write(5, &pattern(2)).unwrap_err().error, Error::Changed);
            assert!(d.flush().is_err());
            assert!(d.info().is_none(), "the sessions of this disk end");
            assert!(d.pipe().ran.is_empty(), "sent to the new card");
            assert_eq!(d.pipe().view(0), &new[..], "{before}");
            assert_eq!(d.pipe().medium(0), &new[..], "{before}");
        }
    }

    #[test]
    fn a_reset_of_the_device_with_writes_waiting_ends_the_disk() {
        let mut d = small();
        d.pipe().reset_attention = true;
        d.write(0, &pattern(1)).unwrap();
        d.pipe().fault(opcode::READ_10, Fault::CswTag);
        assert_eq!(fails(&mut d, 0), Error::Changed);
        assert!(d.lost_writes());
        // After a flush there is nothing to lose.
        let mut d = small();
        d.pipe().reset_attention = true;
        d.write(0, &pattern(1)).unwrap();
        assert_eq!(d.flush(), Ok(Flushed::Done));
        d.pipe().fault(opcode::READ_10, Fault::CswTag);
        reads(&mut d, 0, 1);
    }

    #[test]
    fn a_reset_of_the_device_after_an_unknown_write_ends_the_disk() {
        let mut d = small();
        d.pipe().reset_attention = true;
        d.pipe().fault(opcode::WRITE_10, Fault::CswTag);
        assert_eq!(d.write(0, &pattern(1)).unwrap_err().outcome, Outcome::Unknown);
        assert_eq!(d.flush(), Err(Error::WritesLost));
    }

    #[test]
    fn synchronize_cache_is_asked_before_the_first_write_not_at_the_start() {
        let mut d = disk();
        assert_eq!(count(&mut d, opcode::SYNCHRONIZE_CACHE_10), 0);
        assert_eq!(d.info().unwrap().flush, None);
        d.write(0, &pattern(1)).unwrap();
        d.write(1, &pattern(1)).unwrap();
        assert_eq!(count(&mut d, opcode::SYNCHRONIZE_CACHE_10), 1);
        assert_eq!(d.info().unwrap().flush, Some(true));
    }

    #[test]
    fn a_stick_without_synchronize_cache_says_so() {
        let mut fake = Fake::one(512, 8);
        fake.synchronize = false;
        let mut d = started(fake);
        d.write(0, &pattern(1)).unwrap();
        assert_eq!(d.info().unwrap().flush, Some(false));
        clear(&mut d);
        assert_eq!(d.flush(), Ok(Flushed::Unsupported));
        assert!(d.pipe().ran.is_empty());
        // A flush before any write asks itself.
        let mut d = small();
        d.pipe().synchronize = false;
        assert_eq!(d.flush(), Ok(Flushed::Unsupported));
        assert_eq!(d.info().unwrap().flush, Some(false));
    }

    #[test]
    fn a_broken_probe_is_left_to_the_flush() {
        for fault in [
            Fault::CswTag,
            Fault::CswStatus(2),
            Fault::Sense(3, 0, 0),
            Fault::Sense(0, 0, 0),
        ] {
            let mut d = small();
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, fault);
            d.write(0, &pattern(1)).unwrap();
            assert_eq!(d.info().unwrap().flush, None, "{fault:?}");
            // With a write waiting it would be a flush: not asked again.
            d.write(1, &pattern(1)).unwrap();
            assert_eq!(count(&mut d, opcode::SYNCHRONIZE_CACHE_10), 1, "{fault:?}");
            assert_eq!(d.flush(), Ok(Flushed::Done), "{fault:?}");
            assert!(!d.lost_writes());
        }
    }

    /// Sense that never arrived is not sense that names nothing.
    #[test]
    fn a_probe_that_fails_without_sense_ends_the_disk() {
        let mut d = small();
        d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::Sense(3, 0, 0));
        d.pipe().fault(opcode::REQUEST_SENSE, Fault::CswStatus(1));
        assert_eq!(d.write(0, &pattern(1)).unwrap_err().error, Error::Changed);
    }

    #[test]
    fn a_stick_that_does_not_answer_the_probe_has_no_flush() {
        let mut d = small();
        d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::CswHang);
        d.write(0, &pattern(1)).unwrap();
        assert_eq!(d.info().unwrap().flush, Some(false));
        d.write(1, &pattern(1)).unwrap();
        assert_eq!(d.flush(), Ok(Flushed::Unsupported));
        assert!(!d.lost_writes());
        assert_eq!(count(&mut d, opcode::SYNCHRONIZE_CACHE_10), 1);
    }

    /// The first probe was not answered properly, so the next flush is the
    /// flush's own, and its failure is marked.
    #[test]
    fn a_flush_that_fails_after_a_broken_probe_is_marked() {
        for key in [3, 4] {
            let mut d = small();
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::CswTag);
            d.write(0, &pattern(1)).unwrap();
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::Sense(key, 0x0c, 0));
            d.write(1, &pattern(1)).unwrap();
            assert!(d.flush().is_err());
            assert!(!written(&mut d, 0, &pattern(1)), "the fake kept its cache");
            lost(&mut d);
        }
    }

    #[test]
    fn the_mark_is_taken_before_or_after_the_start() {
        for fault in [
            (opcode::SYNCHRONIZE_CACHE_10, Fault::Sense(3, 0x0c, 0)),
            (opcode::SYNCHRONIZE_CACHE_10, Fault::CswHang),
            (opcode::WRITE_10, Fault::Deferred(3, 0x0c)),
            (opcode::WRITE_10, Fault::CswTag),
            (opcode::READ_10, Fault::CswTag),
            (opcode::READ_10, Fault::Sense(6, 0x28, 0)),
        ] {
            for take_first in [true, false] {
                let mut d = small();
                d.write(0, &pattern(1)).unwrap();
                d.pipe().fault(fault.0, fault.1);
                match fault.0 {
                    opcode::WRITE_10 => assert!(d.write(1, &pattern(1)).is_err()),
                    opcode::READ_10 => drop(d.read(0, &mut [0; 512])),
                    _ => assert!(d.flush().is_err()),
                }
                if take_first {
                    assert!(d.take_lost_writes(), "{fault:?}");
                    d.start().unwrap();
                } else {
                    d.start().unwrap();
                    assert!(d.take_lost_writes(), "{fault:?}");
                }
                assert!(!d.lost_writes(), "{fault:?} {take_first}");
                d.write(0, &pattern(1)).unwrap();
                assert_eq!(d.flush(), Ok(Flushed::Done), "{fault:?} {take_first}");
            }
        }
    }

    /// Nothing says such a stick has kept anything: the start says so, and the
    /// mark is taken after it.
    #[test]
    fn a_stick_without_flush_is_marked_by_every_start_after_a_write() {
        let mut d = small();
        d.pipe().synchronize = false;
        d.write(0, &pattern(1)).unwrap();
        assert!(!d.take_lost_writes());
        d.start().unwrap();
        assert!(d.take_lost_writes());
        assert_eq!(d.flush(), Ok(Flushed::Unsupported));
        // A loss: either order.
        for take_first in [true, false] {
            d.write(0, &pattern(1)).unwrap();
            d.pipe().fault(opcode::READ_10, Fault::CswTag);
            d.read(0, &mut [0; 512]).unwrap();
            if take_first {
                assert!(d.take_lost_writes());
                d.start().unwrap();
            } else {
                d.start().unwrap();
                assert!(d.take_lost_writes());
            }
            assert!(!d.lost_writes());
        }
    }

    #[test]
    fn a_write_to_a_sleeping_disk_is_sent_when_it_wakes() {
        let mut d = small();
        for _ in 0..3 {
            d.pipe().fault(opcode::WRITE_10, Fault::Sense(2, 4, 1));
        }
        d.write(0, &pattern(1)).unwrap();
        assert_eq!(count(&mut d, opcode::WRITE_10), 4);
        assert_eq!(d.flush(), Ok(Flushed::Done));
        assert!(durable(&mut d, 0, &pattern(1)));
        // One that does not wake: nothing was written, and nothing is marked.
        let mut d = small();
        for _ in 0..1000 {
            d.pipe().fault(opcode::WRITE_10, Fault::Sense(2, 4, 1));
        }
        let e = d.write(0, &pattern(1)).unwrap_err();
        assert_eq!(e.outcome, Outcome::NotDone);
        d.start().unwrap();
        assert!(!d.lost_writes());
    }

    /// Once data has been taken, it is not known what became of it.
    #[test]
    fn a_write_that_took_data_is_not_sent_again_to_a_sleeping_disk() {
        let mut d = small();
        d.pipe().fault(opcode::WRITE_10, Fault::Asleep(512));
        let e = d.write(0, &pattern(2)).unwrap_err();
        assert_eq!(e.outcome, Outcome::Unknown);
        assert_eq!(count(&mut d, opcode::WRITE_10), 1);
    }

    /// The mark, then: no `Done` until it is taken and the disk started again.
    fn lost(d: &mut Disk<Fake>) {
        assert!(d.lost_writes());
        assert!(d.flush().is_err());
        assert!(d.start().is_ok());
        assert!(d.lost_writes(), "a start forgot");
        assert_eq!(d.flush(), Err(Error::WritesLost));
        assert!(d.take_lost_writes());
        assert!(!d.lost_writes());
        d.write(0, &pattern(1)).unwrap();
        assert_eq!(d.flush(), Ok(Flushed::Done));
        assert!(durable(d, 0, &pattern(1)));
    }

    #[test]
    fn a_failed_flush_is_an_error_at_once_and_stays_one() {
        for fault in [
            Fault::Sense(3, 0x0c, 0),
            Fault::Sense(4, 0x44, 0),
            Fault::Sense(0xb, 0, 0),
            Fault::Deferred(3, 0x0c),
            Fault::Deferred(2, 4),
            Fault::Deferred(5, 0x20),
            Fault::CswHang,
            Fault::CswTag,
            Fault::CswStatus(2),
            Fault::Late,
        ] {
            let mut d = small();
            d.write(0, &pattern(1)).unwrap();
            clear(&mut d);
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, fault);
            assert!(d.flush().is_err(), "{fault:?}");
            assert_eq!(count(&mut d, opcode::SYNCHRONIZE_CACHE_10), 1, "{fault:?}");
            assert_eq!(d.flush(), Err(Error::WritesLost), "{fault:?}");
            lost(&mut d);
        }
    }

    #[test]
    fn a_flush_of_a_stick_not_ready_is_asked_again() {
        let mut d = small();
        d.write(0, &pattern(1)).unwrap();
        clear(&mut d);
        for _ in 0..20 {
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::Sense(2, 4, 1));
        }
        assert_eq!(d.flush(), Ok(Flushed::Done));
        assert!(durable(&mut d, 0, &pattern(1)));
        for _ in 0..3 {
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::Sense(2, 0, 0));
        }
        assert!(d.flush().is_err());
        assert!(!d.lost_writes(), "nothing says they are gone");
    }

    #[test]
    fn status_without_sense_ends_the_disk() {
        for sense in [Fault::CswTag, Fault::Short(0), Fault::CswHang, Fault::CswStatus(1)] {
            for code in [0x28, 0x29] {
                let mut d = small();
                d.write(0, &pattern(1)).unwrap();
                d.pipe().attention.push_back(code);
                d.pipe().fault(opcode::REQUEST_SENSE, sense);
                let e = d.write(1, &pattern(1)).unwrap_err();
                assert!(matches!(e.error, Error::Changed | Error::Failed), "{sense:?} {e:?}");
                assert_eq!(d.write(1, &pattern(1)).unwrap_err().outcome, Outcome::NotDone);
                assert!(d.flush().is_err());
                lost(&mut d);
            }
        }
        // Sense that says nothing is the same.
        let mut d = small();
        d.pipe().fault(opcode::READ_10, Fault::Sense(0, 0, 0));
        assert_eq!(fails(&mut d, 0), Error::Changed);
    }

    #[test]
    fn a_device_that_leaves_during_sense_leaves_the_write_unknown() {
        let mut d = small();
        d.pipe().fault(opcode::WRITE_10, Fault::Sense(3, 0x0c, 0));
        d.pipe().fault(opcode::REQUEST_SENSE, Fault::GoneAtData);
        let e = d.write(0, &pattern(1)).unwrap_err();
        assert_eq!((e.outcome, e.error), (Outcome::Unknown, Error::Removed));
        assert!(d.lost_writes());
    }

    /// A deferred error is of an earlier write: waiting writes are lost, and
    /// the command that was told is not known to be untouched.
    #[test]
    fn a_deferred_error() {
        let mut d = small();
        d.write(0, &pattern(1)).unwrap();
        d.pipe().fault(opcode::READ_10, Fault::Deferred(3, 0x0c));
        reads(&mut d, 4, 1);
        lost(&mut d);
        for key in [3, 5, 6, 7] {
            let mut d = small();
            d.write(0, &pattern(1)).unwrap();
            d.pipe().fault(opcode::WRITE_10, Fault::Deferred(key, 0x0c));
            let e = d.write(1, &pattern(1)).unwrap_err();
            assert_eq!(e.outcome, Outcome::Unknown, "key {key}");
            assert!(!matches!(e.error, Error::Medium(_) | Error::WriteProtected), "{e:?}");
            assert!(d.lost_writes(), "key {key}");
        }
    }

    #[test]
    fn a_hang_or_a_broken_transport_with_writes_waiting_loses_them() {
        for fault in [
            Fault::DataHang,
            Fault::CswHang,
            Fault::CswTag,
            Fault::Babble,
            Fault::Late,
        ] {
            let mut d = small();
            d.write(0, &pattern(1)).unwrap();
            d.pipe().fault(opcode::READ_10, fault);
            reads(&mut d, 4, 1);
            assert_eq!(d.flush(), Err(Error::WritesLost), "{fault:?}");
            lost(&mut d);
        }
        // A write that ends unknown, with nothing else waiting.
        let mut d = small();
        d.pipe().fault(opcode::WRITE_10, Fault::CswHang);
        assert_eq!(d.write(0, &pattern(1)).unwrap_err().outcome, Outcome::Unknown);
        lost(&mut d);
        // With nothing waiting nothing is lost.
        let mut d = small();
        d.pipe().fault(opcode::READ_10, Fault::CswTag);
        reads(&mut d, 4, 1);
        d.write(0, &pattern(1)).unwrap();
        assert_eq!(d.flush(), Ok(Flushed::Done));
        assert!(!d.lost_writes());
    }

    #[test]
    fn a_start_with_writes_waiting_marks_them_lost() {
        let mut d = small();
        d.write(0, &pattern(1)).unwrap();
        d.pipe().attention.push_back(0x29);
        assert!(d.start().is_ok());
        assert_eq!(d.flush(), Err(Error::WritesLost));
        // The mark was made at the start, so taking it is enough.
        assert!(d.take_lost_writes());
        assert_eq!(d.flush(), Ok(Flushed::Done));
    }

    #[test]
    fn taking_the_mark_does_not_let_the_same_start_say_done() {
        let mut d = small();
        d.write(0, &pattern(1)).unwrap();
        d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::Sense(3, 0x0c, 0));
        assert!(d.flush().is_err());
        assert!(d.take_lost_writes());
        clear(&mut d);
        assert_eq!(d.flush(), Err(Error::WritesLost));
        assert!(d.pipe().ran.is_empty());
    }

    #[test]
    fn a_hung_flush_ends_within_the_budget() {
        let mut d = small();
        d.write(0, &pattern(1)).unwrap();
        d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::CswHang);
        d.pipe().slow = 300_000_000;
        let before = d.pipe().clock;
        assert!(d.flush().is_err());
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
    }

    /// A wrong residue is passed over on reads of a stick known for it, never
    /// on a write.
    #[test]
    fn writes_stay_strict_about_the_residue() {
        for all in [1, 512] {
            let mut fake = Fake::one(512, 8);
            fake.residue_all = Some(all);
            let mut d = started(fake);
            assert!(d.info().unwrap().notes.wrong_residue);
            assert_eq!(d.write(0, &pattern(1)).unwrap_err().outcome, Outcome::Unknown);
        }
    }

    /// Whatever goes wrong, `Done` is true only if every write that was
    /// reported done is on the medium.
    #[test]
    fn done_means_on_the_medium_whatever_goes_wrong() {
        let faults = [
            Fault::CbwStall,
            Fault::CbwHang,
            Fault::DataStall(9),
            Fault::Short(7),
            Fault::DataHang,
            Fault::Babble,
            Fault::CswHang,
            Fault::CswStall(2),
            Fault::CswTag,
            Fault::CswStatus(1),
            Fault::CswStatus(2),
            Fault::Late,
            Fault::Sense(3, 0x0c, 0),
            Fault::Sense(2, 4, 1),
            Fault::Sense(6, 0x29, 0),
            Fault::Sense(5, 0x20, 0),
            Fault::Sense(0, 0, 0),
            Fault::Deferred(3, 0x0c),
            Fault::Deferred(6, 0x29),
        ];
        let ops = [
            opcode::READ_10,
            opcode::WRITE_10,
            opcode::SYNCHRONIZE_CACHE_10,
            opcode::TEST_UNIT_READY,
            opcode::REQUEST_SENSE,
        ];
        let mut state = 7u64;
        let mut random = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 16) as usize % limit
        };
        let mut done = 0;
        for _ in 0..20_000 {
            let mut fake = Fake::one(512, 4);
            fake.reset_attention = random(2) == 0;
            fake.reset_stalls = random(4) == 0;
            let mut d = started(fake);
            // What was reported done since the mark was last taken.
            let mut expect: [Option<u8>; 4] = [None; 4];
            for step in 0..12u8 {
                if random(2) == 0 {
                    d.pipe().faults.clear();
                    d.pipe().fault(ops[random(ops.len())], faults[random(faults.len())]);
                }
                match random(8) {
                    0..3 => {
                        let block = random(4);
                        match d.write(block as u64, &[step; 512]) {
                            Ok(()) => expect[block] = Some(step),
                            Err(_) => expect[block] = None,
                        }
                    }
                    3 | 4 => {
                        if d.flush() == Ok(Flushed::Done) {
                            done += 1;
                            for (block, byte) in expect.iter().enumerate() {
                                if let Some(byte) = byte {
                                    assert_eq!(d.pipe().medium(0)[block * 512], *byte);
                                }
                            }
                        }
                    }
                    5 => {
                        let _ = d.read(0, &mut [0; 512]);
                    }
                    6 => {
                        let _ = d.check();
                    }
                    _ => {
                        if d.start().is_ok() && d.take_lost_writes() {
                            expect = [None; 4];
                        }
                    }
                }
            }
        }
        assert!(done > 1000, "{done}");
    }

    #[test]
    fn a_long_write_stops_before_its_time_runs_out() {
        let mut fake = Fake::one(512, 320);
        fake.max = 4096;
        let mut d = started(fake);
        for _ in 0..3 {
            d.pipe().fault(opcode::WRITE_10, Fault::CswEmpty(0));
        }
        // Time passes outside the disk's own waits.
        d.pipe().slow = 2_000_000_000;
        let before = d.pipe().clock;
        let e = d.write(0, &pattern(320)).unwrap_err();
        assert_eq!((e.outcome, e.error), (Outcome::NotDone, Error::TimedOut));
        assert!(e.done > 0 && e.done < 320);
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
    }

    #[test]
    fn a_large_block_number_is_written_with_sixteen_bytes() {
        assert_eq!(Cdb::write(1 << 32, 1).bytes()[0], opcode::WRITE_16);
        assert_eq!(Cdb::write(5, 1).bytes()[0], opcode::WRITE_10);
    }

    /// A source that gives the whole data, and counts what it was asked for;
    /// from the `fails`th piece on it is gone, having given half of it.
    fn source<'a>(data: &'a [u8], fails: usize, asked: &'a mut usize) -> impl FnMut(usize, &mut [u8]) -> bool + 'a {
        move |at, part| {
            *asked += 1;
            if *asked >= fails {
                let half = part.len() / 2;
                part[..half].copy_from_slice(&data[at..at + half]);
                return false;
            }
            part.copy_from_slice(&data[at..at + part.len()]);
            true
        }
    }

    fn deadline(d: &mut Disk<Fake>, left: u64) -> u64 {
        d.pipe().clock + left
    }

    #[test]
    fn a_write_in_pieces_sends_each_piece_once() {
        let mut d = small();
        let data = pattern(20);
        let (mut asked, mut bounce) = (0, [0; 4096]);
        let by = deadline(&mut d, CALL_BUDGET_NS);
        d.write_from(3, data.len(), &mut bounce, by, source(&data, 99, &mut asked)).unwrap();
        assert_eq!((asked, count(&mut d, opcode::WRITE_10)), (3, 3));
        assert!(written(&mut d, 3, &data));
    }

    /// Nothing of a piece that was not given whole is sent: neither the half
    /// that arrived nor what an earlier piece left in the bounce buffer.
    #[test]
    fn a_source_that_goes_away_sends_nothing_of_that_piece() {
        for fails in 1..=3 {
            let mut d = small();
            let data = pattern(20);
            let (mut asked, mut bounce) = (0, [0xee; 4096]);
            let by = deadline(&mut d, CALL_BUDGET_NS);
            let given = (fails - 1) * 8;
            let got = d.write_from(3, data.len(), &mut bounce, by, source(&data, fails, &mut asked));
            assert_eq!(got, Err(FromError::Source { done: given as u64 }));
            assert_eq!(count(&mut d, opcode::WRITE_10), fails - 1);
            assert_eq!(asked, fails, "the source was asked again");
            assert!(written(&mut d, 3, &data[..given * 512]));
            let rest = (3 + given) * 512;
            let untouched = small().pipe().view(0);
            assert!(d.pipe().view(0)[rest..] == untouched[rest..], "a partly given piece reached the stick");
        }
    }

    #[test]
    fn a_range_that_leaves_the_disk_writes_nothing_of_itself() {
        let mut d = small();
        let data = pattern(20);
        let (mut asked, mut bounce) = (0, [0; 4096]);
        let by = deadline(&mut d, CALL_BUDGET_NS);
        let got = d.write_from(50, data.len(), &mut bounce, by, source(&data, 99, &mut asked));
        let not = WriteError { done: 0, outcome: Outcome::NotDone, error: Error::OutOfRange };
        assert_eq!(got, Err(FromError::Write(not)));
        assert!(d.pipe().ran.is_empty() && asked == 0);
    }

    #[test]
    fn a_failed_piece_ends_the_write_and_nothing_is_repeated() {
        let mut d = small();
        d.pipe().fault(opcode::WRITE_10, Fault::CswEmpty(0));
        d.pipe().fault(opcode::WRITE_10, Fault::Sense(3, 0x0c, 0));
        let data = pattern(20);
        let (mut asked, mut bounce) = (0, [0; 4096]);
        let by = deadline(&mut d, CALL_BUDGET_NS);
        let Err(FromError::Write(e)) = d.write_from(3, data.len(), &mut bounce, by, source(&data, 99, &mut asked)) else {
            panic!("the write passed");
        };
        assert_eq!((e.done, e.outcome, e.error), (8, Outcome::Unknown, Error::Medium(11)));
        assert_eq!((asked, count(&mut d, opcode::WRITE_10)), (2, 2));
    }

    #[test]
    fn a_write_ends_in_its_call_and_sends_nothing_without_the_time() {
        let mut d = small();
        let data = pattern(20);
        let (mut asked, mut bounce) = (0, [0; 4096]);
        let least = COMMAND_PATIENCE_NS + RECOVERY_RESERVE_NS;
        let by = deadline(&mut d, least - 1);
        let Err(FromError::Write(e)) = d.write_from(0, data.len(), &mut bounce, by, source(&data, 99, &mut asked)) else {
            panic!("the write passed");
        };
        assert_eq!((e.done, e.outcome, e.error), (0, Outcome::NotDone, Error::TimedOut));
        assert_eq!(count(&mut d, opcode::WRITE_10), 0);
        // Each transfer takes two seconds: the pieces share one budget.
        let mut d = small();
        let data = pattern(64);
        d.pipe().slow = 2_000_000_000;
        let by = deadline(&mut d, CALL_BUDGET_NS);
        let before = d.pipe().clock;
        let Err(FromError::Write(e)) = d.write_from(0, data.len(), &mut bounce, by, source(&data, 99, &mut asked)) else {
            panic!("the write passed");
        };
        assert_eq!((e.outcome, e.error), (Outcome::NotDone, Error::TimedOut));
        assert!(e.done > 0 && e.done < 64 && e.done % 8 == 0, "{}", e.done);
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
    }
}

/// From the review of the write path: large blocks, and fake sticks with faults
/// taken at random.
#[cfg(feature = "write")]
mod review {
    use super::*;
    use crate::{Flushed, FromError, Outcome, WriteError};
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn a_transport_fault_under_a_write_is_told() {
        for (fault, broke) in [(Fault::CbwStall, true), (Fault::DataHang, true), (Fault::CswTag, true), (Fault::Sense(3, 0xc, 0), false)] {
            let mut d = started(Fake::one(512, 64));
            d.write(0, &[1; 512]).unwrap();
            assert!(!d.write_broke());
            d.pipe().fault(opcode::WRITE_10, fault);
            assert!(d.write(1, &[2; 512]).is_err());
            assert_eq!(d.write_broke(), broke);
            d.start().unwrap();
            assert!(!d.write_broke());
        }
    }

    #[test]
    fn rv_4096_pieces() {
        let mut fake = Fake::one(4096, 64);
        fake.max = 65536;
        let mut d = started(fake);
        let data: Vec<u8> = (0..40 * 4096usize).map(|i| (i * 7 % 253) as u8).collect();
        let mut bounce = vec![0xee; 65536];
        let by = d.pipe().clock + CALL_BUDGET_NS;
        let before = d.pipe().view(0).to_vec();
        d.write_from(24, data.len(), &mut bounce, by, |at, p| { p.copy_from_slice(&data[at..at + p.len()]); true }).unwrap();
        let after = d.pipe().view(0).to_vec();
        assert!(after[24 * 4096..] == data[..] && after[..24 * 4096] == before[..24 * 4096]);
        assert_eq!(count(&mut d, opcode::WRITE_10), 3);
        let r = d.write_from(63, 8192, &mut bounce, by, |_, _| true);
        assert!(matches!(r, Err(FromError::Write(WriteError { outcome: Outcome::NotDone, .. }))));
    }

    #[test]
    fn rv_random() {
        let mut s = 0x1234_5678_9abc_def1u64;
        let mut rnd = move |n: u64| { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 11) % n };
        let (mut done, mut oks) = (0u32, 0u32);
        for _ in 0..60_000 {
            let size = if rnd(2) == 0 { 512usize } else { 4096 };
            let mut fake = Fake::one(size as u32, 48);
            fake.max = 4 * 4096;
            fake.reset_stalls = rnd(4) == 0;
            fake.reset_attention = rnd(3) == 0;
            fake.synchronize = rnd(8) != 0;
            let mut d = started(fake);
            let mut model = d.pipe().view(0).to_vec();
            let mut sure = [true; 48];
            let mut bounce = vec![0; 2 * 4096];
            for step in 0..12u8 {
                if rnd(4) == 0 {
                    let op = [opcode::WRITE_10, opcode::READ_10, opcode::SYNCHRONIZE_CACHE_10, opcode::REQUEST_SENSE][rnd(4) as usize];
                    let n = size * rnd(3) as usize + rnd(2) as usize * 100;
                    let f = [Fault::CbwStall, Fault::CbwHang, Fault::Short(n), Fault::DataStall(n), Fault::DataStallNoResidue(n),
                        Fault::Residue(size as u32), Fault::ShortNoResidue(n), Fault::DataHang, Fault::CswHang, Fault::CswStall(1), Fault::CswStall(2),
                        Fault::CswEmpty(1), Fault::CswTag, Fault::CswStatus(2), Fault::Sense(3, 0xc, 0), Fault::Sense(2, 4, 1), Fault::Sense(5, 0x20, 0),
                        Fault::Sense(6, 0x28, 0), Fault::Sense(6, 0x29, 0), Fault::Sense(0, 0, 0), Fault::Asleep(n), Fault::Partial(n, 3, 0xc),
                        Fault::GoneAtData, Fault::GoneAtStatus, Fault::Deferred(3, 0xc), Fault::Late][rnd(26) as usize];
                    d.pipe().fault(op, f);
                }
                let first = rnd(48) as usize;
                let blocks = 1 + rnd((48 - first).min(9) as u64) as usize;
                match rnd(5) {
                    0 | 1 => {
                        let data = vec![step ^ 0x80 | 1; blocks * size];
                        let by = d.pipe().clock + CALL_BUDGET_NS;
                        let r = d.write_from(first as u64, data.len(), &mut bounce, by, |at, p| { p.copy_from_slice(&data[at..at + p.len()]); true });
                        match r {
                            Ok(()) => {
                                oks += 1;
                                model[first * size..(first + blocks) * size].copy_from_slice(&data);
                                sure[first..first + blocks].fill(true);
                            }
                            Err(_) => sure[first..first + blocks].fill(false),
                        }
                    }
                    2 | 3 => { let mut b = vec![0; blocks * size]; let _ = d.read(first as u64, &mut b); }
                    _ => if d.flush() == Ok(Flushed::Done) {
                        done += 1;
                        let m = d.pipe().medium(0).to_vec();
                        for b in 0..48 { if sure[b] {
                            assert!(m[b * size..(b + 1) * size] == model[b * size..(b + 1) * size], "block {b} is not what was answered OK");
                        } }
                    }
                }
                // A disk that ended takes nothing more.
                if d.info().is_none() { break; }
            }
        }
        // The faults leave enough to have looked at.
        assert!(done > 1000 && oks > 1000, "{done} flushes, {oks} writes");
    }
}
