//! The body of the `tls_wire` fuzz target (fuzz/fuzz_targets/tls_wire.rs) on a million inputs made by a small generator: a smoke test that
//! the target's own assertions hold where no fuzzer runs (the nightly run is the real one).
use std::fmt::Write;

use nacre_tlswire::{Job, JobRead, Message, NAME_MOST, REQUEST_MOST, label};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn one(rng: &mut Rng) {
    let (mut words, labels) = ([0u64; 4], [label::DATA, label::END, label::NOTE, rng.next() as u32]);
    for w in &mut words {
        // Small numbers as often as any: the codes and lengths of the protocol are small.
        *w = if rng.next() % 3 == 0 { rng.next() } else { rng.next() % 40 };
    }
    let label = labels[(rng.next() % 4) as usize];
    if let Some(message) = Message::unpack(label, words) {
        let (again, again_words) = message.pack();
        assert_eq!(Message::unpack(again, again_words), Some(message), "{message:?}");
        if let Message::End(refused) = message {
            let mut said = String::new();
            write!(said, "{refused}").unwrap();
            assert!(!said.is_empty() && said.is_ascii() && !said.contains(['\r', '\n', '\x1b']), "{said:?}");
        }
    }
    // A page: a good job with a few bytes changed, or noise.
    let mut page = vec![0u8; 4096];
    Job { name: "host.test", port: 443, badge: 7, request: b"GET / HTTP/1.0\r\n\r\n" }.write(&mut page);
    for _ in 0..rng.next() % 6 {
        let at = (rng.next() % 300) as usize;
        page[at] = rng.next() as u8;
    }
    if rng.next() % 50 == 0 {
        page.truncate((rng.next() % 4096) as usize);
    }
    if let Some(job) = JobRead::read(&page) {
        assert!(job.name_len >= 1 && job.name_len <= NAME_MOST && job.request_len <= REQUEST_MOST && job.port != 0);
        assert!(job.name().bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')));
        let mut written = vec![0u8; 4096];
        assert!(Job { name: job.name(), port: job.port, badge: job.badge, request: job.request() }.write(&mut written), "{:?} {} {}", job.name(), job.name_len, job.request_len);
        let back = JobRead::read(&written).expect("a job that was written is read");
        assert_eq!((back.name(), back.port, back.badge, back.request()), (job.name(), job.port, job.badge, job.request()));
    }
}

#[test]
fn the_fuzz_target_holds_on_made_up_inputs() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..1_000_000 {
        one(&mut rng);
    }
}
