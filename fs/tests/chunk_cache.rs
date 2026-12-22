//! The one-chunk read cache of the store (`Store::read_chunk`): a file read
//! in pieces smaller than its chunks reads each chunk from the device once,
//! and the cache never answers with bytes that a write, commit, checkpoint,
//! reopening or a change made through the device has replaced.

mod common;

use common::{fresh, options, pattern, with};
use nacre_fs::*;
use proptest::prelude::*;

const CHUNK: usize = 1 << 17;

fn make(fs: &mut Fs<MemDevice>, bytes: &[u8]) -> Handle {
    let root = fs.root();
    with(fs, Durability::Durable, |fs, t| {
        let h = fs.create_file_with(t, &root, "f", 17)?;
        fs.write(t, &h, 0, bytes)?;
        Ok(h)
    })
    .unwrap()
}

#[test]
fn a_sequential_read_reads_each_chunk_once() {
    let mut fs = fresh(4096);
    let data = pattern(7, 4 * CHUNK);
    let h = make(&mut fs, &data);
    // Warm the tree nodes, then count only data reads.
    let _ = fs.read(None, &h, 0, 10).unwrap();
    let mut got = Vec::new();
    let before = fs.device().counts.bytes_read;
    for piece in 0..8 {
        got.extend(fs.read(None, &h, (piece * CHUNK / 2) as u64, CHUNK / 2).unwrap());
    }
    let read = fs.device().counts.bytes_read - before;
    assert_eq!(got, data);
    // Four chunks of 128 KiB once each (the first is already held), plus no more
    // than a few nodes; without the cache this was twice that.
    assert!(read <= (4 * CHUNK + 64 * 1024) as u64, "{read}");
}

#[test]
fn a_write_after_a_read_is_seen() {
    let mut fs = fresh(4096);
    let h = make(&mut fs, &pattern(1, CHUNK));
    assert_eq!(fs.read(None, &h, 0, 100).unwrap(), pattern(1, CHUNK)[..100]);
    with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &h, 10, b"new")).unwrap();
    let mut want = pattern(1, CHUNK);
    want[10..13].copy_from_slice(b"new");
    assert_eq!(fs.read(None, &h, 0, 100).unwrap(), want[..100]);
    fs.checkpoint().unwrap();
    assert_eq!(fs.read(None, &h, 0, CHUNK).unwrap(), want);
}

#[test]
fn a_reopened_pool_does_not_use_the_old_chunk() {
    let mut fs = fresh(4096);
    let h = make(&mut fs, &pattern(2, CHUNK));
    let _ = fs.read(None, &h, 0, 100).unwrap();
    fs.checkpoint().unwrap();
    let device = fs.into_device();
    let mut fs = Fs::open(device, OpenOptions::default()).unwrap();
    let h = fs.lookup(None, &fs.root(), "f").unwrap();
    assert_eq!(fs.read(None, &h, 0, CHUNK).unwrap(), pattern(2, CHUNK));
}

/// A change made through the device (a fault injected after a cached read)
/// is seen by the next read: the cache is dropped by `device_mut`.
#[test]
fn a_fault_injected_through_the_device_is_seen() {
    let mut fs = fresh(4096);
    let data = pattern(9, CHUNK);
    let h = make(&mut fs, &data);
    fs.checkpoint().unwrap();
    assert_eq!(fs.read(None, &h, 0, 100).unwrap(), data[..100]);
    assert_eq!(fs.read(None, &h, 100, 100).unwrap(), data[100..200]);
    let at = fs.device().image().windows(64).position(|w| w == &data[..64]).expect("the chunk is on the device");
    fs.device_mut().image_mut()[at + 5] ^= 0xff;
    assert!(matches!(fs.read(None, &h, 0, 100), Err(Error::Mismatch(_))));
}

#[derive(Clone, Debug)]
enum Act {
    Write { at: usize, len: usize, seed: u64, durable: bool },
    Truncate(usize),
    Read { at: usize, len: usize },
    Checkpoint,
    Reopen,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        3 => (0..3 * CHUNK, 1..CHUNK, any::<u64>(), any::<bool>())
            .prop_map(|(at, len, seed, durable)| Act::Write { at, len, seed, durable }),
        1 => (0..3 * CHUNK).prop_map(Act::Truncate),
        6 => (0..3 * CHUNK, 1..CHUNK).prop_map(|(at, len)| Act::Read { at, len }),
        1 => Just(Act::Checkpoint),
        1 => Just(Act::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]
    #[test]
    fn reads_equal_a_reference_buffer(acts in prop::collection::vec(act(), 1..40)) {
        let mut fs = Fs::format(MemDevice::new(8192), options()).unwrap();
        let mut model: Vec<u8> = Vec::new();
        let mut h = make(&mut fs, &[]);
        for a in acts {
            match a {
                Act::Write { at, len, seed, durable } => {
                    let data = pattern(seed, len);
                    let d = if durable { Durability::Durable } else { Durability::Atomic };
                    with(&mut fs, d, |fs, t| fs.write(t, &h, at as u64, &data)).unwrap();
                    if model.len() < at + len { model.resize(at + len, 0); }
                    model[at..at + len].copy_from_slice(&data);
                }
                Act::Truncate(n) => {
                    with(&mut fs, Durability::Atomic, |fs, t| fs.truncate(t, &h, n as u64)).unwrap();
                    model.resize(n, 0);
                }
                Act::Read { at, len } => {
                    let got = fs.read(None, &h, at as u64, len).unwrap();
                    let end = (at + len).min(model.len());
                    let want = if at >= model.len() { &[][..] } else { &model[at..end] };
                    prop_assert_eq!(&got[..], want);
                }
                Act::Checkpoint => { fs.checkpoint().unwrap(); }
                Act::Reopen => {
                    fs.checkpoint().unwrap();
                    let device = fs.into_device();
                    fs = Fs::open(device, OpenOptions::default()).unwrap();
                    h = fs.lookup(None, &fs.root(), "f").unwrap();
                }
            }
        }
        let all = fs.read(None, &h, 0, model.len().min(1 << 20)).unwrap();
        prop_assert_eq!(&all[..], &model[..all.len()]);
    }
}
