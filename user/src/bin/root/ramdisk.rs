//! Test only (`ramdisk-test`): the client of the RAM disk (`block/ramdisk.rs`),
//! which serves with `blockserve::serve_copying`. Data goes both ways; a buffer
//! that is too small, or may not be written, is refused; a buffer that goes
//! takes its session and nothing else; a read-only disk takes no write.

use nacre_blk::{answer, op};

use super::*;

/// As in `block/ramdisk.rs`.
const RAM: u64 = 1 << 62;
const READ_ONLY: u64 = 1;

/// The slot `block` receives on.
const SERVICE: u64 = 1;
/// The other client's badge (the first is `nacre_blk::CLIENT_BADGE`).
const OTHER: u64 = nacre_blk::PROBE_BADGE;
/// Where the two clients' buffers are mapped here.
const FIRST_AT: usize = 0x4000_d000_0000;
const OTHER_AT: usize = 0x4000_d100_0000;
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
    let gives = [give(endpoint, SERVICE, RECEIVE, 0)];
    let (domain, budget) = start_kept(boot, "block", "block", argument, &gives, PAGES)?;
    delete(endpoint).map_err(|_| "could not delete")?;
    Ok(Server { domain, budget, client, other, supervisor, more })
}

fn stop(server: Server) -> Result<(), &'static str> {
    expect(ask(server.supervisor, op::SHUTDOWN, [0; 4]) == answer::OK, "the RAM disk did not shut down")?;
    wait_ended(server.domain, "the RAM disk did not end")?;
    for slot in [server.client, server.other, server.supervisor, server.domain].into_iter().chain(server.more) {
        delete(slot).map_err(|_| "could not delete")?;
    }
    destroy(server.budget).map_err(|_| "could not destroy the RAM disk's budget")?;
    delete(server.budget).map_err(|_| "could not delete")
}

fn buffer(budget: u64, pages: usize, at: usize) -> Result<u64, &'static str> {
    let slot = user::allocate_from(budget, pages).map_err(|_| "no buffer")?;
    user::map(slot, at).map_err(|_| "the buffer could not be mapped")?;
    Ok(slot)
}

pub(super) fn run(boot: &Boot) -> Result<(), &'static str> {
    let first = buffer(BUDGET, BUFFER_PAGES, FIRST_AT)?;
    let server = start(boot, RAM)?;
    writable(&server, first)?;
    gone(&server)?;
    expect(ask(server.client, op::READ, [8, 8, 0, 0]) == answer::OK, "the other session ended too")?;
    stop(server)?;
    let server = start(boot, RAM | READ_ONLY)?;
    read_only(&server, first)?;
    stop(server)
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
    let blocks = unsafe { ((FIRST_AT + 8) as *const u64).read_volatile() };
    expect(blocks == BLOCKS, "INFO wrote no record")?;

    fill(FIRST_AT, 4096, 1);
    expect(ask(to, op::WRITE, [8, 8, 0, 0]) == answer::OK, "WRITE failed")?;
    expect(holds(FIRST_AT, 4096, 1), "WRITE changed the buffer")?;
    fill(FIRST_AT, BUFFER_PAGES * 4096, 2);
    expect(ask(to, op::READ, [8, 8, 0, 0]) == answer::OK, "READ failed")?;
    expect(holds(FIRST_AT, 4096, 1), "READ did not give what was written")?;
    // Nothing past the bytes asked for.
    expect(holds(FIRST_AT + 4096, 1, 2u8.wrapping_add((4096 % 251) as u8)), "READ went past its bytes")?;
    expect(ask(to, op::FLUSH, [0; 4]) == answer::OK, "FLUSH failed")?;
    expect(ask(to, op::READ, [BLOCKS - 1, 2, 0, 0]) != answer::OK, "a read past the disk")?;
    expect(ask(to, op::READ, [0, BUFFER_PAGES as u64 * 8 + 1, 0, 0]) != answer::OK, "a read past the buffer")?;

    // Two extents: the second page of data out to blocks 32.., the first to 40..
    fill(FIRST_AT + 4096, 4096, 3);
    fill(FIRST_AT + 8192, 4096, 4);
    put(FIRST_AT, &nacre_blk::entry(8192, 32, 8));
    put(FIRST_AT + nacre_blk::EXTENT_BYTES, &nacre_blk::entry(4096, 40, 8));
    expect(ask(to, op::WRITEV, [2, 0, 0, 0]) == answer::OK, "WRITEV failed")?;
    fill(FIRST_AT + 4096, 8192, 5);
    put(FIRST_AT, &nacre_blk::entry(4096, 32, 8));
    put(FIRST_AT + nacre_blk::EXTENT_BYTES, &nacre_blk::entry(8192, 40, 8));
    expect(ask(to, op::READV, [2, 0, 0, 0]) == answer::OK, "READV failed")?;
    expect(holds(FIRST_AT + 4096, 4096, 4) && holds(FIRST_AT + 8192, 4096, 3), "the extents came back wrong")
}

/// A buffer that goes: revoked by its owner, and with its budget.
fn gone(server: &Server) -> Result<(), &'static str> {
    let to = server.other;
    for destroyed in [false, true] {
        let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
        let mine = buffer(budget, 2, OTHER_AT)?;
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
    let mine = buffer(budget, 2, OTHER_AT)?;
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
    let mine = buffer(budget, 2, OTHER_AT)?;
    expect(open(to, 2, mine) == answer::OK, "OPEN after the lost buffers")?;
    expect(ask(server.supervisor, op::RELEASE, [OTHER, 0, 0, 0]) == answer::OK, "RELEASE failed")?;
    expect(ask(to, op::READ, [0, 1, 0, 0]) == answer::INVALID, "a released session still served")?;
    destroy(budget).map_err(|_| "could not destroy")?;
    delete(budget).map_err(|_| "could not delete")
}

fn read_only(server: &Server, first: u64) -> Result<(), &'static str> {
    let to = server.client;
    expect(open(to, BUFFER_PAGES as u64, first) == answer::OK, "OPEN was refused")?;
    fill(FIRST_AT, 4096, 6);
    expect(ask(to, op::WRITE, [8, 8, 0, 0]) == answer::READ_ONLY, "a read-only disk took a WRITE")?;
    put(FIRST_AT, &nacre_blk::entry(4096, 8, 8));
    expect(ask(to, op::WRITEV, [1, 0, 0, 0]) == answer::READ_ONLY, "a read-only disk took a WRITEV")?;
    expect(ask(to, op::FLUSH, [0; 4]) == answer::READ_ONLY, "a read-only disk took a FLUSH")?;
    fill(FIRST_AT, 4096, 7);
    expect(ask(to, op::READ, [8, 8, 0, 0]) == answer::OK, "READ of a read-only disk failed")
}
