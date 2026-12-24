//! Reading a file in order asks for its next chunks in the same request
//! (stage S4d, `docs/design-storage-perf.md` section 10): fewer requests, no
//! byte read twice, and nothing that goes wrong with a chunk nobody asked for
//! is the reader's problem.

mod common;

use common::{options, pattern, with};
use nacre_fs::*;
use proptest::prelude::*;

const CHUNK: usize = 1 << 17;
/// Bytes of a block.
const BLOCK: usize = 4096;
const HALF: usize = CHUNK / 2;

/// Records every request for more than a tree node, and fails the ones that
/// touch `bad`.
struct Watched {
    inner: MemDevice,
    /// The extents of each request, in bytes.
    calls: Vec<Vec<usize>>,
    bad: Option<(u64, DeviceError)>,
    /// Requests failed for it.
    failed: usize,
}

impl Watched {
    fn check(&mut self, block: u64, length: usize) -> Result<(), DeviceError> {
        match self.bad {
            Some((bad, error)) if (block..block + (length / BLOCK) as u64).contains(&bad) => {
                self.failed += 1;
                Err(error)
            }
            _ => Ok(()),
        }
    }
    fn note(&mut self, extents: Vec<usize>) {
        if extents.iter().any(|&n| n > 16 << 10) {
            self.calls.push(extents);
        }
    }
}

impl BlockDevice for Watched {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.note(vec![buffer.len()]);
        self.check(block, buffer.len())?;
        self.inner.read(block, buffer)
    }
    fn write(&mut self, block: u64, data: &[u8], fua: bool) -> Result<(), DeviceError> {
        self.inner.write(block, data, fua)
    }
    fn read_many(&mut self, extents: &mut [(u64, &mut [u8])]) -> Result<(), DeviceError> {
        self.note(extents.iter().map(|(_, b)| b.len()).collect());
        for (block, buffer) in extents {
            self.check(*block, buffer.len())?;
            self.inner.read(*block, buffer)?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        self.inner.flush()
    }
}

fn pool(version: u32) -> Fs<Watched> {
    let device = Watched { inner: MemDevice::new(8192), calls: Vec::new(), bad: None, failed: 0 };
    Fs::format(device, FormatOptions { version, ..options() }).unwrap()
}

fn file(fs: &mut Fs<Watched>, name: &str, bytes: &[u8]) -> Handle {
    let root = fs.root();
    let h = with(fs, Durability::Durable, |fs, t| {
        let h = fs.create_file_with(t, &root, name, 17)?;
        fs.write(t, &h, 0, bytes)?;
        Ok(h)
    })
    .unwrap();
    fs.checkpoint().unwrap();
    fs.device_mut().calls.clear();
    h
}

/// The block the chunk of `data` at `chunk` is stored at.
fn stored_at(fs: &Fs<Watched>, data: &[u8], chunk: usize) -> u64 {
    let part = &data[chunk * CHUNK..chunk * CHUNK + BLOCK];
    fs.device().inner.image().chunks(BLOCK).position(|b| b == part).unwrap() as u64
}

fn read(fs: &mut Fs<Watched>, h: &Handle, at: usize) -> Result<Vec<u8>, Error> {
    fs.read(None, h, at as u64, HALF)
}

#[test]
fn a_file_read_in_order_takes_fewer_requests_and_no_byte_twice() {
    for version in [1, 2] {
        let mut fs = pool(version);
        // Sixteen chunks and a short one.
        let data = pattern(3, 16 * CHUNK + 50_000);
        let h = file(&mut fs, "f", &data);
        let mut got = Vec::new();
        while got.len() < data.len() {
            got.extend(read(&mut fs, &h, got.len()).unwrap());
        }
        assert!(got == data);
        let calls = &fs.device().calls;
        // Two alone, then one ahead, then three at a time.
        assert_eq!(calls.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 2, 3, 3, 3, 3, 1], "version {version}");
        assert_eq!(calls.iter().flatten().sum::<usize>(), 16 * CHUNK + 13 * BLOCK, "whole blocks, once each");
    }
}

/// What one request reads is asked for together from the start.
#[test]
fn a_request_over_several_chunks_is_one_call() {
    for version in [1, 2] {
        let mut fs = pool(version);
        let data = pattern(4, 6 * CHUNK);
        let h = file(&mut fs, "f", &data);
        assert!(fs.read(None, &h, (2 * CHUNK) as u64, 3 * CHUNK).unwrap() == data[2 * CHUNK..5 * CHUNK]);
        assert_eq!(fs.device().calls, [vec![CHUNK; 3]], "version {version}");
    }
}

#[test]
fn reads_out_of_order_read_nothing_more() {
    for version in [1, 2] {
        let mut fs = pool(version);
        let data = pattern(5, 12 * CHUNK);
        let h = file(&mut fs, "f", &data);
        let order = [7, 2, 9, 0, 5, 11, 3, 8, 1, 10, 6, 4];
        for c in order {
            assert!(read(&mut fs, &h, c * CHUNK).unwrap() == data[c * CHUNK..c * CHUNK + HALF]);
        }
        assert_eq!(fs.device().calls, vec![vec![CHUNK]; order.len()], "version {version}");
    }
}

/// Two files read in turns are both read ahead; with three nothing is, so
/// nothing is read and thrown away.
#[test]
fn files_read_in_turns_waste_nothing() {
    for version in [1, 2] {
        for readers in [2, 3] {
            let mut fs = pool(version);
            let data: Vec<Vec<u8>> = (0..readers).map(|n| pattern(10 + n, 7 * CHUNK)).collect();
            let files: Vec<Handle> = data.iter().enumerate().map(|(n, d)| file(&mut fs, &format!("f{n}"), d)).collect();
            for c in 0..7 {
                for (h, d) in files.iter().zip(&data) {
                    assert!(read(&mut fs, h, c * CHUNK).unwrap() == d[c * CHUNK..c * CHUNK + HALF]);
                }
            }
            let calls = &fs.device().calls;
            assert_eq!(calls.iter().flatten().count(), 7 * readers as usize, "a chunk once: {calls:?}");
            assert_eq!(calls.len(), if readers == 2 { 2 * 4 } else { 3 * 7 }, "version {version}: {calls:?}");
        }
    }
}

/// A chunk ahead that cannot be read, or is not what its pointer says, is the
/// error of the read that asks for it.
#[test]
fn a_bad_chunk_ahead_does_not_fail_the_read_before_it() {
    for version in [1, 2] {
        for damaged in [false, true] {
            let mut fs = pool(version);
            let data = pattern(6, 6 * CHUNK);
            let h = file(&mut fs, "f", &data);
            let at = stored_at(&fs, &data, 3);
            if damaged {
                fs.device_mut().inner.image_mut()[at as usize * BLOCK + 9] ^= 1;
            } else {
                fs.device_mut().bad = Some((at, DeviceError::Medium(at)));
            }
            for c in 0..3 {
                assert!(read(&mut fs, &h, c * CHUNK).unwrap() == data[c * CHUNK..c * CHUNK + HALF], "chunk {c}");
            }
            let got = read(&mut fs, &h, 3 * CHUNK);
            if damaged {
                assert!(matches!(got, Err(Error::Mismatch(_))), "{got:?}");
            } else {
                assert!(matches!(got, Err(Error::Device(DeviceError::Medium(b))) if b == at), "{got:?}");
            }
            assert!(read(&mut fs, &h, 4 * CHUNK).unwrap() == data[4 * CHUNK..4 * CHUNK + HALF]);
        }
    }
}

/// A request that took as long as one may is not followed by another.
#[test]
fn a_timeout_is_answered_after_one_request() {
    for version in [1, 2] {
        let mut fs = pool(version);
        let data = pattern(7, 6 * CHUNK);
        let h = file(&mut fs, "f", &data);
        let at = stored_at(&fs, &data, 3);
        read(&mut fs, &h, 0).unwrap();
        read(&mut fs, &h, CHUNK).unwrap();
        fs.device_mut().bad = Some((at, DeviceError::Timeout));
        fs.device_mut().calls.clear();
        let got = read(&mut fs, &h, 2 * CHUNK);
        assert!(matches!(got, Err(Error::Device(DeviceError::Timeout))), "{got:?}");
        assert_eq!(fs.device().calls.len(), 1);
        // Asked again, it is read without the one that does not answer.
        assert!(read(&mut fs, &h, 2 * CHUNK).unwrap() == data[2 * CHUNK..2 * CHUNK + HALF]);
    }
}

/// Bytes and requests of reading `bytes` of a file in pieces, with a durable
/// write to another file after every `every`th. A write drops what is kept.
fn beside_a_writer(version: u32, shift: u8, bytes: usize, piece: usize, every: usize) -> (usize, usize) {
    let mut fs = pool(version);
    let root = fs.root();
    let data = pattern(8, bytes);
    let h = with(&mut fs, Durability::Durable, |fs, t| {
        let h = fs.create_file_with(t, &root, "f", shift)?;
        fs.write(t, &h, 0, &data)?;
        Ok(h)
    })
    .unwrap();
    let other = file(&mut fs, "other", b"0");
    let (mut read, mut calls) = (0, 0);
    for (n, want) in data.chunks(piece).enumerate() {
        // Not cleared: `device_mut` drops what is kept, as a write does.
        let before = fs.device().calls.len();
        assert!(fs.read(None, &h, (n * piece) as u64, piece).unwrap() == want);
        read += fs.device().calls[before..].iter().flatten().sum::<usize>();
        calls += fs.device().calls.len() - before;
        if (n + 1) % every == 0 {
            with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &other, 0, &[n as u8])).unwrap();
        }
    }
    (read, calls)
}

/// Chunks read ahead and lost to a write each time are soon hardly read ahead:
/// little more is read than without readahead, and in no more requests.
#[test]
fn a_reader_beside_a_writer_wastes_little() {
    const TOTAL: usize = 8 << 20;
    for version in [1, 2] {
        // (chunk, piece, a write after so many reads, bytes read without readahead)
        for (shift, piece, every, least) in [
            (17, CHUNK, 1, TOTAL),
            // Each chunk is read twice: the write comes in its middle.
            (17, HALF, 1, 2 * TOTAL),
            (17, HALF, 2, TOTAL),
            (15, HALF, 1, TOTAL),
            (15, 1 << 15, 1, TOTAL),
        ] {
            let (read, calls) = beside_a_writer(version, shift, TOTAL, piece, every);
            let what = format!("version {version}, chunk {}, piece {piece}: {read} for {least}", 1 << shift);
            assert!(read >= least && read <= least + least / 5, "{what}");
            assert!(calls <= least / piece.min(1 << shift), "{what}, {calls} calls");
        }
    }
}

/// Three files in turns, two chunks a turn, and one file read at two commits
/// side by side: more is read ahead for none, or next to none.
#[test]
fn readers_that_take_each_others_place_waste_little() {
    for version in [1, 2] {
        let mut fs = pool(version);
        let data = pattern(9, 8 * CHUNK);
        let files: Vec<Handle> = (0..3).map(|n| file(&mut fs, &format!("f{n}"), &data)).collect();
        for turn in 0..4 {
            for h in &files {
                for half in 0..4 {
                    let at = turn * 2 * CHUNK + half * HALF;
                    assert!(read(&mut fs, h, at).unwrap() == data[at..at + HALF]);
                }
            }
        }
        assert_eq!(fs.device().calls.iter().flatten().sum::<usize>(), 3 * data.len(), "version {version}");

        let root = fs.root();
        let then = fs.info().sequence;
        let old = fs.open_at(&root, then).and_then(|root| fs.lookup(None, &root, "f0")).unwrap();
        let new = pattern(10, data.len());
        with(&mut fs, Durability::Durable, |fs, t| fs.write(t, &files[0], 0, &new)).unwrap();
        fs.checkpoint().unwrap();
        fs.device_mut().calls.clear();
        for at in (0..data.len()).step_by(HALF) {
            assert!(read(&mut fs, &files[0], at).unwrap() == new[at..at + HALF]);
            assert!(read(&mut fs, &old, at).unwrap() == data[at..at + HALF]);
        }
        // Each half of each chunk of both, as before readahead, and a little.
        let read = fs.device().calls.iter().flatten().sum::<usize>();
        assert!(read <= 4 * data.len() + 4 * CHUNK, "version {version}: {read}");
    }
}

/// A chunk that does not read is not asked for with every chunk before it.
#[test]
fn a_bad_chunk_ahead_is_tried_once() {
    const SMALL: usize = 1 << 15;
    for version in [1, 2] {
        let mut fs = pool(version);
        let root = fs.root();
        let data = pattern(11, 40 * SMALL);
        let h = with(&mut fs, Durability::Durable, |fs, t| {
            let h = fs.create_file_with(t, &root, "f", 15)?;
            fs.write(t, &h, 0, &data)?;
            Ok(h)
        })
        .unwrap();
        fs.checkpoint().unwrap();
        let bad = &data[24 * SMALL..24 * SMALL + BLOCK];
        let at = fs.device().inner.image().chunks(BLOCK).position(|b| b == bad).unwrap() as u64;
        fs.device_mut().calls.clear();
        fs.device_mut().bad = Some((at, DeviceError::Medium(at)));
        for c in 0..24 {
            assert!(fs.read(None, &h, (c * SMALL) as u64, SMALL).unwrap() == data[c * SMALL..(c + 1) * SMALL], "chunk {c}");
        }
        assert_eq!(fs.device().failed, 1, "version {version}");
    }
}

#[derive(Clone, Debug)]
enum Act {
    Write { at: usize, len: usize, seed: u64, durable: bool },
    Truncate(usize),
    /// Some pieces in a row.
    Scan { at: usize, pieces: usize, len: usize },
    Checkpoint,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        3 => (0..7 * CHUNK, 1..2 * CHUNK, any::<u64>(), any::<bool>())
            .prop_map(|(at, len, seed, durable)| Act::Write { at, len, seed, durable }),
        1 => (0..8 * CHUNK).prop_map(Act::Truncate),
        6 => (0..7 * CHUNK, 1..10usize, 1..CHUNK).prop_map(|(at, pieces, len)| Act::Scan { at, pieces, len }),
        1 => Just(Act::Checkpoint),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
    /// The head, and a version kept from before the changes, read in order
    /// between writes: always what a plain buffer holds.
    #[test]
    fn scans_equal_a_reference_buffer(version in 1u32..3, acts in prop::collection::vec(act(), 1..25)) {
        let mut fs = pool(version);
        let mut model = pattern(1, 6 * CHUNK);
        let past = model.clone();
        let h = file(&mut fs, "f", &model);
        let then = fs.info().sequence;
        let root = fs.root();
        let old = fs.open_at(&root, then).and_then(|root| fs.lookup(None, &root, "f"));
        prop_assert!(old.is_ok(), "{:?}", old);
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
                Act::Scan { at, pieces, len } => {
                    for p in 0..pieces {
                        let at = at + p * len;
                        for (h, want) in [(Some(&h), &model), (old.as_ref().ok(), &past)] {
                            let Some(h) = h else { continue };
                            let got = fs.read(None, h, at as u64, len).unwrap();
                            let end = (at + len).min(want.len());
                            prop_assert!(got[..] == want[at.min(end)..end], "at {} of {}", at, want.len());
                        }
                    }
                }
                Act::Checkpoint => { fs.checkpoint().unwrap(); }
            }
        }
    }
}
