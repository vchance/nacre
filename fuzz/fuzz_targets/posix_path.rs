//! How a program's C library reads a path (`docs/design-posix.md` 8.1). The
//! path is a program's own, or what a script in it was given: it must return,
//! never panic, and give a path with no `.`, `..` or empty name, which is in
//! a root only where its names are.
//!
//! Run with `cargo +nightly fuzz run posix_path` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_posix::path::{Full, NAME_MOST, PATH_MOST, below, towards, within};

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(3, |&b| b == 0).map(Full::of);
    let (Some(Ok(path)), Some(Ok(one)), Some(Ok(two))) = (parts.next(), parts.next(), parts.next()) else { return };
    for full in [&path, &one, &two] {
        let bytes = full.bytes();
        assert!(bytes.len() <= PATH_MOST);
        let fine = |name: &[u8]| !matches!(name, b"" | b"." | b"..") && name.len() <= NAME_MOST;
        assert!(bytes.is_empty() || bytes.split(|&b| b == b'/').all(fine));
        // Read again it is the same.
        if !bytes.is_empty() {
            assert_eq!(Full::of(bytes).unwrap().bytes(), bytes);
        }
    }
    let (path, roots) = (path.bytes(), [one.bytes(), two.bytes()]);
    let names = |p: &[u8]| p.split(|&b| b == b'/').filter(|n| !n.is_empty()).map(<[u8]>::to_vec).collect::<Vec<_>>();
    for root in roots {
        assert_eq!(below(path, root).is_some(), names(path).starts_with(&names(root)));
        if let Some(rest) = below(path, root) {
            assert_eq!([names(root), names(rest)].concat(), names(path));
        }
        let above = names(root).len() > names(path).len() && names(root).starts_with(&names(path));
        assert_eq!(towards(path, root), above.then(|| &root[root.len() - names(root)[names(path).len()..].join(&b'/').len()..]).map(|r| r.split(|&b| b == b'/').next().unwrap()));
    }
    match within(path, roots.into_iter()) {
        Some((i, rest)) => {
            assert_eq!(below(path, roots[i]), Some(rest));
            assert!(roots.iter().all(|root| below(path, root).is_none_or(|other| other.len() >= rest.len())));
        }
        None => assert!(roots.iter().all(|root| below(path, root).is_none())),
    }
});
