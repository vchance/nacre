//! BLAKE3, portable, with no `unsafe` and no dependency.
//!
//! A port of the reference implementation in the BLAKE3 specification: one
//! compression at a time, no SIMD. It is tested against all the official test
//! vectors in all three modes (`tests/blake3.rs`). Why the crate carries its
//! own: `docs/filesystem-format.md` section 1.

/// Bytes of a hash.
pub const OUT_LEN: usize = 32;
/// Bytes of a key for the keyed mode.
pub const KEY_LEN: usize = 32;

const BLOCK_LEN: usize = 64;
const CHUNK_LEN: usize = 1024;

const CHUNK_START: u32 = 1 << 0;
const CHUNK_END: u32 = 1 << 1;
const PARENT: u32 = 1 << 2;
const ROOT: u32 = 1 << 3;
const KEYED_HASH: u32 = 1 << 4;
const DERIVE_KEY_CONTEXT: u32 = 1 << 5;
const DERIVE_KEY_MATERIAL: u32 = 1 << 6;

const IV: [u32; 8] = [
    0x6A09_E667,
    0xBB67_AE85,
    0x3C6E_F372,
    0xA54F_F53A,
    0x510E_527F,
    0x9B05_688C,
    0x1F83_D9AB,
    0x5BE0_CD19,
];

const MSG_PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

#[inline(always)]
fn g(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, mx: u32, my: u32) {
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(mx);
    state[d] = (state[d] ^ state[a]).rotate_right(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(12);
    state[a] = state[a].wrapping_add(state[b]).wrapping_add(my);
    state[d] = (state[d] ^ state[a]).rotate_right(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_right(7);
}

#[inline(always)]
fn round(state: &mut [u32; 16], m: &[u32; 16]) {
    g(state, 0, 4, 8, 12, m[0], m[1]);
    g(state, 1, 5, 9, 13, m[2], m[3]);
    g(state, 2, 6, 10, 14, m[4], m[5]);
    g(state, 3, 7, 11, 15, m[6], m[7]);
    g(state, 0, 5, 10, 15, m[8], m[9]);
    g(state, 1, 6, 11, 12, m[10], m[11]);
    g(state, 2, 7, 8, 13, m[12], m[13]);
    g(state, 3, 4, 9, 14, m[14], m[15]);
}

fn permute(m: &mut [u32; 16]) {
    let mut permuted = [0; 16];
    for i in 0..16 {
        permuted[i] = m[MSG_PERMUTATION[i]];
    }
    *m = permuted;
}

fn compress(cv: &[u32; 8], block_words: &[u32; 16], counter: u64, block_len: u32, flags: u32) -> [u32; 16] {
    let mut state = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV[0],
        IV[1],
        IV[2],
        IV[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut block = *block_words;
    for r in 0..7 {
        round(&mut state, &block);
        if r < 6 {
            permute(&mut block);
        }
    }
    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= cv[i];
    }
    state
}

fn first_8_words(out: [u32; 16]) -> [u32; 8] {
    let mut cv = [0; 8];
    cv.copy_from_slice(&out[..8]);
    cv
}

fn words_from_le_bytes(bytes: &[u8], words: &mut [u32]) {
    for (word, four) in words.iter_mut().zip(bytes.chunks_exact(4)) {
        *word = u32::from_le_bytes([four[0], four[1], four[2], four[3]]);
    }
}

/// What a chunk or a parent node will hash to, before it is known whether it
/// is the root.
struct Output {
    input_cv: [u32; 8],
    block_words: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl Output {
    fn chaining_value(&self) -> [u32; 8] {
        first_8_words(compress(&self.input_cv, &self.block_words, self.counter, self.block_len, self.flags))
    }

    fn root_bytes(&self, out: &mut [u8]) {
        for (counter, out_block) in out.chunks_mut(2 * OUT_LEN).enumerate() {
            let words = compress(
                &self.input_cv,
                &self.block_words,
                counter as u64,
                self.block_len,
                self.flags | ROOT,
            );
            for (word, bytes) in words.iter().zip(out_block.chunks_mut(4)) {
                bytes.copy_from_slice(&word.to_le_bytes()[..bytes.len()]);
            }
        }
    }
}

#[derive(Clone)]
struct ChunkState {
    cv: [u32; 8],
    chunk_counter: u64,
    block: [u8; BLOCK_LEN],
    block_len: u8,
    blocks_compressed: u8,
    flags: u32,
}

impl ChunkState {
    fn new(key: &[u32; 8], chunk_counter: u64, flags: u32) -> Self {
        Self {
            cv: *key,
            chunk_counter,
            block: [0; BLOCK_LEN],
            block_len: 0,
            blocks_compressed: 0,
            flags,
        }
    }

    fn len(&self) -> usize {
        BLOCK_LEN * self.blocks_compressed as usize + self.block_len as usize
    }

    fn start_flag(&self) -> u32 {
        if self.blocks_compressed == 0 { CHUNK_START } else { 0 }
    }

    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.block_len as usize == BLOCK_LEN {
                let mut words = [0; 16];
                words_from_le_bytes(&self.block, &mut words);
                self.cv = first_8_words(compress(
                    &self.cv,
                    &words,
                    self.chunk_counter,
                    BLOCK_LEN as u32,
                    self.flags | self.start_flag(),
                ));
                self.blocks_compressed += 1;
                self.block = [0; BLOCK_LEN];
                self.block_len = 0;
            }
            let want = BLOCK_LEN - self.block_len as usize;
            let take = want.min(input.len());
            self.block[self.block_len as usize..self.block_len as usize + take].copy_from_slice(&input[..take]);
            self.block_len += take as u8;
            input = &input[take..];
        }
    }

    fn output(&self) -> Output {
        let mut words = [0; 16];
        words_from_le_bytes(&self.block, &mut words);
        Output {
            input_cv: self.cv,
            block_words: words,
            counter: self.chunk_counter,
            block_len: u32::from(self.block_len),
            flags: self.flags | self.start_flag() | CHUNK_END,
        }
    }
}

fn parent_output(left: &[u32; 8], right: &[u32; 8], key: &[u32; 8], flags: u32) -> Output {
    let mut words = [0; 16];
    words[..8].copy_from_slice(left);
    words[8..].copy_from_slice(right);
    Output {
        input_cv: *key,
        block_words: words,
        counter: 0,
        block_len: BLOCK_LEN as u32,
        flags: PARENT | flags,
    }
}

/// An incremental hasher.
#[derive(Clone)]
pub struct Hasher {
    chunk: ChunkState,
    key: [u32; 8],
    // One subtree's chaining value for each set bit of the number of chunks
    // so far: 54 is enough for 2^64 bytes.
    stack: [[u32; 8]; 54],
    stack_len: u8,
    flags: u32,
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    fn with(key: [u32; 8], flags: u32) -> Self {
        Self {
            chunk: ChunkState::new(&key, 0, flags),
            key,
            stack: [[0; 8]; 54],
            stack_len: 0,
            flags,
        }
    }

    /// The plain hash.
    pub fn new() -> Self {
        Self::with(IV, 0)
    }

    /// The keyed hash, a MAC.
    pub fn new_keyed(key: &[u8; KEY_LEN]) -> Self {
        let mut words = [0; 8];
        words_from_le_bytes(key, &mut words);
        Self::with(words, KEYED_HASH)
    }

    /// Key derivation: `context` should be a fixed string, unique to its use.
    pub fn new_derive_key(context: &str) -> Self {
        let mut hasher = Self::with(IV, DERIVE_KEY_CONTEXT);
        hasher.update(context.as_bytes());
        let mut key = [0; KEY_LEN];
        hasher.finalize_into(&mut key);
        let mut words = [0; 8];
        words_from_le_bytes(&key, &mut words);
        Self::with(words, DERIVE_KEY_MATERIAL)
    }

    fn push(&mut self, cv: [u32; 8]) {
        self.stack[self.stack_len as usize] = cv;
        self.stack_len += 1;
    }

    fn pop(&mut self) -> [u32; 8] {
        self.stack_len -= 1;
        self.stack[self.stack_len as usize]
    }

    fn add_chunk(&mut self, mut cv: [u32; 8], mut total_chunks: u64) {
        // A finished subtree for each trailing zero bit of the chunk count.
        while total_chunks & 1 == 0 {
            let left = self.pop();
            cv = parent_output(&left, &cv, &self.key, self.flags).chaining_value();
            total_chunks >>= 1;
        }
        self.push(cv);
    }

    /// Adds input.
    pub fn update(&mut self, mut input: &[u8]) -> &mut Self {
        while !input.is_empty() {
            if self.chunk.len() == CHUNK_LEN {
                let cv = self.chunk.output().chaining_value();
                let total = self.chunk.chunk_counter + 1;
                self.add_chunk(cv, total);
                self.chunk = ChunkState::new(&self.key, total, self.flags);
            }
            let want = CHUNK_LEN - self.chunk.len();
            let take = want.min(input.len());
            self.chunk.update(&input[..take]);
            input = &input[take..];
        }
        self
    }

    /// Writes as many output bytes as `out` holds. The first 32 are the hash.
    pub fn finalize_into(&self, out: &mut [u8]) {
        let mut output = self.chunk.output();
        let mut remaining = self.stack_len as usize;
        while remaining > 0 {
            remaining -= 1;
            output = parent_output(&self.stack[remaining], &output.chaining_value(), &self.key, self.flags);
        }
        output.root_bytes(out);
    }

    /// The 32-byte hash.
    pub fn finalize(&self) -> [u8; OUT_LEN] {
        let mut out = [0; OUT_LEN];
        self.finalize_into(&mut out);
        out
    }
}

/// The BLAKE3 hash of `input`.
pub fn hash(input: &[u8]) -> [u8; OUT_LEN] {
    Hasher::new().update(input).finalize()
}
