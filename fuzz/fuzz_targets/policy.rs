//! Compares the reader of policy files with the `toml` crate
//! (`docs/design-policy-file.md` 6): **whatever ours takes, `toml` takes too,
//! with the same tables, keys and values and no others.** A difference would
//! be a file that says one thing here and more in watoots. What ours refuses
//! is not looked at: it takes less than TOML on purpose.
//!
//! And what the policy then means must not panic, must be within the limits,
//! and every path of it must be one that is resolved and that the command line
//! would take.
//!
//! Run with `cargo +nightly fuzz run policy` from the repository root.
#![no_main]

use console::policy::{Policy, Vars, Which, resolve, say_refused};
use console::shell::{LIBS, MEM_LEAST, MEM_MOST, READS};
use console::toml::{Document, ITEMS, KEYS, Value};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    compare(data);
    mean(data);
    // The two tables every policy needs, so that more of them mean something.
    let mut whole = data.to_vec();
    whole.extend_from_slice(b"\n[determinism]\nenabled = false\n[signature]\nrequired = false\n");
    compare(&whole);
    mean(&whole);
});

fn compare(data: &[u8]) {
    let Ok(ours) = Document::read(data) else { return };
    let text = std::str::from_utf8(data).expect("ours takes text alone");
    let theirs: toml::Table = toml::from_str(text).expect("ours took what toml does not");
    assert_eq!(ours.tables().count(), theirs.len());
    let mut keys = 0;
    for (name, _) in ours.tables() {
        let table = theirs[name].as_table().expect("a table");
        for entry in ours.entries().filter(|entry| entry.table == name) {
            let value = match entry.key.split_once('.') {
                Some((first, second)) => &table[first][second],
                None => &table[entry.key],
            };
            same(entry.value, value);
            keys += 1;
        }
        // And no key that ours went over: those of a table in it count each.
        let dotted = |key: &str| ours.entries().any(|e| e.table == name && e.key.split_once('.').is_some_and(|(first, _)| first == key));
        let count: usize = table.iter().map(|(key, value)| if dotted(key) { value.as_table().expect("a table").len() } else { 1 }).sum();
        assert_eq!(count, ours.entries().filter(|entry| entry.table == name).count());
    }
    assert_eq!(keys, ours.entries().count());
    assert!(keys <= KEYS);
}

fn same(ours: Value<'_>, theirs: &toml::Value) {
    match (ours, theirs) {
        (Value::Text(a), toml::Value::String(b)) => assert_eq!(a, b),
        (Value::Whole(a), toml::Value::Integer(b)) => assert_eq!(i64::try_from(a), Ok(*b)),
        (Value::Truth(a), toml::Value::Boolean(b)) => assert_eq!(a, *b),
        (Value::List(a), toml::Value::Array(b)) => {
            assert!(b.len() <= ITEMS);
            assert_eq!(a.count(), b.len());
            a.zip(b).for_each(|((_, a), b)| same(a, b));
        }
        (Value::Table(a), toml::Value::Table(b)) => {
            assert!(b.len() <= ITEMS);
            assert_eq!(a.count(), b.len());
            a.for_each(|(name, a)| same(a, &b[name]));
        }
        (ours, theirs) => panic!("{ours:?} is {theirs:?}"),
    }
}

fn mean(data: &[u8]) {
    let refused = |why| say_refused(&mut String::new(), &why).expect("it can be said");
    let policy = match Policy::read(data) {
        Ok(policy) => policy,
        Err(why) => return refused(why),
    };
    // One that is not used is refused: only those that may be are given.
    let used = |name: &str| data.windows(name.len()).any(|part| part == name.as_bytes());
    let given = [used("${workspace}").then_some(("workspace", "/w")), used("${stick}").then_some(("stick", "V-0:"))];
    let mut paths = Vec::new();
    let vars = Vars { plugin_dir: "/opt/p", given: &given };
    if let Err(why) = policy.paths(&vars, &mut |which, path| paths.push((which, path.to_string()))) {
        return refused(why);
    }
    for (_, path) in &paths {
        let mut again = String::new();
        assert_eq!(resolve(path, &mut again), Ok(()));
        assert_eq!(&again, path);
    }
    let folders = paths.iter().filter(|(which, _)| *which != Which::Lib).count();
    assert!(folders <= READS && paths.len() - folders <= LIBS);
    let launch = policy.launch("/x", "", paths.iter().map(|(which, path)| (*which, path.as_str()))).expect("room for each");
    assert_eq!(launch.writes.count_ones() as usize, paths.iter().filter(|(which, _)| *which == Which::Write).count());
    assert!(launch.mem.is_none_or(|bytes| (MEM_LEAST..=MEM_MOST).contains(&bytes) && bytes % 4096 == 0));
}
