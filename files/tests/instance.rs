//! Instance numbers (`docs/design-restart.md` 6.2): a restarted service never
//! mints a session badge or a generation of an earlier instance.

use nacre_files::proto::{self, MAX_INSTANCE, SESSION_BADGE, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{FormatOptions, Fs, MemDevice, Retention, Stamp, WallClock};

fn service(instance: u32) -> Service<MemDevice> {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(1024), options).unwrap();
    Service::new(fs, Config::F3).with_instance(instance).unwrap()
}

fn clock() -> Clock {
    Clock { time: nacre_fs::format::TimeKind::Unknown, monotonic: 1, wall: WallClock::Unconfirmed, stamp: Stamp { boot: [7; 16], monotonic: 1, wall: None } }
}

#[test]
fn instances_never_share_a_badge_or_a_generation() {
    let mut seen = std::collections::HashSet::new();
    let mut generations = std::collections::HashSet::new();
    for instance in [0, 1, 2, 3, 1000, MAX_INSTANCE] {
        let mut s = service(instance);
        assert!(generations.insert(s.generation()), "generation of instance {instance}");
        for _ in 0..3 {
            let opened = s.open(0x1_0000, proto::VERSION, 1).unwrap();
            assert_ne!(opened.badge & SESSION_BADGE, 0);
            assert_eq!(opened.words[2], s.generation());
            assert!(seen.insert(opened.badge), "badge {:#x} of instance {instance}", opened.badge);
            // Closing the session frees the place; the nonce still moves on.
            s.close(opened.slot);
        }
    }
    assert!(service(MAX_INSTANCE).generation() > service(MAX_INSTANCE - 1).generation());
}

#[test]
fn instance_zero_is_what_it_was() {
    let mut s = service(0);
    assert_eq!(s.generation(), 1);
    assert_eq!(s.open(0x1_0000, proto::VERSION, 1).unwrap().badge, SESSION_BADGE | 1 << 3);
}

#[test]
fn a_stale_badge_is_not_a_session_of_the_next_instance() {
    let mut first = service(1);
    let old = first.open(0x1_0000, proto::VERSION, 1).unwrap();
    assert_eq!(first.session_of(old.badge), Some(old.slot));
    // The same place and the same nonce in the next instance.
    let mut second = service(2);
    let new = second.open(0x1_0000, proto::VERSION, 1).unwrap();
    assert_eq!(new.slot, old.slot);
    assert_ne!(new.badge, old.badge);
    assert_eq!(second.session_of(old.badge), None);
    assert_eq!(second.session_of(new.badge), Some(new.slot));
    // A SYNC with the old generation is LOST, not OK.
    let reply = second.request(new.slot, op::SYNC, [old.words[2], 1, 0, 0], &mut vec![0; proto::BUFFER], &clock());
    assert_eq!(reply.status, status::LOST);
}

#[test]
fn an_instance_past_the_limit_is_refused() {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(1024), options).unwrap();
    assert!(Service::new(fs, Config::F3).with_instance(MAX_INSTANCE + 1).is_none());
}
