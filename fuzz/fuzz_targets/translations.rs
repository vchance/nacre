//! Feeds the reader of the shell's store of translated WebAssembly files arbitrary bytes, as the file and as its lines with the digest
//! they would need (`docs/design-wasm-direct.md`, sections 3 and 8). It must never panic, what it takes must be within the list's bounds and
//! write back as the same bytes, and no change to such a list may panic or leave the bounds.
//!
//! Run with `cargo +nightly fuzz run translations` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_linker::list::seal;
use nacre_linker::translations::{BYTES_MOST, ENTRIES_MOST, Entry, FILE_MOST, Translations, copy_of, hint, is_copy};

fuzz_target!(|data: &[u8]| {
    look(data);
    if let Ok(lines) = core::str::from_utf8(data) {
        look(&seal("nacre translations 1\n", lines));
        // `hint` takes any name and gives one the list keeps.
        let name = hint(lines);
        let entry = Entry { wasm: [1; 32], translator: [2; 32], copy: [3; 32], size: 1, secs: 0, name };
        assert!(Translations::default().insert(entry, &[2; 32]).is_ok());
    }
});

fn look(file: &[u8]) {
    let Ok(list) = Translations::read(file) else { return };
    assert!(list.entries().len() <= ENTRIES_MOST && file.len() <= FILE_MOST && list.bytes() <= BYTES_MOST);
    assert_eq!(list.write(), file);
    for entry in list.entries() {
        assert!(is_copy(&copy_of(&entry.wasm)));
        assert_eq!(list.find(&entry.wasm, &entry.translator), Some(entry));
        let mut after = list.clone();
        assert_eq!(after.remove(&entry.wasm).as_ref(), Some(entry));
        assert!(!after.names(&entry.wasm));
        // The same entry again replaces itself, and makes every entry of another translator stale.
        let mut again = list.clone();
        assert!(again.insert(entry.clone(), &entry.translator).is_ok());
        assert!(again.entries().len() <= ENTRIES_MOST && again.bytes() <= BYTES_MOST);
        assert!(again.entries().iter().all(|had| had.translator == entry.translator));
        assert_eq!(again.entries().last(), Some(entry));
        assert!(Translations::read(&again.write()).is_ok());
    }
}
