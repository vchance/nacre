//! The records of NTS key establishment (RFC 8915 section 4), which are the server's.
//!
//! What is taken is within its bounds, and an answer that is whole stays the same with more after it.
//!
//! Run with `cargo +nightly fuzz run nts_ke` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_nts::ke::{self, COOKIE_MOST, COOKIES_MOST, Refused};

fuzz_target!(|data: &[u8]| {
    let _ = nacre_nts::cert::validity(data);
    let got = ke::answer(data);
    if let Ok(answer) = &got {
        assert!(!answer.cookies.is_empty() && answer.cookies.len() <= COOKIES_MOST);
        assert!(answer.cookies.iter().all(|c| !c.is_empty() && c.len() <= COOKIE_MOST && c.len() % 4 == 0));
        assert_ne!(answer.port, Some(0));
    }
    if !matches!(got, Err(Refused::Short)) && data.len() < ke::ANSWER_MOST {
        let mut longer = data.to_vec();
        longer.push(0);
        assert_eq!(ke::answer(&longer), got);
    }
});
