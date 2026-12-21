//! The transport against the fake device, with more than one queue, and the
//! checks every device type shares.

use nacre_virtio::{
    bring_up, check_common, fail, mark_of, max_queue, notify_at, notify_off, offered_features,
    queue_size, queue_vector, virtqueue, Bar, BringUp, Mark, Queue, Reject, Regs, ACCESS_PLATFORM,
    VERSION_1,
};

const GOOD: u64 = VERSION_1 | ACCESS_PLATFORM;

fn queue(size: u16) -> Queue {
    Queue { desc: 0x1000, driver: 0x2000, device: 0x3000, size }
}

fn accept(offered: u64) -> Result<u64, Reject> {
    check_common(Mark::Confined, offered)?;
    Ok(GOOD)
}

#[test]
fn two_queues_become_ready_and_the_driver_is_ok() {
    let mut bar = Bar::with_queues(GOOD | 1, &[256, 128]);
    bring_up(&mut bar, accept, &[queue(256), queue(64)]).unwrap();
    assert!(bar.enabled(0));
    assert!(bar.enabled(1));
    assert!(!bar.enabled(2));
    assert_eq!(bar.status() & 4, 4);
}

#[test]
fn the_second_queue_too_big_fails_the_device_and_enables_nothing_after_it() {
    let mut bar = Bar::with_queues(GOOD, &[256, 128, 128]);
    let err = bring_up(&mut bar, accept, &[queue(256), queue(256), queue(8)]);
    assert_eq!(err, Err(BringUp::Queue(1)));
    assert_eq!(bar.status(), 128);
    assert!(bar.enabled(0), "queue 0 was already programmed when queue 1 failed");
    assert!(!bar.enabled(1));
    assert!(!bar.enabled(2));
}

#[test]
fn a_queue_the_device_does_not_have_is_refused() {
    let mut bar = Bar::with_queues(GOOD, &[8]);
    assert_eq!(bring_up(&mut bar, accept, &[queue(8), queue(8)]), Err(BringUp::Queue(1)));
    assert_eq!(max_queue(&mut bar, 1), 0);
    assert_eq!(bar.status(), 128);
}

#[test]
fn a_size_that_is_not_a_power_of_two_or_is_zero_is_refused() {
    for size in [0, 3, 12] {
        let mut bar = Bar::with_queues(GOOD, &[16, 16]);
        assert_eq!(bring_up(&mut bar, accept, &[queue(8), queue(size)]), Err(BringUp::Queue(1)));
    }
}

#[test]
fn queue_registers_follow_the_select() {
    let mut bar = Bar::with_queues(GOOD, &[256, 64]);
    assert_eq!(max_queue(&mut bar, 0), 256);
    assert_eq!(max_queue(&mut bar, 1), 64);
    bar.write16(0x16, 1);
    bar.write16(0x1e, 7);
    assert_eq!(notify_off(&mut bar, 1), 7);
    assert_eq!(notify_off(&mut bar, 0), 0);
    assert_eq!(queue_vector(&mut bar, 0, 3), 3);
    assert_eq!(queue_vector(&mut bar, 1, 0xffff), 0xffff);
    assert_eq!(queue_vector(&mut bar, 0, 0xffff), 0xffff);
}

#[test]
fn the_device_status_resets_every_queue() {
    let mut bar = Bar::with_queues(GOOD, &[8, 8]);
    bring_up(&mut bar, accept, &[queue(8), queue(8)]).unwrap();
    bar.write8(0x14, 0);
    assert!(!bar.enabled(0));
    assert!(!bar.enabled(1));
    assert_eq!(max_queue(&mut bar, 1), 8);
}

#[test]
fn a_driver_refusal_is_reported_as_its_own_and_fails_the_device() {
    let mut bar = Bar::with_queues(ACCESS_PLATFORM, &[8]);
    assert_eq!(bring_up(&mut bar, accept, &[queue(8)]), Err(BringUp::Refused(Reject::Legacy)));
    assert_eq!(bar.status(), 128);
    assert!(!bar.enabled(0));
    let mut bare = Bar::with_queues(VERSION_1, &[8]);
    assert_eq!(bring_up(&mut bare, accept, &[queue(8)]), Err(BringUp::Refused(Reject::NoPlatform)));
}

#[test]
fn features_the_device_did_not_offer_are_not_kept() {
    let mut bar = Bar::with_queues(VERSION_1, &[8]);
    let greedy = |_| Ok::<_, Reject>(GOOD);
    assert_eq!(bring_up(&mut bar, greedy, &[queue(8)]), Err(BringUp::FeaturesNotAccepted));
    assert_eq!(bar.status(), 128);
}

#[test]
fn no_queues_is_a_ready_device() {
    let mut bar = Bar::with_queues(GOOD, &[]);
    bring_up(&mut bar, accept, &[]).unwrap();
    assert_eq!(bar.status(), 1 | 2 | 8 | 4);
    assert_eq!(offered_features(&mut bar), GOOD);
    fail(&mut bar);
    assert_eq!(bar.status(), 128);
}

#[test]
fn common_checks_come_in_a_fixed_order() {
    assert_eq!(check_common(Mark::Trusted, 0), Err(Reject::Trusted));
    assert_eq!(check_common(Mark::Confined, ACCESS_PLATFORM), Err(Reject::Legacy));
    assert_eq!(check_common(Mark::Weaker, VERSION_1), Err(Reject::NoPlatform));
    assert_eq!(check_common(Mark::Weaker, GOOD), Ok(()));
    assert_eq!(mark_of(0), None);
    assert_eq!(mark_of(1), Some(Mark::Confined));
    assert_eq!(mark_of(3), Some(Mark::Weaker));
    assert_eq!(mark_of(5), Some(Mark::Trusted));
    assert_eq!(mark_of(2), None);
}

#[test]
fn layout_and_notify_addresses() {
    // Queues of 256 entries: a 4 KiB table, 518 B available (516 plus the
    // used-event field) and 2 054 B used (2 052 plus avail-event), three pages.
    let q = virtqueue(256).unwrap();
    assert_eq!(q.driver, 4096);
    assert_eq!(q.device, 4616);
    assert_eq!(q.bytes, 4616 + 2054);
    assert!(q.bytes <= 3 * 4096);
    assert_eq!(queue_size(256, 256), Some(256));
    assert_eq!(queue_size(100, 256), None);
    assert_eq!(queue_size(1024, 256), Some(256));
    // Two queues, a multiplier of 4: queue 1 sits four bytes in.
    assert_eq!(notify_at(1, 4, 8), Some(4));
    assert_eq!(notify_at(1, 0, 2), Some(0));
    assert_eq!(notify_at(u16::MAX, u64::MAX, 8), None);
}
