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
