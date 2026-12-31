//! All that the file service holds at once, each part filled as far as a
//! client can fill it, within the memory it has (`budget/`).
//!
//! No test harness.

mod budget;

use budget::{NOT_HEAP_PAGES, Rig, SPARE, budget_pages, said};
use nacre_files::proto::{self, BUFFER, DURABLE, ROOT_HANDLE, SESSIONS, TXNS, kind, op, status};
use nacre_files::service::MAPPED_BYTES;
use nacre_fs::{CACHE_BYTES, CHANGED_LIMIT, DIRTY_LIMIT, LOG_BYTES, Rights, STREAM_BYTES_MOST};
use nacre_heap::PAGE;

/// The bounds there are (`docs/filesystem-service.md`, "Who holds how much"),
/// with the drive's queue, the image, stack and buffers: with 2 MiB to spare
/// they are within the budget. What fills them below says what they take.
const PARTS: usize = proto::TXN_SHARE as usize * SESSIONS
    + proto::TXN_SHARED as usize
    + MAPPED_BYTES * SESSIONS
    + DIRTY_LIMIT as usize
    + CHANGED_LIMIT
    + CACHE_BYTES
    + LOG_BYTES
    + STREAM_BYTES_MOST
    + (512 << 10)
    + NOT_HEAP_PAGES * PAGE;

/// What a transaction is filled with, one request's worth at a time.
#[derive(Clone, Copy)]
enum Fill {
    /// Lists that start after names of this length.
    Listed(usize),
    /// New files with this many bytes in them.
    Written(usize),
}

/// Fills a transaction of `slot` with up to `most` of `fill`: the
/// transaction, and how many it took before one was refused.
trait Filled {
    fn filled(&mut self, slot: usize, fill: Fill, most: usize) -> (u64, usize);
}

impl Filled for Rig {
    fn filled(&mut self, slot: usize, fill: Fill, most: usize) -> (u64, usize) {
        let txn = self.ok(slot, op::BEGIN, [0; 4], &[])[0];
        for n in 0..most {
            let fits = match fill {
                Fill::Listed(len) => {
                    let after = format!("{n:0len$}");
                    self.call(slot, op::LIST, [ROOT_HANDLE, txn, len as u64, 0], after.as_bytes()).0 == status::OK
                }
                Fill::Written(bytes) => {
                    let name = format!("w{n}");
                    let words = [ROOT_HANDLE, txn, name.len() as u64, kind::FILE];
                    let (made, file) = self.call(slot, op::CREATE, words, name.as_bytes());
                    made == status::OK && {
                        let data = vec![7; bytes];
                        let written = self.call(slot, op::WRITE, [file[0], txn, 0, bytes as u64], &data).0;
                        // A refusal ends the transaction, not the handle.
                        self.ok(slot, op::RELEASE, [file[0], 0, 0, 0], &[]);
                        written == status::OK
                    }
                }
            };
            if !fits {
                return (txn, n);
            }
        }
        (txn, most)
    }
}

fn main() {
    assert!(PARTS + SPARE <= budget_pages() * PAGE, "the parts take {} KiB of {} pages", PARTS >> 10, budget_pages());
    // Room enough that no history is given up for space in this test:
    // `history.rs` is for that.
    let mut rig = budget::start(budget::drive(768 << 10, *b"file memory pl!!"));
    said("opened");

    // History: many commits, each kept, and free space in small pieces.
    for n in 0..3000u64 {
        let name = format!("h{n}");
        let file = rig.create(0, ROOT_HANDLE, 0, &name, kind::FILE);
        rig.ok(0, op::WRITE, [file, 0, 0, 5000], &[7; 5000]);
        rig.ok(0, op::RELEASE, [file, 0, 0, 0], &[]);
        rig.ok(0, op::SYNC, [0; 4], &[]);
        if n % 2 == 1 {
            rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
        }
    }
    // Past the retention pass's time: it looks at all of them.
    rig.now += 120_000_000_000;
    rig.ok(0, op::INFO, [0; 4], &[]);
    said("3000 commits and a retention pass");
    // Grants that come and go, each with its changes in the log.
    for n in 0..2000u64 {
        rig.service.close(7);
        let grant = (100 + n) << 16 | u64::from(Rights::ALL.0);
        assert_eq!(rig.service.open(grant, proto::VERSION, rig.now).unwrap().slot, 7);
        let file = rig.create(7, ROOT_HANDLE, 0, &format!("g{n}"), kind::FILE);
        rig.ok(7, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    said("2000 grants");
    // Every handle of every session.
    for s in 0..SESSIONS {
        while rig.call(s, op::LOOKUP, [ROOT_HANDLE, 0, 2, 0], b"g1").0 == status::OK {}
    }
    for s in 0..SESSIONS {
        for handle in 1..=proto::HANDLES as u64 {
            rig.call(s, op::RELEASE, [handle, 0, 0, 0], &[]);
        }
    }
    said("handles");
    // A listing of a folder of thousands of names.
    let (status, _) = rig.call(0, op::LIST, [ROOT_HANDLE, 0, 0, 0], &[]);
    assert_eq!(status, status::OK);
    said("a listing");

    // Names as long as they may be, from every grant: the conflict log, the
    // nodes read and the nodes not yet written.
    let mut folders = [0; SESSIONS];
    for (s, folder) in folders.iter_mut().enumerate() {
        *folder = rig.create(s, ROOT_HANDLE, 0, &format!("folder{s}"), kind::DIR);
    }
    for n in 0..1500 {
        for s in 0..SESSIONS {
            let name = format!("{n:0>240}");
            let file = rig.create(s, folders[s], 0, &name, kind::FILE);
            rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
        }
    }
    said("long names");

    // A large file of small chunks, and a copy that is not durable.
    let small = rig.create(0, ROOT_HANDLE, 0, "small chunks", kind::FILE | 12 << 16);
    let copy = rig.create(0, ROOT_HANDLE, 0, "copy", kind::FILE);
    let piece = vec![5; BUFFER];
    for file in [small, copy] {
        for n in 0..640 {
            rig.ok(0, op::WRITE, [file, 0, n * BUFFER as u64, BUFFER as u64], &piece);
        }
    }
    said("a copy of 40 MiB");

    // Many small files, each in a commit that is not durable: what a program
    // that writes, or a folder being copied, leaves. Their content is in the
    // trees' changed nodes.
    for n in 0..6000 {
        let s = n % SESSIONS;
        let file = rig.create(s, folders[s], 0, &format!("small{n:0>200}"), kind::FILE);
        rig.ok(s, op::WRITE, [file, 0, 0, 2000], &piece[..2000]);
        rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    said("6000 small files");

    // Every session's mappings, filled with what is not written back.
    for s in 0..SESSIONS {
        let file = rig.create(s, ROOT_HANDLE, 0, &format!("mapped{s}"), kind::FILE);
        rig.ok(s, op::TRUNCATE, [file, 0, 1 << 20, 0], &[]);
        let map = rig.ok(s, op::MAP, [file, 1, 0, 1 << 20], &[])[0];
        for at in (0..1 << 20).step_by(128 << 10) {
            let (status, _) = rig.call(s, op::MAP_STORE, [map, 0, at, 1], b"x");
            assert!(status == status::OK || status == status::FULL, "{status}");
        }
    }
    said("mappings");

    // Every transaction there can be, and together nearly all they may hold:
    // 1 MiB a session, 8 MiB of the 8.5.
    let mut held = Vec::new();
    for s in 0..SESSIONS {
        for t in 0..TXNS {
            let txn = rig.ok(s, op::BEGIN, [0; 4], &[])[0];
            held.push((s, txn));
            let file = rig.create(s, ROOT_HANDLE, txn, &format!("held{s}.{t}"), kind::FILE);
            for n in 0..8 {
                rig.ok(s, op::WRITE, [file, txn, n * BUFFER as u64, BUFFER as u64], &piece);
            }
        }
    }
    said("transactions");

    // With all that held: more changes, a durable one, and the large file of
    // small chunks goes.
    // The transactions are by now too old to be kept from anything, so that
    // the log refuses nobody for them.
    rig.now += 11_000_000_000;
    for n in 0..300 {
        for s in 0..SESSIONS {
            let name = format!("more{n:0>236}");
            let file = rig.create(s, folders[s], 0, &name, kind::FILE);
            rig.ok(s, op::WRITE, [file, 0, 0, BUFFER as u64], &piece);
            rig.ok(s, op::RELEASE, [file, 0, 0, 0], &[]);
        }
    }
    said("more changes");
    rig.ok(0, op::REMOVE | DURABLE, [ROOT_HANDLE, 0, 12, 0], b"small chunks");
    said("the large file removed");

    // Transactions filled with one kind of thing after another, and ended, as
    // in `heap_attack.rs`, but on top of all that is held by now.
    for (s, txn) in held {
        rig.call(s, op::ABORT, [txn, 0, 0, 0], &[]);
    }
    let listed = [5, 20, 50, 110, 240, 255].map(Fill::Listed);
    let written = [500, 1000, 2000, 60_000].map(Fill::Written);
    // On a pull request (`NACRE_SHORT`) the two ends of each: the kinds of
    // very short items take most of the time and hold no more than these.
    let short = std::env::var_os("NACRE_SHORT").is_some_and(|v| !v.is_empty());
    let kinds: Vec<Fill> = listed.into_iter().chain(written).collect();
    let kinds = if short { vec![kinds[2], kinds[5], kinds[6], kinds[9]] } else { kinds };
    for fill in kinds {
        let mut open = Vec::new();
        for s in 0..SESSIONS - 1 {
            for _ in 0..TXNS {
                let (probe, fit) = rig.filled(s, fill, 100_000);
                rig.call(s, op::ABORT, [probe, 0, 0, 0], &[]);
                open.push((s, rig.filled(s, fill, fit).0));
            }
        }
        for (s, txn) in open {
            rig.call(s, op::ABORT, [txn, 0, 0, 0], &[]);
        }
    }
    said("transactions of every kind");

    // Every block a commit stops using is an entry in the pool's own tree,
    // whose changed nodes are held like any other's: many files one after
    // another, and one larger than anything above, of the smallest chunks.
    let zeros = vec![0; BUFFER];
    let chunked = |rig: &mut Rig, name: &str, pieces: u64| {
        let file = rig.create(0, ROOT_HANDLE, 0, name, kind::FILE | 12 << 16);
        for n in 0..pieces {
            rig.ok(0, op::WRITE, [file, 0, n * BUFFER as u64, BUFFER as u64], &zeros);
        }
        file
    };
    for n in 0..600 {
        let file = chunked(&mut rig, &format!("mib{n}"), 16);
        rig.ok(0, op::RELEASE, [file, 0, 0, 0], &[]);
    }
    for n in 0..600 {
        let name = format!("mib{n}");
        rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
    }
    said("600 files of 1 MiB removed");
    let file = chunked(&mut rig, "700 MiB", 700 * 16);
    rig.ok(0, op::TRUNCATE, [file, 0, 0, 0], &[]);
    said("a file of 700 MiB cut to nothing");
    let fs = rig.service.fs().unwrap();
    fs.checkpoint().unwrap();
    let (ever, heap) = budget::ever();
    assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
    // The check is the host tool's, not the service's.
    budget::unbound();
    assert!(fs.check().unwrap().ok());
    said("checked");
}
