//! Which sticks are there (`docs/plan-more-programs.md` 5.2, `docs/design-volumes.md` 4.7): one read-only question on the stick endpoint, on
//! which the USB supervisor alone receives, answered from the list it already keeps, whether or not a `usbread` is serving. It is the shell's alone; no program holds
//! a capability to it. One call asks for one stick by its number, and the answer says how many there are, so that the shell asks at most
//! [`MOST`] times, each for [`WAIT_NS`] at most. Everything is pure: the programs bring the system calls.
//!
//! | Label | Words | Answer's words |
//! |---|---|---|
//! | [`WHICH`] | the stick's number, from 0 | how many and its number; its place, speed, state and why; the maker's and the product's numbers; 1 if there are more than [`MOST`] |
//!
//! The label of an answer is [`OK`] when there is a stick of that number, and [`NONE`] when there is not (the number is past the last).

/// The question. Its number is apart from [`crate::op`]'s: it is asked on the same endpoint as they are.
pub const WHICH: u32 = 16;
/// The most sticks one answer counts.
pub const MOST: usize = 8;
/// How long the shell waits for an answer after the first: the supervisor waits for the next question a moment, so that they follow at once.
pub const WAIT_NS: u64 = 300_000_000;
/// How long it waits for the first: the supervisor looks at this endpoint from time to time, and a pass may take a moment.
pub const FIRST_WAIT_NS: u64 = 2_000_000_000;

/// An answer that holds a stick.
pub const OK: u32 = 0;
/// The number is past the last stick.
pub const NONE: u32 = 1;

/// What is the matter with a stick that is there.
pub mod state {
    /// This one is served: its volume is the one `volumes` lists.
    pub const SERVED: u8 = 0;
    /// Another is served, and this one waits until that one is taken out.
    pub const WAITS: u8 = 1;
    /// This one is not used, for the reason in `why`.
    pub const REFUSED: u8 = 2;
    /// The port is turned off, after an eject or after faults, until a stick has been taken out of it and put in again.
    pub const PORT_OFF: u8 = 3;
    /// Listed, not served yet (its driver has not started).
    pub const PENDING: u8 = 4;
}

/// Why a stick is refused.
pub mod why {
    /// Not known.
    pub const UNKNOWN: u8 = 0;
    /// On a port that is not named: a boot option names the one stick's port.
    pub const NOT_NAMED: u8 = 1;
    /// On the keyboard's port.
    pub const KEYBOARD_PORT: u8 = 2;
    /// This kernel serves no stick.
    pub const NO_DRIVER: u8 = 3;
}

/// One stick of the list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Listed {
    /// Where the device is: the port, and above it the hubs' ports, four bits each, as the list's own record says it.
    pub place: u32,
    /// 1 low, 2 full, 3 high, 4 SuperSpeed; 0 not known.
    pub speed: u8,
    /// One of [`state`].
    pub state: u8,
    /// One of [`why`] where the state is [`state::REFUSED`].
    pub why: u8,
    /// The maker's number, which the device says of itself; 0 where there is no device (a port turned off).
    pub vendor: u16,
    /// The product's number, as the device says it.
    pub product: u16,
}

/// The words of the answer for stick `index` of `count`. `more`: there are more than are counted, as [`MOST`] is all that fit.
pub fn encode(count: usize, index: usize, one: &Listed, more: bool) -> [u64; 4] {
    [
        (count as u64) | (index as u64) << 8,
        u64::from(one.place) | u64::from(one.speed) << 32 | u64::from(one.state) << 40 | u64::from(one.why) << 48,
        u64::from(one.vendor) | u64::from(one.product) << 16,
        u64::from(more),
    ]
}

/// What an answer says: how many, which, the stick, and whether there are more than it counts. The shell checks all of it: the answer is another
/// program's.
pub fn decode(words: [u64; 4]) -> Option<(usize, usize, Listed, bool)> {
    let count = (words[0] & 0xff) as usize;
    let index = (words[0] >> 8 & 0xff) as usize;
    // Only a count at the most can leave any out.
    let more = words[3] == 1 && count == MOST;
    if count > MOST || index >= count || words[0] >> 16 != 0 || words[3] != u64::from(more) || words[1] >> 56 != 0 || words[2] >> 32 != 0 {
        return None;
    }
    let listed = Listed {
        place: words[1] as u32,
        speed: (words[1] >> 32) as u8,
        state: (words[1] >> 40) as u8,
        why: (words[1] >> 48) as u8,
        vendor: words[2] as u16,
        product: (words[2] >> 16) as u16,
    };
    (listed.state <= state::PENDING && listed.speed <= 4).then_some((count, index, listed, more))
}
