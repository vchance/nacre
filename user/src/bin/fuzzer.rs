//! A hostile program: makes thousands of system calls with random and
//! awkward arguments. The kernel must answer each with a status, never crash,
//! and still work afterwards. Last, it makes a system call that does not
//! exist, for which the kernel ends it.
//!
//! It holds no endpoint or notification, so no call can block; it gains memory
//! objects, budgets and reply objects as it goes, and endpoints and
//! notifications that only it can reach. Calling, sending and receiving on
//! those would wait for ever, so it does not; waiting is safe, since it gives
//! every wait a deadline.
//!
//! It makes domains too, one at a time: the only domain capabilities it can
//! hold are to children it made, so what it ends, maps into and gives to is
//! never itself or another program. A thread it starts in a child faults at
//! once, which ends the child.
#![no_std]
#![no_main]

use user::mapping::Spot;
use user::{
    BUDGET, Error, allocate, check, clock, map, println, syscall, syscall8, thread_exit,
};

const CALLS: u32 = 50_000;
/// The system calls it tries: everything but `EXIT` and `THREAD_EXIT`, which
/// would end it (or, with no other thread, the program), and the two retired
/// numbers (2 and 3), which it does try.
// 2 and 3 are retired and 45 is past the end: they must return `INVALID`.
// 39 to 42 are entropy and time: it holds neither capability.
// 35 destroys budgets: those it splits, since the one it was given it may only
// spend, so it cannot take itself away.
// 34 sets fault handlers: on its children, whose threads then wait for an
// answer it does not give, until it ends them.
// 36 to 38 set priorities: its domain's ceiling is none, so it can set none.
// 43 and 44 are a context's overrun notification and its account: no context
// of its own is ever bound, so the first is refused and the second reads
// nothing.
// 29 to 33 are the calls on devices: it has no device control and so no
// interrupt either, and each must be refused.
// 56 sets its recovery range: it takes no fault for the range to matter,
// and one it did take would end it or stop its count, which the matrix sees.
const NUMBERS: [u64; 45] = [
    0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36,
    37, 38, 39, 40, 41, 42, 43, 44, 45, 56,
];
const MAP: u64 = abi::call::MAP;
const DOMAIN_CREATE: u64 = abi::call::DOMAIN_CREATE;
const DOMAIN_GIVE: u64 = abi::call::DOMAIN_GIVE;
const MAP_INTO: u64 = abi::call::MAP_INTO;
const DOMAIN_END: u64 = abi::call::DOMAIN_END;
const DOMAIN_INFO: u64 = abi::call::DOMAIN_INFO;
/// `THREAD_CREATE` and `THREAD_START`.
const THREAD_CREATE: u64 = 20;
const THREAD_START: u64 = 21;
/// Threads it may make: thread slots are shared by every program, and stopped
/// ones are not given back until the program ends.
const MAX_THREADS: u32 = 4;
/// Where a page for its threads' stacks is mapped, and how much of it each
/// thread may use.
const STACKS: Spot = user::spot!(0x8000_0000, 1 << 20);
const STACK_EACH: usize = 512;
const USER_BASE: u64 = 0x4000_0000_0000;
const USER_END: u64 = USER_BASE + (1 << 39);
/// Values that tend to break arithmetic and bounds checks.
const AWKWARD: [u64; 20] = [
    0,
    1,
    30,
    31,
    32,
    33,
    PLACES - 1,
    PLACES,
    511,
    512,
    513,
    4095,
    4096,
    1 << 32,
    1 << 63,
    u64::MAX,
    u64::MAX - 4095,
    USER_END - 4096,
    USER_END,
    USER_BASE - 4096,
];
/// Addresses it cannot read, for the write call: any it could read would
/// just print its own memory.
const UNREADABLE: [u64; 7] = [
    0,
    1,
    0x4020_0000,
    USER_BASE - 1,
    USER_END - 1,
    u64::MAX,
    1 << 63,
];

/// How many places its table has; the masks of its own objects are one word.
const PLACES: u64 = abi::SLOTS as u64;
const _: () = assert!(PLACES <= 64);

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[(self.next() % from.len() as u64) as usize]
    }

    /// A place of a table. Nearly always one of the 32 where something is
    /// likely to be: the lowest and the highest 16, and its budget's.
    fn place(&mut self) -> u64 {
        if self.next() % 16 == 0 {
            return self.next() % PLACES;
        }
        // 0 to 15, the highest 16, and one in 33 the budget's.
        match self.next() % 33 {
            low @ 0..16 => low,
            32 => BUDGET,
            high => PLACES - 32 + high,
        }
    }

    fn argument(&mut self) -> u64 {
        match self.next() % 4 {
            0 => self.pick(&AWKWARD),
            // A slot, or a small count.
            1 if self.next() % 8 == 0 => PLACES + self.next() % 8,
            1 => self.place(),
            // Somewhere in program memory, page aligned.
            2 => USER_BASE + (self.next() % (1 << 39) & !0xfff),
            _ => self.next(),
        }
    }
}

/// What the fuzzer's SSE registers hold, on x86-64.
#[cfg(target_arch = "x86_64")]
const SEED: u64 = 0xf022_0002;

user::program!(main);

/// What a thread it starts runs: it ends at once. It needs only a little stack.
extern "C" fn child(_: usize) -> ! {
    thread_exit()
}

/// Whether the child in slot `kid` has not ended.
fn live(kid: Option<u64>) -> bool {
    kid.is_some_and(|kid| {
        let [status, state, ..] = syscall8(DOMAIN_INFO, [kid, 0, 0, 0, 0, 0, 0, 0]);
        status == abi::status::OK && state != abi::domain::state::ENDED
    })
}

/// Points most calls on domains at its child, with arguments that get past the
/// first checks.
fn aim(random: &mut Random, number: u64, kid: Option<u64>, args: &mut [u64; 8]) {
    // Its own threads are made with `NO_SLOT`; one in four is made elsewhere.
    if number == THREAD_CREATE && random.next() % 4 != 0 {
        args[1] = abi::NO_SLOT;
    }
    if number == abi::call::FAULT_HANDLER
        && let Some(kid) = kid
        && random.next() % 4 != 0
    {
        args[0] = kid;
        let endpoint = random.place();
        args[1] = random.pick(&[endpoint, abi::NO_SLOT]);
        args[2] = random.next() % 3;
    }
    if !(DOMAIN_CREATE..=DOMAIN_INFO).contains(&number) && number != THREAD_CREATE {
        return;
    }
    if random.next() % 4 == 0 {
        return;
    }
    let Some(kid) = kid else {
        if number == DOMAIN_CREATE {
            args[0] = BUDGET;
        }
        return;
    };
    match number {
        DOMAIN_CREATE => args[0] = BUDGET,
        THREAD_CREATE => {
            args[0] = BUDGET;
            if args[1] != abi::NO_SLOT {
                args[1] = kid;
            }
        }
        DOMAIN_GIVE => {
            args[0] = kid;
            args[1] = random.place();
            args[2] = random.place();
            args[4] = random.next() % 3;
        }
        MAP_INTO => {
            args[0] = kid;
            args[1] = random.place();
            args[2] = USER_BASE + (random.next() % 64) * 4096;
            args[3] = random.pick(&[
                abi::access::READ_ONLY,
                abi::access::READ_WRITE,
                abi::access::READ_EXECUTE,
                args[3],
            ]);
        }
        DOMAIN_END => {
            // Now and then, so that children last long enough to be built.
            args[0] = if random.next() % 8 == 0 { kid } else { BUDGET };
        }
        _ => args[0] = kid,
    }
}

fn main(seed: usize) {
    println!("fuzzer: making {CALLS} system calls with random arguments");
    let mut random = Random(seed as u64 | 1);
    // It keeps to 32 places, the lowest 16 and the highest: the library hands
    // out no others. Spread over the whole table, what it holds would be named
    // too seldom, and more of it would use up its budget.
    for slot in 16..PLACES - 16 {
        user::slots::reserve(slot);
    }
    let mut answered = [0u32; 8];
    // Slots holding endpoints and notifications it made itself. Nobody else
    // can send, receive or signal on them, so sending, receiving or waiting
    // there would wait for ever: its own mistake, which the kernel reports,
    // but not a test.
    let mut own = 0u64;
    // Notifications among `own`. `MAP`'s notice has to be one of these.
    let mut notes = 0u64;
    // Calls that returned something in a result word no call gives.
    let mut stray = 0u32;
    // Threads made, and started. A thread it starts must run something that
    // is safe, or the fault would end the program: a mapped stack of its own
    // and `child`. Without the page, none is started.
    let (mut made, mut started) = (0u32, 0usize);
    let stacks = allocate(1).ok().filter(|&memory| map(memory, STACKS.at(4096)).is_ok());
    // The slot of the capability to its latest child. Domain slots are shared
    // by every program, so it has one live child at most.
    let mut kid: Option<u64> = None;
    // SAFETY: x86-64 has SSE2.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        user::simd::load(SEED)
    };
    for _ in 0..CALLS {
        let number = random.pick(&NUMBERS);
        // All eight words: calls must ignore the ones they do not take.
        let mut args: [u64; 8] = core::array::from_fn(|_| random.argument());
        // Most calls start with a slot: name one it may hold, most of the time.
        match random.next() % 4 {
            0 => {}
            // Its budget, so memory and budget calls get past the first check.
            1 => args[0] = BUDGET,
            _ => args[0] = random.place(),
        }
        // Keep its budget, which the check at the end needs; deleting anything
        // else, and revoking, is fair game.
        if number == 11 && args[0] == BUDGET {
            continue;
        }
        // Nor the stack page of its threads, which would fault them.
        if number == 11 && Some(args[0]) == stacks {
            continue;
        }
        // Small counts get further than huge ones.
        if random.next() % 2 == 0 {
            args[1] = random.next() % 600;
        }
        if number == 0 {
            args[0] = random.pick(&UNREADABLE);
        }
        aim(&mut random, number, kid, &mut args);
        // Its print capability is how it says what it found: random words
        // do not name it (to delete or move it would silence the test).
        for word in &mut args {
            if *word == u64::from(abi::PRINT_SLOT) {
                *word = 1;
            }
        }
        // A child is ended, never dropped while it lives.
        if number == 11 && Some(args[0]) == kid && live(kid) {
            continue;
        }
        if number == DOMAIN_CREATE && live(kid) {
            continue;
        }
        let slot = 1u64
            .checked_shl(args[0] as u32)
            .filter(|_| args[0] < PLACES)
            .unwrap_or(0);
        // These calls name their endpoint in the low 16 bits of the first word,
        // with more after it, which the fuzzer leaves random.
        let endpoint = 1u64
            .checked_shl(args[0] as u32 & 0xffff)
            .filter(|_| args[0] & 0xffff < PLACES)
            .unwrap_or(0);
        if matches!(number, 14 | 15 | 16 | 18) && own & endpoint != 0 {
            continue;
        }
        if number == THREAD_CREATE && made >= MAX_THREADS {
            continue;
        }
        if number == THREAD_START {
            // Half the starts name an address that is not a stack, which must
            // be refused; the others are safe ones, which start the thread.
            let top = STACKS.here() + STACK_EACH * (started + 1);
            match stacks {
                Some(_) if random.next() % 2 == 0 && started < 7 => {
                    args[1] = child as *const () as usize as u64;
                    args[2] = top as u64;
                }
                _ => args[2] = random.pick(&[0, 1, USER_BASE, u64::MAX]),
            }
        }
        // A call that can wait gets a deadline, never one that would wait for
        // ever: none at all, one that has passed, or one a little way off.
        if matches!(number, 5 | 14 | 15 | 16 | 18) {
            args[3] = match random.next() % 3 {
                0 => 0,
                1 => clock().saturating_sub(1),
                _ => clock() + 50_000,
            };
        }
        // Zero is no notice (`docs/ipc.md` decision 46). A random fourth word
        // stopped most `MAP` calls at that check. Three calls in four ask for
        // none; the fourth names a notification this program still holds.
        if number == MAP {
            args[3] = 0;
            if random.next() % 4 == 0 && notes != 0 {
                args[2] = u64::from(notes.trailing_zeros());
                args[3] = 1;
            }
        }
        // A call that makes a capability is told where, from the library's free
        // slots, most of the time; the rest keep their random destination,
        // which the kernel must refuse without a trace (out of range) or
        // answer `Occupied`.
        let mut placed = None;
        if let Some(word) = abi::destination_word(number)
            && random.next() % 8 != 0
            && let Ok(slot) = user::slots::take()
        {
            args[word] = slot;
            placed = Some(slot);
        }
        let results = syscall8(number, args);
        let result = check(results[0]);
        match (placed, result) {
            (Some(slot), Err(error)) if error != Error::Occupied => user::slots::release(slot),
            _ => {}
        }
        if number == 11 && result.is_ok() {
            user::slots::release(args[0]);
        }
        // No call that fails gives more than its status, and none that
        // succeeds gives more than two words besides it, except the ones that
        // receive a message, which cannot succeed here: the rest must come back
        // zero, not as the random words that went in.
        // `VERSION` gives three: the version and the features.
        // So does `DOMAIN_INFO`: state, threads and how.
        // And `CONTEXT_INFO` (44): a context's account.
        let receives = matches!(number, 14 | 16 | 18 | 19 | 44 | DOMAIN_INFO);
        if !receives && results[3..].iter().any(|&word| word != 0) {
            stray += 1;
        }
        match (number, result) {
            (THREAD_CREATE, Ok(())) => made += 1,
            (THREAD_START, Ok(())) => started += 1,
            (DOMAIN_CREATE, Ok(())) => kid = Some(args[3]),
            (10, Ok(())) => {
                let made = 1u64.checked_shl(args[2] as u32).unwrap_or(0);
                own |= made;
                if args[1] == abi::kind::NOTIFICATION {
                    notes |= made;
                }
            }
            (11, Ok(_)) => {
                own &= !slot;
                notes &= !slot;
            }
            // Whatever is derived from an object of its own is as unreachable.
            (12, Ok(())) if own & slot != 0 => {
                let made = 1u64.checked_shl(args[3] as u32).unwrap_or(0);
                own |= made;
                if notes & slot != 0 {
                    notes |= made;
                }
            }
            _ => {}
        }
        let status = match result {
            Ok(_) => 0,
            Err(Error::NoCapability) => 1,
            Err(Error::NotPermitted) => 2,
            Err(Error::BadAddress) => 3,
            Err(Error::Gone) => 4,
            Err(Error::Full) => 5,
            Err(Error::OutOfMemory) => 6,
            Err(_) => 7,
        };
        answered[status] += 1;
    }
    // A child left alive would outlast it, holding a domain slot.
    if let Some(kid) = kid {
        let _ = syscall(DOMAIN_END, [kid, 0, 0, 0]);
    }
    // The kernel must still work for it: its budget pays for one more page.
    let after = allocate(1);
    println!(
        "fuzzer: survived; ok {}, no capability {}, not permitted {}, bad address {}, \
         full {}, out of memory {}, other {}; allocating after: {}",
        answered[0],
        answered[1],
        answered[2],
        answered[3],
        answered[5],
        answered[6],
        answered[4] + answered[7],
        if after.is_ok() || after == Err(Error::OutOfMemory) || after == Err(Error::Full) {
            "answered"
        } else {
            "WRONG"
        },
    );
    if stray != 0 {
        println!("fuzzer: result words WRONG in {stray} calls");
    }
    // SAFETY: as above.
    #[cfg(target_arch = "x86_64")]
    if unsafe { user::simd::intact(SEED) } {
        println!("fuzzer: SIMD registers intact across system calls");
    } else {
        println!("fuzzer: SIMD registers CORRUPTED");
    }
    // A call that does not exist is an error, not a fault.
    match syscall(1000, [0; 4]) {
        Err(Error::Invalid) => println!("fuzzer: a call that does not exist is invalid"),
        other => println!("fuzzer: a call that does not exist gave {other:?}"),
    }
}

const _: () = assert!(user::mapping::apart(&[&[STACKS]]));
