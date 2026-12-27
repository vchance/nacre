//! Long names: written by hand, and as macOS's own driver wrote them.

mod common;

use common::{parts, Build, Mem, Shape, AT, SMALL};
use nacre_fat::{Error, Volume};

/// The root folder of a FAT32 volume made with `newfs_msdos`, its files made
/// through macOS's driver (macOS 27), entry by entry. `notes.txt` and
/// `UPPER.TXT` need no long name. Two files have the short name `MEETIN~2.TXT`.
const MACOS: [&str; 27] = [
    "412e0066007300650076000f00ba65006e0074007300640000000000ffffffff",
    "46534556454e7e302020201200c18f1e9b5d9b5d00008f1e9b5d030000000000",
    "422e0074007800740000000f0019ffffffffffffffffffffffff0000ffffffff",
    "014d0065006500740069000f00196e00670020006e006f007400000065007300",
    "4d454554494e7e325458542000c68f1e9b5d9b5d00008f1e9b5d050001000000",
    "42200032002e00740078000f001974000000ffffffffffffffff0000ffffffff",
    "014d0065006500740069000f00196e00670020006e006f007400000065007300",
    "4d454554494e7e325458542000c68f1e9b5d9b5d00008f1e9b5d060001000000",
    "41630061006600e90020000f00846d0065006e0075002e007400000078007400",
    "434146e94d457e335458542000c68f1e9b5d9b5d00008f1e9b5d070001000000",
    "4e4f5445532020205458542018c68f1e9b5d9b5d00008f1e9b5d080001000000",
    "4152006500610064006d000f007365002e0054005800540000000000ffffffff",
    "524541444d4520205458542000c68f1e9b5d9b5d00008f1e9b5d090001000000",
    "4161002e0062002e0063000f00070000ffffffffffffffffffff0000ffffffff",
    "417e3420202020204320202000c68f1e9b5d9b5d00008f1e9b5d0a0001000000",
    "41740068006900720074000f0055650065006e00630068006100000072007300",
    "5448495254457e352020202000c78f1e9b5d9b5d00008f1e9b5d0c0001000000",
    "42610072006100630074000f009465007200730020006e00610000006d006500",
    "017400770065006e0074000f009479002d007300690078002000000063006800",
    "5457454e54597e362020202000c78f1e9b5d9b5d00008f1e9b5d0d0001000000",
    "4120006c006500610064000f00e82e007400780074000000ffff0000ffffffff",
    "4c45417e372020205458542000c78f1e9b5d9b5d00008f1e9b5d0e0001000000",
    "41c0032000112220003dd80f005c00de2e0074007800740000000000ffffffff",
    "5f5f5f7e382020205458542000c78f1e9b5d9b5d00008f1e9b5d0f0001000000",
    "55505045522020205458542000c78f1e9b5d9b5d00008f1e9b5d100001000000",
    "414c006f006e00670020000f006946006f006c0064006500720000000000ffff",
    "4c4f4e47464f7e39202020100000901e9b5d9b5d0000901e9b5d110000000000",
];

fn macos() -> Vec<u8> {
    let mut b = Build::new(SMALL);
    for (index, row) in MACOS.iter().enumerate() {
        let bytes: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&row[2 * i..2 * i + 2], 16).unwrap()).collect();
        let at = b.slot(2, index);
        b.v[at..at + 32].copy_from_slice(&bytes);
    }
    b.finish()
}

#[test]
fn names_as_macos_writes_them() {
    let mut volume = Volume::open(Mem::new(macos(), 512)).unwrap();
    let listed = volume.list(&[], 0, 100).unwrap().entries;
    let names: Vec<(&[u8], Option<&str>)> = listed.iter().map(|e| (e.name(), e.long_name())).collect();
    let expected: [(&[u8], Option<&str>); 13] = [
        (b"FSEVEN~0", Some(".fseventsd")),
        (b"MEETIN~2.TXT", Some("Meeting notes.txt")),
        (b"MEETIN~2.TXT", Some("Meeting notes 2.txt")),
        (b"CAF\xE9ME~3.TXT", Some("caf\u{e9} menu.txt")),
        (b"NOTES.TXT", None),
        (b"README.TXT", Some("Readme.TXT")),
        (b"A~4.C", Some("a.b.c")),
        (b"THIRTE~5", Some("thirteenchars")),
        (b"TWENTY~6", Some("twenty-six characters name")),
        (b"LEA~7.TXT", Some(" lead.txt")),
        (b"___~8.TXT", Some("\u{3c0} \u{2211} \u{1f600}.txt")),
        (b"UPPER.TXT", None),
        (b"LONGFO~9", Some("Long Folder")),
    ];
    assert_eq!(names, expected);
    // By the long name, in either case of its ASCII letters, and by the short.
    for name in ["meeting NOTES 2.txt", "Meeting notes.txt", "MEETIN~2.TXT", "readme.txt", "A.B.C", "caf\u{e9} MENU.txt", "notes.txt"] {
        assert_eq!(volume.size(&[name]), Ok(1), "{name:?}");
    }
    // Other letters are compared as they are.
    assert_eq!(volume.size(&["caf\u{c9} menu.txt"]), Err(Error::NotFound));
}

/// A root with one file of short name `short`, `long` before it after
/// `change`: the long name it is listed with.
fn listed(long: &[u16], short: &[u8; 11], change: impl Fn(&mut Vec<[u8; 32]>)) -> Option<String> {
    let mut b = Build::new(SMALL);
    let mut before = parts(long, short);
    change(&mut before);
    for (index, part) in before.iter().enumerate() {
        let at = b.slot(2, index);
        b.v[at..at + 32].copy_from_slice(part);
    }
    b.file(2, short, b"x");
    let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
    let entries = volume.list(&[], 0, 10).unwrap().entries;
    assert_eq!(entries.len(), 1);
    let long = entries[0].long_name().map(String::from);
    if let Some(long) = &long {
        assert_eq!(volume.size(&[long]), Ok(1));
    }
    long
}

fn units(name: &str) -> Vec<u16> {
    name.encode_utf16().collect()
}

#[test]
fn parts_that_do_not_hold_together_leave_the_short_name() {
    const SHORT: &[u8; 11] = b"SOMENA~1TXT";
    let name = "some name of three parts.txt";
    let long = units(name);
    let with = |change: &dyn Fn(&mut Vec<[u8; 32]>)| listed(&long, SHORT, change);
    assert_eq!(with(&|_| {}).as_deref(), Some(name));
    // The order, the count, the checksum, the type and the cluster.
    assert_eq!(with(&|p| p.swap(1, 2)), None);
    assert_eq!(with(&|p| { p.remove(0); }), None);
    assert_eq!(with(&|p| { p.remove(1); }), None);
    assert_eq!(with(&|p| { p.pop(); }), None);
    assert_eq!(with(&|p| p[1][13] ^= 1), None);
    assert_eq!(with(&|p| p.iter_mut().for_each(|e| e[13] ^= 1)), None);
    assert_eq!(with(&|p| p[0][12] = 1), None);
    assert_eq!(with(&|p| p[2][26] = 1), None);
    for first in [0x40, 0x55, 0x7F] {
        assert_eq!(with(&|p| p[0][0] = first), None, "{first:x}");
    }
    // Something between the parts and the file.
    assert_eq!(with(&|p| p.push({
        let mut deleted = [0; 32];
        deleted[0] = 0xE5;
        deleted
    })), None);
    // Something after the terminator that is not padding.
    assert_eq!(with(&|p| p[0][AT[12]] = 1), None);
    // An orphan before a whole name does not spoil it.
    assert_eq!(with(&|p| p.insert(0, p[1])).as_deref(), Some(name));
}

#[test]
fn what_no_long_name_may_be() {
    const SHORT: &[u8; 11] = b"SOMENA~1TXT";
    let of = |long: &[u16]| listed(long, SHORT, |_| {});
    let longest = "n".repeat(255);
    assert_eq!(of(&units(&longest)), Some(longest));
    assert_eq!(of(&units(&"n".repeat(256))), None);
    assert_eq!(of(&units(&"n".repeat(260))), None);
    // Unpaired surrogates, and a pair.
    for bad in [&[0x61, 0xD800][..], &[0xDC00, 0x61], &[0x61, 0xD800, 0x62], &[0xDC00, 0xD800]] {
        assert_eq!(of(bad), None, "{bad:x?}");
    }
    assert_eq!(of(&[0xD83D, 0xDE00]).as_deref(), Some("\u{1f600}"));
    // Controls, the marks FAT forbids, and ends other systems drop.
    for bad in ["a\x1b[2Jb", "a\u{9b}b", "a\x07", "a\x7f", "a\nb", "a/b", "a\\b", "a:b", "a?b", "a.", "a ", ".", ".."] {
        assert_eq!(of(&units(bad)), None, "{bad:?}");
    }
    assert_eq!(of(&[]), None);
}

#[test]
fn a_long_name_that_reads_as_a_short_one_is_that_short_name() {
    let of = |long: &str, short: &[u8; 11]| listed(&units(long), short, |_| {});
    assert_eq!(of("Readme.txt", b"README  TXT").as_deref(), Some("Readme.txt"));
    // Another file's name, and its own in capitals, which says nothing.
    assert_eq!(of("SECRET.TXT", b"README  TXT"), None);
    assert_eq!(of("Secret.txt", b"README  TXT"), None);
    assert_eq!(of("README.TXT", b"README  TXT"), None);
    // With a space the short name is made without it.
    assert_eq!(of("my notes.txt", b"MYNOTE~1TXT").as_deref(), Some("my notes.txt"));
}

#[test]
fn a_long_name_across_two_pieces_stays_whole() {
    let mut b = Build::new(SMALL);
    let dir = b.dir(2, b"DIR        ");
    for n in 0..20u8 {
        let short = [b'F', b'A' + n, b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' '];
        let long = format!("a name long enough for two entries {n}");
        b.named(dir, &long, &short);
        b.file(dir, &short, b"x");
    }
    let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
    for most in [1, 3, 7] {
        let (mut from, mut seen) = (0, 0);
        loop {
            let piece = volume.list(&["DIR"], from, most).unwrap();
            for entry in &piece.entries {
                assert_eq!(entry.long_name(), Some(format!("a name long enough for two entries {seen}").as_str()), "{most}");
                seen += 1;
            }
            let Some(next) = piece.next else { break };
            from = next;
        }
        assert_eq!(seen, 20);
    }
}

/// A root with a whole name of three parts, then a second one damaged by
/// `change`: the long name of the second.
fn after_a_whole_name(change: impl Fn(&mut Vec<[u8; 32]>)) -> Option<String> {
    let mut b = Build::new(SMALL);
    b.named(2, "an earlier name of 3 parts.txt", b"EARLIE~1TXT");
    b.file(2, b"EARLIE~1TXT", b"x");
    let mut damaged = parts(&units("the later name of 3 parts.txt"), b"SOMENA~1TXT");
    assert_eq!(damaged.len(), 3);
    change(&mut damaged);
    // After the first name's three parts and its file.
    for (index, part) in damaged.iter().enumerate() {
        let at = b.slot(2, index + 4);
        b.v[at..at + 32].copy_from_slice(part);
    }
    b.file(2, b"SOMENA~1TXT", b"x");
    let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
    let entries = volume.list(&[], 0, 10).unwrap().entries;
    assert_eq!(entries[0].long_name(), Some("an earlier name of 3 parts.txt"));
    entries[1].long_name().map(String::from)
}

#[test]
fn a_missing_part_is_not_filled_from_the_name_before() {
    assert_eq!(after_a_whole_name(|_| {}).as_deref(), Some("the later name of 3 parts.txt"));
    // The middle one, and the one that holds the name's beginning.
    assert_eq!(after_a_whole_name(|p| { p.remove(1); }), None);
    assert_eq!(after_a_whole_name(|p| { p.pop(); }), None);
}

#[test]
fn a_name_ends_in_its_last_part() {
    let mut early = units("a name");
    early.push(0);
    early.resize(26, 0xFFFF);
    assert_eq!(listed(&early, b"ANAME~1    ", |_| {}), None);
}

#[test]
fn a_label_or_a_deleted_entry_ends_a_long_name() {
    for (first, attr) in [(b'L', 0x08), (0xE5, 0x20)] {
        let mut b = Build::new(SMALL);
        b.named(2, "a long name", b"ALONGN~1   ");
        let mut between = [b' '; 11];
        between[0] = first;
        b.entry(2, &between, attr, 0, 0);
        b.file(2, b"ALONGN~1   ", b"x");
        let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
        let entries = volume.list(&[], 0, 10).unwrap().entries;
        assert_eq!(entries.last().unwrap().long_name(), None, "{attr:x}");
        assert_eq!(volume.size(&["a long name"]), Err(Error::NotFound), "{attr:x}");
    }
}

#[test]
fn a_short_name_is_taken_before_a_long_one_and_the_first_of_two_long_ones() {
    let mut b = Build::new(SMALL);
    b.named(2, "my notes.txt", b"MYNOTE~1TXT");
    b.file(2, b"MYNOTE~1TXT", b"1");
    b.file(2, b"MY NOTESTXT", b"22");
    b.named(2, "one long name", b"ONELON~1   ");
    b.file(2, b"ONELON~1   ", b"333");
    b.named(2, "One Long Name", b"ONELON~2   ");
    b.file(2, b"ONELON~2   ", b"4444");
    let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
    assert_eq!(volume.size(&["my notes.txt"]), Ok(2));
    assert_eq!(volume.size(&["ONE LONG NAME"]), Ok(3));
}

#[test]
fn a_piece_that_ends_for_its_sectors_goes_on_at_a_long_name_s_start() {
    // One call reads 256 sectors, of 16 entries each: the name lies over the end.
    const START: usize = 256 * 16 - 2;
    let shape = Shape { clusters: 1300, ..SMALL };
    let mut b = Build::new(shape);
    let dir = b.dir(2, b"DIR        ");
    let long = "a name that lies across the end of a piece";
    let mut entries = vec![[0; 32]; START - 2];
    entries.iter_mut().for_each(|entry| entry[0] = 0xE5);
    entries.extend(parts(&units(long), b"ANAMET~1   "));
    for (index, entry) in entries.iter().enumerate() {
        let at = b.slot(dir, index + 2);
        b.v[at..at + 32].copy_from_slice(entry);
    }
    b.file(dir, b"ANAMET~1   ", b"x");
    let mut volume = Volume::open(Mem::new(b.finish(), 512)).unwrap();
    let first = volume.list(&["DIR"], 0, 10).unwrap();
    assert_eq!((first.entries.len(), first.next), (0, Some(START as u32)));
    let second = volume.list(&["DIR"], START as u32, 10).unwrap();
    assert_eq!(second.entries[0].long_name(), Some(long));
}
