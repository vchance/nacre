use nacre_tlswire::*;

#[test]
fn a_job_is_read_back_and_nothing_else_is_taken() {
    let mut page = vec![0u8; PAGE];
    let request = b"GET / HTTP/1.0\r\n\r\n";
    assert!(Job { name: "example.test", port: 443, badge: 77, request }.write(&mut page));
    let job = JobRead::read(&page).unwrap();
    assert_eq!((job.name(), job.port, job.badge, job.request()), ("example.test", 443, 77, &request[..]));
    for (at, byte) in [(0, 1), (4, 0), (5, 0), (6, 0), (7, 1), (9, 0x10)] {
        let mut bad = page.clone();
        bad[at] ^= byte;
        if at == 4 || at == 5 {
            bad[4] = 0;
            bad[5] = 0;
        }
        if at == 6 {
            bad[6] = 0;
            bad[7] = 0;
        }
        assert!(JobRead::read(&bad).is_none(), "byte {at}");
    }
    let mut odd = page.clone();
    odd[32] = b' ';
    assert!(JobRead::read(&odd).is_none(), "a name with a blank in it");
    assert!(!Job { name: "", port: 443, badge: 0, request }.write(&mut page));
    assert!(!Job { name: &"a".repeat(254), port: 443, badge: 0, request }.write(&mut page));
    assert!(!Job { name: "a", port: 443, badge: 0, request: &[0; REQUEST_MOST + 1] }.write(&mut page));
    assert!(JobRead::read(&page[..100]).is_none());
}

#[test]
fn messages_pack_and_unpack_and_a_bad_number_is_nothing() {
    for message in [
        Message::Data { len: 1 },
        Message::Data { len: DATA_MOST },
        Message::Done { bytes: 5 },
        Message::Stale { published: 1_762_732_800 },
        Message::End(Refused { code: Code::Expired, a: 9, b: 2, c: 0 }),
        Message::End(Refused::of(Code::Usage)),
    ] {
        let (label, words) = message.pack();
        assert_eq!(Message::unpack(label, words), Some(message));
    }
    // A call that brings nothing is not a message: the helper that makes one is refused.
    assert_eq!(Message::unpack(label::DATA, [0, 0, 0, 0]), None);
    assert_eq!(Message::unpack(label::DATA, [DATA_MOST as u64 + 1, 0, 0, 0]), None);
    assert_eq!(Message::unpack(label::DATA, [u64::MAX, 0, 0, 0]), None);
    assert_eq!(Message::unpack(label::END, [999, 0, 0, 0]), None);
    assert_eq!(Message::unpack(label::END, [u64::MAX, 0, 0, 0]), None);
    assert_eq!(Message::unpack(label::NOTE, [PUBLISHED_LATEST, 0, 0, 0]), None);
    assert_eq!(Message::unpack(label::NOTE, [1_762_732_800, 1, 0, 0]), None);
    assert_eq!(Message::unpack(1, [0; 4]), None);
}

#[test]
fn every_code_has_words_and_none_has_what_a_server_chose() {
    for n in 0..30 {
        let Some(code) = Code::of(n) else { continue };
        for a in [0, 1, 2, 3, 4, 255, u64::MAX] {
            let text = Refused { code, a, b: 2, c: 1_700_000_000 }.to_string();
            assert!(!text.is_empty());
            assert!(text.is_ascii(), "{text}");
        }
    }
    assert!(Code::of(20).is_none());
}

#[test]
fn a_date_is_the_date() {
    assert_eq!(Date(0).to_string(), "1970-01-01 00:00");
    assert_eq!(Date(1_782_648_000).to_string(), "2026-06-28 12:00");
    assert_eq!(Date(951_782_400).to_string(), "2000-02-29 00:00");
    assert_eq!(Date(1_704_067_200).to_string(), "2024-01-01 00:00");
}

#[test]
fn the_clock_is_named_and_a_refusal_says_what_the_clock_said() {
    let text = Refused { code: Code::Expired, a: 1_782_648_000, b: 2, c: 0 }.to_string();
    assert_eq!(text, "the certificate has expired (the clock says 2026-06-28 12:00, from the PC's clock (CMOS), not confirmed as UTC)");
    for n in 1..=4 {
        assert_eq!(source_number(source_name(n)), n);
    }
    assert_eq!(source_number("something else"), 0);
    let early = Refused { code: Code::ClockTooEarly, a: 1_704_067_200, b: 2, c: 1_764_547_200 }.to_string();
    assert!(early.contains("earlier than this system's list") && early.contains("2025-12-01"), "{early}");
}

#[test]
fn alerts_are_numbers() {
    assert_eq!(alert_number("UnknownCA"), 13);
    assert_eq!(alert_number("Nonsense"), 255);
    assert!(Refused { code: Code::PeerAlert, a: 255, b: 0, c: 0 }.to_string().ends_with("an alert"));
    assert!(Refused { code: Code::PeerAlert, a: 13, b: 0, c: 0 }.to_string().ends_with("UnknownCA"));
}

#[test]
fn a_name_that_is_not_text_is_refused_not_read_as_empty() {
    let mut page = vec![0u8; 4096];
    assert!(Job { name: "host.test", port: 443, badge: 1, request: b"GET / HTTP/1.0\r\n\r\n" }.write(&mut page));
    assert!(JobRead::read(&page).is_some());
    for bad in [0xffu8, 0x80, 0xc3, 0x00, b' ', b'/'] {
        page[32 + 3] = bad;
        assert!(JobRead::read(&page).is_none(), "byte {bad:#x}");
    }
}
