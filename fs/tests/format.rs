//! Every codec of the format: round trips, bytes at the offsets the format
//! note gives, what a reader must refuse, and no panic on any input.

use nacre_fs::Error;
use nacre_fs::blake3;
use nacre_fs::format::*;
use proptest::prelude::*;

fn pointer(address: u64, length: u32, birth: u64, kind: u8, level: u8, fill: u8) -> Pointer {
    Pointer {
        address,
        length,
        hash: [fill; 32],
        birth,
        kind,
        level,
    }
}

fn node_pointer() -> impl Strategy<Value = Pointer> {
    (0u64..1 << 40, any::<u64>(), 0u8..=LEVEL_MAX, any::<u8>()).prop_map(|(a, b, l, f)| pointer(a, NODE as u32, b, KIND_NODE, l, f))
}

fn stamp() -> impl Strategy<Value = Stamp> {
    (any::<[u8; 16]>(), any::<u64>(), proptest::option::of(-(1i64 << 40)..1i64 << 40)).prop_map(|(boot, monotonic, wall)| Stamp {
        boot,
        monotonic,
        wall,
    })
}

#[test]
fn pointer_bytes() {
    let p = pointer(0x0102_0304_0506_0708, 0x1234, 0x1112_1314_1516_1718, KIND_CHUNK, 0, 0xab);
    let bytes = p.encode();
    assert_eq!(bytes.len(), 88);
    assert_eq!(bytes[0..8], [8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(bytes[8..12], [0x34, 0x12, 0, 0]);
    assert_eq!(bytes[12..16], [0x34, 0x12, 0, 0]);
    assert_eq!(bytes[16..48], [0xab; 32]);
    assert_eq!(bytes[48..56], [0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11]);
    assert_eq!(bytes[56..80], [0; 24]);
    assert_eq!(bytes[80..88], [1, 0, 2, 0, 0, 0, 0, 0]);
    assert_eq!(Pointer::decode(&bytes), Ok(p));
    assert_eq!(p.blocks(), 2);
}

#[test]
fn pointer_refusals() {
    let good = pointer(5, NODE as u32, 9, KIND_NODE, 3, 1).encode();
    let refuse = |change: &dyn Fn(&mut [u8; 88])| {
        let mut bytes = good;
        change(&mut bytes);
        assert!(matches!(Pointer::decode(&bytes), Err(Error::Corrupt(_))));
    };
    refuse(&|b| b[80] = 2); // another hash
    refuse(&|b| b[81] = 1); // compressed
    refuse(&|b| b[82] = 3); // unknown kind
    refuse(&|b| b[82] = 0);
    refuse(&|b| b[83] = LEVEL_MAX + 1);
    refuse(&|b| b[84] = 1); // encrypted
    refuse(&|b| b[85] = 1); // reserved
    refuse(&|b| b[60] = 1); // a nonce
    refuse(&|b| b[8] = 1); // a node of the wrong length
    refuse(&|b| b[12] = 1); // logical length differs
    refuse(&|b| b[0..8].copy_from_slice(&u64::MAX.to_le_bytes())); // wraps
    assert!(Pointer::decode(&good[..87]).is_err());
    // A chunk of no bytes, or of more than 1 MiB.
    assert!(Pointer::decode(&pointer(0, 0, 1, KIND_CHUNK, 0, 0).encode()).is_err());
    assert!(Pointer::decode(&pointer(0, (1 << 20) + 1, 1, KIND_CHUNK, 0, 0).encode()).is_err());
    assert!(Pointer::decode(&pointer(0, 1 << 20, 1, KIND_CHUNK, 0, 0).encode()).is_ok());
    assert!(Pointer::decode(&pointer(0, 1, 1, KIND_CHUNK, 1, 0).encode()).is_err());
}

#[test]
fn label_bytes_and_refusals() {
    let label = Label {
        version: VERSION,
        features: [0; 3],
        pool: [7; 16],
        blocks: 1000,
        flags: FLAG_EXPERIMENTAL,
    };
    let block = label.encode();
    assert_eq!(block.len(), BLOCK);
    assert_eq!(&block[0..8], b"NacreFS\0");
    assert_eq!(block[8..16], [1, 0, 0, 0, 0, 1, 0, 0]);
    assert_eq!(block[40..56], [7; 16]);
    assert_eq!(u64::from_le_bytes(block[56..64].try_into().unwrap()), 1000);
    assert_eq!(u32::from_le_bytes(block[64..68].try_into().unwrap()), 4096);
    assert_eq!(u32::from_le_bytes(block[68..72].try_into().unwrap()), 16384);
    assert_eq!(u32::from_le_bytes(block[72..76].try_into().unwrap()), 64);
    assert_eq!(u32::from_le_bytes(block[76..80].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(block[80..88].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(block[88..96].try_into().unwrap()), 935);
    assert_eq!(u64::from_le_bytes(block[96..104].try_into().unwrap()), 65);
    assert_eq!(u64::from_le_bytes(block[104..112].try_into().unwrap()), 870);
    assert_eq!(block[112], 1);
    assert_eq!(block[224..256], blake3::hash(&block[..224]));
    assert!(block[256..].iter().all(|&b| b == 0));
    assert_eq!(Label::decode(&block), Ok(label));

    // Any flipped bit of the 256 bytes is seen.
    for bit in 0..256 * 8 {
        let mut bad = block.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(Label::decode(&bad), Err(Error::NotFormatted), "bit {bit}");
    }
    // With the hash put right again, each field is checked on its own.
    let reseal = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bad = block.clone();
        change(&mut bad);
        let hash = blake3::hash(&bad[..224]);
        bad[224..256].copy_from_slice(&hash);
        Label::decode(&bad)
    };
    assert_eq!(reseal(&|b| b[8] = 2), Err(Error::Version(2)));
    assert!(matches!(reseal(&|b| b[13] = 0), Err(Error::Corrupt(_))));
    assert!(matches!(reseal(&|b| b[56] = 0), Err(Error::Corrupt(_)))); // blocks no longer match the places
    assert!(matches!(reseal(&|b| b[64] = 1), Err(Error::Corrupt(_))));
    assert!(matches!(reseal(&|b| b[96] = 66), Err(Error::Corrupt(_))));
    assert!(matches!(reseal(&|b| b[112] = 3), Err(Error::Corrupt(_))));
    assert!(matches!(reseal(&|b| b[120] = 1), Err(Error::Corrupt(_)))); // reserved
    assert_eq!(Label::decode(&block[..100]), Err(Error::NotFormatted));
    // Too small a device.
    assert!(
        Label::decode(
            &Label {
                blocks: MIN_BLOCKS - 1,
                ..label
            }
            .encode()
        )
        .is_err()
    );
}

#[test]
fn root_record_bytes_and_refusals() {
    let record = RootRecord {
        version: VERSION,
        flags: FLAG_EXPERIMENTAL,
        features: [0; 3],
        pool: [9; 16],
        sequence: 0x0a0b,
        epoch: 3,
        tree: pointer(77, NODE as u32, 0x0a0b, KIND_NODE, 2, 0x55),
        free: 123,
        waiting: 45,
        stamp: Stamp {
            boot: [4; 16],
            monotonic: 99,
            wall: Some(-5),
        },
        object_tree: None,
    };
    let block = record.encode();
    assert_eq!(block.len(), BLOCK);
    assert_eq!(&block[0..8], b"NacreRT\0");
    assert_eq!(block[8..16], [1, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(block[40..56], [9; 16]);
    assert_eq!(block[56..58], [0x0b, 0x0a]);
    assert_eq!(block[64], 3);
    assert_eq!(block[72..160], record.tree.encode());
    assert_eq!(block[160], 123);
    assert_eq!(block[168], 45);
    assert_eq!(block[176..192], [4; 16]);
    assert_eq!(block[192], 99);
    assert_eq!(block[200..208], (-5i64).to_le_bytes());
    assert!(block[208..480].iter().all(|&b| b == 0));
    assert_eq!(block[480..512], blake3::hash(&block[..480]));
    assert!(block[512..].iter().all(|&b| b == 0));
    assert_eq!(RootRecord::decode(&block, true), Ok(Some(record)));

    // A torn or stale slot is no record, never an error and never a record.
    for bit in 0..512 * 8 {
        let mut bad = block.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(RootRecord::decode(&bad, true), Ok(None), "bit {bit}");
    }
    assert_eq!(RootRecord::decode(&[0; BLOCK], true), Ok(None));
    let reseal = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bad = block.clone();
        change(&mut bad);
        let hash = blake3::hash(&bad[..480]);
        bad[480..512].copy_from_slice(&hash);
        RootRecord::decode(&bad, true)
    };
    assert_eq!(reseal(&|b| b[8] = 9), Err(Error::Version(9)));
    assert!(matches!(reseal(&|b| b[12] = 2), Err(Error::Corrupt(_))));
    assert!(matches!(reseal(&|b| b[56..64].fill(0)), Err(Error::Corrupt(_)))); // sequence 0
    assert!(matches!(reseal(&|b| b[72 + 82] = KIND_CHUNK), Err(Error::Corrupt(_))));
    assert!(matches!(reseal(&|b| b[300] = 1), Err(Error::Corrupt(_)))); // reserved
    assert!(matches!(reseal(&|b| b[450] = 1), Err(Error::Corrupt(_)))); // a MAC in version 1
    // Unknown feature bits decode: the opener decides what to do with them.
    assert_eq!(reseal(&|b| b[32] = 1).unwrap().unwrap().features, [0, 0, 1]);
    // No wall clock.
    let quiet = RootRecord {
        stamp: Stamp::default(),
        ..record
    };
    assert_eq!(quiet.encode()[200..208], i64::MIN.to_le_bytes());
    assert_eq!(RootRecord::decode(&quiet.encode(), true), Ok(Some(quiet)));
}

#[test]
fn object_record_bytes_and_refusals() {
    let file = ObjectRecord {
        kind: Kind::File,
        chunk_shift: 17,
        flags: OBJECT_INLINE,
        links: 2,
        size: 300,
        created: 4,
        changed: 6,
        parent: 0,
        content: 0,
    };
    let bytes = file.encode();
    assert_eq!(bytes.len(), 64);
    assert_eq!(bytes[..8], [1, 17, 1, 0, 2, 0, 0, 0]);
    assert_eq!(bytes[8..10], [44, 1]);
    assert_eq!(bytes[16], 4);
    assert_eq!(bytes[24], 6);
    assert_eq!(ObjectRecord::decode(&bytes), Ok(file));
    let dir = ObjectRecord {
        kind: Kind::Dir,
        chunk_shift: 0,
        flags: 0,
        links: 1,
        size: 0,
        created: 1,
        changed: 1,
        parent: 1,
        content: 0,
    };
    assert_eq!(ObjectRecord::decode(&dir.encode()), Ok(dir));
    let bad = |record: ObjectRecord| assert!(ObjectRecord::decode(&record.encode()).is_err());
    bad(ObjectRecord { chunk_shift: 11, ..file });
    bad(ObjectRecord { chunk_shift: 21, ..file });
    bad(ObjectRecord { size: 2049, ..file }); // inline and too large
    // The marks (format note 6.1): a flag nobody defined, and a file that
    // keeps no history stored inline, are refused; the marks alone are not.
    bad(ObjectRecord { flags: 8, ..file });
    bad(ObjectRecord { flags: OBJECT_INLINE | OBJECT_NO_HISTORY, ..file });
    bad(ObjectRecord { flags: OBJECT_NEVER_PURGE, ..dir });
    let marked = ObjectRecord { flags: OBJECT_NO_HISTORY | OBJECT_NEVER_PURGE, ..file };
    assert_eq!(marked.encode()[2..4], [6, 0]);
    assert_eq!(ObjectRecord::decode(&marked.encode()), Ok(marked));
    assert!(marked.no_history() && marked.never_purge() && !marked.inline());
    assert_eq!(ObjectRecord::decode(&ObjectRecord { flags: OBJECT_INLINE | OBJECT_NEVER_PURGE, ..file }.encode()).map(|r| r.inline()), Ok(true));
    bad(ObjectRecord { parent: 1, ..file });
    bad(ObjectRecord {
        size: FILE_MAX + 1,
        flags: 0,
        ..file
    });
    bad(ObjectRecord { size: 1, ..dir });
    bad(ObjectRecord { links: 2, ..dir });
    bad(ObjectRecord { chunk_shift: 12, ..dir });
    let mut raw = file.encode();
    raw[0] = 3;
    assert!(ObjectRecord::decode(&raw).is_err());
    let mut raw = file.encode();
    raw[50] = 1;
    assert!(ObjectRecord::decode(&raw).is_err());
    assert!(ObjectRecord::decode(&file.encode()[..63]).is_err());
    let mut long = file.encode();
    long.push(0);
    assert!(ObjectRecord::decode(&long).is_err());
}

#[test]
fn entries_names_and_keys() {
    assert_eq!(entry_encode(0x0102, Kind::Dir), [2, 1, 0, 0, 0, 0, 0, 0, 2]);
    assert_eq!(entry_decode(&entry_encode(7, Kind::File)), Ok((7, Kind::File)));
    assert!(entry_decode(&[0; 9]).is_err());
    assert!(entry_decode(&[1, 0, 0, 0, 0, 0, 0, 0, 3]).is_err());
    assert!(entry_decode(&[1; 8]).is_err());

    assert!(name_ok("a") && name_ok("é.txt") && name_ok(&"x".repeat(255)) && name_ok("..."));
    for bad in ["", ".", "..", "a/b", "a\0", &"x".repeat(256)] {
        assert!(!name_ok(bad), "{bad:?}");
    }

    // Keys order as their numbers do.
    assert_eq!(object_key(0x0102, item::ENTRY, b"n"), [0, 0, 0, 0, 0, 0, 1, 2, 3, b'n']);
    assert!(chunk_key(1, 255) < chunk_key(1, 256));
    assert!(chunk_key(1, u64::MAX) < object_key(2, item::RECORD, b""));
    assert!(object_key(9, item::RECORD, b"") < object_key(9, item::ATTR, b"a"));
    assert_eq!(object_key_parts(&chunk_key(5, 4096)), Ok((5, item::CHUNK, &4096u64.to_be_bytes()[..])));
    assert_eq!(chunk_offset(&4096u64.to_be_bytes()), Ok(4096));
    assert!(chunk_offset(&[0; 7]).is_err());
    assert!(object_key_parts(&[0; 8]).is_err());
    assert_eq!(key(table::DEAD, &[1, 2, 3, 4], b"").len(), 33);
    assert_eq!(key_numbers::<2>(&key(table::WAITING, &[7, 8], b"")), Ok(([7, 8], &b""[..])));
    assert!(key(table::FREE, &[255], b"") < key(table::FREE, &[256], b""));
    assert!(key_numbers::<2>(&[5, 0, 0]).is_err());
}

#[test]
fn node_bytes_and_refusals() {
    let leaf = NodeImage {
        level: 0,
        tree: TREE_VOLUME,
        birth: 5,
        items: Items::Leaf(vec![(b"a".to_vec(), b"xyz".to_vec()), (b"b".to_vec(), vec![])]),
    };
    let bytes = leaf.encode().unwrap();
    assert_eq!(bytes.len(), NODE);
    assert_eq!(&bytes[0..4], b"NCRN");
    assert_eq!(bytes[4..8], [0, 2, 2, 0]);
    assert_eq!(bytes[8..12], [32 + 8 + 5, 0, 0, 0]);
    assert_eq!(bytes[16], 5);
    assert_eq!(bytes[32..45], [1, 0, 3, 0, b'a', b'x', b'y', b'z', 1, 0, 0, 0, b'b']);
    assert!(bytes[45..].iter().all(|&b| b == 0));
    assert_eq!(NodeImage::decode(&bytes), Ok(leaf.clone()));

    let inner = NodeImage {
        level: 1,
        tree: TREE_POOL,
        birth: 5,
        items: Items::Inner(vec![
            (b"a".to_vec(), pointer(1, NODE as u32, 4, KIND_NODE, 0, 1)),
            (b"m".to_vec(), pointer(5, NODE as u32, 5, KIND_NODE, 0, 2)),
        ]),
    };
    let inner_bytes = inner.encode().unwrap();
    assert_eq!(inner_bytes[32..35], [1, 0, b'a']);
    assert_eq!(inner_bytes[35..123], pointer(1, NODE as u32, 4, KIND_NODE, 0, 1).encode());
    assert_eq!(NodeImage::decode(&inner_bytes), Ok(inner.clone()));

    let refuse = |from: &[u8], change: &dyn Fn(&mut Vec<u8>)| {
        let mut bad = from.to_vec();
        change(&mut bad);
        assert!(matches!(NodeImage::decode(&bad), Err(Error::Corrupt(_))));
    };
    refuse(&bytes, &|b| b[0] = 0);
    refuse(&bytes, &|b| b[4] = LEVEL_MAX + 1);
    refuse(&bytes, &|b| b[4] = 1); // a leaf's items read as an interior node's
    refuse(&bytes, &|b| b[5] = 3);
    refuse(&bytes, &|b| b[6] = 3); // more items than bytes
    refuse(&bytes, &|b| b[6] = 1); // fewer items than bytes
    refuse(&bytes, &|b| b[8] = 31);
    refuse(&bytes, &|b| b[8] = 44);
    refuse(&bytes, &|b| b[12] = 1);
    refuse(&bytes, &|b| b[24] = 1);
    refuse(&bytes, &|b| b[100] = 1); // bytes after the items
    refuse(&bytes, &|b| b[NODE - 1] = 1);
    refuse(&bytes, &|b| b[44] = b'a'); // keys not rising
    refuse(&bytes, &|b| b[32] = 0); // an empty key
    refuse(&bytes, &|b| b.truncate(NODE - 1));
    refuse(&inner_bytes, &|b| b[35 + 83] = 1); // a child of the wrong level
    refuse(&inner_bytes, &|b| b[35 + 82] = KIND_CHUNK);
    refuse(&inner_bytes, &|b| b[35 + 48] = 6); // a child born after its parent
    refuse(&inner_bytes, &|b| b[6] = 0); // an interior node with no child
    // An empty leaf is allowed.
    let empty = NodeImage {
        items: Items::Leaf(vec![]),
        ..leaf.clone()
    };
    assert_eq!(NodeImage::decode(&empty.encode().unwrap()), Ok(empty));
    // Limits of the writer.
    let with = |key: Vec<u8>, value: Vec<u8>| {
        NodeImage {
            items: Items::Leaf(vec![(key, value)]),
            ..leaf.clone()
        }
        .encode()
    };
    assert!(with(vec![1; KEY_MAX], vec![0; VALUE_MAX]).is_some());
    assert!(with(vec![1; KEY_MAX + 1], vec![]).is_none());
    assert!(with(vec![1], vec![0; VALUE_MAX + 1]).is_none());
    assert!(with(vec![], vec![]).is_none());
    let full = NodeImage {
        items: Items::Leaf((0..5u8).map(|i| (vec![i], vec![0; 4000])).collect()),
        ..leaf
    };
    assert!(full.encode().is_none());
}

#[test]
fn commit_and_volume_records() {
    let commit = CommitRecord {
        tree: pointer(3, NODE as u32, 8, KIND_NODE, 0, 9),
        sequence: 8,
        parent: 5,
        parent_id: [3; 32],
        stamp: Stamp {
            boot: [1; 16],
            monotonic: 77,
            wall: Some(1_800_000_000),
        },
        next_object: 12,
        note: "nightly".into(),
    };
    let bytes = commit.encode();
    assert_eq!(bytes.len(), 242 + 7);
    assert_eq!(bytes[..88], commit.tree.encode());
    assert_eq!(bytes[88], 8);
    assert_eq!(bytes[96], 5);
    assert_eq!(bytes[104..136], [3; 32]);
    assert_eq!(bytes[136..168], [0; 32]);
    assert_eq!(bytes[168..184], [1; 16]);
    assert_eq!(bytes[184], 77);
    assert_eq!(bytes[200], 12);
    assert_eq!(bytes[240..242], [7, 0]);
    assert_eq!(&bytes[242..], b"nightly");
    assert_eq!(CommitRecord::decode(&bytes), Ok(commit.clone()));
    assert_eq!(commit.id(), blake3::hash(&bytes));
    let refuse = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bad = bytes.clone();
        change(&mut bad);
        assert!(CommitRecord::decode(&bad).is_err());
    };
    refuse(&|b| b[140] = 1); // a second parent
    refuse(&|b| b[210] = 1); // a MAC
    refuse(&|b| b[240] = 6); // the note's length
    refuse(&|b| b.push(b'x'));
    refuse(&|b| b[245] = 0xff); // not UTF-8
    refuse(&|b| b[96] = 8); // its own parent
    refuse(&|b| b[82] = KIND_CHUNK);

    let volume = VolumeRecord {
        root: 1,
        next_object: 40,
        head: 8,
        head_blocks: 100,
        dead_blocks: 20,
        retention: Retention::DEFAULT,
        name: "data".into(),
    };
    let bytes = volume.encode();
    assert_eq!(bytes.len(), 132);
    assert_eq!(bytes[8], 1);
    assert_eq!(bytes[16], 40);
    assert_eq!(bytes[24], 8);
    assert_eq!(bytes[32], 100);
    assert_eq!(bytes[40], 20);
    assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 3600);
    assert_eq!(u64::from_le_bytes(bytes[56..64].try_into().unwrap()), 0);
    assert_eq!(u64::from_le_bytes(bytes[64..72].try_into().unwrap()), 172_800);
    assert_eq!(u64::from_le_bytes(bytes[72..80].try_into().unwrap()), 3600);
    assert_eq!(&bytes[128..], b"data");
    assert_eq!(VolumeRecord::decode(&bytes), Ok(volume));
    let mut bad = bytes.clone();
    bad[0] = 1;
    assert!(VolumeRecord::decode(&bad).is_err());
    let mut bad = bytes.clone();
    bad[8] = 2;
    assert!(VolumeRecord::decode(&bad).is_err());
    let mut bad = bytes;
    bad[115] = 1;
    assert!(VolumeRecord::decode(&bad).is_err());
}

proptest! {
    #[test]
    fn pointers_round_trip(a in 0u64..1 << 50, length in 1u32..=1 << 20, birth: u64, hash: [u8; 32]) {
        let p = Pointer { address: a, length, hash, birth, kind: KIND_CHUNK, level: 0 };
        prop_assert_eq!(Pointer::decode(&p.encode()), Ok(p));
    }

    #[test]
    fn root_records_round_trip(tree in node_pointer(), sequence in 1u64.., epoch: u64, free: u64, waiting: u64,
                               pool: [u8; 16], stamp in stamp(), features: [u64; 3]) {
        let record = RootRecord { version: VERSION, flags: FLAG_EXPERIMENTAL, features, pool, sequence, epoch, tree, free, waiting, stamp, object_tree: None };
        prop_assert_eq!(RootRecord::decode(&record.encode(), true), Ok(Some(record)));
    }

    #[test]
    fn commit_records_round_trip(tree in node_pointer(), sequence in 1u64.., parent_id: [u8; 32], stamp in stamp(),
                                 next_object: u64, note in "\\PC{0,60}") {
        let record = CommitRecord { tree, sequence, parent: sequence - 1, parent_id, stamp, next_object, note };
        prop_assert_eq!(CommitRecord::decode(&record.encode()), Ok(record));
    }

    #[test]
    fn nodes_round_trip(mut keys in proptest::collection::btree_set(proptest::collection::vec(any::<u8>(), 1..40), 0..60),
                        value in proptest::collection::vec(any::<u8>(), 0..200), birth: u64, inner: bool) {
        let items = if inner && !keys.is_empty() {
            Items::Inner(keys.iter().map(|k| (k.clone(), pointer(k.len() as u64, NODE as u32, birth / 2, KIND_NODE, 2, k[0]))).collect())
        } else {
            Items::Leaf(std::mem::take(&mut keys).into_iter().map(|k| (k, value.clone())).collect())
        };
        let level = if matches!(items, Items::Inner(_)) { 3 } else { 0 };
        let node = NodeImage { level, tree: TREE_VOLUME, birth, items };
        let bytes = node.encode().unwrap();
        prop_assert_eq!(NodeImage::decode(&bytes), Ok(node));
    }

    /// No decoder panics, whatever it is given, and what one accepts encodes
    /// back to the same bytes: there is one way to write each thing.
    #[test]
    fn decoders_take_anything(bytes in proptest::collection::vec(any::<u8>(), 0..600), header in proptest::collection::vec(any::<u8>(), 0..64)) {
        if let Ok(p) = Pointer::decode(&bytes) { prop_assert_eq!(&p.encode()[..], &bytes[..]); }
        let _ = Label::decode(&bytes);
        let _ = RootRecord::decode(&bytes, false);
        if let Ok(r) = ObjectRecord::decode(&bytes) { prop_assert_eq!(r.encode(), bytes.clone()); }
        if let Ok(r) = CommitRecord::decode(&bytes) { prop_assert_eq!(r.encode(), bytes.clone()); }
        if let Ok(r) = VolumeRecord::decode(&bytes) { prop_assert_eq!(r.encode(), bytes.clone()); }
        let _ = entry_decode(&bytes);
        let _ = object_key_parts(&bytes);
        let _ = key_numbers::<4>(&bytes);
        // A node whose header is noise over a plausible start.
        let mut node = vec![0u8; NODE];
        node[..4].copy_from_slice(b"NCRN");
        node[4..4 + header.len().min(28)].copy_from_slice(&header[..header.len().min(28)]);
        let n = bytes.len().min(NODE - 32);
        node[32..32 + n].copy_from_slice(&bytes[..n]);
        if let Ok(image) = NodeImage::decode(&node) { prop_assert_eq!(image.encode().unwrap(), node); }
    }

    /// The same with the magic and the hash made right, so that the fields
    /// behind them are reached.
    #[test]
    fn sealed_records_take_anything(mut bytes in proptest::collection::vec(any::<u8>(), 512)) {
        bytes[..8].copy_from_slice(b"NacreRT\0");
        bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
        let hash = blake3::hash(&bytes[..480]);
        bytes[480..].copy_from_slice(&hash);
        let _ = RootRecord::decode(&bytes, true);
        bytes[..8].copy_from_slice(b"NacreFS\0");
        let hash = blake3::hash(&bytes[..224]);
        bytes[224..256].copy_from_slice(&hash);
        let _ = Label::decode(&bytes);
    }
}
