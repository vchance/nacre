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

/// Reads `blocks` blocks from `block` and compares them with the medium.
fn reads(disk: &mut Disk<Fake>, block: u64, blocks: usize) {
    let size = disk.info().unwrap().block_size as usize;
    let mut buffer = vec![0xaa; blocks * size];
    disk.read(block, &mut buffer).unwrap();
    let at = block as usize * size;
    assert_eq!(buffer, disk.pipe().medium(0)[at..at + buffer.len()]);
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
    assert_eq!(bot::csw(&good, 7, 16), done(false, 16));
    assert_eq!(bot::csw(&good, 7, 15), None, "residue longer than the transfer");
    assert_eq!(bot::csw(&good, 8, 16), None, "tag");
    assert_eq!(bot::csw(&good[..12], 7, 16), None, "short");
    let mut long = good.to_vec();
    long.push(0);
    assert_eq!(bot::csw(&long, 7, 16), None, "long");
    let mut w = good;
    w[3] = 0x43;
    assert_eq!(bot::csw(&w, 7, 16), None, "signature");
    let mut w = good;
    w[12] = 2;
    assert_eq!(bot::csw(&w, 7, 0), Some(bot::Status::Phase), "residue is not looked at");
    w[12] = 3;
    assert_eq!(bot::csw(&w, 7, 16), None, "reserved status");
    w[12] = 0;
    assert_eq!(bot::csw(&w, 7, 16), done(true, 16));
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
    };
    assert_eq!(Sense::parse(&fixed), got);
    assert_eq!(Sense::parse(&[0x72, 6, 0x28, 1]), got);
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
        Fault::Sense(0, 0, 0),
        Fault::Sense(1, 0x18, 0),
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
                asc: 0,
                ascq: 0,
            }),
        ),
    ] {
        let mut d = disk();
        clear(&mut d);
        for _ in 0..5 {
            d.pipe().fault(opcode::READ_10, fault);
        }
        assert_eq!(fails(&mut d, 3), error, "{fault:?}");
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
                ascq: 0,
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
    assert_eq!(d.pipe().recovery, [0, 0], "tried twice");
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
        assert!([0x00, 0x03, 0x12, 0x1a, 0x25, 0x28, 0x88, 0x9e].contains(op), "{op:#x}");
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

#[cfg(feature = "write")]
mod writes {
    use super::*;

    fn pattern(blocks: usize) -> Vec<u8> {
        (0..blocks * 512).map(|i| (i % 251) as u8).collect()
    }

    fn written(d: &mut Disk<Fake>, block: usize, data: &[u8]) -> bool {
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
        assert_eq!(d.pipe().cached, 3);
        assert_eq!(d.flush(), Ok(Flushed::Done));
        assert_eq!(d.pipe().cached, 0);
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
            assert!(written(&mut d, 0, &data[..4096]), "{fault:?}");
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
    fn a_reset_of_the_device_with_writes_waiting_ends_the_disk() {
        let mut d = small();
        d.pipe().reset_attention = true;
        d.write(0, &pattern(1)).unwrap();
        d.pipe().fault(opcode::READ_10, Fault::CswTag);
        assert_eq!(fails(&mut d, 0), Error::Changed);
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
        assert_eq!(d.flush(), Err(Error::Changed));
    }

    #[test]
    fn a_stick_without_synchronize_cache_says_so() {
        let mut fake = Fake::one(512, 8);
        fake.synchronize = false;
        let mut d = started(fake);
        assert!(!d.info().unwrap().flush);
        d.write(0, &pattern(1)).unwrap();
        clear(&mut d);
        assert_eq!(d.flush(), Ok(Flushed::Unsupported));
        assert!(d.pipe().ran.is_empty());
        // One that hangs on it is the same, and is not ended by the question.
        let mut fake = Fake::one(512, 8);
        fake.fault(opcode::SYNCHRONIZE_CACHE_10, Fault::CswHang);
        let mut d = started(fake);
        assert!(!d.info().unwrap().flush);
        d.pipe().fault(opcode::READ_10, Fault::DataHang);
        reads(&mut d, 0, 1);
        // One that only later says so.
        let mut d = small();
        d.pipe().synchronize = false;
        assert_eq!(d.flush(), Ok(Flushed::Unsupported));
        assert!(!d.info().unwrap().flush);
    }

    #[test]
    fn a_flush_that_fails_is_never_done() {
        for fault in [Fault::Sense(3, 0x0c, 0), Fault::CswTag, Fault::CswStatus(2)] {
            let mut d = small();
            d.write(0, &pattern(1)).unwrap();
            for _ in 0..3 {
                d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, fault);
            }
            assert!(d.flush().is_err(), "{fault:?}");
        }
        let mut d = small();
        for _ in 0..3 {
            d.pipe().fault(opcode::SYNCHRONIZE_CACHE_10, Fault::CswHang);
        }
        let before = d.pipe().clock;
        assert_eq!(d.flush(), Err(Error::Failed));
        assert!(d.pipe().clock - before <= CALL_BUDGET_NS);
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
}
