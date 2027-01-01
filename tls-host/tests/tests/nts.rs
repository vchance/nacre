//! `nacre-nts` against published vectors: RFC 5297 appendix A for AES-SIV, RFC
//! 8448 section 3 for HKDF-Expand-Label. The whole exporter is held against a
//! real server's with the client that uses it.

use nacre_nts::{Key, Secret, expand_label, open, seal};
use rustls::KeyLog;

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.chars().filter(|c| !c.is_whitespace()).map(|c| c.to_digit(16).expect("hex") as u8).collect();
    assert!(digits.len() % 2 == 0);
    digits.chunks(2).map(|pair| pair[0] << 4 | pair[1]).collect()
}

fn check(key: &str, headers: &[&str], plaintext: &str, output: &str) {
    let mut bytes: [u8; 32] = hex(key).try_into().expect("32 bytes");
    let key = Key::new(&mut bytes);
    assert_eq!(bytes, [0; 32], "the caller's copy is wiped");
    let headers: Vec<Vec<u8>> = headers.iter().map(|h| hex(h)).collect();
    let headers: Vec<&[u8]> = headers.iter().map(Vec::as_slice).collect();
    let sealed = seal(&key, &headers, &hex(plaintext)).expect("seals");
    assert_eq!(sealed, hex(output));
    assert_eq!(open(&key, &headers, &sealed), Some(hex(plaintext)));
    for at in [0, sealed.len() - 1] {
        let mut changed = sealed.clone();
        changed[at] ^= 1;
        assert_eq!(open(&key, &headers, &changed), None);
    }
    assert_eq!(open(&key, &headers[1..], &sealed), None);
}

#[test]
fn aes_siv_is_rfc_5297s() {
    check(
        "fffefdfc fbfaf9f8 f7f6f5f4 f3f2f1f0 f0f1f2f3 f4f5f6f7 f8f9fafb fcfdfeff",
        &["10111213 14151617 18191a1b 1c1d1e1f 20212223 24252627"],
        "11223344 55667788 99aabbcc ddee",
        "85632d07 c6e8f37f 950acd32 0a2ecc93 40c02b96 90c4dc04 daef7f6a fe5c",
    );
    check(
        "7f7e7d7c 7b7a7978 77767574 73727170 40414243 44454647 48494a4b 4c4d4e4f",
        &[
            "00112233 44556677 8899aabb ccddeeff deaddada deaddada ffeeddcc bbaa9988 77665544 33221100",
            "10203040 50607080 90a0",
            "09f91102 9d74e35b d84156c5 635688c0",
        ],
        "74686973 20697320 736f6d65 20706c61 696e7465 78742074 6f20656e 63727970 74207573 696e6720 5349562d 414553",
        "7bdb6e3b 432667eb 06f4d14b ff2fbd0f cb900f2f ddbe4043 26601965 c889bf17 dba77ceb 094fa663 b7a3f748 ba8af829 \
         ea64ad54 4a272e9c 485b62a3 fd5c0d",
    );
}

#[test]
fn expand_label_is_rfc_8448s() {
    let secret = hex("18 df 06 84 3d 13 a0 8b f2 a4 49 84 4c 5f 8a 47 80 01 bc 4d 4c 62 79 84 d5 a4 1d a8 d0 40 29 19");
    let transcript = hex("96 08 10 2a 0f 1c cc 6d b6 25 0b 7b 7e 41 7b 1a 00 0e aa da 3d aa e4 77 7a 76 86 c9 ff 83 df 13");
    let mut out = [0; 32];
    assert!(expand_label(&secret, b"exp master", &transcript, &mut out));
    assert_eq!(out.to_vec(), hex("fe 22 f8 81 17 6e da 18 eb 8f 44 52 9e 67 92 c5 0c 9a 3f 89 45 2f 68 d8 ae 31 1b 43 09 d3 cf 50"));
    assert!(!expand_label(&secret[..31], b"exp master", &transcript, &mut out));
}

#[test]
fn the_secret_gives_keys_once_and_prints_nothing() {
    let secret = Secret::new();
    assert!(secret.take_keys().is_none());
    secret.log("CLIENT_TRAFFIC_SECRET_0", &[], &[1; 32]);
    assert!(secret.take_keys().is_none(), "only the exporter secret is taken");
    secret.log("EXPORTER_SECRET", &[], &[1; 32]);
    assert_eq!(format!("{secret:?}"), "Secret(..)");
    let keys = secret.take_keys().expect("keys");
    assert_ne!(seal(&keys.to_server, &[], b"x"), seal(&keys.to_client, &[], b"x"));
    assert_eq!(format!("{keys:?}"), "Keys { to_server: Key(..), to_client: Key(..) }");
    assert!(secret.take_keys().is_none(), "taking them wiped the secret");
}


mod protocol {
    use nacre_nts::ntp::{Question, Refused, question, reply};
    use nacre_nts::{Key, ke, open, policy, seal};

    fn record(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut out = [kind.to_be_bytes(), (body.len() as u16).to_be_bytes()].concat();
        out.extend_from_slice(body);
        out
    }

    fn good() -> Vec<u8> {
        [record(0x8001, &[0, 0]), record(0x8004, &[0, 15]), record(5, &[7; 100]), record(5, &[8; 100]), record(0x8000, &[])].concat()
    }

    #[test]
    fn an_answer_of_key_establishment_is_read_and_refused() {
        let answer = ke::answer(&good()).expect("good");
        assert_eq!((answer.cookies.len(), answer.server, answer.port), (2, None, None));
        for cut in 0..good().len() {
            assert_eq!(ke::answer(&good()[..cut]), Err(ke::Refused::Short), "{cut}");
        }
        let with = |extra: Vec<u8>| ke::answer(&[extra, good()].concat());
        assert_eq!(with(record(0x8002, &[0, 1])), Err(ke::Refused::Error(1)));
        assert_eq!(with(record(0x8063, &[])), Err(ke::Refused::Malformed), "critical and unknown");
        assert!(with(record(99, &[1])).is_ok(), "unknown and not critical");
        assert_eq!(with(record(6, b"a b")), Err(ke::Refused::Malformed));
        assert_eq!(with(record(6, b"time.example")).expect("named").server, Some(b"time.example".to_vec()));
        assert_eq!(with(record(7, &[0x11, 0x22])).expect("port").port, Some(0x1122));
        assert_eq!(ke::answer(&record(0x8000, &[])), Err(ke::Refused::Protocol));
    }

    /// A server's answer to `packet`, made as RFC 8915 section 5.7 says.
    fn answer(packet: &[u8], asked: &Question, to_client: &Key, seconds: u32) -> Vec<u8> {
        let mut out = vec![0; 48];
        out[0] = 0x24;
        out[1] = 2;
        out[24..32].copy_from_slice(&packet[40..48]);
        for at in [32, 40] {
            out[at..at + 4].copy_from_slice(&seconds.to_be_bytes());
        }
        out.extend_from_slice(&[1, 4, 0, 36]);
        out.extend_from_slice(&asked.id);
        let mut cookie = vec![2, 4, 0, 104];
        cookie.extend_from_slice(&[9; 100]);
        let nonce = [3; 16];
        let sealed = seal(to_client, &[&out, &nonce], &cookie).expect("sealed");
        let length = 4 + 4 + nonce.len() + sealed.len();
        out.extend_from_slice(&[4, 4]);
        out.extend_from_slice(&(length as u16).to_be_bytes());
        out.extend_from_slice(&16u16.to_be_bytes());
        out.extend_from_slice(&(sealed.len() as u16).to_be_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        out
    }

    #[test]
    fn a_question_is_answered_and_a_changed_answer_is_refused() {
        let (to_server, to_client) = (Key::new(&mut [1; 32]), Key::new(&mut [2; 32]));
        let asked = Question { id: [5; 32], nonce: [6; 16], transmit: [7; 8] };
        let packet = question(&asked, &[4; 100], &to_server).expect("made");
        assert_eq!((packet[0], packet.len() % 4), (0x23, 0));
        // The server can open the authenticator: everything before it is held.
        let at = 48 + 36 + 104;
        assert_eq!(open(&to_server, &[&packet[..at], &asked.nonce], &packet[at + 24..]), Some(vec![]));
        // 2027-03-01 00:00:00 UTC in NTP seconds.
        let seconds = 4_012_848_000u32;
        let good = answer(&packet, &asked, &to_client, seconds);
        let read = reply(&good, &asked, &to_client).expect("authentic");
        assert_eq!(read.sent, u64::from(seconds - 2_208_988_800) * 1_000_000_000);
        assert_eq!(read.cookies, vec![vec![9; 100]]);
        assert!(Refused::Forged.wait_on() && Refused::Cookie.wait_on() && !Refused::Slower.wait_on());
        for at in 0..good.len() {
            let mut changed = good.clone();
            changed[at] ^= 1;
            let read = reply(&changed, &asked, &to_client);
            // The nonce's and fields' padding aside, every byte counts.
            assert!(read.is_err(), "byte {at} was changed and the answer taken: {read:?}");
        }
        assert_eq!(reply(&good, &asked, &to_server), Err(Refused::Forged));
        let other = Question { id: [0; 32], ..asked };
        assert_eq!(reply(&good, &other, &to_client), Err(Refused::Other));
    }

    #[test]
    fn the_clock_is_moved_only_as_the_owner_decided() {
        use policy::{BOUND_MOST, Clock, Verdict, estimate, verdict};
        let second = 1_000_000_000;
        let t = 1_800_000_000 * second;
        let b = second / 10;
        assert_eq!(verdict(Clock::Unproven, None, t, b, 0), Verdict::Set);
        assert_eq!(verdict(Clock::Unproven, Some(t + 3600 * second), t, b, 0), Verdict::Set);
        assert_eq!(verdict(Clock::Unproven, None, t, b, t + 1), Verdict::BelowFloor);
        assert_eq!(verdict(Clock::Unproven, None, t, BOUND_MOST + 1, 0), Verdict::Uncertain);
        assert_eq!(verdict(Clock::Typed, Some(t + 60 * second), t, b, 0), Verdict::Set);
        assert_eq!(verdict(Clock::Typed, Some(t + 600 * second), t, b, 0), Verdict::TypedStays);
        let good = Clock::Network { bound: second / 5 };
        assert_eq!(verdict(good, Some(t + second / 4), t, b, 0), Verdict::Keep);
        assert_eq!(verdict(good, Some(t + 2 * second), t, b, 0), Verdict::Set);
        assert_eq!(verdict(good, Some(t + 2000 * second), t, b, 0), Verdict::TooLarge);
        assert_eq!(estimate(100, 110, 5, 30), Some((120, 15)));
        assert_eq!(estimate(100, 140, 5, 30), None);

        // One direction held back, again and again: the clock is right (`true_now`) and stays.
        for held in [10, 2, 1] {
            let mut true_now = t;
            for _ in 0..100 {
                true_now += 3600 * second;
                // The way there is held: the server answers `held` later, and its time is taken as half as old.
                let (time, bound) = estimate(true_now + held * second, true_now + held * second, 0, held * second).expect("possible");
                let got = verdict(good, Some(true_now + held * second), time, bound, 0);
                assert!(matches!(got, Verdict::Keep | Verdict::Uncertain), "held {held} s: {got:?}");
            }
        }

        // Days without an answer: the bound has grown by drift, and a good answer is taken, both to
        // move a clock that has wandered and to make the bound small again.
        let drifted = Clock::Network { bound: 20 * second };
        assert_eq!(verdict(drifted, Some(t + 8 * second), t, b, 0), Verdict::Set);
        assert_eq!(verdict(drifted, Some(t + second / 10), t, b, 0), Verdict::Set);
        // A poor answer does not move a clock it agrees with.
        assert_eq!(verdict(good, Some(t + second * 9 / 10), t, BOUND_MOST, 0), Verdict::Keep);
    }
}
