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

fn with_output(libraries: bool) -> Vec<u8> {
    let mut out = vec![0xaa; 4096];
    let handles = [
        Handle { name: "console", kind: kind::CONSOLE, slot: 0, rights: 3 },
        Handle { name: "output", kind: kind::OUTPUT, slot: 9, rights: 7 },
        Handle { name: "input", kind: kind::FILE, slot: 10, rights: 1 },
    ];
    let mapped = [Library { name: b"vector.so", exports: EXPORTS }];
    let libs = if libraries { Libraries { mapped: &mapped, starts: &[0x2000] } } else { Libraries::default() };
    let n = write_with(&mut out, &[b"/bin/x"], &[], &handles, 0x7000, &libs).unwrap();
    out.truncate(n);
    out
}

#[test]
fn an_output_is_version_3_and_read_as_written() {
    for libraries in [false, true] {
        let bytes = with_output(libraries);
        assert_eq!(bytes[8], WITH_OUTPUT as u8);
        assert_eq!(length(&bytes), Ok(bytes.len()));
        let start = parse(&bytes).unwrap();
        assert_eq!(start.args().collect::<Vec<_>>(), [b"/bin/x"]);
        let output = start.handle("output").unwrap();
        assert_eq!((output.kind, output.slot, output.rights), (kind::OUTPUT, 9, 7));
        assert_eq!(start.handle("input").unwrap().kind, kind::FILE);
        assert_eq!(start.libraries().len(), usize::from(libraries));
        assert_eq!(start.status_address(), 0x7000);
    }
}

#[test]
fn only_an_output_makes_version_3() {
    // The same handles with no output are written as before, byte for byte as version 1 and 2 are.
    let handles = [Handle { name: "console", kind: kind::CONSOLE, slot: 0, rights: 3 }];
    let (mut a, mut b) = (vec![0; 4096], vec![0; 4096]);
    let n = write(&mut a, &[b"/bin/x"], &[], &handles, 0x7000).unwrap();
    let m = write_with(&mut b, &[b"/bin/x"], &[], &handles, 0x7000, &Libraries::default()).unwrap();
    assert_eq!(a[..n], b[..m]);
    assert_eq!(a[8], VERSION as u8);
    assert_eq!(with_libraries()[8], WITH_LIBRARIES as u8);
    // Two outputs are one too many.
    let two = [Handle { name: "output", kind: kind::OUTPUT, slot: 9, rights: 7 }, Handle { name: "o2", kind: kind::OUTPUT, slot: 10, rights: 7 }];
    assert_eq!(write(&mut a, &[], &[], &two, 0x7000), Err(Error::Count));
}

#[test]
fn a_block_of_the_wrong_version_for_its_handles_is_refused() {
    // Version 3 with no output, and an output in version 1 or 2: not what this crate writes.
    let mut bytes = with_output(false);
    for byte in [VERSION, WITH_LIBRARIES] {
        bytes[8] = byte as u8;
        assert!(parse(&bytes).is_err(), "version {byte} with an output");
    }
    let mut plain = sample();
    plain[8] = WITH_OUTPUT as u8;
    assert!(parse(&plain).is_err());
    let mut libs = with_libraries();
    libs[8] = WITH_OUTPUT as u8;
    assert!(parse(&libs).is_err());
}

#[test]
fn no_libraries_and_yet_exports_or_starts_is_refused() {
    // Version 3 may have no libraries; its exports and start functions are then none.
    let mut bytes = with_output(true);
    bytes[28..32].copy_from_slice(&0u32.to_le_bytes());
    assert!(parse(&bytes).is_err());
    assert!(parse(&with_output(false)).is_ok());
}

#[test]
fn a_handle_is_found_by_its_kind_as_well_as_its_name() {
    let mut out = vec![0xaa; 4096];
    let handles = [
        Handle { name: "output", kind: kind::PATH, slot: 3, rights: 1 },
        Handle { name: "output", kind: kind::OUTPUT, slot: 9, rights: 7 },
    ];
    let n = write_with(&mut out, &[b"/bin/x"], &[], &handles, 0x7000, &Libraries::default()).unwrap();
    let start = parse(&out[..n]).unwrap();
    assert_eq!(start.handle("output").unwrap().kind, kind::PATH);
    assert_eq!(start.handle_of("output", kind::OUTPUT).unwrap().slot, 9);
    assert!(start.handle_of("input", kind::FILE).is_none());
}

#[test]
fn every_cut_and_every_changed_byte_with_an_output() {
    let bytes = with_output(true);
    for cut in 0..bytes.len() {
        let _ = parse(&bytes[..cut]);
    }
    for at in 0..bytes.len() {
        for value in [0u8, 1, 2, 3, 0x7f, 0xff] {
            let mut changed = bytes.clone();
            changed[at] = value;
            if let Ok(start) = parse(&changed) {
                // What it accepts can be walked.
                let _ = start.handles().count() + start.args().count() + start.libraries().count();
                let _ = start.exports(0).count() + start.starts().count();
            }
        }
    }
}

/// What a program built before version 3 checks of a block, as `length` did then: a block of version 3 is refused by it, by its own
/// version error, before it reads anything else.
fn old_length(header: &[u8]) -> Result<(), Error> {
    if u64::from_le_bytes(header[..8].try_into().unwrap()) != MAGIC {
        return Err(Error::Magic);
    }
    match u32::from_le_bytes(header[8..12].try_into().unwrap()) {
        1 | 2 => Ok(()),
        _ => Err(Error::Version),
    }
}

#[test]
fn a_program_built_before_version_3_refuses_it_by_its_own_error() {
    assert_eq!(old_length(&sample()), Ok(()));
    assert_eq!(old_length(&with_libraries()), Ok(()));
    assert_eq!(old_length(&with_output(false)), Err(Error::Version));
    assert_eq!(old_length(&with_output(true)), Err(Error::Version));
}

/// The handles of a big `run`: four files and folders (`console::shell::READS`), a stick's folder, notes, an output, and the generator. (The
/// most is a slot more: files hold up to 4 `--read` files, `--input`, and a component, so the generator can be at slot 11.)
fn with_entropy(libraries: bool, output: bool) -> Vec<u8> {
    let mut out = vec![0xaa; MOST];
    let mut handles = vec![
        Handle { name: "console", kind: kind::CONSOLE, slot: 0, rights: 3 },
        Handle { name: "budget", kind: kind::BUDGET, slot: 31, rights: 8 },
    ];
    for (i, name) in ["/a", "/b", "/c", "/d", "input", "component"].into_iter().enumerate() {
        handles.push(Handle { name, kind: kind::FILE, slot: 1 + i as u64, rights: 1 });
    }
    handles.push(Handle { name: "notes", kind: kind::NOTES, slot: 9, rights: 3 });
    if output {
        handles.push(Handle { name: "output", kind: kind::OUTPUT, slot: 10, rights: 3 });
    }
    handles.push(Handle { name: "entropy", kind: kind::ENTROPY, slot: 11, rights: 1 });
    let mapped = [Library { name: b"lib", exports: &[(b"f".as_slice(), 0x1000)] }];
    let starts = [0x2000u64];
    let libs = if libraries { Libraries { mapped: &mapped, starts: &starts } } else { Libraries::default() };
    let n = write_with(&mut out, &[b"/bin/x"], &[], &handles, 0x7000, &libs).unwrap();
    out.truncate(n);
    out
}

#[test]
fn a_generator_is_a_handle_of_its_kind_in_every_version_and_changes_none() {
    for (libraries, output, version) in [(false, false, VERSION), (true, false, WITH_LIBRARIES), (false, true, WITH_OUTPUT), (true, true, WITH_OUTPUT)] {
        let bytes = with_entropy(libraries, output);
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), version, "a generator does not change the version");
        let start = parse(&bytes).unwrap();
        let found = start.handle_of("entropy", kind::ENTROPY).unwrap();
        assert_eq!((found.slot, found.rights), (11, 1));
        // Found by kind, and by name and kind; never as a file, a folder or the notes: what a program that does not know the kind does with
        // the handles of the kinds it does know is not touched by it.
        assert!(start.handle_of("entropy", kind::FILE).is_none());
        assert_eq!(start.handles().filter(|h| h.kind == kind::FILE).count(), 6);
        assert_eq!(start.handles().filter(|h| h.kind == kind::NOTES).count(), 1);
        assert_eq!(start.handles().filter(|h| h.kind == kind::PATH || h.kind == kind::PATH_WRITE || h.kind == kind::STICK_PATH).count(), 0);
    }
}

#[test]
fn every_cut_and_every_changed_byte_with_a_generator() {
    let bytes = with_entropy(true, true);
    for cut in 0..bytes.len() {
        assert!(parse(&bytes[..cut]).is_err());
    }
    for at in 0..bytes.len() {
        for flip in [1u8, 0x80, 0xff] {
            let mut changed = bytes.clone();
            changed[at] ^= flip;
            let _ = parse(&changed);
        }
    }
}
