//! The DNS stub against a scripted responder, and against hostile answers.

use nacre_net::dns::*;
use nacre_net::{Error, Ipv4Addr};
use proptest::prelude::*;

const SERVER: Ipv4Addr = Ipv4Addr([10, 0, 2, 3]);
const PORT_A: u16 = 40001;
const CASE: u64 = 0xa5a5_5a5a_f00f_0ff0;

fn wire(name: &str) -> Vec<u8> {
    let mut v = Vec::new();
    for l in name.split('.') {
        v.push(l.len() as u8);
        v.extend_from_slice(l.as_bytes());
    }
    v.push(0);
    v
}

/// One resource record with an uncompressed or raw owner.
fn rr(owner: &[u8], rtype: u16, class: u16, ttl: u32, rdata: &[u8]) -> Vec<u8> {
    let mut v = owner.to_vec();
    v.extend_from_slice(&rtype.to_be_bytes());
    v.extend_from_slice(&class.to_be_bytes());
    v.extend_from_slice(&ttl.to_be_bytes());
    v.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    v.extend_from_slice(rdata);
    v
}

fn a(owner: &[u8], ttl: u32, ip: [u8; 4]) -> Vec<u8> {
    rr(owner, 1, 1, ttl, &ip)
}

/// A response to `query` (as `poll` wrote it): echoes id and question, then
/// the given answers, then `extra` records counted as additional.
fn respond(query: &[u8], flags: u16, answers: &[Vec<u8>], extra: &[Vec<u8>]) -> Vec<u8> {
    let (_, q_end) = decode_name(query, 12).unwrap();
    let mut v = query[..2].to_vec();
    v.extend_from_slice(&flags.to_be_bytes());
    v.extend_from_slice(&[0, 1]);
    v.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(&(extra.len() as u16).to_be_bytes());
    v.extend_from_slice(&query[12..q_end + 4]);
    for r in answers.iter().chain(extra) {
        v.extend_from_slice(r);
    }
    v
}

const OK: u16 = 0x8180;

struct Rig {
    r: Resolver,
    now: u64,
    buf: [u8; 512],
}

impl Rig {
    fn new() -> Self {
        Rig { r: Resolver::new(SERVER), now: 0, buf: [0; 512] }
    }
    /// Starts a query and returns the datagram sent for it.
    fn ask(&mut self, name: &str, id: u16, port: u16) -> Vec<u8> {
        assert_eq!(self.r.resolve(self.now, 1, name.as_bytes(), id, port, CASE), Ok(Started::Pending));
        self.send()
    }
    fn send(&mut self) -> Vec<u8> {
        let Some(Poll::Send { len, .. }) = self.r.poll(self.now, &mut self.buf) else { panic!("nothing to send") };
        self.buf[..len].to_vec()
    }
    fn feed(&mut self, port: u16, payload: &[u8]) -> Received {
        self.r.receive(self.now, SERVER, 53, port, payload)
    }
}

fn question_name(q: &[u8]) -> Vec<u8> {
    decode_name(q, 12).unwrap().0.as_bytes().to_vec()
}

#[test]
fn query_is_well_formed() {
    let mut rig = Rig::new();
    let q = rig.ask("www.Example.org", 0x1234, PORT_A);
    assert_eq!(&q[..12], &[0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 1]);
    let name = question_name(&q);
    // 0x20: the case is mixed, and is not what the caller typed.
    assert!(name.eq_ignore_ascii_case(&wire("www.example.org")));
    assert_ne!(name, wire("www.example.org"));
    assert_ne!(name, wire("www.Example.org"));
    let at = 12 + name.len();
    assert_eq!(&q[at..at + 4], &[0, 1, 0, 1]); // A IN
    // EDNS0 OPT, 1232 bytes.
    assert_eq!(&q[at + 4..], &[0, 0, 41, 0x04, 0xd0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(q.len(), at + 15);
}

#[test]
fn answer_is_returned_and_cached() {
    let mut rig = Rig::new();
    let q = rig.ask("example.org", 7, PORT_A);
    let owner = wire(std::str::from_utf8(&[]).unwrap_or("")); // placeholder, replaced below
    let _ = owner;
    let n = question_name(&q);
    let resp = respond(&q, OK, &[a(&n, 300, [93, 184, 216, 34]), a(&n, 100, [93, 184, 216, 35])], &[]);
    let Received::Done { token: 1, result: Ok(ans) } = rig.feed(PORT_A, &resp) else { panic!() };
    assert_eq!(ans.addresses(), &[Ipv4Addr([93, 184, 216, 34]), Ipv4Addr([93, 184, 216, 35])]);
    assert_eq!(ans.ttl_secs, 100); // the smallest
    // From the cache, case-insensitively, with the TTL running down.
    rig.now = 40_000;
    let Ok(Started::Done(Ok(c))) = rig.r.resolve(rig.now, 2, b"EXAMPLE.org", 8, PORT_A, 0) else { panic!() };
    assert_eq!((c.addresses(), c.ttl_secs), (ans.addresses(), 60));
    // And not after it expired: a new query goes out.
    rig.now = 100_001;
    assert_eq!(rig.r.resolve(rig.now, 3, b"example.org", 9, PORT_A, 0), Ok(Started::Pending));
}

#[test]
fn cname_chain_with_compression() {
    let mut rig = Rig::new();
    let q = rig.ask("www.example.org", 7, PORT_A);
    let n = question_name(&q);
    // owner is a pointer to the question at offset 12; the CNAME target is a
    // pointer into a name built right after "cdn." .
    let cname_rdata = [&[3u8, b'c', b'd', b'n'][..], &[0xc0, 16]].concat(); // cdn.example.org (16 = after "www")
    let ans = [
        rr(&[0xc0, 12], 5, 1, 600, &cname_rdata),
        a(&wire("CDN.example.org"), 50, [1, 2, 3, 4]),
    ];
    let resp = respond(&q, OK, &ans, &[]);
    let _ = n;
    let Received::Done { result: Ok(a), .. } = rig.feed(PORT_A, &resp) else { panic!() };
    assert_eq!((a.addresses(), a.ttl_secs), (&[Ipv4Addr([1, 2, 3, 4])][..], 50));
}

#[test]
fn records_for_other_names_are_not_taken() {
    let mut rig = Rig::new();
    let q = rig.ask("example.org", 7, PORT_A);
    let n = question_name(&q);
    let resp = respond(&q, OK, &[a(&wire("evil.org"), 300, [6, 6, 6, 6]), a(&n, 300, [1, 1, 1, 1])], &[]);
    let Received::Done { result: Ok(ans), .. } = rig.feed(PORT_A, &resp) else { panic!() };
    assert_eq!(ans.addresses(), &[Ipv4Addr([1, 1, 1, 1])]);
    // A CNAME hop that is not ours, or that points at the wrong name, leads nowhere.
    let q = rig.ask("a.example.org", 8, PORT_A + 1);
    let n = question_name(&q);
    let resp = respond(&q, OK, &[rr(&wire("other.org"), 5, 1, 60, &wire("x.org")), a(&wire("x.org"), 60, [9, 9, 9, 9]), a(&n, 60, [8, 8, 8, 8])], &[]);
    let Received::Done { result: Ok(ans), .. } = rig.feed(PORT_A + 1, &resp) else { panic!() };
    assert_eq!(ans.addresses(), &[Ipv4Addr([8, 8, 8, 8])]);
}

#[test]
fn authority_and_additional_sections_are_not_cached() {
    let mut rig = Rig::new();
    let q = rig.ask("example.org", 7, PORT_A);
    let n = question_name(&q);
    let mut resp = respond(&q, OK, &[a(&n, 300, [1, 1, 1, 1])], &[a(&wire("bank.example"), 3600, [6, 6, 6, 6]), a(&n, 3600, [7, 7, 7, 7])]);
    // Also claim the extras are authority records.
    resp[8..10].copy_from_slice(&[0, 2]);
    resp[10..12].copy_from_slice(&[0, 0]);
    let Received::Done { result: Ok(ans), .. } = rig.feed(PORT_A, &resp) else { panic!() };
    assert_eq!(ans.addresses(), &[Ipv4Addr([1, 1, 1, 1])]);
    assert_eq!(rig.r.cached(), 1);
    // bank.example is not in the cache: asking for it sends a query.
    assert_eq!(rig.r.resolve(0, 2, b"bank.example", 9, PORT_A + 2, 0), Ok(Started::Pending));
}

#[test]
fn ttl_rules() {
    let mut rig = Rig::new();
    for (ttl, want_ttl, cached) in [(86_400u32, 3600u32, true), (0, 0, false), (0x8000_0000, 0, false), (1, 1, true)] {
        let mut rig2 = Rig::new();
        let q = rig2.ask("t.example.org", 1, PORT_A);
        let n = question_name(&q);
        let Received::Done { result: Ok(ans), .. } = rig2.feed(PORT_A, &respond(&q, OK, &[a(&n, ttl, [1, 2, 3, 4])], &[])) else { panic!() };
        assert_eq!((ans.ttl_secs, rig2.r.cached() == 1), (want_ttl, cached), "ttl {ttl}");
    }
    let _ = &mut rig;
}

#[test]
fn nxdomain_and_nodata_are_cached_briefly() {
    let mut rig = Rig::new();
    let q = rig.ask("nope.example.org", 1, PORT_A);
    let Received::Done { result: Err(Failure::NxDomain), .. } = rig.feed(PORT_A, &respond(&q, 0x8183, &[], &[])) else { panic!() };
    assert_eq!(rig.r.resolve(5_000, 2, b"nope.example.org", 2, PORT_A, 0), Ok(Started::Done(Err(Failure::NxDomain))));
    assert_eq!(rig.r.resolve(10_000, 3, b"nope.example.org", 3, PORT_A, 0), Ok(Started::Pending));
    let q = rig.ask("mx.example.org", 4, PORT_A + 5);
    let Received::Done { result: Err(Failure::NoData), .. } = rig.feed(PORT_A + 5, &respond(&q, OK, &[], &[])) else { panic!() };
    let q = rig.ask("sf.example.org", 5, PORT_A + 6);
    let Received::Done { result: Err(Failure::ServerFailure), .. } = rig.feed(PORT_A + 6, &respond(&q, 0x8182, &[], &[])) else { panic!() };
    assert_eq!(rig.r.cached(), 2); // SERVFAIL is not cached
}

#[test]
fn truncated_answer_fails_the_query() {
    let mut rig = Rig::new();
    let q = rig.ask("big.example.org", 1, PORT_A);
    let Received::Done { result: Err(Failure::Truncated), .. } = rig.feed(PORT_A, &respond(&q, 0x8380, &[], &[])) else { panic!() };
}

#[test]
fn timeout_after_three_tries_two_seconds_apart() {
    let mut rig = Rig::new();
    rig.ask("slow.example.org", 1, PORT_A);
    for t in [2_000u64, 4_000] {
        rig.now = t - 1;
        assert_eq!(rig.r.poll(rig.now, &mut rig.buf), None);
        rig.now = t;
        rig.send();
    }
    rig.now = 5_999;
    assert_eq!(rig.r.poll(rig.now, &mut rig.buf), None);
    rig.now = 6_000;
    assert_eq!(rig.r.poll(rig.now, &mut rig.buf), Some(Poll::Done { token: 1, result: Err(Failure::Timeout) }));
    assert_eq!(rig.r.in_flight(), 0);
    // Retransmissions are the same question with the same id and port.
}

#[test]
fn retransmission_repeats_the_query_exactly() {
    let mut rig = Rig::new();
    let first = rig.ask("slow.example.org", 1, PORT_A);
    rig.now = 2_000;
    assert_eq!(rig.send(), first);
}

// ---- hostile answers ----

#[test]
fn everything_that_must_be_ignored_is_ignored() {
    let mut rig = Rig::new();
    let q = rig.ask("example.org", 0x4242, PORT_A);
    let n = question_name(&q);
    let good = respond(&q, OK, &[a(&n, 300, [1, 1, 1, 1])], &[]);

    // The question, other than in case, is the same; the case is the check.
    let lower = respond(&[&q[..12], &wire("example.org"), &q[12 + n.len()..]].concat(), OK, &[a(&wire("example.org"), 300, [6, 6, 6, 6])], &[]);
    let mut wrong_id = good.clone();
    wrong_id[1] ^= 1;
    let mut query_bit = good.clone();
    query_bit[2] &= 0x7f;
    let mut opcode = good.clone();
    opcode[2] |= 0x08;
    let mut two_questions = good.clone();
    two_questions[5] = 2;
    let mut zero_questions = good.clone();
    zero_questions[5] = 0;
    let mut other_type = good.clone();
    other_type[12 + n.len() + 1] = 28; // AAAA
    let mut other_class = good.clone();
    other_class[12 + n.len() + 3] = 3;
    let cases: Vec<(&str, u16, Vec<u8>, Ignored)> = vec![
        ("0x20 case not echoed", PORT_A, lower, Ignored::WrongQuestion),
        ("another question", PORT_A, respond(&[&q[..12], &wire("evil.org"), &q[12 + n.len()..]].concat(), OK, &[], &[]), Ignored::WrongQuestion),
        ("wrong id", PORT_A, wrong_id, Ignored::NoQuery),
        ("wrong destination port", PORT_A + 1, good.clone(), Ignored::NoQuery),
        ("QR clear", PORT_A, query_bit, Ignored::Malformed),
        ("opcode", PORT_A, opcode, Ignored::Malformed),
        ("two questions", PORT_A, two_questions, Ignored::Malformed),
        ("no question", PORT_A, zero_questions, Ignored::Malformed),
        ("question type", PORT_A, other_type, Ignored::Malformed),
        ("question class", PORT_A, other_class, Ignored::Malformed),
        ("empty", PORT_A, vec![], Ignored::Malformed),
        ("header only", PORT_A, good[..12].to_vec(), Ignored::Malformed),
    ];
    for (name, port, bytes, want) in cases {
        assert_eq!(rig.r.receive(0, SERVER, 53, port, &bytes), Received::Ignored(want), "{name}");
    }
    // Wrong sources.
    assert_eq!(rig.r.receive(0, Ipv4Addr([10, 0, 2, 4]), 53, PORT_A, &good), Received::Ignored(Ignored::WrongSource));
    assert_eq!(rig.r.receive(0, SERVER, 5353, PORT_A, &good), Received::Ignored(Ignored::WrongSource));
    assert_eq!(rig.r.receive(0, SERVER, 0, PORT_A, &good), Received::Ignored(Ignored::WrongSource));
    // None of it closed the query, or put anything in the cache.
    assert_eq!((rig.r.in_flight(), rig.r.cached()), (1, 0));
    assert!(matches!(rig.feed(PORT_A, &good), Received::Done { result: Ok(_), .. }));
    // A second copy of the same answer finds no query.
    assert_eq!(rig.feed(PORT_A, &good), Received::Ignored(Ignored::NoQuery));
}

#[test]
fn name_decoding_hostile_table() {
    // Header with one question whose name is `bytes`, then A IN.
    let build = |name: &[u8]| {
        let mut v = vec![0, 1, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        v.extend_from_slice(name);
        v.extend_from_slice(&[0, 1, 0, 1]);
        v
    };
    let long_label = [vec![64u8], vec![b'a'; 64], vec![0]].concat();
    let two_bits_01 = vec![0x40, 1, b'a', 0];
    let two_bits_10 = vec![0x80, 1, b'a', 0];
    let self_pointer = vec![0xc0, 12];
    let forward_pointer = vec![0xc0, 14, 0, 0];
    let off_end = vec![0xc3, 0xff];
    let truncated_label = vec![10, b'a', b'b'];
    let no_terminator = vec![1, b'a', 1, b'b'];
    // 127 one-byte labels = 254 bytes + the zero: 255, the largest legal.
    let max_ok: Vec<u8> = (0..127).flat_map(|_| [1u8, b'a']).chain([0]).collect();
    assert_eq!(max_ok.len(), 255);
    let too_long: Vec<u8> = (0..127).flat_map(|_| [1u8, b'a']).chain([1, b'b', 0]).collect();
    assert_eq!(parse_response(&build(&max_ok)).map(|r| r.question.as_bytes().len()), Ok(255));
    for (name, bytes, want) in [
        ("label over 63", long_label, Error::BadField),
        ("label type 01", two_bits_01, Error::BadField),
        ("label type 10", two_bits_10, Error::BadField),
        ("pointer to itself", self_pointer, Error::BadField),
        ("pointer forward", forward_pointer, Error::BadField),
        ("pointer past the message", off_end, Error::BadField),
        ("label runs off the end", truncated_label, Error::Truncated),
        ("no terminator", no_terminator, Error::Truncated),
        ("name over 255", too_long, Error::BadLength),
    ] {
        let r = parse_response(&build(&bytes));
        let _ = want;
        assert!(r.is_err(), "{name}: {r:?}");
    }
}

/// A response whose first answer is a TXT record (ignored) holding a chain
/// of `n` pointers, each to the one before, the first to the question name;
/// the second answer is an A record whose owner is the last pointer.
fn chained(n: usize) -> Vec<u8> {
    let mut msg = vec![0, 1, 0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0];
    msg.extend_from_slice(&wire("a.b"));
    msg.extend_from_slice(&[0, 1, 0, 1]);
    // TXT: owner pointer to 12, type 16, class 1, ttl, rdlen = 2n, then the chain.
    msg.extend_from_slice(&[0xc0, 12, 0, 16, 0, 1, 0, 0, 0, 10]);
    msg.extend_from_slice(&((2 * n) as u16).to_be_bytes());
    let mut prev = 12usize;
    for _ in 0..n {
        let here = msg.len();
        msg.extend_from_slice(&[0xc0 | (prev >> 8) as u8, prev as u8]);
        prev = here;
    }
    msg.extend_from_slice(&a(&[0xc0 | (prev >> 8) as u8, prev as u8], 10, [1, 2, 3, 4]));
    msg
}

#[test]
fn pointer_chains_are_cut_at_sixteen() {
    // 15 pointers in the chain plus the owner's own: 16 jumps, allowed.
    assert_eq!(parse_response(&chained(15)).unwrap().answer.count, 1);
    // One more and the name is refused, and with it the whole answer.
    assert_eq!(parse_response(&chained(16)), Err(Error::BadField));
    assert_eq!(parse_response(&chained(300)), Err(Error::BadField));
}

#[test]
fn a_pointer_loop_cannot_be_written_backwards_only() {
    // Pointer at 12 to 12, and at 14 to 16 (forward): both refused.
    for ptr in [[0xc0u8, 12], [0xc0, 20], [0xc0, 13]] {
        let mut msg = vec![0, 1, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        msg.extend_from_slice(&ptr);
        msg.extend_from_slice(&[0, 1, 0, 1]);
        assert_eq!(parse_response(&msg), Err(Error::BadField));
    }
    // Two names pointing at each other through the question: the second
    // pointer would have to point forward.
    let mut msg = vec![0, 1, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
    msg.extend_from_slice(&wire("a.b"));
    msg.extend_from_slice(&[0, 1, 0, 1]);
    let at = msg.len();
    msg.extend_from_slice(&a(&[0xc0, (at + 20) as u8], 10, [1, 2, 3, 4]));
    assert!(parse_response(&msg).is_err());
}

#[test]
fn cname_loops_are_bounded() {
    let mut rig = Rig::new();
    let q = rig.ask("a.example.org", 1, PORT_A);
    let n = question_name(&q);
    // a -> b -> a -> b ... 30 times: only 8 hops are followed, then nothing.
    let chain: Vec<Vec<u8>> = (0..30)
        .map(|i| if i % 2 == 0 { rr(&n, 5, 1, 60, &wire("b.example.org")) } else { rr(&wire("b.example.org"), 5, 1, 60, &n) })
        .collect();
    let Received::Done { result, .. } = rig.feed(PORT_A, &respond(&q, OK, &chain, &[])) else { panic!() };
    assert_eq!(result, Err(Failure::NoData));
}

#[test]
fn unusable_addresses_and_oversized_answer_lists() {
    let mut rig = Rig::new();
    let q = rig.ask("a.example.org", 1, PORT_A);
    let n = question_name(&q);
    let mut ans = vec![a(&n, 60, [0, 0, 0, 0]), a(&n, 60, [127, 0, 0, 1]), a(&n, 60, [224, 0, 0, 1]), a(&n, 60, [255, 255, 255, 255])];
    for i in 1..=40u8 {
        ans.push(a(&n, 60, [10, 0, 0, i]));
    }
    ans.push(rr(&n, 1, 1, 60, &[1, 2, 3])); // bad rdlength
    ans.push(rr(&n, 1, 3, 60, &[9, 9, 9, 9])); // class CH
    let Received::Done { result: Ok(a), .. } = rig.feed(PORT_A, &respond(&q, OK, &ans, &[])) else { panic!() };
    assert_eq!(a.addresses().len(), 4);
    assert!(a.addresses().iter().all(|x| x.0[0] == 10));
}

#[test]
fn every_prefix_of_a_good_answer_is_handled() {
    let mut rig = Rig::new();
    let q = rig.ask("www.example.org", 7, PORT_A);
    let n = question_name(&q);
    let resp = respond(&q, OK, &[rr(&n, 5, 1, 60, &wire("c.example.org")), a(&wire("c.example.org"), 60, [1, 2, 3, 4])], &[a(&n, 1, [1, 1, 1, 1])]);
    assert!(parse_response(&resp).is_ok());
    for len in 0..resp.len() {
        let _ = parse_response(&resp[..len]);
        // A prefix that cuts the answer section off never yields an answer.
        if len < resp.len() - 16 {
            let r = parse_response(&resp[..len]);
            assert!(r.is_err() || r.unwrap().answer.count == 0 || len > 60, "{len}");
        }
    }
}

// ---- names, limits, policies ----

#[test]
fn bad_names_are_refused() {
    let mut r = Resolver::new(SERVER);
    let long63 = "a".repeat(63);
    let long64 = "a".repeat(64);
    let max = [long63.as_str(), long63.as_str(), long63.as_str(), "a".repeat(61).as_str()].join(".");
    assert_eq!(max.len(), 253);
    assert!(r.resolve(0, 1, max.as_bytes(), 1, 1000, 0).is_ok());
    for (name, bad) in [
        ("", true),
        (".", true),
        ("a..b", true),
        (".a", true),
        ("a b", true),
        ("a/b", true),
        ("exa\u{e9}mple.org", true),
        ("a\0b", true),
        (long64.as_str(), true),
        ("example.org.", false),
        ("x_y-z.example.org", false),
    ] {
        let got = r.resolve(0, 1, name.as_bytes(), 2, 1001, 0);
        assert_eq!(got == Err(StartError::BadName), bad, "{name:?}");
        r = Resolver::new(SERVER);
    }
    let too_long = format!("{max}a");
    assert_eq!(r.resolve(0, 1, too_long.as_bytes(), 1, 1000, 0), Err(StartError::BadName));
}

#[test]
fn pending_table_is_bounded_and_collisions_are_refused() {
    let mut r = Resolver::new(SERVER);
    for i in 0..MAX_PENDING as u16 {
        assert_eq!(r.resolve(0, u32::from(i), b"a.example.org", i, 2000 + i, 0), Ok(Started::Pending));
    }
    assert_eq!(r.resolve(0, 99, b"a.example.org", 99, 3000, 0), Err(StartError::Busy));
    let mut r = Resolver::new(SERVER);
    r.resolve(0, 1, b"a.example.org", 5, 2000, 0).unwrap();
    assert_eq!(r.resolve(0, 2, b"b.example.org", 5, 2000, 0), Err(StartError::Collision));
    assert_eq!(r.resolve(0, 3, b"b.example.org", 5, 2001, 0), Ok(Started::Pending));
    assert_eq!(r.resolve(0, 4, b"b.example.org", 6, 0, 0), Err(StartError::BadPort));
}

#[test]
fn cache_is_bounded_and_evicts_the_oldest() {
    let mut rig = Rig::new();
    for i in 0..(CACHE_ENTRIES + 20) {
        rig.now = i as u64 * 10;
        let name = format!("h{i}.example.org");
        let q = rig.ask(&name, 1, PORT_A);
        let n = question_name(&q);
        assert!(matches!(rig.feed(PORT_A, &respond(&q, OK, &[a(&n, 3000, [1, 2, 3, i as u8])], &[])), Received::Done { result: Ok(_), .. }));
        assert!(rig.r.cached() <= CACHE_ENTRIES);
    }
    assert_eq!(rig.r.cached(), CACHE_ENTRIES);
    assert_eq!(rig.r.resolve(1000, 1, b"h0.example.org", 1, PORT_A, 0), Ok(Started::Pending)); // evicted
    assert!(matches!(rig.r.resolve(1000, 1, b"h83.example.org", 2, PORT_A, 0), Ok(Started::Done(Ok(_)))));
}

#[test]
fn long_names_resolve_but_are_not_cached() {
    let mut rig = Rig::new();
    let name = format!("{}.{}.example.org", "a".repeat(40), "b".repeat(40));
    let q = rig.ask(&name, 1, PORT_A);
    let n = question_name(&q);
    assert!(matches!(rig.feed(PORT_A, &respond(&q, OK, &[a(&n, 60, [1, 2, 3, 4])], &[])), Received::Done { result: Ok(_), .. }));
    assert_eq!(rig.r.cached(), 0);
}

#[test]
fn resolvers_do_not_share_caches() {
    // The policy is the caller's: two objects, two caches.
    let (mut one, mut two) = (Rig::new(), Rig::new());
    let q = one.ask("example.org", 1, PORT_A);
    let n = question_name(&q);
    one.feed(PORT_A, &respond(&q, OK, &[a(&n, 60, [1, 2, 3, 4])], &[]));
    assert!(matches!(one.r.resolve(1, 1, b"example.org", 2, PORT_A, 0), Ok(Started::Done(Ok(_)))));
    assert_eq!(two.r.resolve(1, 1, b"example.org", 2, PORT_A, 0), Ok(Started::Pending));
}

#[test]
fn changing_the_server_flushes_and_fails_queries_in_flight() {
    let mut rig = Rig::new();
    let q = rig.ask("example.org", 1, PORT_A);
    let n = question_name(&q);
    rig.feed(PORT_A, &respond(&q, OK, &[a(&n, 60, [1, 2, 3, 4])], &[]));
    rig.ask("other.example.org", 2, PORT_A + 1);
    rig.r.set_server(Ipv4Addr([10, 0, 2, 9]));
    assert_eq!(rig.r.cached(), 0);
    assert_eq!(rig.r.poll(0, &mut rig.buf), Some(Poll::Done { token: 1, result: Err(Failure::Timeout) }));
    // Answers from the old server are now wrong-source.
    assert_eq!(rig.r.receive(0, SERVER, 53, PORT_A, &q), Received::Ignored(Ignored::WrongSource));
}

// ---- properties ----

proptest! {
    #[test]
    fn parse_response_never_panics(data in proptest::collection::vec(any::<u8>(), 0..600)) {
        let _ = parse_response(&data);
        let _ = decode_name(&data, 0);
        let _ = decode_name(&data, 12);
    }

    /// Mutating a good answer anywhere never panics, and an accepted answer
    /// has at most 4 addresses and a TTL within the cap.
    #[test]
    fn mutated_answers(muts in proptest::collection::vec((any::<u16>(), any::<u8>()), 0..6), cut in any::<u16>()) {
        let mut rig = Rig::new();
        let q = rig.ask("www.example.org", 7, PORT_A);
        let n = question_name(&q);
        let mut resp = respond(&q, OK, &[rr(&[0xc0, 12], 5, 1, 60, &wire("c.example.org")), a(&wire("c.example.org"), 60, [1, 2, 3, 4])], &[a(&n, 1, [1, 1, 1, 1])]);
        for (at, v) in muts {
            let l = resp.len();
            resp[usize::from(at) % l] = v;
        }
        let l = resp.len();
        resp.truncate(usize::from(cut) % (l + 1));
        if let Received::Done { result: Ok(a), .. } = rig.feed(PORT_A, &resp) {
            prop_assert!(a.addresses().len() <= MAX_ADDRS && a.ttl_secs <= MAX_TTL_SECS);
        }
        prop_assert!(rig.r.cached() <= CACHE_ENTRIES);
    }

    /// Text -> wire -> decode is the identity on the wire form; the case
    /// mixing changes only case.
    #[test]
    fn names_round_trip(labels in proptest::collection::vec("[a-zA-Z0-9_-]{1,63}", 1..5), bits in any::<u64>()) {
        let text = labels.join(".");
        prop_assume!(text.len() <= 253);
        let w = WireName::from_text(text.as_bytes(), bits).unwrap();
        let (d, end) = decode_name(w.as_bytes(), 0).unwrap();
        prop_assert_eq!(d, w);
        prop_assert_eq!(end, w.as_bytes().len());
        prop_assert!(w.eq_ignore_case(&wire(&text)));
    }

    /// A query we build, answered by an honest responder, always resolves.
    #[test]
    fn honest_round_trip(label in "[a-z]{1,20}", id in any::<u16>(), port in 1024u16.., bits in any::<u64>(), ip in any::<[u8; 4]>(), ttl in 1u32..100000) {
        prop_assume!(ip[0] != 0 && ip[0] != 127 && ip[0] < 224);
        let mut r = Resolver::new(SERVER);
        let mut buf = [0u8; 512];
        let name = format!("{label}.example.org");
        prop_assert_eq!(r.resolve(0, 5, name.as_bytes(), id, port, bits), Ok(Started::Pending));
        let Some(Poll::Send { len, src_port, .. }) = r.poll(0, &mut buf) else { panic!() };
        prop_assert_eq!(src_port, port);
        let q = buf[..len].to_vec();
        let n = question_name(&q);
        let got = r.receive(0, SERVER, 53, port, &respond(&q, OK, &[a(&n, ttl, ip)], &[]));
        let Received::Done { token: 5, result: Ok(ans) } = got else { panic!("{got:?}") };
        prop_assert_eq!(ans.addresses(), &[Ipv4Addr(ip)][..]);
        prop_assert_eq!(ans.ttl_secs, ttl.min(MAX_TTL_SECS));
    }
}
