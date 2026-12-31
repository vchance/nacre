//! Giving up history through the service, within the memory it has
//! (`budget/`): a file in chunks of 4 KiB, every second one written again, and
//! the drive filled, so that commit after commit is given up whose blocks lie
//! apart; then the same file over in the holes, and gone. With `NACRE_LONG`,
//! as the daily run sets it, twice the size.
//!
//! No test harness.

mod budget;

use budget::{Rig, SPARE, said};
use nacre_files::proto::{BUFFER, ROOT_HANDLE, kind, op, status};

/// Writes a new file until the drive is full or it has `most` chunks of
/// 64 KiB, and lets it go. What it took.
fn grow(rig: &mut Rig, name: &str, shift: u64, most: u64) -> u64 {
    let what = kind::FILE | shift << 16;
    let file = rig.create(0, ROOT_HANDLE, 0, name, what);
    let zeros = vec![0; BUFFER];
    let mut n = 0;
    while n < most {
        rig.now += 200_000_000;
        match rig.call(0, op::WRITE, [file, 0, n * BUFFER as u64, BUFFER as u64], &zeros).0 {
            status::OK => n += 1,
            status::LATER => rig.now += 2_000_000_000,
            other => {
                assert_eq!(other, status::NO_SPACE, "{name}, after {n}");
                break;
            }
        }
    }
    rig.ok(0, op::RELEASE, [file, 0, 0, 0], &[]);
    n
}

fn main() {
    let long = std::env::var_os("NACRE_LONG").is_some_and(|v| !v.is_empty());
    let every: u64 = if long { 150_000 } else { 75_000 };
    let drive = budget::drive(every * 5, *b"file history pl!");
    let mut rig = budget::start(drive);

    grow(&mut rig, "x", 12, every / 8);
    let x = rig.ok(0, op::LOOKUP, [ROOT_HANDLE, 0, 1, 0], b"x")[0];
    let zeros = [0; 4096];
    for n in 0..every {
        rig.ok(0, op::WRITE, [x, 0, 2 * n * 4096, 4096], &zeros);
        if n % 512 == 0 {
            rig.now += 1_000_000_000;
        }
    }
    rig.ok(0, op::RELEASE, [x, 0, 0, 0], &[]);
    said("every second chunk written again");
    for n in 0..5 {
        grow(&mut rig, &format!("rest{n}"), 17, u64::MAX);
    }
    said("the drive filled, history given up");
    // The later of them were written into the holes, in smaller chunks: they go
    // again, and leave the holes to what follows.
    for n in 1..5u8 {
        let name = format!("rest{n}");
        rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, name.len() as u64, 0], name.as_bytes());
    }
    let holes = grow(&mut rig, "z", 12, u64::MAX) * 16;
    assert!(holes > every / 4, "{holes}");
    said("a file in the holes");
    rig.ok(0, op::REMOVE, [ROOT_HANDLE, 0, 1, 0], b"z");
    grow(&mut rig, "v", 12, u64::MAX);
    said("removed, and written over");

    let (ever, heap) = budget::ever();
    assert!(ever + SPARE <= heap, "{} KiB of heap were used, of {} KiB", ever >> 10, heap >> 10);
    budget::unbound();
    let fs = rig.service.fs().unwrap();
    fs.checkpoint().unwrap();
    assert!(fs.check().unwrap().ok());
}
