//! BLAKE3 against the official test vectors: all 35 input lengths, the three
//! modes, 131 bytes of extended output each, with the input fed whole and in
//! uneven pieces.

use nacre_fs::blake3::{Hasher, hash};

const KEY: &[u8; 32] = b"whats the Elvish word for friend";
const CONTEXT: &str = "BLAKE3 2019-12-27 16:29:52 test vectors context";

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn fed(mut hasher: Hasher, input: &[u8], piece: usize) -> Vec<u8> {
    for part in input.chunks(piece.max(1)) {
        hasher.update(part);
    }
    let mut out = vec![0; 131];
    hasher.finalize_into(&mut out);
    out
}

#[test]
fn official_vectors() {
    let text = include_str!("data/blake3-vectors.txt");
    let mut cases = 0;
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<&str> = line.split(' ').collect();
        let length: usize = fields[0].parse().unwrap();
        let input: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
        let expected = [unhex(fields[1]), unhex(fields[2]), unhex(fields[3])];
        assert!(expected.iter().all(|e| e.len() == 131));
        for piece in [usize::MAX, 1, 63, 64, 65, 1023, 1024, 1025, 4096] {
            if piece != usize::MAX && length / piece > 20_000 {
                continue;
            }
            assert_eq!(fed(Hasher::new(), &input, piece), expected[0], "hash, length {length}");
            assert_eq!(fed(Hasher::new_keyed(KEY), &input, piece), expected[1], "keyed, length {length}");
            assert_eq!(fed(Hasher::new_derive_key(CONTEXT), &input, piece), expected[2], "derive, length {length}");
        }
        assert_eq!(hash(&input)[..], expected[0][..32]);
        cases += 1;
    }
    assert_eq!(cases, 35);
}

#[test]
fn the_empty_hash() {
    assert_eq!(
        hash(b""),
        unhex("af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262")[..]
    );
}
