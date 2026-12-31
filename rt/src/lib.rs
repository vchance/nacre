//! What a program needs to run on Nacre: its entry point, system calls, heap,
//! printing and the network client. (`user` adds what the system's own
//! programs need and re-exports all of this; `tls/` takes this crate alone.) The same source builds for every architecture; only `syscall`
//! differs.
#![no_std]

extern crate alloc;

use core::arch::asm;
use core::fmt;

#[doc(hidden)]
pub mod aslr;
pub mod entropy;
pub mod guarded;
pub mod heap;
mod blocks;
pub mod link;
pub mod mapping;
pub mod net;
pub mod recover;
pub mod slots;
pub mod stack;
pub mod sync;
pub mod time;

/// Where the producer and consumer map their shared page of ring and buffers.
pub const RING: mapping::Spot = crate::spot!(0x1000_0000, 4096);
/// For `mapping::apart`.
pub const SPOTS: &[mapping::Spot] = &[RING];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The slot holds no capability of the right kind.
    NoCapability,
    /// The capability lacks the right for this operation.
    NotPermitted,
    /// An address or buffer the kernel cannot use.
    BadAddress,
    /// The object or capability went away, for example by revocation.
    Gone,
    /// A table is full, or a limit of the call was reached.
    Full,
    /// The destination slot holds a capability already.
    Occupied,
    /// Out of memory, or over this program's limit.
    OutOfMemory,
    /// An argument the kernel does not accept.
    Invalid,
    /// The deadline came before what the call waited for.
    TimedOut,
    /// The receiver of a message cannot take the capabilities it carries.
    Refused,
    /// What was asked for does not exist yet, and the call does not wait:
    /// random bytes before the generator is seeded, the time on a machine
    /// with no clock.
    NotReady,
    /// The CPU time asked for cannot be promised: the core has promised too
    /// much, or the domain's share does not cover it.
    NotAdmitted,
    Unknown(u64),
}

/// Rights, call numbers and status codes come from the `abi` crate, which the
/// kernel shares.
pub use abi::rights;
use abi::{call, kind, status};

/// Makes system call `number` with eight argument words, and returns the eight
/// result words, the status first. Registers: on AArch64 the words go in and
/// come out in x0 to x7 and the number is in x8. On x86-64 the arguments are
/// in rdi, rsi, rdx, r10, r8, r9, r12 and r13, the number in rax, and the
/// results in rax, rdi, rsi, rdx, r10, r8, r9 and r12. A call ignores the
/// words it does not take and returns zero in the results it does not give.
pub fn syscall8(number: u64, args: [u64; 8]) -> [u64; 8] {
    let mut results = [0u64; 8];
    // SAFETY: the kernel changes only the eight result registers.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!(
            "svc #0",
            inlateout("x0") args[0] => results[0],
            inlateout("x1") args[1] => results[1],
            inlateout("x2") args[2] => results[2],
            inlateout("x3") args[3] => results[3],
            inlateout("x4") args[4] => results[4],
            inlateout("x5") args[5] => results[5],
            inlateout("x6") args[6] => results[6],
            inlateout("x7") args[7] => results[7],
            in("x8") number,
            options(nostack),
        );
    }
    // SAFETY: as above.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") number => results[0],
            inlateout("rdi") args[0] => results[1],
            inlateout("rsi") args[1] => results[2],
            inlateout("rdx") args[2] => results[3],
            inlateout("r10") args[3] => results[4],
            inlateout("r8") args[4] => results[5],
            inlateout("r9") args[5] => results[6],
            inlateout("r12") args[6] => results[7],
            in("r13") args[7],
            // SYSCALL leaves the return address and flags here.
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    results
}

/// Makes system call `number` with the first four argument words, and returns
/// the first two results beyond the status. Programs use the wrappers below;
/// this is for tests that need arguments no wrapper would pass.
pub fn syscall(number: u64, args: [u64; 4]) -> Result<[u64; 2], Error> {
    let [a, b, c, d] = args;
    let [status, first, second, ..] = syscall8(number, [a, b, c, d, 0, 0, 0, 0]);
    check(status).map(|()| [first, second])
}

/// Turns a status word into a result.
pub fn check(status: u64) -> Result<(), Error> {
    match status {
        status::OK => Ok(()),
        status::NO_CAPABILITY => Err(Error::NoCapability),
        status::NOT_PERMITTED => Err(Error::NotPermitted),
        status::BAD_ADDRESS => Err(Error::BadAddress),
        status::GONE => Err(Error::Gone),
        status::FULL => Err(Error::Full),
        status::OCCUPIED => Err(Error::Occupied),
        status::NO_MEMORY => Err(Error::OutOfMemory),
        status::INVALID => Err(Error::Invalid),
        status::TIMED_OUT => Err(Error::TimedOut),
        status::REFUSED => Err(Error::Refused),
        status::NOT_READY => Err(Error::NotReady),
        status::NOT_ADMITTED => Err(Error::NotAdmitted),
        other => Err(Error::Unknown(other)),
    }
}

/// Writes `bytes` to the kernel's console through the program's print
/// capability (`abi::PRINT_SLOT`, `call::PRINT`), at most `abi::print::MAX`
/// bytes a call. The kernel says how many it took (through a badge a line at
/// most, and it may take fewer), and the rest goes with the next call. A
/// program that holds none writes to its sink (`set_sink`, which
/// `user::program!` sets to the console it was lent) and gets
/// `Error::NoCapability` if it has none (`docs/design-write-capability.md`).
pub fn write(bytes: &[u8]) -> Result<(), Error> {
    use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
    /// This program has been told once that it has no print capability.
    static NONE: AtomicBool = AtomicBool::new(false);
    if NONE.load(Relaxed) {
        return write_elsewhere(bytes);
    }
    let slot = abi::PRINT_SLOT as u64;
    let mut rest = bytes;
    while !rest.is_empty() {
        let piece = &rest[..rest.len().min(abi::print::MAX)];
        match syscall(call::PRINT, [slot, piece.as_ptr() as u64, piece.len() as u64, 0]) {
            Ok([taken, _]) => {
                let taken = usize::try_from(taken).unwrap_or(usize::MAX).min(piece.len());
                // Nothing taken of text that is not empty: not a way to go on.
                if taken == 0 {
                    return Err(Error::Invalid);
                }
                rest = &rest[taken..];
            }
            Err(Error::NoCapability) => {
                NONE.store(true, Relaxed);
                return write_elsewhere(rest);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A program given no print capability, as the programs the shell starts,
/// prints where the library that started it said: `set_sink`.
static SINK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Where the text goes of a program that holds no print capability, which has
/// no other way to say anything through the kernel: the console it was lent.
/// Set once, at the start, by `user::program!`.
pub fn set_sink(sink: fn(&[u8]) -> bool) {
    SINK.store(sink as usize, core::sync::atomic::Ordering::Relaxed);
}

/// Writes `bytes` to the console in slot 0, which the shell lends to what it starts
/// (`user::link::shell::LENT_CONSOLE`), by the console protocol's `Write` (docs/terminal.md): the
/// label `"CO" << 16 | 1`, the length in word 0 and the bytes, eight to a word, in the others. For a
/// program that cannot link the `console` crate (`tls`); `user::early` has the full client. True if
/// all of it was taken. A console taken back, or none in the slot, is false: there is nobody to tell.
pub fn lent_console_write(bytes: &[u8]) -> bool {
    const WRITE: u32 = 0x434f_0001;
    const MOST: usize = 24;
    let mut rest = bytes;
    // `Written(0)` is the console busy (its port has no room, or the other side has its turn): the
    // rest is sent again, as the full client does, but not for ever.
    let mut idle = 0u32;
    while !rest.is_empty() {
        let n = rest.len().min(MOST);
        let mut words = [0u64; 4];
        words[0] = n as u64;
        for (i, &byte) in rest[..n].iter().enumerate() {
            words[1 + i / 8] |= u64::from(byte) << (8 * (i % 8));
        }
        let Ok(answer) = call(0, &Message::new(WRITE, words), 0, NEVER) else {
            return false;
        };
        // A write reply, with no error byte.
        if answer.label != 0x434f_0081 {
            return false;
        }
        let taken = usize::try_from(answer.words[0]).unwrap_or(0).min(n);
        idle = if taken == 0 { idle + 1 } else { 0 };
        if idle > 100_000 {
            return false;
        }
        rest = &rest[taken..];
    }
    true
}

fn write_elsewhere(bytes: &[u8]) -> Result<(), Error> {
    match SINK.load(core::sync::atomic::Ordering::Relaxed) {
        0 => Err(Error::NoCapability),
        address => {
            // SAFETY: the word is zero or what `set_sink` stored, the address
            // of a `fn(&[u8]) -> bool`.
            let sink: fn(&[u8]) -> bool = unsafe { core::mem::transmute(address) };
            // A text that did not get out is not said to have: a panic that
            // could not be said is a fault.
            if sink(bytes) { Ok(()) } else { Err(Error::Gone) }
        }
    }
}

pub fn exit() -> ! {
    let _ = syscall(call::EXIT, [0; 4]);
    unreachable!("the kernel does not return from exit")
}

/// A new thread of this program's domain, stopped, paid for by the budget in
/// `budget`: returns the slot of the capability that names it. It does not run
/// until `thread_start`.
pub fn thread_create(budget: u64) -> Result<u64, Error> {
    thread_create_in(budget, abi::NO_SLOT)
}

/// Starts the stopped thread `thread` names at `entry`, which gets `argument`,
/// with `stack` as the top of its stack: an address of the program's own
/// memory, 16-byte aligned, that the thread's stack may grow down from. It
/// runs at once, on this thread's core or another. `entry` must not return.
pub fn thread_start(
    thread: u64,
    entry: extern "C" fn(usize) -> !,
    stack: usize,
    argument: usize,
) -> Result<(), Error> {
    syscall(
        call::THREAD_START,
        [thread, entry as usize as u64, stack as u64, argument as u64],
    )
    .map(drop)
}

/// Ends this thread only. If it was the program's last thread that had been
/// started, the program ends, as by `exit`.
pub fn thread_exit() -> ! {
    let _ = syscall(call::THREAD_EXIT, [0; 4]);
    unreachable!("the kernel does not return from thread_exit")
}

/// Ends the thread `thread` names, which is one of this program's, and
/// returns once it has stopped, even if it ran on another core. `Gone` if it
/// has ended already.
pub fn thread_stop(thread: u64) -> Result<(), Error> {
    syscall(call::THREAD_STOP, [thread, 0, 0, 0]).map(drop)
}

/// A new, empty domain named `name` in the kernel's log, paid for by the
/// budget in `budget`: returns the slot of the capability to it.
pub fn domain_create(budget: u64, name: &str) -> Result<u64, Error> {
    slots::placed(|slot| domain_create_at(budget, name, slot))
}

/// As `domain_create`, with the capability in `slot`, which must be free.
pub fn domain_create_at(budget: u64, name: &str, slot: u64) -> Result<(), Error> {
    let [low, high] = abi::pack_name(name);
    syscall(call::DOMAIN_CREATE, [budget, low, high, slot]).map(drop)
}

/// Derives the capability in `here` into slot `there` of `domain`'s table, with
/// the rights of it that are in `keep`, and `badge` if that is not zero.
pub fn domain_give(
    domain: u64,
    here: u64,
    there: u64,
    keep: u64,
    badge: u64,
) -> Result<(), Error> {
    check(syscall8(call::DOMAIN_GIVE, [domain, here, there, keep, badge, 0, 0, 0])[0])
}

/// Maps the memory in slot `memory` into `domain` at `address`, as `access`
/// (one of `abi::access`) says.
pub fn map_into(domain: u64, memory: u64, address: mapping::Addr, access: u64) -> Result<(), Error> {
    syscall(call::MAP_INTO, [domain, memory, address.get() as u64, access]).map(drop)
}

/// Ends the domain `domain` names, as `exit` by one of its threads would.
pub fn domain_end(domain: u64) -> Result<(), Error> {
    syscall(call::DOMAIN_END, [domain, 0, 0, 0]).map(drop)
}

/// What `domain_info` says: `abi::domain::state` and `how`, and the threads
/// started and not yet ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainInfo {
    pub state: u64,
    pub threads: u64,
    pub how: u64,
}

/// Has the kernel set `bits` of `notification` once, when `domain` has ended
/// (`DOMAIN_INFO` says `ENDED`); at once if it has already. `abi::NONE` as the
/// notification takes the registration back. Needs `CONTROL` on the domain and
/// the right to signal those bits; a later call replaces the registration.
pub fn domain_notify(domain: u64, notification: u64, bits: u64) -> Result<(), Error> {
    syscall(call::DOMAIN_NOTIFY, [domain, notification, bits, 0]).map(drop)
}

/// Writes of `bytes`, at most `abi::serial::WRITE_MAX`, to the serial port of
/// the kernel's log what it takes now (`call::CONSOLE_WRITE`, which has the
/// rules): how many it took, and whether the line was cut since the last call.
pub fn console_write(port: u64, bytes: &[u8]) -> Result<(usize, bool), Error> {
    let mut words = [0; abi::serial::WRITE_MAX];
    let length = bytes.len().min(words.len());
    words[..length].copy_from_slice(&bytes[..length]);
    let [low, high] = [0, 8].map(|at| u64::from_le_bytes(words[at..at + 8].try_into().expect("8 bytes")));
    let [status, taken, cut, ..] = syscall8(call::CONSOLE_WRITE, [port, length as u64, low, high, 0, 0, 0, 0]);
    check(status).map(|()| (taken as usize, cut != 0))
}

pub fn domain_info(domain: u64) -> Result<DomainInfo, Error> {
    let [status, state, threads, how, ..] =
        syscall8(call::DOMAIN_INFO, [domain, 0, 0, 0, 0, 0, 0, 0]);
    check(status).map(|()| DomainInfo {
        state,
        threads,
        how,
    })
}

/// A new, stopped thread of `domain`, paid for by the budget in `budget`, as
/// `thread_create` makes one of this program's.
pub fn thread_create_in(budget: u64, domain: u64) -> Result<u64, Error> {
    slots::placed(|slot| thread_create_at(budget, domain, slot))
}

/// As `thread_create_in`, with the capability in `slot`, which must be free.
pub fn thread_create_at(budget: u64, domain: u64, slot: u64) -> Result<(), Error> {
    syscall(call::THREAD_CREATE, [budget, domain, slot, 0]).map(drop)
}

/// `THREAD_START` of a thread in any domain: `entry` and `stack` are addresses
/// of that domain's memory.
pub fn thread_start_at(thread: u64, entry: u64, stack: u64, argument: u64) -> Result<(), Error> {
    syscall(call::THREAD_START, [thread, entry, stack, argument]).map(drop)
}

/// No capability, in a message's slots.
pub const NO_SLOT: u16 = abi::NO_SLOT as u16;

/// Flags of a message, above its label.
pub mod flags {
    /// Sent: the capabilities leave the sender instead of being copied.
    use abi::info;
    pub const MOVE: u32 = (info::MOVE >> info::FLAGS_SHIFT) as u32;
    /// Received: the sender called, and waits for a reply through the reply
    /// object the message was received with.
    pub const CALLED: u32 = (info::CALLED >> info::FLAGS_SHIFT) as u32;
    /// Received after a reply: the reply found no caller.
    pub const REPLY_LOST: u32 = (info::REPLY_LOST >> info::FLAGS_SHIFT) as u32;
    /// Received with `CALLED`: the call came with the caller's scheduling
    /// context, on which the receiver now runs (`endpoint_donating`).
    pub const LENT: u32 = (info::LENT >> info::FLAGS_SHIFT) as u32;
    /// Received: the message is a fault, which only the kernel can make.
    pub const FAULT: u32 = (info::FAULT >> info::FLAGS_SHIFT) as u32;
}

/// Makes the endpoint in `endpoint` where the faults of `target` go, a thread
/// or a domain this program may control, with `badge` if that is not zero
/// (docs/faults.md). `NO_SLOT` as the endpoint removes what was set.
pub fn fault_handler(target: u64, endpoint: u64, badge: u64) -> Result<(), Error> {
    syscall(call::FAULT_HANDLER, [target, endpoint, badge, 0]).map(drop)
}

/// What a fault message says: see `abi::fault`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    /// Zero for an ordinary fault. For a failed region access, the pager
    /// cause or a kernel value from abi::fault::cause.
    pub cause: u32,
    pub kind: u64,
    pub address: u64,
    pub ip: u64,
    pub access: u64,
    pub stack_page: u64,
}

impl Fault {
    /// The fault `message` tells of; `None` if a program sent it.
    pub fn of(message: &Message) -> Option<Fault> {
        let [kind, address, ip, last] = message.words;
        if message.flags & flags::FAULT == 0 || u64::from(message.label) == abi::fault::kind::REGION {
            return None;
        }
        Some(Fault {
            cause: message.label,
            kind,
            address,
            ip,
            access: last & abi::fault::access::MASK,
            stack_page: last & !abi::fault::access::MASK,
        })
    }

    /// What a memory fault was doing, in a word.
    pub fn doing(&self) -> &'static str {
        match self.access {
            abi::fault::access::READ => "read",
            abi::fault::access::WRITE => "write",
            abi::fault::access::EXECUTE => "execute",
            _ => "not an access",
        }
    }
}

/// The answer to a fault that runs the thread again: where it faulted if `at`
/// is zero, else at that address.
pub fn resume(at: u64) -> Message {
    Message::new(abi::fault::reply::RESUME, [at, 0, 0, 0])
}

/// The answer to a fault that ends the thread.
pub fn end_faulted_thread() -> Message {
    Message::new(abi::fault::reply::END_THREAD, [0; 4])
}

/// The answer to a fault that ends the thread's program.
pub fn end_faulted_program() -> Message {
    Message::new(abi::fault::reply::END_DOMAIN, [0; 4])
}

/// A message: a label, up to four capabilities by slot, and four words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    pub label: u32,
    /// `flags`: `MOVE` when sending, `CALLED` and `REPLY_LOST` on receipt.
    pub flags: u32,
    /// Slots of the capabilities to give, `NO_SLOT` for none; on receipt, the
    /// slots they landed in, each at the position it was sent in.
    pub slots: [u16; 4],
    pub words: [u64; 4],
}

impl Message {
    /// A message of `label` with `words` and no capabilities.
    pub const fn new(label: u32, words: [u64; 4]) -> Self {
        Message {
            label,
            flags: 0,
            slots: [NO_SLOT; 4],
            words,
        }
    }

    /// This message carrying the capabilities in `slots`, copied, or moved if
    /// `moving`. At most four.
    pub fn with_capabilities(mut self, slots: &[u16], moving: bool) -> Self {
        for (to, from) in self.slots.iter_mut().zip(slots) {
            *to = *from;
        }
        if moving {
            self.flags |= flags::MOVE;
        }
        self
    }

    pub fn called(&self) -> bool {
        self.flags & flags::CALLED != 0
    }

    pub fn reply_lost(&self) -> bool {
        self.flags & flags::REPLY_LOST != 0
    }

    pub fn info(&self) -> u64 {
        u64::from(self.label) | u64::from(self.flags) << abi::info::FLAGS_SHIFT
    }

    fn slots_word(&self) -> u64 {
        self.slots
            .iter()
            .enumerate()
            .fold(0, |word, (k, &slot)| word | u64::from(slot) << (16 * k))
    }

    fn from_results(results: [u64; 8]) -> Self {
        let [_, info, slots, _, w0, w1, w2, w3] = results;
        Message {
            label: info as u32,
            flags: (info >> abi::info::FLAGS_SHIFT) as u32,
            slots: core::array::from_fn(|k| (slots >> (16 * k)) as u16),
            words: [w0, w1, w2, w3],
        }
    }
}

/// A message received, and the badge of the capability it was sent through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    pub message: Message,
    /// Zero if that capability has none.
    pub badge: u64,
}

/// The four arguments every sending call has after the endpoint: info, slots,
/// deadline, and the words.
fn sending(target: u64, message: &Message, deadline: u64) -> [u64; 8] {
    let [m0, m1, m2, m3] = message.words;
    [
        target,
        message.info(),
        message.slots_word(),
        deadline,
        m0,
        m1,
        m2,
        m3,
    ]
}

/// What a receiving call names: the endpoint, the reply object, and the window
/// of `accept` slots (at most four) from `base` that it takes capabilities in.
fn receiving(endpoint: u64, reply: u64, accept: u64, base: u64) -> u64 {
    endpoint | reply << 16 | accept << abi::ACCEPT_SHIFT | base << abi::RECEIVE_BASE_SHIFT
}

/// Takes the window a receive will use: `accept` slots in a row from the
/// library's slots (`slots::take_run`), which are the program's until
/// `landed` gives back the ones no capability came to.
fn window(accept: u64) -> Result<u64, Error> {
    if accept > abi::MAX_ACCEPT {
        return Err(Error::Invalid);
    }
    slots::take_run(accept)
}

/// After a receive (or a call that takes a reply) with a window of `accept`
/// slots from `base`: the slots of the window that nothing landed in are the
/// library's again.
fn landed<T>(accept: u64, base: u64, result: Result<T, Error>, slots_word: impl Fn(&T) -> [u16; 4]) -> Result<T, Error> {
    let kept = result.as_ref().map(&slots_word).unwrap_or([NO_SLOT; 4]);
    for slot in base..base + accept {
        if !kept.iter().any(|&k| u64::from(k) == slot) {
            slots::release(slot);
        }
    }
    result
}

/// The slots a message moves out of this program's table when it is delivered.
fn moved(message: &Message) {
    if message.flags & flags::MOVE != 0 {
        for &slot in message.slots.iter().filter(|&&slot| slot != NO_SLOT) {
            slots::release(u64::from(slot));
        }
    }
}

fn received(results: [u64; 8]) -> Result<Received, Error> {
    check(results[0])?;
    Ok(Received {
        message: Message::from_results(results),
        badge: results[3],
    })
}

/// Sends `message` and waits for the answer, giving up at `deadline`, which
/// covers waiting for a server and waiting for it to answer. The answer may
/// carry up to `accept` capabilities. A deadline that has passed fails
/// without sending.
pub fn call(
    endpoint: u64,
    message: &Message,
    accept: u64,
    deadline: u64,
) -> Result<Message, Error> {
    let base = window(accept)?;
    let results = syscall8(
        call::CALL,
        sending(receiving(endpoint, 0, accept, base), message, deadline),
    );
    let answer = check(results[0]).map(|()| Message::from_results(results));
    if answer.is_ok() {
        moved(message);
    }
    landed(accept, base, answer, |m| m.slots)
}

/// Sends `message` and waits until a server takes it, or `deadline`: with a
/// deadline that has passed, as 0 has, only if one already waits.
pub fn send(endpoint: u64, message: &Message, deadline: u64) -> Result<(), Error> {
    let sent = check(syscall8(call::SEND, sending(endpoint, message, deadline))[0]);
    if sent.is_ok() {
        moved(message);
    }
    sent
}

/// Waits for a message on `endpoint`, with the reply object in `reply`, which
/// it may be answered through, and up to `accept` capabilities, until
/// `deadline`.
pub fn receive(endpoint: u64, reply: u64, accept: u64, deadline: u64) -> Result<Received, Error> {
    let base = window(accept)?;
    let mut args = [0; 8];
    args[0] = receiving(endpoint, reply, accept, base);
    args[3] = deadline;
    let got = received(syscall8(call::RECEIVE, args));
    landed(accept, base, got, |r| r.message.slots)
}

/// Answers the caller bound to the reply object in `reply`: `Gone` if there
/// is none, as when its deadline passed, and `Refused` if the caller does not
/// take what the answer carries, in which case it waits on.
pub fn reply(reply: u64, message: &Message) -> Result<(), Error> {
    let answered = check(syscall8(call::REPLY, sending(reply, message, 0))[0]);
    if answered.is_ok() {
        moved(message);
    }
    answered
}

/// `reply`, then `receive` with the same reply object, in one call. If the
/// answer found no caller the message received has `reply_lost`.
pub fn reply_receive(
    endpoint: u64,
    reply: u64,
    answer: &Message,
    accept: u64,
    deadline: u64,
) -> Result<Received, Error> {
    let base = window(accept)?;
    let args = sending(receiving(endpoint, reply, accept, base), answer, deadline);
    let got = received(syscall8(call::REPLY_RECEIVE, args));
    // The answer left with the call, whether or not the receive then found
    // anything (`reply_lost` says it found no caller).
    if got.is_ok() {
        moved(answer);
    }
    landed(accept, base, got, |r| r.message.slots)
}

pub fn signal(notification: u64) -> Result<(), Error> {
    syscall(call::SIGNAL, [notification, 0, 0, 0]).map(drop)
}

/// The deadline that never comes.
pub const NEVER: u64 = abi::NEVER;

/// Waits until the notification has been signalled, and clears it.
pub fn wait(notification: u64) -> Result<u64, Error> {
    wait_until(notification, 0, NEVER)
}

/// Waits until a bit in `mask` (any bit, if it is zero) of the notification
/// is set, and clears and returns the bits of the mask that were. Gives up
/// with `TimedOut` at `deadline`, a time on the clock `clock` reads: with a
/// deadline that has passed, as 0 has, it does not wait, but still takes bits
/// that are there.
pub fn wait_until(notification: u64, mask: u64, deadline: u64) -> Result<u64, Error> {
    syscall(call::WAIT, [notification, mask, 0, deadline]).map(|[bits, _]| bits)
}

/// The kernel's monotonic clock, in nanoseconds.
pub fn clock() -> u64 {
    syscall(call::CLOCK, [0; 4]).map_or(0, |[now, _]| now)
}

/// The kernel's ABI version and optional features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    /// Bits of `abi::feature`.
    pub features: u64,
}

/// The kernel's ABI version. A kernel that does not have the call is older
/// than any this library works with, and reads as version 0.0.
pub fn version() -> Version {
    let [status, major, minor, features, ..] = syscall8(call::VERSION, [0; 8]);
    match check(status) {
        Ok(()) => Version { major, minor, features },
        Err(_) => Version { major: 0, minor: 0, features: 0 },
    }
}

/// The ABI this library asks of the kernel. `NACRE_TEST_OLD_ABI`, which only
/// `scripts/test-matrix.py` sets, builds a program that asks for 4.5, as one
/// left on a disk from before 5.0 does.
const NEEDS: (u64, u64) = match option_env!("NACRE_TEST_OLD_ABI") {
    Some(_) => (4, 5),
    None => (abi::VERSION_MAJOR, abi::VERSION_MINOR),
};

/// Exits with a message unless the kernel's ABI is one this library speaks:
/// the same major version, and a minor at least the one it was built for.
/// `program!` calls this once, at start.
pub fn check_version() {
    let kernel = version();
    let (major, minor) = NEEDS;
    if kernel.major != major || kernel.minor < minor {
        println!(
            "abi mismatch: kernel {}.{}, program needs {}.{}+",
            kernel.major,
            kernel.minor,
            major,
            minor
        );
        match MISMATCH.load(core::sync::atomic::Ordering::Relaxed) {
            0 => exit(),
            address => {
                // SAFETY: the word is zero or what `set_mismatch` stored, the
                // address of a `fn() -> !`.
                let ends: fn() -> ! = unsafe { core::mem::transmute(address) };
                ends()
            }
        }
    }
}

/// What ends a program whose version check failed, if it was set: it leaves
/// its parent a code to say so (`user::start::VERSION_MISMATCH`).
static MISMATCH: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Sets what ends the program when its version check fails.
pub fn set_mismatch(ends: fn() -> !) {
    MISMATCH.store(ends as usize, core::sync::atomic::Ordering::Relaxed);
}

/// The `$early` of a program that needs nothing in place.
pub fn no_early(_: usize) {}

/// Maps a memory object at `address`, writable if the capability allows it.
pub fn map(memory: u64, address: mapping::Addr) -> Result<(), Error> {
    syscall(call::MAP, [memory, address.get() as u64, 0, 0]).map(drop)
}

/// Whether the kernel has unmap notices and `RECOVER` (`feature::RECOVERY`),
/// asked once. A kernel without them would take the two words of
/// `map_with_notice` for nothing, map, and never tell.
pub fn has_recovery() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering::Relaxed};
    static KNOWN: AtomicU8 = AtomicU8::new(0);
    match KNOWN.load(Relaxed) {
        0 => {
            let has = version().features & abi::feature::RECOVERY != 0;
            KNOWN.store(if has { 1 } else { 2 }, Relaxed);
            has
        }
        known => known == 1,
    }
}

/// As `map`, with an unmap notice (`docs/ipc.md` 4.15): the kernel sets
/// `bits`, which must not be zero, in `notification` when the mapping has
/// been removed, whoever removed it: a `revoke` by whoever the memory came
/// from, the end of the budget that paid for it, and this program's own
/// `delete` of `memory` too. So after `delete(memory)` has returned the bits
/// are there, whatever else was going on, and a program takes them without
/// waiting before it uses them for another mapping. A thread that reads the
/// mapping as it goes faults before the notice is there: see `guarded`.
///
/// The capability to the notification needs the right to signal those
/// bits, when this is called; a mapping keeps its one notice if the right
/// is taken away later. Make the notification from this program's own
/// budget: the kernel names it without holding it, and one that went first,
/// with a client's budget for instance, is not signalled.
///
/// `Invalid` with no bits, and on a kernel that has no notices.
pub fn map_with_notice(memory: u64, address: mapping::Addr, notification: u64, bits: u64) -> Result<(), Error> {
    if bits == 0 || !has_recovery() {
        return Err(Error::Invalid);
    }
    syscall(call::MAP, [memory, address.get() as u64, notification, bits]).map(drop)
}

/// Sets this program's recovery range, of which it has one: a thread that
/// takes a fault reading or writing memory while it runs code in
/// `start..end` goes on at `resume`, with the address it could not reach in
/// its first argument register and the pager cause or zero in the second. All three
/// zero removes the range. Programs use `guarded`, which owns the range.
/// Crate-private so a second library cannot take that range
/// (`docs/ipc.md`, decision 52).
pub(crate) fn recover(start: usize, end: usize, resume: usize) -> Result<(), Error> {
    syscall(call::RECOVER, [start as u64, end as u64, resume as u64, 0]).map(drop)
}

/// Deletes every capability derived from the one in `slot`, and returns how
/// many there were.
pub fn revoke(slot: u64) -> Result<u64, Error> {
    syscall(call::REVOKE, [slot, 0, 0, 0]).map(|[count, _]| count)
}

/// The slot of the program's own budget, which pays for its memory.
pub const BUDGET: u64 = abi::BUDGET_SLOT as u64;

/// A new memory object of `pages` pages, readable and writable, paid for by the
/// program's budget: returns its slot. Programs normally use the heap instead.
pub fn allocate(pages: usize) -> Result<u64, Error> {
    allocate_from(BUDGET, pages)
}

/// As `allocate`, paid for by the budget in `budget`.
pub fn allocate_from(budget: u64, pages: usize) -> Result<u64, Error> {
    slots::placed(|slot| allocate_at(budget, pages, slot))
}

/// As `allocate_from`, with the capability in `slot`, which must be free.
pub fn allocate_at(budget: u64, pages: usize, slot: u64) -> Result<(), Error> {
    syscall(call::ALLOCATE, [budget, pages as u64, slot, 0]).map(drop)
}

/// Moves `pages` from the budget in `budget` to a new one, for example to hand
/// to another program: returns its slot. They go back when it is destroyed.
pub fn split(budget: u64, pages: usize) -> Result<u64, Error> {
    slots::placed(|slot| split_at(budget, pages, slot))
}

/// As `split`, with the new budget in `slot`, which must be free.
pub fn split_at(budget: u64, pages: usize, slot: u64) -> Result<(), Error> {
    syscall(call::SPLIT, [budget, pages as u64, slot, 0]).map(drop)
}

/// What a budget may still take of the kernel's fixed tables, and what it was
/// given: `[domains, threads, DMA spaces]` each (`call::LIMITS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub left: [u8; 3],
    pub total: [u8; 3],
}

fn limits_of(left: u64, total: u64) -> Limits {
    let bytes = |word: u64| [word as u8, (word >> 8) as u8, (word >> 16) as u8];
    Limits { left: bytes(left), total: bytes(total) }
}

/// Reads what the budget in `budget` may take of the fixed tables: needs `SPEND`.
pub fn limits(budget: u64) -> Result<Limits, Error> {
    let [status, left, total, ..] = syscall8(call::LIMITS, [budget, 0, 0, 0, 0, 0, 0, 0]);
    check(status).map(|()| limits_of(left, total))
}

/// Sets the totals of the budget in `budget`, which this program split off
/// (it needs `DESTROY`), to `[domains, threads, DMA spaces]`, taking or giving
/// back the difference from the budget it was split from.
pub fn set_limits(budget: u64, counts: [u8; 3]) -> Result<Limits, Error> {
    let [domains, threads, dma] = counts.map(u64::from);
    let [status, left, total, ..] = syscall8(call::LIMITS, [budget, 1, domains, threads, dma, 0, 0, 0]);
    check(status).map(|()| limits_of(left, total))
}

/// Destroys the budget in `budget` and everything it paid for, and every
/// budget split from it (docs/teardown.md): needs `rights::DESTROY`, which the
/// one who split it has. Capabilities to what went answer `Error::Gone` until
/// deleted. Returns when all is done; does not return if the budget pays for
/// the calling thread or its domain.
pub fn destroy(budget: u64) -> Result<(), Error> {
    syscall(call::DESTROY, [budget, 0, 0, 0]).map(|_| ())
}

/// Drops the capability in `slot`, and unmaps what was mapped through it.
/// The object goes, and its pages go back to its budget, once nothing else
/// refers to it.
pub fn delete(slot: u64) -> Result<(), Error> {
    let result = syscall(call::DELETE, [slot, 0, 0, 0]).map(|_| ());
    // A slot that holds nothing (a revoked capability is gone from it) is free
    // either way.
    if matches!(result, Ok(()) | Err(Error::Gone | Error::NoCapability)) {
        slots::release(slot);
    }
    result
}

/// A new capability for the object of the one in `slot`, with only the rights
/// in `keep` that it has: returns its slot. A `badge` that is not zero is set
/// on it, if the source has none; a receiver then sees it with every message
/// sent through the new capability, and a signal through it sets the badge's
/// bits in the notification. Revoking the source revokes the new one.
pub fn derive(slot: u64, keep: u64, badge: u64) -> Result<u64, Error> {
    slots::placed(|destination| derive_at(slot, keep, badge, destination))
}

/// As `derive`, with the new capability in `destination`, which must be free.
pub fn derive_at(slot: u64, keep: u64, badge: u64, destination: u64) -> Result<(), Error> {
    syscall(call::DERIVE, [slot, keep, badge, destination]).map(drop)
}

/// A new scheduling context (`docs/realtime.md`), not set and not bound,
/// paid for by the budget in `budget`: returns its slot.
pub fn create_context(budget: u64) -> Result<u64, Error> {
    create(budget, kind::CONTEXT)
}

/// A new object of `made` (an `abi::kind`) paid for by `budget`, in a slot of
/// the library's choosing; `create_at` names it.
pub fn create(budget: u64, made: u64) -> Result<u64, Error> {
    slots::placed(|slot| create_at(budget, made, slot))
}

/// As `create`, with the capability in `slot`, which must be free.
pub fn create_at(budget: u64, made: u64, slot: u64) -> Result<(), Error> {
    syscall(call::CREATE, [budget, made, slot, 0]).map(drop)
}

/// A new endpoint through which calls lend the caller's scheduling context
/// (`abi::endpoint::DONATING`), paid for by `budget`: returns its slot.
pub fn endpoint_donating(budget: u64) -> Result<u64, Error> {
    slots::placed(|slot| {
        let args = [budget, kind::ENDPOINT, slot, abi::endpoint::DONATING];
        syscall(call::CREATE, args).map(drop)
    })
}

/// What became of the call the reply object in `reply` answers: bits of
/// `abi::reply`.
pub fn reply_info(reply: u64) -> Result<u64, Error> {
    syscall(call::REPLY_INFO, [reply, 0, 0, 0]).map(|[state, _]| state)
}

/// What `range_info` reports (`abi::call::RANGE_INFO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeInfo {
    pub start: u64,
    pub blocks: u64,
    pub write: bool,
    /// The packed id of the root, or of this object when it is a root.
    pub origin: u64,
}

/// A new root range (`abi::call::RANGE_CREATE`), paid for by `budget`.
/// `write` is 0 or 1. Returns its slot.
pub fn range_create(budget: u64, start: u64, blocks: u64, write: u64) -> Result<u64, Error> {
    slots::placed(|destination| {
        let [status, ..] = syscall8(call::RANGE_CREATE, [budget, start, blocks, write, destination, 0, 0, 0]);
        check(status)
    })
}

/// A new range inside `parent` (`abi::call::RANGE_DERIVE`). `write` is 0 or 1.
/// Returns its slot.
pub fn range_derive(parent: u64, start: u64, blocks: u64, write: u64) -> Result<u64, Error> {
    slots::placed(|destination| {
        let [status, ..] = syscall8(call::RANGE_DERIVE, [parent, start, blocks, write, destination, 0, 0, 0]);
        check(status)
    })
}

/// The bounds and origin of the range in `slot`.
pub fn range_info(slot: u64) -> Result<RangeInfo, Error> {
    let [status, start, blocks, write, origin, ..] = syscall8(call::RANGE_INFO, [slot, 0, 0, 0, 0, 0, 0, 0]);
    check(status)?;
    Ok(RangeInfo {
        start,
        blocks,
        write: write != 0,
        origin,
    })
}

/// Sets what the scheduling context is (`docs/realtime.md` 7c), its core
/// (`abi::NONE`: this one) and its CPU budget: its thread runs for at most
/// `budget` nanoseconds in every `period`, and is set aside when it is used up
/// until the next period begins. `level` 1 to `abi::sched::LEVELS` is a place
/// in the driver band, a higher one running first, above every reservation;
/// `abi::sched::RESERVATION` (0) is a reservation, scheduled earliest
/// deadline first (`context_set_reservation`). `Invalid` for a level out of
/// range, a core there is not, a period outside `abi::sched::PERIOD_MIN_NS`
/// to `PERIOD_MAX_NS` or a budget below `BUDGET_MIN_NS` or above the period;
/// `NotPermitted` above the domain's ceiling; `NotAdmitted` if the core or
/// this program's CPU share does not cover it: the program that sets a
/// context pays for it, until the context is deleted. A new budget, period or
/// core starts a period at once, or, for a context ahead of its rate, when it
/// no longer is (`abi::call::CONTEXT_SET`).
pub fn context_set_budget(
    context: u64,
    level: u64,
    core: u64,
    budget: u64,
    period: u64,
) -> Result<(), Error> {
    let [status, ..] = syscall8(
        call::CONTEXT_SET,
        [context, level, core, budget, period, 0, 0, 0],
    );
    check(status)
}

/// A reservation of `budget` every `period` on `core`: `context_set_budget`
/// with no level.
pub fn context_set_reservation(
    context: u64,
    core: u64,
    budget: u64,
    period: u64,
) -> Result<(), Error> {
    context_set_budget(context, abi::sched::RESERVATION, core, budget, period)
}

/// Has the kernel set `bits` of `notification` whenever the context's budget
/// runs out before its period ends (`abi::NONE`: no longer). The context
/// must be bound, and the binding ends when it is unbound; the capability to
/// the notification needs the right to signal those bits.
pub fn context_notify(context: u64, notification: u64, bits: u64) -> Result<(), Error> {
    syscall(call::CONTEXT_NOTIFY, [context, notification, bits, 0]).map(drop)
}

/// What a scheduling context has used and missed since it was bound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContextInfo {
    /// Times its budget ran out before the period ended.
    pub overruns: u64,
    /// Periods that ended with budget left though its thread was ready to
    /// run throughout.
    pub misses: u64,
    /// Nanoseconds of processor time charged to it.
    pub used: u64,
    /// Periods begun.
    pub periods: u64,
    /// Its budget and period in nanoseconds, as last set; zero: none.
    pub budget: u64,
    pub period: u64,
    /// Nanoseconds left of the budget in the period that is running.
    pub left: u64,
}

/// Reads a scheduling context's account. The counts are kept while it is
/// bound to a thread and start again from zero when it is bound again.
pub fn context_info(context: u64) -> Result<ContextInfo, Error> {
    let [status, overruns, misses, used, periods, budget, period, left] =
        syscall8(call::CONTEXT_INFO, [context, 0, 0, 0, 0, 0, 0, 0]);
    check(status).map(|()| ContextInfo {
        overruns,
        misses,
        used,
        periods,
        budget,
        period,
        left,
    })
}

/// Binds the context to the thread (`abi::NONE`: unbinds it).
pub fn context_bind(context: u64, thread: u64) -> Result<(), Error> {
    syscall(call::CONTEXT_BIND, [context, thread, 0, 0]).map(drop)
}

/// The highest level of the driver band the threads of the domain `domain`
/// names may have, at most `abi::sched::LEVELS`. It is given no share of CPU,
/// or loses the one it had: it can set no scheduling context
/// (`domain_share`). Its threads can still be bound to one set for them.
pub fn domain_ceiling(domain: u64, priority: u64) -> Result<(), Error> {
    domain_share(domain, priority, 0)
}

/// As `domain_ceiling`, and gives the domain `share` of this program's own
/// CPU share, in parts per million of one core (`abi::sched::SHARE_WHOLE`):
/// what the scheduling contexts it sets may add up to. It comes
/// back when the domain ends or the share is lowered. `NotAdmitted` for
/// more than this program has left, or less than the domain has spent;
/// `NotPermitted` to change a share another domain gave.
pub fn domain_share(domain: u64, priority: u64, share: u64) -> Result<(), Error> {
    syscall(call::DOMAIN_CEILING, [domain, priority, share, 0]).map(drop)
}

/// A new endpoint, which the program can send and receive on, paid for by the
/// budget in `budget`: returns its slot.
pub fn create_endpoint(budget: u64) -> Result<u64, Error> {
    create(budget, kind::ENDPOINT)
}

/// A new notification, which the program can signal and wait on, paid for by
/// the budget in `budget`: returns its slot.
pub fn create_notification(budget: u64) -> Result<u64, Error> {
    create(budget, kind::NOTIFICATION)
}

/// A new reply object, which a server receives with and answers through, paid
/// for by the budget in `budget`: returns its slot. A server that handles
/// `n` calls at once needs `n`.
pub fn create_reply(budget: u64) -> Result<u64, Error> {
    create(budget, kind::REPLY)
}

/// One line of output, sent in a single system call so lines from different
/// programs never mix. Longer text is cut off.
pub struct Line {
    buffer: [u8; 256],
    length: usize,
}

impl Line {
    pub const fn new() -> Self {
        Line {
            buffer: [0; 256],
            length: 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buffer[..self.length]
    }

    pub fn flush(&mut self) {
        // Output that fails has nowhere else to go.
        let _ = write(&self.buffer[..self.length]);
        self.length = 0;
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buffer.len() - self.length;
        let take = s.len().min(room);
        self.buffer[self.length..self.length + take].copy_from_slice(&s.as_bytes()[..take]);
        self.length += take;
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        let mut line = $crate::Line::new();
        let _ = core::fmt::Write::write_fmt(&mut line, format_args!($($arg)*));
        let _ = core::fmt::Write::write_str(&mut line, "\n");
        line.flush();
    }};
}

/// Defines the entry point: `main` gets the argument the kernel passes in, and
/// the program exits when it returns.
#[macro_export]
macro_rules! program {
    ($main:path) => {
        $crate::program!($main, $crate::no_early);
    };
    // `$early`, with the argument, runs before the version check: for what a
    // program needs in place to say, or leave a code, when it does not match
    // (`user::program!`).
    ($main:path, $early:path) => {
        // The stack pointer is as the parent left it only before anything
        // has run: what is at it is taken first (`aslr.rs`).
        #[cfg(target_arch = "x86_64")]
        #[unsafe(no_mangle)]
        #[unsafe(naked)]
        extern "C" fn _start(argument: usize) -> ! {
            // The kernel has left room for a return address below the pointer
            // the thread was started with, as if this had been called.
            core::arch::naked_asm!("lea rsi, [rsp + 8]", "jmp {run}", run = sym __nacre_run)
        }

        #[cfg(target_arch = "aarch64")]
        #[unsafe(no_mangle)]
        #[unsafe(naked)]
        extern "C" fn _start(argument: usize) -> ! {
            core::arch::naked_asm!("mov x1, sp", "b {run}", run = sym __nacre_run)
        }

        extern "C" fn __nacre_run(argument: usize, stack: *mut u8) -> ! {
            // SAFETY: the pointer this thread started with, from `_start`.
            unsafe { $crate::aslr::adopt(stack) };
            $early(argument);
            $crate::check_version();
            $main(argument);
            $crate::exit()
        }
    };
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let mut line = Line::new();
    let _ = core::fmt::Write::write_fmt(&mut line, format_args!("panic: {}\n", info.message()));
    // With a print capability the message is said and the program exits. Without
    // one it cannot say it: it faults on purpose, so that the kernel's own line
    // names the domain and where, and the program's parent sees a fault and not
    // a clean exit.
    match write(line.as_bytes()) {
        Ok(()) => exit(),
        Err(_) => fault_on_purpose(),
    }
}

/// Ends the program with a fault the kernel reports: an undefined instruction.
#[cfg(target_arch = "x86_64")]
fn fault_on_purpose() -> ! {
    // SAFETY: an instruction that is undefined on purpose, which raises the
    // fault and does not return; it reads and writes nothing.
    unsafe { core::arch::asm!("ud2", options(noreturn, nomem, nostack)) }
}

/// As the x86 one, with the breakpoint instruction.
#[cfg(target_arch = "aarch64")]
fn fault_on_purpose() -> ! {
    // SAFETY: an instruction that raises a fault and does not return; it reads
    // and writes nothing.
    unsafe { core::arch::asm!("brk #0", options(noreturn, nomem, nostack)) }
}

/// The registers of a device: `pages` pages at physical `base`, asked for with
/// the device control in `control`: returns the slot of the capability, which
/// `map` maps uncached.
pub fn device_memory(control: u64, base: usize, pages: usize) -> Result<u64, Error> {
    slots::placed(|slot| {
        syscall(call::DEVICE_MEMORY, [control, base as u64, pages as u64, slot]).map(drop)
    })
}

/// Interrupt line `line`, masked until it is bound: returns its slot.
pub fn interrupt_create(control: u64, line: u64) -> Result<u64, Error> {
    slots::placed(|slot| syscall(call::INTERRUPT_CREATE, [control, line, slot, 0]).map(drop))
}

/// One message interrupt of the PCI function in `function`: returns its slot.
/// The kernel programs the message. `NOT_PERMITTED` when the machine does
/// not remap interrupts.
pub fn message(function: u64) -> Result<u64, Error> {
    slots::placed(|slot| syscall(call::MESSAGE, [function, slot, abi::message::DEFAULT, 0]).map(drop))
}

/// The same, as an MSI and nothing else (version 5.2): `NOT_PERMITTED` for a
/// function that has no MSI capability, whatever else it has. Delete the
/// interrupt of an earlier `message` of the same function before asking: a
/// function has one message at a time.
pub fn message_msi(function: u64) -> Result<u64, Error> {
    slots::placed(|slot| syscall(call::MESSAGE, [function, slot, abi::message::MSI, 0]).map(drop))
}

/// The `count` I/O ports from `first` (x86-64): returns the slot of the
/// capability, which lets this program use them as long as it holds it.
pub fn ports_create(control: u64, first: u16, count: u16) -> Result<u64, Error> {
    slots::placed(|slot| {
        let args = [control, u64::from(first), u64::from(count), slot];
        syscall(call::PORTS_CREATE, args).map(drop)
    })
}

/// A PCI function as `pci_info` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciFunction {
    /// `segment << 16 | bus << 8 | device << 3 | function`.
    pub address: u32,
    pub vendor: u16,
    pub device: u16,
    /// Base class, subclass and programming interface, from the high bits.
    pub class: u32,
    pub revision: u8,
    /// `abi::dma::quality` bits.
    pub quality: u64,
    /// Why it is not handed out (`abi::dma::reason`), or 0.
    pub reason: u64,
    /// The memory BAR asked for, known only while a program holds the
    /// function (it is measured when it is handed out): its physical base and
    /// its pages, 0 if there is none.
    pub bar: (usize, usize),
    /// How many of its requests the IOMMU has refused since boot.
    pub faults: u64,
}

/// The `index`-th PCI function the kernel found at boot and its memory BAR
/// number `bar`, asked with the device control in `control`; `None` past the
/// last function.
pub fn pci_info(control: u64, index: usize, bar: usize) -> Result<Option<PciFunction>, Error> {
    let [status, address, ids, state, base, pages, faults, _] =
        syscall8(call::PCI_INFO, [control, index as u64, bar as u64, 0, 0, 0, 0, 0]);
    if status == abi::status::INVALID {
        return Ok(None);
    }
    check(status)?;
    Ok(Some(PciFunction {
        address: address as u32,
        vendor: ids as u16,
        device: (ids >> 16) as u16,
        class: (ids >> 32) as u32 & 0xff_ffff,
        revision: (ids >> 56) as u8,
        quality: state & ((1 << abi::dma::quality::REASON_SHIFT) - 1),
        reason: state >> abi::dma::quality::REASON_SHIFT,
        bar: (base as usize, pages as usize),
        faults,
    }))
}

/// A function's shared group (`pci_group`).
pub struct PciGroup {
    pub number: u64,
    /// How many functions it has.
    pub members: u64,
    /// Which are switched off for this boot, and which a program holds: bit n
    /// for function number n of the group's device.
    pub held_off: u64,
    pub claimed: u64,
}

/// The shared group of the `index`-th function, asked with the device control
/// in `control`: `None` past the last function, and for one in no group.
pub fn pci_group(control: u64, index: usize) -> Result<Option<PciGroup>, Error> {
    let [status, _, _, _, number, members, held_off, claimed] =
        syscall8(call::PCI_INFO, [control, index as u64, 0, 5, 0, 0, 0, 0]);
    if status == abi::status::INVALID {
        return Ok(None);
    }
    check(status)?;
    Ok((members != 0).then_some(PciGroup { number, members, held_off, claimed }))
}

/// Where a virtio structure sits in a BAR. `which` is 1 common, 2 notify,
/// 3 ISR or 4 device. `None` past the last function. A length of zero means
/// the function has no such structure, or is not one asked about before a
/// claim (not a virtio endpoint, or not one that may be handed out). This does
/// not claim the function.
pub struct VirtioRegion {
    /// The BAR number the capability names.
    pub bar: u8,
    /// Byte offset of the structure in that BAR.
    pub offset: u64,
    /// Byte length. Zero means there is no usable structure of this kind.
    pub length: u64,
    /// The notify multiplier, or zero when `which` is not notify.
    pub multiplier: u64,
}

/// The virtio structure `which` names on the `index`-th function, asked with
/// the device control in `control`.
pub fn pci_virtio(control: u64, index: usize, which: u64) -> Result<Option<VirtioRegion>, Error> {
    let [status, _, _, _, bar, offset, length, multiplier] =
        syscall8(call::PCI_INFO, [control, index as u64, 0, which, 0, 0, 0, 0]);
    if status == abi::status::INVALID {
        return Ok(None);
    }
    check(status)?;
    Ok(Some(VirtioRegion {
        bar: bar as u8,
        offset,
        length,
        multiplier,
    }))
}

/// Takes the PCI function at `address`: returns the slot of its capability
/// and the mark on it (`abi::dma::quality`). **Read the mark**: `TRUSTED`
/// means nothing confines the device, and `WEAKER` that nothing confines the
/// interrupts it can raise.
pub fn pci_claim(control: u64, address: u32) -> Result<(u64, u64), Error> {
    claim_accepting(control, address, 0)
}

/// As `pci_claim`, by a program that also takes a function marked
/// `abi::dma::quality::SHARED`: the claim switches off the functions that
/// share its isolation group, for the rest of the boot. Only for a driver
/// that the loss of them may be asked of, and never for one that holds data
/// worth more than the convenience (`docs/iommu.md` 11.10).
pub fn pci_claim_shared(control: u64, address: u32) -> Result<(u64, u64), Error> {
    claim_accepting(control, address, abi::dma::accept::SHARED)
}

fn claim_accepting(control: u64, address: u32, accept: u64) -> Result<(u64, u64), Error> {
    let mut mark = 0;
    let slot = slots::placed(|slot| {
        let [quality, _] = syscall(call::PCI_CLAIM, [control, u64::from(address), slot, accept])?;
        mark = quality;
        Ok(())
    })?;
    Ok((slot, mark))
}

/// A DMA space with no window, paid for by `budget`: returns its slot.
pub fn dma_create(budget: u64) -> Result<u64, Error> {
    slots::placed(|slot| syscall(call::DMA_CREATE, [budget, slot, 0, 0]).map(drop))
}

/// Lets the function in `device` reach the windows of `space`, and nothing
/// else, and master the bus.
pub fn dma_attach(space: u64, device: u64) -> Result<(), Error> {
    syscall(call::DMA_ATTACH, [space, device, 0, 0]).map(drop)
}

/// Makes a window: the whole memory object in `memory` at device address
/// `address`, which the device may read, and write if `write`. It goes with
/// the capability in `memory`, with `dma_unmap`, and with the space.
pub fn dma_map(space: u64, memory: u64, address: u64, write: bool) -> Result<(), Error> {
    let access = if write { abi::dma::access::WRITE } else { abi::dma::access::READ };
    syscall(call::DMA_MAP, [space, memory, address, access]).map(drop)
}

/// Removes the window that begins at device address `address`. When this
/// returns the device cannot reach its pages.
pub fn dma_unmap(space: u64, address: u64) -> Result<(), Error> {
    syscall(call::DMA_UNMAP, [space, address, 0, 0]).map(drop)
}

/// The mark on the function in `device` now, how many of its requests the
/// IOMMU has refused, and how many windows its space has.
pub fn dma_info(device: u64) -> Result<(u64, u64, u64), Error> {
    let [status, quality, faults, windows, ..] =
        syscall8(call::DMA_INFO, [device, 0, 0, 0, 0, 0, 0, 0]);
    check(status).map(|()| (quality, faults, windows))
}

/// The physical address of page `page` of the memory object in `memory`, for
/// the holder of a `TRUSTED` function.
pub fn dma_physical(device: u64, memory: u64, page: usize) -> Result<u64, Error> {
    syscall(call::DMA_PHYSICAL, [device, memory, page as u64, 0]).map(|[address, _]| address)
}

/// The interrupt signals `notification` with `bits` from now on, and is
/// unmasked.
pub fn interrupt_bind(interrupt: u64, notification: u64, bits: u64) -> Result<(), Error> {
    syscall(call::INTERRUPT_BIND, [interrupt, notification, bits, 0]).map(drop)
}

/// The device has been dealt with: unmasks the line. Look at the device once
/// more afterwards.
pub fn interrupt_ack(interrupt: u64) -> Result<(), Error> {
    syscall(call::INTERRUPT_ACK, [interrupt, 0, 0, 0]).map(drop)
}
