//! Feeds the reader of the owner's library list arbitrary bytes, as the file
//! and as its lines with the digest they would need
//! (`docs/design-shared-libraries.md`, stage 3). It must never panic, what it
//! takes must be within the list's bounds and write back as the same bytes,
//! and no change to such a list may panic.
//!
//! Run with `cargo +nightly fuzz run liblist` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_linker::list::{LIBRARIES_MOST, List, USES_MOST, hash};

fuzz_target!(|data: &[u8]| {
    look(data);
    let mut file = b"nacre libraries 1\n".to_vec();
    file.extend_from_slice(data);
    let digest = hash(&file)[..8].iter().fold(0u64, |held, &b| held << 8 | u64::from(b));
    file.extend_from_slice(format!("end {digest:016x}\n").as_bytes());
    look(&file);
});

fn look(file: &[u8]) {
    let Ok(list) = List::read(file) else { return };
    assert!(list.libraries.len() <= LIBRARIES_MOST && list.uses.len() <= USES_MOST);
    assert_eq!(list.write(), file);
    for library in &list.libraries {
        let mut after = list.clone();
        after.remove(&library.hash);
        let _ = list.losses(&after);
        for u in &list.uses {
            let mut with = list.clone();
            let _ = with.allow(&library.hash, u.program.clone());
            let _ = list.losses(&with);
            assert!(List::read(&with.write()) == Ok(with));
        }
    }
}
