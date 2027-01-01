//! What the shell, `time` and the program that holds the clock (`timeroot`)
//! say to each other. One endpoint; the badge of the capability says who calls.
//!
//! What `time` says of itself (`Status`) is its own word: it is shown as that
//! and nothing is decided by it. Words are checked where they are read, and
//! what does not fit a case is refused.

/// The badge of `time`'s capability, and the shell's.
pub const TIME: u64 = 1;
pub const SHELL: u64 = 2;

/// Labels of calls. `time` to root: `GRANTS`, `SETTINGS`, `NAME`, `STATUS`.
/// The shell to root: the rest.
pub mod label {
    pub const GRANTS: u32 = 0x5401;
    pub const SETTINGS: u32 = 0x5402;
    pub const NAME: u32 = 0x5403;
    pub const STATUS: u32 = 0x5404;
    pub const SET_NAME: u32 = 0x5411;
    pub const SET_NETWORK: u32 = 0x5412;
    pub const SET_TIME: u32 = 0x5413;
    pub const AUTO: u32 = 0x5414;
    pub const STATE: u32 = 0x5415;
    pub const FLOOR: u32 = 0x5416;
}

/// What an answer's label says.
pub mod answer {
    pub const OK: u32 = 0;
    /// A word that is not one, or a call that badge may not make.
    pub const REFUSED: u32 = 1;
    /// `GRANTS`: the network has none to give now (it restarts); ask again.
    pub const NO_NETWORK: u32 = 2;
    /// `SET_TIME`: before the saved floor, and the call did not say to lower it.
    pub const BELOW_FLOOR: u32 = 3;
    /// `SET_TIME`: the clock would not be set.
    pub const FAILED: u32 = 4;
    /// `SETTINGS`: nothing has changed since the generation the caller had.
    pub const SAME: u32 = 5;
}

/// The longest name: a DNS name.
pub const NAME_MOST: usize = 253;
/// Bytes of a name in one call.
pub const CHUNK: usize = 24;
/// The calls a name takes.
pub const CHUNKS: usize = NAME_MOST.div_ceil(CHUNK);

/// Bytes of a name's chunk as three words; a name is cut in chunks by index.
pub fn pack_chunk(name: &[u8], index: usize) -> [u64; 3] {
    let mut bytes = [0u8; CHUNK];
    if let Some(rest) = name.get(index * CHUNK..) {
        let n = rest.len().min(CHUNK);
        bytes[..n].copy_from_slice(&rest[..n]);
    }
    core::array::from_fn(|k| u64::from_le_bytes(bytes[8 * k..8 * k + 8].try_into().unwrap_or([0; 8])))
}

/// The inverse: puts the chunk's bytes at `index` in `name` (`NAME_MOST` bytes).
/// False for an index past the end.
pub fn put_chunk(name: &mut [u8; NAME_MOST], index: usize, words: [u64; 3]) -> bool {
    if index >= CHUNKS {
        return false;
    }
    let mut bytes = [0u8; CHUNK];
    for (k, word) in words.iter().enumerate() {
        bytes[8 * k..8 * k + 8].copy_from_slice(&word.to_le_bytes());
    }
    let at = index * CHUNK;
    let n = (NAME_MOST - at).min(CHUNK);
    name[at..at + n].copy_from_slice(&bytes[..n]);
    true
}

/// Why an operator's answer was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The certificate is not one we take (name, date, authority).
    Certificate,
    /// The server named another server for time.
    OtherServer,
    /// It named another port.
    OtherPort,
    /// It does not speak NTS (no such protocol, or no cookies).
    NoNts,
    /// Nothing answered, or the connection failed.
    Unreachable,
    /// Anything else it said that cannot be.
    Protocol,
}

impl Why {
    const ALL: [Why; 6] = [Why::Certificate, Why::OtherServer, Why::OtherPort, Why::NoNts, Why::Unreachable, Why::Protocol];

    fn number(self) -> u64 {
        Why::ALL.iter().position(|&w| w == self).unwrap_or(0) as u64
    }

    fn from(number: u64) -> Option<Why> {
        Why::ALL.get(usize::try_from(number).ok()?).copied()
    }
}

/// What `time` says of itself. Which operator is 0 or 1, the order of the
/// settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Nothing asked yet.
    NotAsked,
    /// Asking.
    Asking,
    /// An agreed time was reported, within `bound` nanoseconds, at `seconds`.
    Agreed { bound: u64, seconds: u64 },
    /// Only this operator answered.
    OnlyOne(u8),
    /// Both answered and cannot both be right: each one's time, in seconds.
    Disagree { a: u64, b: u64 },
    /// A round trip of this many milliseconds.
    Slow { who: u8, millis: u64 },
    Refused { who: u8, why: Why },
    /// The operator asked us to stop (`DENY` or `RSTR`).
    Stopped(u8),
    /// The operator said `RATE`: ask it less often.
    Rate(u8),
}

impl Status {
    pub fn pack(self) -> [u64; 4] {
        match self {
            Status::NotAsked => [0, 0, 0, 0],
            Status::Asking => [1, 0, 0, 0],
            Status::Agreed { bound, seconds } => [2, bound, seconds, 0],
            Status::OnlyOne(who) => [3, u64::from(who), 0, 0],
            Status::Disagree { a, b } => [4, a, b, 0],
            Status::Slow { who, millis } => [5, u64::from(who), millis, 0],
            Status::Refused { who, why } => [6, u64::from(who), why.number(), 0],
            Status::Stopped(who) => [7, u64::from(who), 0, 0],
            Status::Rate(who) => [8, u64::from(who), 0, 0],
        }
    }

    /// Anything that is not a status is `None`: the spare words are zero too.
    pub fn unpack(words: [u64; 4]) -> Option<Status> {
        let [kind, a, b, spare] = words;
        let who = |n: u64| u8::try_from(n).ok().filter(|&n| n < 2);
        let status = match kind {
            0 if (a, b) == (0, 0) => Status::NotAsked,
            1 if (a, b) == (0, 0) => Status::Asking,
            2 => Status::Agreed { bound: a, seconds: b },
            3 if b == 0 => Status::OnlyOne(who(a)?),
            4 => Status::Disagree { a, b },
            5 => Status::Slow { who: who(a)?, millis: b },
            6 => Status::Refused { who: who(a)?, why: Why::from(b)? },
            7 if b == 0 => Status::Stopped(who(a)?),
            8 if b == 0 => Status::Rate(who(a)?),
            _ => return None,
        };
        (spare == 0).then_some(status)
    }
}

/// `SETTINGS`' answer: whether the shell has given them, whether the network is
/// asked, the two names' lengths, and the generation.
pub fn pack_settings(generation: u64, given: bool, on: bool, lengths: [usize; 2]) -> [u64; 4] {
    [generation, u64::from(given) | u64::from(on) << 1, lengths[0] as u64 | (lengths[1] as u64) << 16, 0]
}

/// Read by `time`, which trusts nothing: lengths over `NAME_MOST` are refused.
pub fn unpack_settings(words: [u64; 4]) -> Option<(u64, bool, bool, [usize; 2])> {
    let [generation, flags, lengths, spare] = words;
    let (a, b) = ((lengths & 0xffff) as usize, (lengths >> 16 & 0xffff) as usize);
    let good = flags < 4 && lengths >> 32 == 0 && spare == 0 && a <= NAME_MOST && b <= NAME_MOST;
    good.then_some((generation, flags & 1 != 0, flags & 2 != 0, [a, b]))
}

/// The slots of the `time` program's table, as the shell fills them (the
/// kernel's own, the budget and the print capability, are where they always
/// are).
pub mod slot {
    /// The shell's endpoint for the round (`SEND`).
    pub const WIRE: u64 = 1;
    /// The generator (`READ`).
    pub const ENTROPY: u64 = 2;
    /// The wall clock (`READ`).
    pub const CLOCK: u64 = 3;
    /// A grant to resolve names and connect to port 4460, with one socket.
    pub const KEY_GRANT: u64 = 4;
    /// A grant for UDP to port 123, with one socket.
    pub const TIME_GRANT: u64 = 5;
}

/// What `time` asks the shell during a round (its calls on `slot::WIRE`),
/// beside `label::STATUS` and `REPORT`.
pub mod job {
    /// The lengths of the two names, and which operators are not asked.
    pub const INFO: u32 = 0x5421;
    /// A chunk of a name: words `[which, index]`; the answer has it.
    pub const NAME: u32 = 0x5422;
    /// The round is over; nothing more will be said.
    pub const DONE: u32 = 0x5423;
    /// `label::STATUS` and this carry `Status` and the `Report`; the answer's
    /// label is `answer::OK`.
    pub const REPORT: u32 = super::super::REPORT as u32;
    pub const STATUS: u32 = super::label::STATUS;
}

/// `job::INFO`'s answer: the two lengths, the operators not to be asked (bit 0
/// and 1), and a spare word.
pub fn pack_info(lengths: [usize; 2], stopped: u8) -> [u64; 4] {
    [lengths[0] as u64 | (lengths[1] as u64) << 16, u64::from(stopped), 0, 0]
}

pub fn unpack_info(words: [u64; 4]) -> Option<([usize; 2], u8)> {
    let [lengths, stopped, a, b] = words;
    let good = lengths >> 32 == 0 && stopped < 4 && (a, b) == (0, 0);
    let (first, second) = ((lengths & 0xffff) as usize, (lengths >> 16) as usize);
    (good && first <= NAME_MOST && second <= NAME_MOST).then_some(([first, second], stopped as u8))
}
