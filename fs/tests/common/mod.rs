//! What the test files share: comparing a store with the model, and making
//! content.
#![allow(dead_code)]

pub mod world;

use std::collections::BTreeMap;

use nacre_fs::model::{Entry, Model, history_tree_of, observe};
use nacre_fs::format::VERSION_2;
use nacre_fs::*;

/// A stamp for test time `n`: a fixed boot, `n` seconds on both clocks.
pub fn stamp(n: u64) -> Stamp {
    Stamp {
        boot: [0xb0; 16],
        monotonic: n * 1_000_000_000,
        wall: Some(n as i64),
    }
}

/// Bytes that depend on `seed` and on their position, so that a chunk put in
/// the wrong place is seen.
pub fn pattern(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// A short description of how two trees differ, for a failure message.
pub fn difference(got: &BTreeMap<String, Entry>, want: &BTreeMap<String, Entry>) -> String {
    for (path, entry) in want {
        match got.get(path) {
            None => return format!("{path:?} is missing"),
            Some(other) if other.facts != entry.facts => {
                return format!("{path:?}: facts {:?}, expected {:?}", other.facts, entry.facts);
            }
            Some(other) if other.attrs != entry.attrs => return format!("{path:?}: attributes differ"),
            Some(other) if other.bytes != entry.bytes => {
                let at = other.bytes.iter().zip(&entry.bytes).position(|(a, b)| a != b);
                return format!(
                    "{path:?}: content differs at {at:?} (lengths {} and {})",
                    other.bytes.len(),
                    entry.bytes.len()
                );
            }
            Some(_) => {}
        }
    }
    match got.keys().find(|path| !want.contains_key(*path)) {
        Some(path) => format!("{path:?} should not be there"),
        None => "no difference".into(),
    }
}

/// The store's head is the model's head.
pub fn same_head<D: BlockDevice>(fs: &mut Fs<D>, model: &Model) -> Result<(), String> {
    let root = fs.root();
    let got = observe(fs, &root).map_err(|e| format!("reading the head: {e:?}"))?;
    let want = model.tree();
    if got != want {
        return Err(format!("the head: {}", difference(&got, &want)));
    }
    Ok(())
}

/// The store is the model: the head, the set of kept commits, every kept
/// commit's whole tree, and the pins.
pub fn same<D: BlockDevice>(fs: &mut Fs<D>, model: &Model) -> Result<(), String> {
    same_head(fs, model)?;
    let kept: Vec<u64> = fs.commits().map_err(|e| format!("{e:?}"))?.iter().map(|c| c.sequence).collect();
    let want: Vec<u64> = model.commits.keys().copied().collect();
    if kept != want {
        return Err(format!("kept commits {kept:?}, expected {want:?}"));
    }
    let root = fs.root();
    for (&sequence, objects) in &model.commits {
        let old = fs.open_at(&root, sequence).map_err(|e| format!("commit {sequence}: {e:?}"))?;
        let got = observe(fs, &old).map_err(|e| format!("reading commit {sequence}: {e:?}"))?;
        let mut want = history_tree_of(objects);
        if fs.format_version() == VERSION_2 {
            // A file made without history keeps no version of itself, so its
            // earlier attributes are gone too, which section 14.5 allows.
            for (path, entry) in want.iter_mut().filter(|(_, entry)| entry.facts.flags.has(FileFlags::NO_HISTORY)) {
                if got.get(path).is_some_and(|got| got.attrs.is_empty()) {
                    entry.attrs.clear();
                }
            }
        }
        if got != want {
            return Err(format!("commit {sequence}: {}", difference(&got, &want)));
        }
    }
    let pins: BTreeMap<String, u64> = fs.pins().map_err(|e| format!("{e:?}"))?.into_iter().collect();
    if pins != model.pins {
        return Err(format!("pins {pins:?}, expected {:?}", model.pins));
    }
    Ok(())
}

/// The checker passes.
pub fn sound<D: BlockDevice>(fs: &mut Fs<D>) -> Result<(), String> {
    let report = fs.check().map_err(|e| format!("check: {e:?}"))?;
    if !report.ok() {
        return Err(format!("check: {:#?}", report.errors));
    }
    Ok(())
}

/// A pull request runs the long tests in a short form (`NACRE_SHORT`, set by
/// ci.yml): fewer of their cases, chosen to still find the faults each was
/// written for. Everywhere else, the daily run too, they run whole.
pub fn short() -> bool {
    std::env::var_os("NACRE_SHORT").is_some_and(|v| !v.is_empty())
}

/// A new pool on a device of `blocks` blocks in memory.
pub fn fresh(blocks: u64) -> Fs<MemDevice> {
    Fs::format(MemDevice::new(blocks), options()).unwrap()
}

thread_local!(
    /// The format version of the pools this test makes.
    pub static VERSION: std::cell::Cell<u32> =
        std::cell::Cell::new(std::env::var("NACRE_FS_VERSION").ok().and_then(|v| v.parse().ok()).unwrap_or(1))
);

/// The options the tests format with: a fixed identifier and time 1.
pub fn options() -> FormatOptions {
    FormatOptions {
        pool: *b"nacre test pool!",
        name: "test".into(),
        retention: Retention::DEFAULT,
        stamp: stamp(1),
        version: VERSION.get(),
    }
}

/// Runs `change` in a transaction of its own and commits it.
pub fn with<D: BlockDevice, T>(
    fs: &mut Fs<D>,
    durability: Durability,
    change: impl FnOnce(&mut Fs<D>, &mut Txn) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut txn = fs.begin();
    let out = change(fs, &mut txn)?;
    fs.commit(txn, durability)?;
    Ok(out)
}
