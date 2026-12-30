//! A program that was handed folders by a derived grant
//! (`docs/filesystem-service.md` 3.1) sends the file service anything: any
//! operation, words and bytes, and opens its sessions again. Whatever it
//! sends, nothing outside its folders is read, listed or changed, no grant of
//! the service's is made by it, and nothing panics. `DERIVE` is also asked of
//! a session that may, with any bytes.
//!
//! Run with `cargo +nightly fuzz run files_grant` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_files::proto::{self, BUFFER, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{FormatOptions, Fs, MemDevice, Retention, Rights, Stamp, WallClock};

/// What only the files outside hold, and the names only they have.
const SECRET: &[u8] = b"kept-apart";
const SHELL: u64 = 0x1_0000 | Rights::ALL.0 as u64;

struct Rig {
    service: Service<MemDevice>,
    buffer: Vec<u8>,
    now: u64,
}

impl Rig {
    fn call(&mut self, slot: usize, label: u32, words: [u64; 4], input: &[u8]) -> (u32, [u64; 4], Vec<u8>) {
        self.now += 1_000_000;
        self.buffer.fill(0);
        let n = input.len().min(BUFFER);
        self.buffer[..n].copy_from_slice(&input[..n]);
        let stamp = Stamp { boot: [7; 16], monotonic: self.now, wall: None };
        let clock = Clock { monotonic: self.now, wall: WallClock::Unconfirmed, stamp };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        (reply.status, reply.words, self.buffer[..reply.out].to_vec())
    }

    fn open(&mut self, grant: u64) -> Option<usize> {
        self.service.open(grant, proto::VERSION, self.now).ok().map(|o| o.slot)
    }

    fn make(&mut self, slot: usize, dir: u64, name: &[u8], what: u64) -> u64 {
        let (status, words, _) = self.call(slot, op::CREATE, [dir, 0, name.len() as u64, what], name);
        assert_eq!(status, status::OK);
        words[0]
    }

    /// The names and contents of the folder of `dir` and below.
    fn tree(&mut self, slot: usize, dir: u64) -> Vec<(Vec<u8>, Vec<u8>)> {
        let (status, words, out) = self.call(slot, op::LIST, [dir, 0, 0, 0], &[]);
        assert_eq!(status, status::OK);
        let (mut at, mut all) = (0, Vec::new());
        for _ in 0..words[0] {
            let (what, length) = (u64::from(out[at]), usize::from(out[at + 1]));
            let name = out[at + 2..at + 2 + length].to_vec();
            at += 2 + length;
            let (status, words, _) = self.call(slot, op::LOOKUP, [dir, 0, length as u64, 0], &name);
            assert_eq!(status, status::OK);
            let held = match what {
                kind::FILE => self.call(slot, op::READ, [words[0], 0, 0, BUFFER as u64], &[]).2,
                _ => self.tree(slot, words[0]).into_iter().flat_map(|(n, c)| [n, c].concat()).collect(),
            };
            self.call(slot, op::RELEASE, [words[0], 0, 0, 0], &[]);
            all.push((name, held));
        }
        all
    }
}

fn words(data: &mut &[u8]) -> Option<u64> {
    let (&first, rest) = data.split_first()?;
    *data = rest;
    // Mostly small: handles, lengths, offsets and kinds.
    Some(match first {
        0..=200 => u64::from(first % 48),
        201..=230 => u64::from(first - 200) << 32 | 1,
        231..=240 => 1 << 16,
        _ => {
            let (word, rest) = data.split_first_chunk::<8>()?;
            *data = rest;
            u64::from_le_bytes(*word)
        }
    })
}

fuzz_target!(|data: &[u8]| {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(MemDevice::new(512), options).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 0 };
    let shell = rig.open(SHELL).unwrap();
    let inside = rig.make(shell, ROOT_HANDLE, b"in", kind::DIR);
    let out = rig.make(shell, ROOT_HANDLE, b"out", kind::DIR);
    let secret = rig.make(shell, ROOT_HANDLE, SECRET, kind::DIR);
    for (dir, name, content) in [(inside, &b"a"[..], &b"inside"[..]), (secret, SECRET, SECRET)] {
        let file = rig.make(shell, dir, name, kind::FILE);
        assert_eq!(rig.call(shell, op::WRITE, [file, 0, 0, content.len() as u64], content).0, status::OK);
    }
    let mut data = data;
    // Any bytes where `DERIVE` is asked for by one that may.
    if let Some((&length, rest)) = data.split_first() {
        let n = usize::from(length).min(rest.len());
        rig.call(shell, op::DERIVE, [0, 0, n as u64, u64::from(length % 3)], &rest[..n]);
        data = &rest[n..];
    }
    let mut asked = Vec::new();
    for (handle, rights) in [(inside, 0b1_1001u64), (out, proto::GIVEN)] {
        asked.extend_from_slice(&handle.to_le_bytes());
        asked.extend_from_slice(&rights.to_le_bytes());
    }
    let (status, made, _) = rig.call(shell, op::DERIVE, [0, 0, asked.len() as u64, 1], &asked);
    // The bytes above may have filled the table.
    if status != status::OK {
        return;
    }
    let badge = made[0];
    let program = rig.open(badge).unwrap();
    let apart = |rig: &mut Rig| {
        let top: Vec<_> = rig.tree(shell, ROOT_HANDLE).into_iter().filter(|(name, _)| name != b"out").collect();
        top
    };
    let before = apart(&mut rig);
    let mut slot = program;
    for _ in 0..64 {
        let Some((&operation, rest)) = data.split_first() else { break };
        data = rest;
        if operation == 0xff {
            slot = rig.open(badge).unwrap();
            continue;
        }
        let label = u32::from(operation % 40) | u32::from(operation & 0x80) << 1;
        let (Some(a), Some(b), Some(c), Some(d)) = (words(&mut data), words(&mut data), words(&mut data), words(&mut data)) else { break };
        let n = data.first().map_or(0, |&n| usize::from(n % 24)).min(data.len());
        let input = data[..n].to_vec();
        data = &data[n..];
        let (status, answer, out) = rig.call(slot, label, [a, b, c, d], &input);
        assert!(!out.windows(SECRET.len()).any(|w| w == SECRET) || input.windows(SECRET.len()).any(|w| w == SECRET));
        assert!(!(status == status::OK && label == op::DERIVE), "a program made a grant: {answer:?}");
    }
    // Only what is below `out` has changed: it was given to be written.
    let after = apart(&mut rig);
    assert_eq!(before, after);
});
