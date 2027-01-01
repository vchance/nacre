//! What `COMPARE` answers and what the service remembers of others' changes
//! (`docs/design-run-undo.md` 2): the numbers both sides use.

/// Bytes of a [`Filter`].
pub const FILTER_BYTES: usize = 2048;

/// The keys of what was changed by others, as a Bloom filter: it may say
/// "yes" of a key never added, and never "no" of one that was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter(pub [u8; FILTER_BYTES]);

impl Default for Filter {
    fn default() -> Self {
        Self([0; FILTER_BYTES])
    }
}

impl Filter {
    fn bits(key: u64) -> [usize; 2] {
        let all = (FILTER_BYTES * 8) as u64;
        [(key % all) as usize, ((key >> 32) % all) as usize]
    }

    /// Notes `key`.
    pub fn add(&mut self, key: u64) {
        for bit in Self::bits(key) {
            self.0[bit / 8] |= 1 << (bit % 8);
        }
    }

    /// Whether `key` may have been noted.
    pub fn may(&self, key: u64) -> bool {
        Self::bits(key).into_iter().all(|bit| self.0[bit / 8] & 1 << (bit % 8) != 0)
    }

    /// Notes all that `other` holds.
    pub fn merge(&mut self, other: &Filter) {
        for (into, from) in self.0.iter_mut().zip(&other.0) {
            *into |= from;
        }
    }

    /// Whether so much was noted that it says yes too often to mean anything.
    pub fn crowded(&self) -> bool {
        self.0.iter().map(|byte| byte.count_ones() as usize).sum::<usize>() > FILTER_BYTES * 4
    }

    /// Says yes to every key from now on: for a change that has no key.
    pub fn fill(&mut self) {
        self.0 = [0xff; FILTER_BYTES];
    }
}

fn hash(parts: &[&[u8]]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in parts.iter().copied().flatten() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
    }
    // So that both halves take part of every byte.
    hash ^= hash >> 31;
    hash = hash.wrapping_mul(0x7fb5_d329_728e_a185);
    hash ^ (hash >> 27)
}

/// The key of the name `name` in the folder with the object number `folder`.
pub fn name_key(folder: u64, name: &[u8]) -> u64 {
    hash(&[b"n", &folder.to_le_bytes(), name])
}

/// The key of the object `object`.
pub fn object_key(object: u64) -> u64 {
    hash(&[b"o", &object.to_le_bytes()])
}

/// A length of `COMPARE` that says the side has no path.
pub const NO_PATH: u64 = 0xffff;
/// In `COMPARE`'s last word: the name given is the only one looked at, and it
/// is answered whether or not it differs.
pub const ONLY: u64 = 1 << 63;
/// Where the transaction is in `COMPARE`'s last word, below [`ONLY`].
pub const TXN_SHIFT: u32 = 48;
/// The largest transaction number that word holds.
pub const TXN_MOST: u64 = (1 << 15) - 1;
/// The most names one `COMPARE` looks at.
pub const NAMES: usize = 128;
/// Bytes of an answer to `COMPARE` before its last name.
pub const HEAD_BYTES: usize = 20;
/// Bytes of an entry of `COMPARE` before its name.
pub const ENTRY_BYTES: usize = 72;

/// The fourth word of `COMPARE`: the lengths of the two paths (or
/// [`NO_PATH`]) and of the name that follows them.
pub fn lengths(a: Option<&str>, b: Option<&str>, name: &str) -> u64 {
    let of = |path: Option<&str>| path.map_or(NO_PATH, |path| path.len() as u64);
    of(a) | of(b) << 16 | (name.len() as u64) << 32
}

/// How many bytes of the buffer a `COMPARE` with that word brings.
pub fn input_len(word: u64) -> u64 {
    let of = |length: u64| if length == NO_PATH { 0 } else { length };
    of(word & 0xffff) + of(word >> 16 & 0xffff) + (word >> 32 & 0xffff)
}

/// What one side of an entry is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Side {
    /// The object.
    pub object: u64,
    /// Bytes in a file.
    pub size: u64,
    /// The commit that changed it last.
    pub changed: u64,
    /// The commit that made it.
    pub created: u64,
    /// One of [`crate::proto::kind`].
    pub kind: u8,
    /// [`crate::proto::mark`] bits.
    pub marks: u8,
}

/// One name of an answer to `COMPARE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// The name.
    pub name: &'a [u8],
    /// What it was in the first commit.
    pub was: Option<Side>,
    /// What it is in the second.
    pub is: Option<Side>,
}

/// An answer to `COMPARE`.
#[derive(Clone, Copy, Debug)]
pub struct Answer<'a> {
    /// The object of the folder of the first path; 0 if there is none.
    pub folder_was: u64,
    /// That of the second.
    pub folder_is: u64,
    /// The last name looked at, to ask for more after.
    pub last: &'a [u8],
    /// The entries, for [`entry`].
    pub entries: &'a [u8],
}

/// Reads an answer to `COMPARE`.
pub fn answer(bytes: &[u8]) -> Option<Answer<'_>> {
    let (head, rest) = bytes.split_first_chunk::<HEAD_BYTES>()?;
    let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| head[at + i]));
    let (last, entries) = rest.split_at_checked(usize::from(head[16]))?;
    Some(Answer { folder_was: word(0), folder_is: word(8), last, entries })
}

/// The first entry of [`Answer::entries`] and what follows it.
pub fn entry(bytes: &[u8]) -> Option<(Entry<'_>, &[u8])> {
    let (head, rest) = bytes.split_first_chunk::<ENTRY_BYTES>()?;
    let (name, rest) = rest.split_at_checked(usize::from(head[4]))?;
    let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| head[at + i]));
    let side = |kind: u8, marks: u8, at: usize| (kind != 0).then(|| Side { object: word(at), size: word(at + 8), changed: word(at + 16), created: word(at + 24), kind, marks });
    Some((Entry { name, was: side(head[0], head[2], 8), is: side(head[1], head[3], 40) }, rest))
}

/// Writes an entry at `out` and answers where it ends.
pub fn put_entry(buffer: &mut [u8], out: usize, entry: &Entry<'_>) -> usize {
    let end = out + ENTRY_BYTES + entry.name.len();
    let record = &mut buffer[out..end];
    record[..ENTRY_BYTES].fill(0);
    for (side, kind, marks, at) in [(entry.was, 0, 2, 8), (entry.is, 1, 3, 40)] {
        if let Some(side) = side {
            record[kind] = side.kind;
            record[marks] = side.marks;
            for (n, word) in [side.object, side.size, side.changed, side.created].into_iter().enumerate() {
                record[at + n * 8..at + n * 8 + 8].copy_from_slice(&word.to_le_bytes());
            }
        }
    }
    record[4] = entry.name.len() as u8;
    record[ENTRY_BYTES..].copy_from_slice(entry.name);
    end
}
