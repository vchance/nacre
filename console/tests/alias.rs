//! Aliases and the file that keeps them.

use console::alias::{is_alias, may_add, read, write, Alias, Damaged, Refused, FILE_MOST, MOST};
use console::volume::{clean, Identity};

fn fat(serial: u32, guid: Option<[u8; 16]>) -> Identity {
    Identity::Fat { serial, sector: 512, sectors: 131_072, guid }
}

fn alias(name: &str, identity: Identity) -> Alias {
    Alias::new(name, identity, clean(b"My Stick")).unwrap()
}

fn all(file: &[u8]) -> Result<Vec<Alias>, Damaged> {
    let mut held = Vec::new();
    let read = read(file, |alias| held.push(alias));
    assert!(read.is_ok() || held.is_empty(), "a damaged file gave an alias");
    read.map(|()| held)
}

fn file(aliases: &[Alias]) -> Vec<u8> {
    let mut held = vec![0; FILE_MOST];
    let length = write(aliases, &mut held).unwrap();
    held.truncate(length);
    held
}

/// A label cleans to capitals and `-`, so none can be an alias or hide one.
#[test]
fn a_made_name_is_never_an_alias() {
    for name in ["a", "photos", "x_1", "abcdefghijklmnop"] {
        assert!(is_alias(name), "{name}");
    }
    for name in ["", "1a", "_a", "A", "Photos", "a-b", "a:b", "a+1", "a.b", "all", "abcdefghijklmnopq", "NACRE-4F2A", "caf\u{e9}"] {
        assert!(!is_alias(name), "{name}");
    }
    for label in [&b"photos"[..], b"a", b"x_1"] {
        assert!(!is_alias(&format!("{}-4F2A", clean(label).text())));
    }
}

#[test]
fn a_volume_has_one_alias_and_an_alias_one_volume() {
    let held = [alias("photos", fat(7, None))];
    assert_eq!(may_add(&held, "work", fat(9, None)), Ok(()));
    assert_eq!(may_add(&held, "photos", fat(9, None)), Err(Refused::Taken(0)));
    assert_eq!(may_add(&held, "photos", fat(7, None)), Err(Refused::Taken(0)));
    assert_eq!(may_add(&held, "work", fat(7, None)), Err(Refused::Has(0)));
    assert_eq!(may_add(&held, "A-B", fat(9, None)), Err(Refused::Name));
    assert_eq!(may_add(&held, "work", fat(0, None)), Err(Refused::NoIdentity));
    let many: Vec<Alias> = (0..MOST as u32).map(|at| alias(&format!("a{at}"), fat(at + 1, None))).collect();
    assert_eq!(may_add(&many, "work", fat(999, None)), Err(Refused::Full));
}

#[test]
fn what_is_written_is_read() {
    let held = [
        alias("photos", fat(0x1234_abcd, None)),
        alias("work", fat(0, Some([9; 16]))),
        alias("disk", Identity::Pool { pool: [3; 16], number: 0 }),
    ];
    assert_eq!(all(&file(&held)), Ok(held.to_vec()));
    assert_eq!(all(&file(&[])), Ok(vec![]));
    // The longest there can be fit.
    let many: Vec<Alias> = (0..MOST as u32)
        .map(|at| {
            let identity = Identity::Fat { serial: u32::MAX, sector: u32::MAX, sectors: u64::MAX - u64::from(at), guid: Some([255; 16]) };
            Alias::new(&format!("abcdefghijklmn{at:02}"), identity, clean(&[b'z'; 40])).unwrap()
        })
        .collect();
    assert_eq!(all(&file(&many)).map(|held| held.len()), Ok(MOST));
}

#[test]
fn a_file_that_is_damaged_at_any_byte_gives_none() {
    let good = file(&[alias("photos", fat(7, None)), alias("work", fat(9, Some([1; 16])))]);
    for at in 0..good.len() {
        assert_eq!(all(&good[..at]), Err(Damaged), "cut at {at}");
        for bit in 0..8 {
            let mut bad = good.clone();
            bad[at] ^= 1 << bit;
            assert_eq!(all(&bad), Err(Damaged), "byte {at} bit {bit}");
        }
    }
    let mut longer = good.clone();
    longer.push(b'\n');
    assert_eq!(all(&longer), Err(Damaged));
}

/// A file with a right digest and wrong contents, as a hand could make.
#[test]
fn what_the_shell_would_not_write_is_not_taken() {
    let one = alias("photos", fat(7, None));
    for twice in [[one, one], [one, alias("photos", fat(9, None))], [one, alias("work", fat(7, None))]] {
        assert_eq!(all(&file(&twice)), Err(Damaged));
    }
    let good = file(&[one]);
    let body = String::from_utf8(good[..good.len() - 21].to_vec()).unwrap();
    for (from, to) in [("photos", "Photos"), ("MY-STICK", "my stick"), (" fat ", " ntfs "), ("00000007", "00000000"), ("MY-STICK", "MY-STICK x"), ("aliases 1", "aliases 2")] {
        let mut bad = body.replace(from, to).into_bytes();
        let mut hash = nacre_sha256::Sha256::new();
        hash.update(&bad);
        let sum = hash.finish();
        let sum: String = sum[..8].iter().map(|byte| format!("{byte:02x}")).collect();
        bad.extend(format!("end {sum}\n").bytes());
        assert_eq!(all(&bad), Err(Damaged), "{to}");
    }
}

#[test]
fn a_file_that_was_not_read_or_is_damaged_is_never_replaced() {
    use console::alias::{State, state, unchangeable};
    let none = |_| panic!("an alias of no file");
    assert_eq!(state(None, none), State::Read);
    // What a file that does not read is given as, and one that is nonsense.
    assert_eq!(state(Some(b""), none), State::Damaged);
    assert_eq!(state(Some(b"nacre aliases 1\n"), none), State::Damaged);
    for off in [false, true] {
        for drop_all in [false, true] {
            assert_eq!(unchangeable(State::Read, drop_all, off), None);
            assert!(unchangeable(State::Unread, drop_all, off).is_some());
            // Only `unalias all`, with files on, gets past a damaged one.
            assert_eq!(unchangeable(State::Damaged, drop_all, off).is_none(), drop_all && !off);
        }
    }
}

/// A stick's pool is a volume of its own even with the built-in pool's identifier and number: what is named for one is never
/// the other's, in either order, and a file written before sticks had a kind of their own reads as it did.
#[test]
fn a_stick_with_the_pools_identifier_is_not_the_pool_and_its_alias_keeps_its_kind() {
    let (pool, stick) = (Identity::Pool { pool: [3; 16], number: 0 }, Identity::StickPool { pool: [3; 16], number: 0 });
    assert_ne!(pool, stick);
    assert_eq!(pool.pool_and_number(), stick.pool_and_number());
    // Either alias first: both are allowed, and neither is taken for the other.
    for order in [[pool, stick], [stick, pool]] {
        let mut held = vec![alias("first", order[0])];
        assert_eq!(may_add(&held, "second", order[1]), Ok(()));
        held.push(alias("second", order[1]));
        assert_eq!(may_add(&held, "third", pool), Err(Refused::Has(order.iter().position(|i| *i == pool).unwrap())));
        assert_eq!(may_add(&held, "third", stick), Err(Refused::Has(order.iter().position(|i| *i == stick).unwrap())));
        assert_eq!(all(&file(&held)), Ok(held.clone()));
    }
    // An old file, with no word for sticks, is read and written back as it was.
    let old = file(&[alias("disk", pool)]);
    assert!(std::str::from_utf8(&old).unwrap().contains("disk pool "));
    assert_eq!(all(&old), Ok(vec![alias("disk", pool)]));
    // And an entry of a stick is not read as the pool's.
    let text = std::str::from_utf8(&file(&[alias("usb", stick)])).unwrap().to_string();
    assert!(text.contains("usb stickpool "), "{text}");
}
