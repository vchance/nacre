//! The channel between the shell and the `tls` program (docs/design-tls.md 4 and 9, `nacre-tlswire`): the shell trusts nothing it
//! reads from the other end, so every number the other end can make is tried. The input is the label and four words of a call, then
//! the first page of the pool as the job.
//!
//! * a call that is a message must come back the same from `pack` and `unpack`, whatever made it, and what it says
//!   (`Refused`'s `Display`) is not empty and is plain ASCII, whatever the numbers in it are;
//! * a page is a job or is not; a job that is read has a name of the characters a host name has, within its lengths, and written again
//!   it reads back the same.
//!
//! Run with `cargo +nightly fuzz run tls_wire` from the repository root.
#![no_main]

use std::fmt::Write;

use libfuzzer_sys::fuzz_target;
use nacre_tlswire::{Job, JobRead, Message, NAME_MOST, REQUEST_MOST};

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 + 32 {
        return;
    }
    let label = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let mut words = [0u64; 4];
    for (i, word) in words.iter_mut().enumerate() {
        *word = u64::from_le_bytes(data[4 + i * 8..12 + i * 8].try_into().unwrap());
    }
    // The labels the protocol has, as often as any other.
    let label = match data.get(36).map(|b| b % 4) {
        Some(0) => nacre_tlswire::label::DATA,
        Some(1) => nacre_tlswire::label::END,
        Some(2) => nacre_tlswire::label::NOTE,
        _ => label,
    };
    if let Some(message) = Message::unpack(label, words) {
        let (again, again_words) = message.pack();
        assert_eq!(Message::unpack(again, again_words), Some(message), "{message:?}");
        if let Message::End(refused) = message {
            let mut said = String::new();
            write!(said, "{refused}").unwrap();
            assert!(!said.is_empty() && said.is_ascii() && !said.contains(['\r', '\n', '\x1b']), "{said:?}");
        }
    }
    let page = &data[37.min(data.len())..];
    let mut full = vec![0u8; 4096];
    let n = page.len().min(full.len());
    full[..n].copy_from_slice(&page[..n]);
    for candidate in [page, &full[..]] {
        if let Some(job) = JobRead::read(candidate) {
            assert!(job.name_len >= 1 && job.name_len <= NAME_MOST && job.request_len <= REQUEST_MOST && job.port != 0);
            assert!(job.name().bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')));
            let mut written = vec![0u8; 4096];
            let made = Job { name: job.name(), port: job.port, badge: job.badge, request: job.request() }.write(&mut written);
            assert!(made);
            let back = JobRead::read(&written).expect("a job that was written is read");
            assert_eq!((back.name(), back.port, back.badge, back.request()), (job.name(), job.port, job.badge, job.request()));
        }
    }
});
