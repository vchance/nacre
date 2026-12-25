//! Host tests from `docs/virtio-blk.md` section 7. The device is not QEMU.

use nacre_blk::{
    answer, blocks_of, bring_up, decide, descriptor, device_config, fail, features_of, header,
    info_flag, max_queue, notify_at, notify_off, offered_features, op, queue_parts, queue_size,
    read_chain, request_chain, sector_of, virtqueue, Bar, BeforeClaim, Mark, Offer, Queue, Refuse, Request,
    Regs, Service, Status, ACCESS_PLATFORM, BLK_SIZE, CONFIG_WCE, DESC_NEXT, DESC_WRITE, FLUSH,
    INFO_BYTES, LOGICAL_4K, LOGICAL_512, MAX_TRANSFER, RO, T_FLUSH, T_IN, T_OUT, VERSION_1,
};

fn offer(features: u64, logical: u32, writeback: u8) -> Offer {
    Offer { features, logical, writeback }
}

fn modern() -> u64 {
    VERSION_1 | ACCESS_PLATFORM | BLK_SIZE | FLUSH
}

fn identity() -> [u8; 20] {
    let mut id = [0; 20];
    id[..14].copy_from_slice(b"nacre-fake-blk");
    id
}

fn service(logical: u32, blocks: u64, features: u64, writeback: u8) -> Service {
    let bytes = vec![0u8; logical as usize * blocks as usize];
    Service::start(Mark::Confined, offer(features, logical, writeback), bytes, identity(), 8).unwrap()
}

#[test]
fn reads_and_writes_both_block_sizes() {
    for logical in [LOGICAL_512, LOGICAL_4K] {
        let mut svc = service(logical, 4, modern(), 0);
        svc.open().unwrap();
        let mut data = vec![0u8; logical as usize];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = i as u8;
        }
        svc.write(1, 1, &mut data, false).unwrap();
        let mut got = vec![0u8; logical as usize];
        svc.read(1, 1, &mut got).unwrap();
        assert_eq!(got, data);
        let sector = sector_of(1, logical).unwrap();
        assert_eq!(sector, u64::from(logical) / 512);
        assert_eq!(&header(0, sector)[8..16], &sector.to_le_bytes());
    }
}

#[test]
fn flush_covers_only_writes_that_completed_before_it() {
    let mut svc = service(LOGICAL_512, 8, modern(), 0);
    svc.open().unwrap();
    let mut a = vec![1u8; 512];
    let mut b = vec![2u8; 512];
    svc.write(0, 1, &mut a, false).unwrap();
    svc.write(3, 1, &mut b, false).unwrap();
    svc.flush().unwrap();
    assert_eq!(svc.durable(), &[0, 3]);
    let mut c = vec![3u8; 512];
    svc.write(4, 1, &mut c, false).unwrap();
    assert_eq!(svc.durable(), &[0, 3]);
    svc.flush().unwrap();
    assert_eq!(svc.durable(), &[0, 3, 4]);
}

#[test]
fn refuses_a_confined_device_without_access_platform() {
    let err = features_of(Mark::Confined, offer(VERSION_1 | BLK_SIZE, LOGICAL_512, 0));
    assert_eq!(err, Err(Refuse::NoPlatform));
    let err = features_of(Mark::Weaker, offer(VERSION_1, 0, 0));
    assert_eq!(err, Err(Refuse::NoPlatform));
}

#[test]
fn refuses_a_legacy_device_and_a_trusted_one_and_an_8192_block() {
    assert_eq!(
        features_of(Mark::Confined, offer(ACCESS_PLATFORM, 0, 0)),
        Err(Refuse::Legacy)
    );
    assert_eq!(
        features_of(Mark::Trusted, offer(modern(), LOGICAL_512, 0)),
        Err(Refuse::Trusted)
    );
    assert_eq!(
        features_of(Mark::Confined, offer(modern(), 8192, 0)),
        Err(Refuse::BlockSize)
    );
    assert_eq!(
        decide(0x1af4, 0x1042, 4),
        BeforeClaim::Refuse(Refuse::Trusted)
    );
    assert_eq!(decide(0x1af4, 0x1001, 1), BeforeClaim::Proceed(Mark::Confined));
    assert_eq!(decide(0x1af4, 0x1042, 1 | 2), BeforeClaim::Proceed(Mark::Weaker));
    assert_eq!(decide(0x8086, 0x1042, 1), BeforeClaim::Refuse(Refuse::NotBlock));
}

#[test]
fn discard_is_unsupported_and_a_second_session_is_full() {
    let mut svc = service(LOGICAL_512, 2, modern(), 0);
    svc.open().unwrap();
    assert_eq!(svc.open(), Err(Status::Full));
    assert_eq!(svc.discard(), Err(Status::Unsupported));
    let mut data = vec![9u8; 512];
    assert_eq!(svc.write(0, 1, &mut data, true), Err(Status::Unsupported));
    let mut got = vec![0u8; 512];
    svc.read(0, 1, &mut got).unwrap();
    assert_eq!(got, vec![0u8; 512]);
    let info = svc.info();
    assert!(!info.fua);
    assert!(info.flush);
    assert!(!info.volatile_cache);
    assert_eq!(info.identity[..14], *b"nacre-fake-blk");
}

#[test]
fn a_volatile_cache_without_flush_serves_reads_only() {
    let features = VERSION_1 | ACCESS_PLATFORM | CONFIG_WCE;
    let mut svc = service(LOGICAL_512, 2, features, 1);
    svc.open().unwrap();
    let info = svc.info();
    assert!(info.volatile_cache);
    assert!(!info.flush);
    assert!(info.writes_refused);
    let mut data = vec![1u8; 512];
    assert_eq!(svc.write(0, 1, &mut data, false), Err(Status::ReadOnly));
    assert_eq!(svc.flush(), Err(Status::ReadOnly));
    let mut got = vec![0u8; 512];
    svc.read(0, 1, &mut got).unwrap();
}

#[test]
fn a_medium_error_names_the_block_and_a_retired_device_is_gone() {
    let mut svc = service(LOGICAL_4K, 2, modern(), 0);
    svc.open().unwrap();
    svc.fail_at(1);
    let mut data = vec![0u8; 4096];
    assert_eq!(svc.write(1, 1, &mut data, false), Err(Status::Medium(1)));
    svc.retire();
    assert_eq!(svc.read(0, 1, &mut data), Err(Status::Gone));
}

#[test]
fn the_queue_becomes_ready_or_the_device_is_refused() {
    let features = modern();
    let mut bar = Bar::new(features, 16);
    let queue = Queue { desc: 0x1000, driver: 0x2000, device: 0x3000, size: 8 };
    bring_up(&mut bar, Mark::Confined, offer(0, LOGICAL_512, 0), queue).unwrap();
    assert!(bar.queue_enabled());
    assert_eq!(bar.status() & 4, 4);

    let mut legacy = Bar::new(ACCESS_PLATFORM, 16);
    let err = bring_up(&mut legacy, Mark::Confined, offer(0, LOGICAL_512, 0), queue);
    assert_eq!(err, Err(Refuse::Legacy));
    assert!(!legacy.queue_enabled());
    assert_eq!(legacy.status(), 128);

    let mut bare = Bar::new(VERSION_1, 16);
    let err = bring_up(&mut bare, Mark::Confined, offer(0, LOGICAL_512, 0), queue);
    assert_eq!(err, Err(Refuse::NoPlatform));
    assert!(!bare.queue_enabled());

    let mut big = Bar::new(features, 16);
    let err = bring_up(&mut big, Mark::Confined, offer(0, 8192, 0), queue);
    assert_eq!(err, Err(Refuse::BlockSize));
    assert!(!big.queue_enabled());
}

#[test]
fn a_queue_layout_matches_the_split_virtqueue_and_the_config_fields() {
    let size = 8u16;
    let layout = virtqueue(size).unwrap();
    assert_eq!(layout.desc, 0);
    assert_eq!(layout.driver, 128);
    assert_eq!((layout.driver as usize) + (6 + 2 * usize::from(size)), 150);
    assert_eq!(layout.device, 152);
    assert_eq!(layout.bytes, 152 + 6 + 8 * usize::from(size));
    let base = 0x1000u64;
    assert_eq!((base + layout.desc) % 16, 0);
    assert_eq!((base + layout.driver) % 2, 0);
    assert_eq!((base + layout.device) % 4, 0);
    assert!(virtqueue(0).is_none());
    assert!(virtqueue(3).is_none());
    assert!(virtqueue(1).is_some());
    assert_eq!(queue_size(1024), Some(64));
    assert_eq!(queue_size(64), Some(64));
    assert_eq!(queue_size(8), Some(8));
    assert_eq!(queue_size(4), Some(4));
    assert_eq!(queue_size(1), Some(1));
    assert_eq!(queue_size(6), None);
    assert_eq!(queue_size(0), None);

    let mut config = [0u8; 33];
    config[20..24].copy_from_slice(&4096u32.to_le_bytes());
    config[32] = 1;
    assert_eq!(device_config(0, &[]), Some((0, 0)));
    assert_eq!(device_config(BLK_SIZE, &config[..23]), None);
    assert_eq!(device_config(BLK_SIZE, &config[..24]), Some((4096, 0)));
    assert_eq!(device_config(BLK_SIZE | CONFIG_WCE, &config), Some((4096, 1)));
    assert_eq!(device_config(CONFIG_WCE, &config[..32]), None);

    let features = VERSION_1 | ACCESS_PLATFORM | BLK_SIZE;
    let mut bar = Bar::new(features, 16);
    assert_eq!(offered_features(&mut bar), features);
    assert_eq!(max_queue(&mut bar), 16);
    fail(&mut bar);
    assert_eq!(bar.status(), 128);
    assert!(!bar.queue_enabled());

    // `queue_notify_off` is the halfword at 0x1e, not a byte offset.
    bar.write16(0x1e, 5);
    assert_eq!(notify_off(&mut bar), 5);
    assert_eq!(notify_at(0, 0, 2), Some(0));
    assert_eq!(notify_at(1, 0, 2), Some(0));
    assert_eq!(notify_at(1, 4, 6), Some(4));
    assert_eq!(notify_at(1, 4, 5), None);
    assert_eq!(notify_at(1, 1, 4), None);

    let iova = 0x1000_0000u64;
    let chain = read_chain(layout, iova, LOGICAL_512, 0).unwrap();
    assert_eq!(chain.header_at, 224);
    assert_eq!(chain.data_at, 240);
    assert_eq!(chain.status_at, 240 + 512);
    assert_eq!(chain.bytes, chain.status_at + 1);
    assert_eq!(chain.header, header(T_IN, 0));
    assert_eq!(
        chain.descriptors[..16],
        descriptor(iova + 224, 16, DESC_NEXT, 1)
    );
    assert_eq!(
        chain.descriptors[16..32],
        descriptor(iova + 240, 512, DESC_NEXT | DESC_WRITE, 2)
    );
    assert_eq!(
        chain.descriptors[32..],
        descriptor(iova + 752, 1, DESC_WRITE, 0)
    );
    assert!(read_chain(layout, iova, 8192, 0).is_none());
    let wide = read_chain(layout, iova, LOGICAL_4K, 8).unwrap();
    assert_eq!(wide.data_at + 4096, wide.status_at);
    assert_eq!(wide.header, header(T_IN, 8));
}

#[test]
fn a_caller_can_info_read_write_and_flush() {
    for logical in [LOGICAL_512, LOGICAL_4K] {
        let mut svc = service(logical, 4, modern(), 0);
        let mut buf = vec![0u8; logical as usize * 2];
        let (label, words) = svc.call(op::INFO, [0; 4], &mut buf);
        assert_eq!(label, answer::OK);
        assert_eq!(words[0], u64::from(logical) | u64::from(logical) << 32);
        assert_eq!(words[1], 4);
        assert_eq!(words[2], MAX_TRANSFER);
        assert_eq!(words[3] & 0xffff, 8);
        assert_eq!(words[3] & info_flag::FLUSH, info_flag::FLUSH);
        assert_eq!(words[3] & info_flag::VOLATILE, 0);
        assert_eq!(buf[32..46], *b"nacre-fake-blk");
        assert_eq!(&buf[52..INFO_BYTES], &[0; INFO_BYTES - 52]);

        let (label, _) = svc.call(op::READ, [0, 1, 0, 0], &mut buf[..logical as usize]);
        assert_eq!(label, answer::INVALID);
        let (label, _) = svc.call(op::OPEN, [0, 0, 0, 0], &mut buf);
        assert_eq!(label, answer::INVALID);
        let (label, _) = svc.call(op::OPEN, [513, 0, 0, 0], &mut buf);
        assert_eq!(label, answer::INVALID);
        let (label, _) = svc.call(op::OPEN, [1, 0, 0, 0], &mut buf);
        assert_eq!(label, answer::OK);
        let (label, _) = svc.call(op::OPEN, [1, 0, 0, 0], &mut buf);
        assert_eq!(label, answer::FULL);

        let one = logical as usize;
        buf[..one].fill(0x5a);
        let (label, _) = svc.call(op::WRITE, [1, 1, 1, 0], &mut buf[..one]);
        assert_eq!(label, answer::UNSUPPORTED);
        let (label, _) = svc.call(op::WRITE, [1, 1, 0, 0], &mut buf[..one]);
        assert_eq!(label, answer::OK);
        buf[..one].fill(0);
        let (label, _) = svc.call(op::READ, [1, 1, 0, 0], &mut buf[..one]);
        assert_eq!(label, answer::OK);
        assert!(buf[..one].iter().all(|byte| *byte == 0x5a));
        let (label, _) = svc.call(op::FLUSH, [0; 4], &mut []);
        assert_eq!(label, answer::OK);
        assert_eq!(svc.durable(), &[1]);
        let (label, _) = svc.call(op::DISCARD, [0; 4], &mut []);
        assert_eq!(label, answer::UNSUPPORTED);
        let (label, words) = svc.call(op::READ, [9, 1, 0, 0], &mut buf[..one]);
        assert_eq!(label, answer::INVALID);
        assert_eq!(words[0], 0);
    }

    let mut wide = service(LOGICAL_4K, 2, modern(), 0);
    let mut buf = vec![0u8; 4096];
    wide.call(op::OPEN, [1, 0, 0, 0], &mut buf);
    wide.fail_at(1);
    let (label, words) = wide.call(op::WRITE, [1, 1, 0, 0], &mut buf);
    assert_eq!(label, answer::MEDIUM);
    assert_eq!(words[0], 1);
    wide.retire();
    let (label, _) = wide.call(op::INFO, [0; 4], &mut buf);
    assert_eq!(label, answer::GONE);

    let features = VERSION_1 | ACCESS_PLATFORM | CONFIG_WCE;
    let mut cached = service(LOGICAL_512, 2, features, 1);
    let mut buf = vec![0u8; 512];
    cached.call(op::OPEN, [1, 0, 0, 0], &mut buf);
    let (label, _) = cached.call(op::WRITE, [0, 1, 0, 0], &mut buf);
    assert_eq!(label, answer::READ_ONLY);
    let (label, _) = cached.call(op::FLUSH, [0; 4], &mut []);
    assert_eq!(label, answer::READ_ONLY);
    let (label, _) = cached.call(op::READ, [0, 1, 0, 0], &mut buf);
    assert_eq!(label, answer::OK);
}

#[test]
fn a_request_names_the_client_buffer_and_a_flush_has_none() {
    let layout = virtqueue(8).unwrap();
    let parts = queue_parts(layout, 2).unwrap();
    assert_eq!((parts.header_at, parts.status_at, parts.end), (224, 256, 258));
    let queue = 0x1000_0000u64;
    let client = 0x2000_0000u64;
    let request = |kind, sector, data, device_writes| Request { kind, sector, data, device_writes };
    let read = request_chain(layout, queue, (0, 2), &request(T_IN, 0, Some((client, 512)), true)).unwrap();
    assert_eq!((read.head, read.descriptors_at, read.descriptor_bytes), (0, 0, 48));
    assert_eq!(read.header, header(T_IN, 0));
    assert_eq!(read.descriptors[..16], descriptor(queue + 224, 16, DESC_NEXT, 1));
    assert_eq!(read.descriptors[16..32], descriptor(client, 512, DESC_NEXT | DESC_WRITE, 2));
    assert_eq!(read.descriptors[32..48], descriptor(queue + 256, 1, DESC_WRITE, 0));
    // The second slot shares nothing with the first.
    let write = request_chain(layout, queue, (1, 2), &request(T_OUT, 8, Some((client, 4096)), false)).unwrap();
    assert_eq!((write.head, write.descriptors_at, write.header_at, write.status_at), (3, 48, 240, 257));
    assert_eq!(write.header, header(T_OUT, 8));
    assert_eq!(write.descriptors[..16], descriptor(queue + 240, 16, DESC_NEXT, 4));
    assert_eq!(write.descriptors[16..32], descriptor(client, 4096, DESC_NEXT, 5));
    assert_eq!(write.descriptors[32..48], descriptor(queue + 257, 1, DESC_WRITE, 0));
    let flush = request_chain(layout, queue, (0, 2), &request(T_FLUSH, 0, None, false)).unwrap();
    assert_eq!(flush.descriptor_bytes, 32);
    assert_eq!(flush.descriptors[16..32], descriptor(queue + 256, 1, DESC_WRITE, 0));
    for (slot, data) in [((0, 2), (client, 0)), ((0, 2), (u64::MAX - 3, 512)), ((2, 2), (client, 512)), ((2, 3), (client, 512))] {
        assert!(request_chain(layout, queue, slot, &request(T_IN, 0, Some(data), true)).is_none());
    }
    assert_eq!(blocks_of(16, LOGICAL_512), Some(16));
    assert_eq!(blocks_of(16, LOGICAL_4K), Some(2));
    assert_eq!(blocks_of(7, LOGICAL_4K), Some(0));
    assert_eq!(blocks_of(16, 8192), None);
}

#[test]
fn a_derived_range_refuses_a_transfer_outside_it() {
    let mut svc = service(LOGICAL_512, 8, modern(), 0);
    let mut buf = vec![0u8; 512];
    assert_eq!(svc.call(op::OPEN, [1, 0, 0, 0], &mut buf).0, answer::OK);
    assert_eq!(svc.call(op::DERIVE, [2, 2, 1, 0], &mut buf).0, answer::OK);
    buf.fill(0x11);
    assert_eq!(svc.call(op::WRITE, [2, 1, 0, 0], &mut buf).0, answer::OK);
    assert_eq!(svc.call(op::WRITE, [1, 1, 0, 0], &mut buf).0, answer::INVALID);
    assert_eq!(svc.call(op::READ, [4, 1, 0, 0], &mut buf).0, answer::INVALID);
    assert_eq!(svc.call(op::DERIVE, [2, 3, 1, 0], &mut buf).0, answer::INVALID);
    assert_eq!(svc.call(op::DERIVE, [3, 1, 0, 0], &mut buf).0, answer::OK);
    assert_eq!(svc.call(op::WRITE, [3, 1, 0, 0], &mut buf).0, answer::READ_ONLY);
}

#[test]
fn read_only_feature_refuses_a_write() {
    let mut svc = service(LOGICAL_512, 1, modern() | RO, 0);
    svc.open().unwrap();
    assert!(svc.info().read_only);
    let mut data = vec![1u8; 512];
    assert_eq!(svc.write(0, 1, &mut data, false), Err(Status::ReadOnly));
}
