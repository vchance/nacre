//! A program that was handed folders by a derived grant
//! (`docs/filesystem-service.md` 3.1) sends the file service anything: any
//! operation, words and bytes, and opens its sessions again. Between its
//! requests the shell moves or removes what was handed over, takes the grant
//! away, and the pool is opened again. Whatever happens, nothing outside what
//! may be written is changed, nothing outside its folders is read or listed,
//! no grant of the service's is made by it, its answers hold no number that
//! says more than it was given, and nothing panics. The rights of each folder
//! are any. `DERIVE` is also asked of a session that may, with any bytes.
//!
//! Run with `cargo +nightly fuzz run files_grant` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_files::proto::{self, BUFFER, HANDLES, ROOT_HANDLE, kind, op, status};
use nacre_files::service::{Clock, Config, Service};
use nacre_fs::{FaultDevice, FormatOptions, Fs, Retention, Rights, Stamp, WallClock};

/// What only the file outside holds, and the names only it has.
const SECRET: &[u8] = b"kept-apart";
/// Its size: no other file of the start has it, and no program gets there by
/// chance.
const SECRET_SIZE: u64 = 23_117;
const SHELL: u64 = 0x1_0000 | Rights::ALL.0 as u64;
/// What lets a holder change what is below a folder.
const CHANGES: u64 = 0b110_0110;

struct Rig {
    service: Service<FaultDevice>,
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
        let clock = Clock { monotonic: self.now, wall: WallClock::Unconfirmed, stamp, time: Default::default() };
        let reply = self.service.request(slot, label, words, &mut self.buffer, &clock);
        assert!(reply.out <= BUFFER);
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

    fn named(&mut self, slot: usize, label: u32, dir: u64, name: &[u8]) -> (u32, u64) {
        let (status, words, _) = self.call(slot, label, [dir, 0, name.len() as u64, 0], name);
        (status, words[0])
    }

    fn release(&mut self, slot: usize, handle: u64) {
        self.call(slot, op::RELEASE, [handle, 0, 0, 0], &[]);
    }

    /// The names and contents of the folder of `dir` and below, without what
    /// bears a name of `but` and what is below that.
    fn tree(&mut self, slot: usize, dir: u64, but: &[&[u8]], deep: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
        let (status, words, out) = self.call(slot, op::LIST, [dir, 0, 0, 0], &[]);
        assert_eq!(status, status::OK);
        let (mut at, mut all) = (0, Vec::new());
        for _ in 0..words[0] {
            let (what, length) = (u64::from(out[at]), usize::from(out[at + 1]));
            let name = out[at + 2..at + 2 + length].to_vec();
            at += 2 + length;
            if but.contains(&name.as_slice()) {
                continue;
            }
            let (status, found) = self.named(slot, op::LOOKUP, dir, &name);
            assert_eq!(status, status::OK);
            let held = match what {
                kind::FILE => self.call(slot, op::READ, [found, 0, 0, BUFFER as u64], &[]).2,
                _ if deep < 8 => self.tree(slot, found, but, deep + 1).into_iter().flat_map(|(n, c)| [n, c].concat()).collect(),
                _ => Vec::new(),
            };
            self.release(slot, found);
            all.push((name, held));
        }
        all
    }

    /// What no request of the program's may change: all but the folders it was
    /// handed with a right to change them, wherever they are now.
    fn apart(&mut self, shell: usize, rights: [u64; 2]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let but: Vec<&[u8]> = [(&b"in"[..], rights[0]), (b"out", rights[1])].into_iter().filter(|(_, r)| r & CHANGES != 0).map(|(n, _)| n).collect();
        self.tree(shell, ROOT_HANDLE, &but, 0)
    }

    /// The shell moves `in` or `out` below the folder kept apart, or removes
    /// what it can of it.
    fn disturb(&mut self, shell: usize, how: u8) {
        let name: &[u8] = if how & 1 == 0 { b"in" } else { b"out" };
        let (status, secret) = self.named(shell, op::LOOKUP, ROOT_HANDLE, SECRET);
        assert_eq!(status, status::OK);
        if how & 2 == 0 {
            let both = [name, name].concat();
            let lengths = name.len() as u64 | (name.len() as u64) << 32;
            self.call(shell, op::RENAME, [ROOT_HANDLE, 0, secret, lengths], &both);
        } else {
            let (status, dir) = self.named(shell, op::LOOKUP, ROOT_HANDLE, name);
            if status == status::OK {
                for held in [&b"a"[..], b"n"] {
                    self.named(shell, op::REMOVE, dir, held);
                }
                self.release(shell, dir);
                self.named(shell, op::REMOVE, ROOT_HANDLE, name);
            }
        }
        self.release(shell, secret);
    }

    /// A flush fails: the pool is opened again, and what was not written is
    /// gone.
    fn reopen(&mut self, shell: usize) {
        let Some(fs) = self.service.fs() else { return };
        fs.device_mut().fail_flushes_after = Some(0);
        self.call(shell, op::SYNC, [0; 4], &[]);
        if let Some(fs) = self.service.fs() {
            fs.device_mut().fail_flushes_after = None;
        }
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

/// What an answer may say in its words.
fn check(label: u32, asked: [u64; 4], status: u32, answer: [u64; 4], out: &[u8]) {
    if status != status::OK {
        assert_eq!(answer, [0; 4], "a refusal that says more: {label} {status}");
        return;
    }
    let operation = label & proto::OP_MASK;
    let whole_volume =
        [op::INFO, op::VOLUME, op::COMMITS, op::RETAIN, op::VERSIONS, op::OPEN_AT, op::AT_TIME, op::PAST, op::GONE, op::DERIVE, op::UNDERIVE, op::SET_NEVER_PURGE];
    assert!(!whole_volume.contains(&operation), "a program was answered {operation}");
    match operation {
        op::LOOKUP | op::CREATE => assert!(answer[0] >= 1 && answer[0] <= HANDLES as u64, "handle {}", answer[0]),
        op::READ => assert!(answer[0] <= asked[3] && answer[0] == out.len() as u64),
        op::LIST | op::LIST_STAT => assert!(answer[1] == out.len() as u64 && answer[2] <= 1),
        op::STAT => assert!(answer[0] != SECRET_SIZE || asked.contains(&SECRET_SIZE), "the size of what is outside"),
        _ => {}
    }
}

fuzz_target!(|data: &[u8]| {
    let options = FormatOptions { pool: *b"file service pl!", retention: Retention::DEFAULT, ..FormatOptions::default() };
    let fs = Fs::format(FaultDevice::new(1024), options).unwrap();
    let mut rig = Rig { service: Service::new(fs, Config::F3), buffer: vec![0; BUFFER], now: 0 };
    let shell = rig.open(SHELL).unwrap();
    let inside = rig.make(shell, ROOT_HANDLE, b"in", kind::DIR);
    let out = rig.make(shell, ROOT_HANDLE, b"out", kind::DIR);
    let secret = rig.make(shell, ROOT_HANDLE, SECRET, kind::DIR);
    let mut long = SECRET.to_vec();
    long.resize(SECRET_SIZE as usize, 0);
    for (dir, name, content) in [(inside, &b"a"[..], &b"inside"[..]), (secret, SECRET, &long[..])] {
        let file = rig.make(shell, dir, name, kind::FILE);
        assert_eq!(rig.call(shell, op::WRITE, [file, 0, 0, content.len() as u64], content).0, status::OK);
    }
    assert_eq!(rig.call(shell, op::SYNC, [0; 4], &[]).0, status::OK);
    let mut data = data;
    // Any bytes where `DERIVE` is asked for by one that may.
    if let Some((&length, rest)) = data.split_first() {
        let n = usize::from(length).min(rest.len());
        rig.call(shell, op::DERIVE, [0, 0, n as u64, u64::from(length % 3)], &rest[..n]);
        data = &rest[n..];
    }
    let Some((&chosen, rest)) = data.split_first_chunk::<2>() else { return };
    data = rest;
    // Read, look up and list, or anything of what may be given.
    let rights = chosen.map(|c| if c & 0x80 != 0 { proto::GIVEN } else { (u64::from(c) & proto::GIVEN).max(1) });
    let mut asked = Vec::new();
    for (handle, rights) in [(inside, rights[0]), (out, rights[1])] {
        asked.extend_from_slice(&handle.to_le_bytes());
        asked.extend_from_slice(&rights.to_le_bytes());
    }
    let (status, made, _) = rig.call(shell, op::DERIVE, [0, 0, asked.len() as u64, 1], &asked);
    // The bytes above may have filled the table.
    if status != status::OK {
        return;
    }
    let badge = made[0];
    let mut slot = rig.open(badge).unwrap();
    let mut before = rig.apart(shell, rights);
    for _ in 0..64 {
        let Some((&operation, rest)) = data.split_first() else { break };
        data = rest;
        // What others do, between the program's requests.
        if operation >= 0xf0 {
            assert_eq!(before, rig.apart(shell, rights));
            match operation {
                0xff => slot = rig.open(badge).unwrap_or(slot),
                0xfe => assert!(matches!(rig.call(shell, op::UNDERIVE, [badge, 0, 0, 0], &[]).0, status::OK | status::NOT_FOUND)),
                0xfd => rig.reopen(shell),
                how => rig.disturb(shell, how),
            }
            before = rig.apart(shell, rights);
            continue;
        }
        let label = u32::from(operation % 40) | u32::from(operation & 0x80) << 1;
        let (Some(a), Some(b), Some(c), Some(d)) = (words(&mut data), words(&mut data), words(&mut data), words(&mut data)) else { break };
        let n = data.first().map_or(0, |&n| usize::from(n % 24)).min(data.len());
        let input = data[..n].to_vec();
        data = &data[n..];
        let (status, answer, out) = rig.call(slot, label, [a, b, c, d], &input);
        assert!(!out.windows(SECRET.len()).any(|w| w == SECRET) || input.windows(SECRET.len()).any(|w| w == SECRET));
        check(label, [a, b, c, d], status, answer, &out);
    }
    assert_eq!(before, rig.apart(shell, rights));
});
