use nacre_start::*;

fn sample() -> Vec<u8> {
    let mut out = vec![0xaa; 4096];
    let handles = [
        Handle { name: "console", kind: kind::CONSOLE, slot: 0, rights: 3 },
        Handle { name: "budget", kind: kind::BUDGET, slot: 60, rights: 8 },
    ];
    let n = write(&mut out, &[b"/bin/x", b"", b"two words"], &[b"A=1"], &handles, 0x7000).unwrap();
    out.truncate(n);
    out
}

#[test]
fn what_is_written_is_read() {
    let bytes = sample();
    assert_eq!(length(&bytes), Ok(bytes.len()));
    let start = parse(&bytes).unwrap();
    assert_eq!(start.args().collect::<Vec<_>>(), [&b"/bin/x"[..], b"", b"two words"]);
    assert_eq!(start.env().collect::<Vec<_>>(), [b"A=1"]);
    assert_eq!(start.handle("budget"), Some(Handle { name: "budget", kind: kind::BUDGET, slot: 60, rights: 8 }));
    assert_eq!(start.handle("files"), None);
    assert_eq!(start.handles().len(), 2);
    assert_eq!(start.status_address(), 0x7000);
    // What follows the block in its pages is not looked at.
    let mut longer = bytes.clone();
    longer.extend([0xff; 100]);
    assert!(parse(&longer).is_ok());
}

#[test]
fn nothing_at_all() {
    let mut out = [0; 64];
    let n = write(&mut out, &[], &[], &[], 0x1000).unwrap();
    let start = parse(&out[..n]).unwrap();
    assert_eq!((start.args().len(), start.env().len(), start.handles().len()), (0, 0, 0));
}

#[test]
fn what_does_not_fit_is_not_written() {
    let mut out = vec![0; MOST * 2];
    assert_eq!(write(&mut out, &[b"a\0b"], &[], &[], 0x1000), Err(Error::Text));
    assert_eq!(write(&mut out, &[], &[], &[], 0x1001), Err(Error::Status));
    assert_eq!(write(&mut out, &[], &[], &[], 0), Err(Error::Status));
    assert_eq!(write(&mut out, &[&[b'a'; MOST]], &[], &[], 0x1000), Err(Error::Length));
    assert_eq!(write(&mut out, &[b"".as_slice(); COUNT + 1], &[], &[], 0x1000), Err(Error::Count));
    assert_eq!(write(&mut out[..10], &[], &[], &[], 0x1000), Err(Error::Length));
}

#[test]
fn every_cut_and_every_changed_byte() {
    let bytes = sample();
    for n in 0..bytes.len() {
        assert!(parse(&bytes[..n]).is_err(), "cut at {n}");
    }
    for at in 0..bytes.len() {
        for bit in 0..8 {
            let mut bad = bytes.clone();
            bad[at] ^= 1 << bit;
            // Refused or not, everything can be walked.
            if let Ok(start) = parse(&bad) {
                let _ = start.args().map(<[u8]>::len).sum::<usize>();
                let _ = start.env().count();
                let _ = start.handles().count();
            }
        }
    }
}

#[test]
fn offsets_outside_are_refused() {
    let bytes = sample();
    let patched = |at: usize, value: u32| {
        let mut bad = bytes.clone();
        bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
        parse(&bad).map(|_| ())
    };
    // The first argument's offset, then its length.
    assert_eq!(patched(40, 0), Err(Error::Offset));
    assert_eq!(patched(40, u32::MAX), Err(Error::Offset));
    assert_eq!(patched(44, u32::MAX), Err(Error::Offset));
    assert_eq!(patched(16, u32::MAX), Err(Error::Count));
    assert_eq!(patched(16, 200), Err(Error::Length));
    assert_eq!(patched(12, u32::MAX), Err(Error::Length));
    // The word a later version would use.
    assert_eq!(patched(28, 1), Err(Error::Version));
}

#[test]
fn exit_codes() {
    assert_eq!(code(0), None);
    assert_eq!(code(said(0)), Some(0));
    assert_eq!(code(said(u32::MAX)), Some(u32::MAX));
    assert_eq!(code(u64::MAX), None);
}

const EXPORTS: &[(&[u8], u64)] = &[(b"luaopen_vector", 0x1000), (b"", 7)];

fn with_libraries() -> Vec<u8> {
    let mut out = vec![0xaa; 4096];
    let handles = [Handle { name: "console", kind: kind::CONSOLE, slot: 0, rights: 3 }];
    let mapped = [Library { name: b"vector.so", exports: EXPORTS }, Library { name: b"libempty.so", exports: &[] }];
    let libraries = Libraries { mapped: &mapped, starts: &[0x2000, 0x3000] };
    let n = write_with(&mut out, &[b"/bin/x"], &[b"A=1"], &handles, 0x7000, &libraries).unwrap();
    out.truncate(n);
    out
}

#[test]
fn libraries_are_read_as_written() {
    let bytes = with_libraries();
    assert_eq!(bytes[8], WITH_LIBRARIES as u8);
    let start = parse(&bytes).unwrap();
    assert_eq!(start.args().collect::<Vec<_>>(), [b"/bin/x"]);
    assert_eq!(start.env().collect::<Vec<_>>(), [b"A=1"]);
    assert_eq!(start.handles().len(), 1);
    assert_eq!(start.libraries().collect::<Vec<_>>(), [&b"vector.so"[..], b"libempty.so"]);
    assert_eq!(start.exports(0).collect::<Vec<_>>(), EXPORTS);
    assert_eq!(start.exports(1).count(), 0);
    assert_eq!(start.exports(2).count(), 0);
    assert_eq!(start.starts().collect::<Vec<_>>(), [0x2000, 0x3000]);
}

#[test]
fn a_block_with_no_library_is_version_1() {
    let bytes = sample();
    assert_eq!(bytes[8], VERSION as u8);
    let start = parse(&bytes).unwrap();
    assert_eq!((start.libraries().len(), start.starts().len(), start.exports(0).count()), (0, 0, 0));
    let libraries = Libraries { mapped: &[], starts: &[1] };
    assert_eq!(write_with(&mut vec![0; 4096], &[], &[], &[], 0x1000, &libraries), Err(Error::Count));
}

#[test]
fn every_cut_and_every_changed_byte_with_libraries() {
    let bytes = with_libraries();
    for n in 0..bytes.len() {
        assert!(parse(&bytes[..n]).is_err(), "cut at {n}");
    }
    for at in 0..bytes.len() {
        for bit in 0..8 {
            let mut bad = bytes.clone();
            bad[at] ^= 1 << bit;
            if let Ok(start) = parse(&bad) {
                let _ = start.libraries().map(<[u8]>::len).sum::<usize>();
                for library in 0..start.libraries().len() {
                    let _ = start.exports(library).count();
                }
                let _ = start.starts().count();
            }
        }
    }
}
