//! Test only (`ramdisk-test`): the client of the RAM disk (`block/ramdisk.rs`),
//! which serves with `blockserve::serve_copying`. Data goes both ways; a buffer
//! that is too small, or may not be written, is refused; a buffer that goes
//! takes its session and nothing else; a read-only disk takes no write.

use user::mapping::Addr;
use user::mapping::Spot;
use nacre_blk::{answer, op};

use super::*;

/// As in `block/ramdisk.rs`.
const RAM: u64 = 1 << 62;
const READ_ONLY: u64 = 1;
const MORTAL: u64 = 2;
const PAUSE_BLOCK: u64 = 96;
const MOST_BLOCKS: u64 = 32;
const PAUSED_SLOT: u64 = 2;
const GO_SLOT: u64 = 3;
/// A window of the copying session, in pages.
const WINDOW_PAGES: usize = 512;
/// Where this program maps a buffer larger than a window.
const BIG_AT: Spot = Spot::new(0xe000_0000, 64 << 20);
/// Long enough for the RAM disk, idle, to take a call.
const PAUSE_CALL_NS: u64 = 1_000_000_000;

/// The slot `block` receives on.
const SERVICE: u64 = 1;
/// The other client's badge (the first is `nacre_blk::CLIENT_BADGE`).
const OTHER: u64 = nacre_blk::PROBE_BADGE;
/// Where the two clients' buffers are mapped here.
const FIRST_AT: Spot = Spot::new(0xd000_0000, 16 << 20);
const OTHER_AT: Spot = Spot::new(0xd100_0000, 16 << 20);
/// The first client's pages: the list of a vectored call, and two of data.
const BUFFER_PAGES: usize = 3;
const BLOCKS: u64 = 128;
const WAIT_NS: u64 = 10_000_000_000;

fn expect(ok: bool, what: &'static str) -> Result<(), &'static str> {
    if ok { Ok(()) } else { Err(what) }
}

/// Sends `message` and answers the label.
fn ask(to: u64, label: u32, words: [u64; 4]) -> u32 {
    asked(to, &Message::new(label, words))
}

fn asked(to: u64, message: &Message) -> u32 {
    call(to, message, 0, clock().saturating_add(WAIT_NS)).map_or(u32::MAX, |answer| answer.label)
}

fn open(to: u64, pages: u64, buffer: u64) -> u32 {
    asked(to, &Message::new(op::OPEN, [pages, 0, 0, 0]).with_capabilities(&[buffer as u16], false))
}

fn fill(at: usize, length: usize, seed: u8) {
    for i in 0..length {
        // SAFETY: the caller's own mapping of `length` bytes at `at`.
        unsafe { ((at + i) as *mut u8).write_volatile(seed.wrapping_add((i % 251) as u8)) };
    }
}

fn holds(at: usize, length: usize, seed: u8) -> bool {
    // SAFETY: as in `fill`.
    (0..length).all(|i| unsafe { ((at + i) as *const u8).read_volatile() } == seed.wrapping_add((i % 251) as u8))
}

fn put(at: usize, bytes: &[u8]) {
    for (i, &byte) in bytes.iter().enumerate() {
        // SAFETY: as in `fill`; the callers stay inside the list page.
        unsafe { ((at + i) as *mut u8).write_volatile(byte) };
    }
}

struct Server {
    domain: u64,
    budget: u64,
    client: u64,
    other: u64,
    supervisor: u64,
    /// The RAM disk says a write is half copied, and is told to go on.
    paused: u64,
    go: u64,
    /// As many more clients as there are places beside the first's.
    more: [u64; nacre_blk::MAX_SESSIONS - 1],
}

fn start(boot: &Boot, argument: u64) -> Result<Server, &'static str> {
    let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let badged = |badge| derive(endpoint, SEND | GRANT, badge).map_err(|_| "could not badge the RAM disk");
    let client = badged(nacre_blk::CLIENT_BADGE)?;
    let other = badged(OTHER)?;
    let supervisor = badged(nacre_blk::SHUTDOWN_BADGE)?;
    let mut more = [0; nacre_blk::MAX_SESSIONS - 1];
    for (i, slot) in more.iter_mut().enumerate() {
        *slot = badged(nacre_blk::client_badge(1 + i as u32))?;
    }
    let paused = create_notification(BUDGET).map_err(|_| "no notification")?;
    let go = create_notification(BUDGET).map_err(|_| "no notification")?;
    let gives = [
        give(endpoint, SERVICE, RECEIVE, 0),
        give(paused, PAUSED_SLOT, SIGNAL, 1),
        give(go, GO_SLOT, WAIT, 0),
    ];
    let (domain, budget) = start_kept(boot, "block", "block", argument, &gives, PAGES)?;
    delete(endpoint).map_err(|_| "could not delete")?;
    Ok(Server { domain, budget, client, other, supervisor, paused, go, more })
}

fn stop(server: Server) -> Result<(), &'static str> {
    expect(ask(server.supervisor, op::SHUTDOWN, [0; 4]) == answer::OK, "the RAM disk did not shut down")?;
    reap(server)
}

/// A RAM disk that has ended, or is about to.
fn reap(server: Server) -> Result<(), &'static str> {
    wait_ended(server.domain, "the RAM disk did not end")?;
    let own = [server.client, server.other, server.supervisor, server.paused, server.go, server.domain];
    for slot in own.into_iter().chain(server.more) {
        delete(slot).map_err(|_| "could not delete")?;
    }
    destroy(server.budget).map_err(|_| "could not destroy the RAM disk's budget")?;
    delete(server.budget).map_err(|_| "could not delete")
}

fn buffer(budget: u64, pages: usize, at: Addr) -> Result<u64, &'static str> {
    let slot = user::allocate_from(budget, pages).map_err(|_| "no buffer")?;
    user::map(slot, at).map_err(|_| "the buffer could not be mapped")?;
    Ok(slot)
}

pub(super) fn run(boot: &Boot) -> Result<(), &'static str> {
    let first = buffer(BUDGET, BUFFER_PAGES, FIRST_AT.at())?;
    let server = start(boot, RAM)?;
    writable(&server, first)?;
    most(&server, first)?;
    gone(&server)?;
    expect(ask(server.client, op::READ, [8, 8, 0, 0]) == answer::OK, "the other session ended too")?;
    stop(server)?;
    let server = start(boot, RAM)?;
    too_large(&server, first)?;
    stop(server)?;
    let server = start(boot, RAM)?;
    half_copied(&server, first)?;
    stop(server)?;
    leaving(boot, first)?;
    let server = start(boot, RAM | READ_ONLY)?;
    read_only(&server, first)?;
    stop(server)
}

/// No more in one request than the disk says it takes.
fn most(server: &Server, first: u64) -> Result<(), &'static str> {
    let to = server.other;
    let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
    let mine = buffer(budget, 6, OTHER_AT.at())?;
    expect(open(to, 6, mine) == answer::OK, "OPEN was refused")?;
    // The place before a live neighbour's opens again.
    expect(open(server.client, BUFFER_PAGES as u64, first) == answer::OK, "a neighbour's session refused an OPEN")?;
    expect(ask(to, op::READ, [0, MOST_BLOCKS, 0, 0]) == answer::OK, "the most a request moves was refused")?;
    expect(ask(to, op::READ, [0, MOST_BLOCKS + 1, 0, 0]) == answer::INVALID, "a READ past the most")?;
    expect(ask(to, op::WRITE, [0, MOST_BLOCKS + 1, 0, 0]) == answer::INVALID, "a WRITE past the most")?;
    put(OTHER_AT.here(), &nacre_blk::entry(4096, 0, MOST_BLOCKS + 1));
    expect(ask(to, op::READV, [1, 0, 0, 0]) == answer::BAD_LIST, "an extent past the most")?;
    expect(ask(server.supervisor, op::RELEASE, [OTHER, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
    destroy(budget).map_err(|_| "could not destroy")?;
    delete(budget).map_err(|_| "could not delete")?;
    delete(mine).map_err(|_| "could not delete")
}

/// An object larger than a window lies over what follows it, whatever the
/// client claims of it: refused, with a neighbour's place free, live or with
/// its buffer gone.
fn too_large(server: &Server, first: u64) -> Result<(), &'static str> {
    let (a, b) = (server.client, server.other);
    // The neighbour's session is there and its buffer is not: the one case in
    // which the kernel lets the object lie over its window.
    expect(open(a, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
    let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
    let mine = buffer(budget, 2, OTHER_AT.at())?;
    expect(open(b, 2, mine) == answer::OK, "OPEN was refused")?;
    revoke(mine).map_err(|_| "could not revoke")?;
    let big = buffer(BUDGET, 2 * WINDOW_PAGES, BIG_AT.at())?;
    let past = BIG_AT.here() + WINDOW_PAGES * 4096;
    fill(past, 4096, 77);
    expect(open(a, 1, big) == answer::INVALID, "an object over two windows was taken")?;
    expect(ask(b, op::WRITE, [48, 8, 0, 0]) == answer::GONE, "a gone buffer read another's memory")?;
    expect(holds(past, 4096, 77), "another's memory was written")?;
    delete(big).map_err(|_| "could not delete")?;
    delete(mine).map_err(|_| "could not delete")?;
    destroy(budget).map_err(|_| "could not destroy")?;
    delete(budget).map_err(|_| "could not delete")?;
    // A window exactly is taken; a page more is not, nor is more than the
    // window and its guard. The others have their places either way.
    for (pages, taken) in [(WINDOW_PAGES, true), (WINDOW_PAGES + 1, false), (2 * WINDOW_PAGES + 1, false), (4 * WINDOW_PAGES, false)] {
        let big = user::allocate(pages).map_err(|_| "no big buffer")?;
        let answered = open(b, 1, big);
        expect((answered == answer::OK) == taken, "a large object got the wrong answer")?;
        expect(taken || answered == answer::INVALID, "a large object was not INVALID")?;
        for &another in &server.more[..2] {
            expect(open(another, BUFFER_PAGES as u64, first) == answer::OK, "a large object took a neighbour's place")?;
        }
        for badge in [OTHER, nacre_blk::client_badge(1), nacre_blk::client_badge(2)] {
            expect(ask(server.supervisor, op::RELEASE, [badge, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
        }
        delete(big).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// A buffer that goes when half of a write has been copied: nothing of it is
/// on the disk, for `WRITE` and for `WRITEV`.
fn half_copied(server: &Server, first: u64) -> Result<(), &'static str> {
    let (to, other) = (server.client, server.other);
    expect(open(to, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
    for vectored in [false, true] {
        let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
        let mine = buffer(budget, 2, OTHER_AT.at())?;
        expect(open(other, 2, mine) == answer::OK, "OPEN was refused")?;
        fill(OTHER_AT.here() + 4096, 4096, 21);
        put(OTHER_AT.here(), &nacre_blk::entry(4096, PAUSE_BLOCK, 8));
        let message = if vectored {
            Message::new(op::WRITEV, [1, 0, 0, 0])
        } else {
            fill(OTHER_AT.here(), 4096, 21);
            Message::new(op::WRITE, [PAUSE_BLOCK, 8, 0, 0])
        };
        // Given up on while the disk holds it half way.
        let answered = call(other, &message, 0, clock().saturating_add(PAUSE_CALL_NS));
        expect(answered.is_err(), "the write did not pause")?;
        wait_until(server.paused, 0, clock().saturating_add(WAIT_NS)).map_err(|_| "the disk did not say it paused")?;
        revoke(mine).map_err(|_| "could not revoke")?;
        signal(server.go).map_err(|_| "could not signal")?;
        expect(ask(other, op::READ, [0, 1, 0, 0]) == answer::INVALID, "the session outlived its buffer")?;
        fill(FIRST_AT.here(), 4096, 9);
        expect(ask(to, op::READ, [PAUSE_BLOCK, 8, 0, 0]) == answer::OK, "READ failed")?;
        // SAFETY: as in `holds`: the disk was never written there.
        let zero = (0..4096).all(|i| unsafe { ((FIRST_AT.here() + i) as *const u8).read_volatile() } == 0);
        expect(zero, "half a write reached the disk")?;
        delete(mine).map_err(|_| "could not delete")?;
        destroy(budget).map_err(|_| "could not destroy")?;
        delete(budget).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// A disk that leaves: noticed while nobody calls, and told by the call that
/// found it out, `READ` or `READV`.
fn leaving(boot: &Boot, first: u64) -> Result<(), &'static str> {
    let server = start(boot, RAM | MORTAL)?;
    expect(open(server.client, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
    expect(ask(server.client, op::FLUSH, [0; 4]) == answer::OK, "FLUSH failed")?;
    reap(server)?;
    for vectored in [false, true] {
        let server = start(boot, RAM | MORTAL)?;
        expect(open(server.client, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
        put(FIRST_AT.here(), &nacre_blk::entry(4096, BLOCKS - 1, 1));
        let (label, words) = if vectored { (op::READV, [1, 0, 0, 0]) } else { (op::READ, [BLOCKS - 1, 1, 0, 0]) };
        expect(ask(server.client, label, words) == answer::GONE, "a disk that left was not GONE")?;
        reap(server)?;
    }
    Ok(())
}

fn writable(server: &Server, first: u64) -> Result<(), &'static str> {
    let to = server.client;
    // More pages claimed than the object has.
    expect(open(to, BUFFER_PAGES as u64 + 1, first) == answer::INVALID, "a short buffer was taken")?;
    // A capability that may only read.
    let looking = derive(first, READ, 0).map_err(|_| "could not derive")?;
    expect(open(to, BUFFER_PAGES as u64, looking) == answer::INVALID, "a read-only buffer was taken")?;
    delete(looking).map_err(|_| "could not delete")?;
    expect(open(to, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;

    expect(ask(to, op::INFO, [0; 4]) == answer::OK, "INFO failed")?;
    // SAFETY: as in `fill`: the capacity in the record.
    let blocks = unsafe { ((FIRST_AT.here() + 8) as *const u64).read_volatile() };
    expect(blocks == BLOCKS, "INFO wrote no record")?;

    fill(FIRST_AT.here(), 4096, 1);
    expect(ask(to, op::WRITE, [8, 8, 0, 0]) == answer::OK, "WRITE failed")?;
    expect(holds(FIRST_AT.here(), 4096, 1), "WRITE changed the buffer")?;
    fill(FIRST_AT.here(), BUFFER_PAGES * 4096, 2);
    expect(ask(to, op::READ, [8, 8, 0, 0]) == answer::OK, "READ failed")?;
    expect(holds(FIRST_AT.here(), 4096, 1), "READ did not give what was written")?;
    // Nothing past the bytes asked for.
    expect(holds(FIRST_AT.here() + 4096, 1, 2u8.wrapping_add((4096 % 251) as u8)), "READ went past its bytes")?;
    expect(ask(to, op::FLUSH, [0; 4]) == answer::OK, "FLUSH failed")?;
    expect(ask(to, op::READ, [BLOCKS - 1, 2, 0, 0]) != answer::OK, "a read past the disk")?;
    expect(ask(to, op::READ, [0, BUFFER_PAGES as u64 * 8 + 1, 0, 0]) != answer::OK, "a read past the buffer")?;

    // Two extents: the second page of data out to blocks 32.., the first to 40..
    fill(FIRST_AT.here() + 4096, 4096, 3);
    fill(FIRST_AT.here() + 8192, 4096, 4);
    put(FIRST_AT.here(), &nacre_blk::entry(8192, 32, 8));
    put(FIRST_AT.here() + nacre_blk::EXTENT_BYTES, &nacre_blk::entry(4096, 40, 8));
    expect(ask(to, op::WRITEV, [2, 0, 0, 0]) == answer::OK, "WRITEV failed")?;
    fill(FIRST_AT.here() + 4096, 8192, 5);
    put(FIRST_AT.here(), &nacre_blk::entry(4096, 32, 8));
    put(FIRST_AT.here() + nacre_blk::EXTENT_BYTES, &nacre_blk::entry(8192, 40, 8));
    expect(ask(to, op::READV, [2, 0, 0, 0]) == answer::OK, "READV failed")?;
    expect(holds(FIRST_AT.here() + 4096, 4096, 4) && holds(FIRST_AT.here() + 8192, 4096, 3), "the extents came back wrong")
}

/// A buffer that goes: revoked by its owner, and with its budget.
fn gone(server: &Server) -> Result<(), &'static str> {
    let to = server.other;
    for destroyed in [false, true] {
        let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
        let mine = buffer(budget, 2, OTHER_AT.at())?;
        for (label, words) in [(op::READ, [8, 8, 0, 0]), (op::WRITE, [48, 8, 0, 0]), (op::READV, [1, 0, 0, 0])] {
            expect(open(to, 2, mine) == answer::OK, "OPEN after a lost buffer")?;
            if destroyed {
                break;
            }
            revoke(mine).map_err(|_| "could not revoke")?;
            expect(ask(to, label, words) == answer::GONE, "a revoked buffer was not GONE")?;
            expect(ask(to, label, words) == answer::INVALID, "the session outlived its buffer")?;
        }
        if destroyed {
            destroy(budget).map_err(|_| "could not destroy")?;
            expect(ask(to, op::WRITE, [48, 8, 0, 0]) == answer::GONE, "a destroyed buffer was not GONE")?;
            expect(ask(to, op::READ, [8, 8, 0, 0]) == answer::INVALID, "the session outlived its buffer")?;
        } else {
            delete(mine).map_err(|_| "could not delete")?;
            destroy(budget).map_err(|_| "could not destroy")?;
        }
        if destroyed {
            // What is left in the slot names nothing.
            delete(mine).map_err(|_| "could not delete")?;
        }
        delete(budget).map_err(|_| "could not delete")?;
    }
    // The lost sessions hold no place: every one beside the first client's is
    // free for another badge.
    let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
    let mine = buffer(budget, 2, OTHER_AT.at())?;
    for &another in &server.more {
        expect(open(another, 2, mine) == answer::OK, "a lost session kept its place")?;
    }
    for i in 0..server.more.len() {
        let badge = nacre_blk::client_badge(1 + i as u32);
        expect(ask(server.supervisor, op::RELEASE, [badge, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
    }
    destroy(budget).map_err(|_| "could not destroy")?;
    delete(budget).map_err(|_| "could not delete")?;
    delete(mine).map_err(|_| "could not delete")?;

    // The badge opens again, and RELEASE ends it.
    let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
    let mine = buffer(budget, 2, OTHER_AT.at())?;
    expect(open(to, 2, mine) == answer::OK, "OPEN after the lost buffers")?;
    expect(ask(server.supervisor, op::RELEASE, [OTHER, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
    expect(ask(to, op::READ, [0, 1, 0, 0]) == answer::INVALID, "a released session still served")?;
    destroy(budget).map_err(|_| "could not destroy")?;
    delete(budget).map_err(|_| "could not delete")
}

fn read_only(server: &Server, first: u64) -> Result<(), &'static str> {
    let to = server.client;
    expect(open(to, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
    fill(FIRST_AT.here(), 4096, 6);
    expect(ask(to, op::WRITE, [8, 8, 0, 0]) == answer::READ_ONLY, "a read-only disk took a WRITE")?;
    put(FIRST_AT.here(), &nacre_blk::entry(4096, 8, 8));
    expect(ask(to, op::WRITEV, [1, 0, 0, 0]) == answer::READ_ONLY, "a read-only disk took a WRITEV")?;
    expect(ask(to, op::FLUSH, [0; 4]) == answer::READ_ONLY, "a read-only disk took a FLUSH")?;
    fill(FIRST_AT.here(), 4096, 7);
    expect(ask(to, op::READ, [8, 8, 0, 0]) == answer::OK, "READ of a read-only disk failed")
}

const _: () = assert!(user::mapping::apart(&[BIG_AT, FIRST_AT, OTHER_AT]));
