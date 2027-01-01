//! Feeds the reader of the owner's list of policies arbitrary bytes, as the file
//! and as its lines with the digest they would need (`docs/design-policy-file.md`,
//! section 5). It must never panic, what it takes must be within the list's
//! bounds and write back as the same bytes, and no change to such a list may panic.
//!
//! Run with `cargo +nightly fuzz run policies` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_linker::list::{hash, seal};
use nacre_linker::policies::{ENTRIES_MOST, FILE_MOST, Policies};

fuzz_target!(|data: &[u8]| {
    look(data);
    if let Ok(lines) = core::str::from_utf8(data) {
        look(&seal("nacre policies 1\n", lines));
    }
});

fn look(file: &[u8]) {
    let Ok(list) = Policies::read(file) else { return };
    assert!(list.entries.len() <= ENTRIES_MOST && file.len() <= FILE_MOST);
    assert_eq!(list.write(), file);
    for entry in &list.entries {
        let mut after = list.clone();
        assert_eq!(after.remove(&entry.path).as_ref(), Some(entry));
        assert!(after.at(&entry.path).is_none());
        let _ = list.elsewhere(&entry.program, &entry.path);
        let _ = list.names(&entry.copy);
        let mut again = list.clone();
        assert!(again.put(entry.clone()).is_ok());
        assert_eq!(again, list);
        let _ = hash(entry.path.as_bytes());
    }
}
