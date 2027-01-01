//! Drives the WASI 0.1 of the WebAssembly runner (`wasm/engine/src/wasi1.rs`) with a guest that is the attacker: a series of calls made
//! of the bytes, against a small service in memory (`start/tests/wasm_fake`), with one folder handed over for writing, one for reading,
//! and a file outside both. It must never panic, and whatever the guest did, nothing outside the folder for writing changed (the folder for
//! reading, the file beside them, the top), and rights given up never came back: not by `fd_fdstat_set_rights` (which never widens), and not
//! by opening again (what is opened has what the folder it was opened through still has, and the right to truncate only if that folder's
//! own rights have it). Pointers, lengths and counts are often the bytes' own, wild.
//!
//! Run with `cargo +nightly fuzz run wasi1` from the repository root.
#![no_main]
extern crate alloc;

#[path = "../../wasm/engine/src/path.rs"]
mod path;
#[path = "../../wasm/engine/src/text.rs"]
mod text;
#[path = "../../wasm/engine/src/tree.rs"]
mod tree;
#[path = "../../wasm/engine/src/volume.rs"]
mod volume;
#[path = "../../wasm/engine/src/wasi1.rs"]
mod wasi1;
#[path = "../../start/tests/wasm_fake/mod.rs"]
mod fake;

use std::collections::BTreeMap;

use fake::{Fake, Node};
use libfuzzer_sys::fuzz_target;
use volume::{Root, Volume};
use wasi1::{Host, Io, Mem};

fn out(_: &[u8]) -> bool {
    true
}
fn input(b: &mut [u8]) -> Option<usize> {
    b.fill(1);
    Some(b.len().min(3))
}
fn now() -> u64 {
    1
}
fn random(b: &mut [u8]) -> bool {
    b.fill(7);
    true
}
fn notice(_: &str) {}

/// The right to set a size by a path: the one that is given up for good.
const SIZE: u64 = 1 << 19;

/// What a descriptor says its rights are: base and inheriting; none if it is not one.
fn rights_of(host: &mut Host, mem: &mut [u8], fd: u32) -> Option<(u64, u64)> {
    host.fd_fdstat_get(&mut Mem(&mut *mem), fd, 400).ok()?;
    Some((u64::from_le_bytes(mem[408..416].try_into().unwrap()), u64::from_le_bytes(mem[416..424].try_into().unwrap())))
}

/// Names that a guest tries, and the bytes that stand for any other.
const NAMES: &[&str] = &[".", "..", "a", "sub", "sub/b", "sub/..", "../secret", "../../x", "/a", "a/", "a/b", "", "x", "y", "sub/c/d", "secret", "in/a", ".nacre"];

struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn byte(&mut self) -> u8 {
        let Some((first, rest)) = self.0.split_first() else { return 0 };
        self.0 = rest;
        *first
    }
    fn word(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
    fn long(&mut self) -> u64 {
        u64::from(self.word()) | u64::from(self.word()) << 32
    }
    fn more(&self) -> bool {
        !self.0.is_empty()
    }
    /// A descriptor: mostly one of the few that are there, sometimes any.
    fn fd(&mut self) -> u32 {
        match self.byte() {
            0..=200 => u32::from(self.byte() % 12),
            _ => self.word(),
        }
    }
    /// Puts a path into the memory and says where.
    fn path(&mut self, mem: &mut [u8]) -> (u32, u32) {
        let at = 4000u32;
        let text: Vec<u8> = match self.byte() {
            0..=160 => NAMES[usize::from(self.byte()) % NAMES.len()].as_bytes().to_vec(),
            _ => {
                let n = usize::from(self.byte() % 40);
                (0..n).map(|_| self.byte()).collect()
            }
        };
        mem[at as usize..at as usize + text.len()].copy_from_slice(&text);
        (at, text.len() as u32)
    }
}

/// Everything in the service that is not below the folder `inside`: the folder itself too (its name and its parent).
fn outside(fake: &Fake, inside: u64) -> BTreeMap<u64, Node> {
    let s = fake.0.lock().unwrap();
    let below = |id: u64| {
        let mut up = s.nodes.get(&id).map_or(0, |n| n.parent);
        for _ in 0..1000 {
            if up == inside {
                return true;
            }
            match s.nodes.get(&up) {
                Some(n) => up = n.parent,
                None => return false,
            }
        }
        false
    };
    s.nodes.iter().filter(|(id, _)| !below(**id)).map(|(id, n)| (*id, n.clone())).collect()
}

fuzz_target!(|data: &[u8]| {
    let mut fake = Fake::new();
    let writing = fake.create(1, "in", true).unwrap();
    let reading = fake.create(1, "ro", true).unwrap();
    let mut kept = 0;
    for (dir, name, folder) in [(1, "secret", false), (writing, "a", false), (writing, "sub", true), (reading, "r", false), (writing, ".nacre", false)] {
        let h = fake.create(dir, name, folder).unwrap();
        if !folder {
            fake.write(h, 0, b"hello").unwrap();
        }
        if name == ".nacre" {
            kept = h;
        }
    }
    let kept_node = fake.0.lock().unwrap().nodes.get(&kept).cloned();
    let before = outside(&fake, writing);
    let roots = vec![Root { name: "/in".into(), handle: writing, write: true }, Root { name: "/ro".into(), handle: reading, write: false }];
    let io = Io { name: "f".into(), args: vec!["f".into()], env: Vec::new(), out, err: out, input, now, random, notice };
    let Ok(mut host) = Host::new(Box::new(fake.clone()), roots, io) else { return };
    let mut mem = vec![0u8; 65536];
    let mut c = Cursor(data);
    for _ in 0..300 {
        if !c.more() {
            break;
        }
        let m = &mut Mem(&mut mem);
        // Not a byte of the guest's own memory is looked at: only what the calls do.
        let wild = c.byte() & 7 == 0;
        let _ = match c.byte() % 28 {
            0 => {
                let (fd, p) = (c.fd(), c.path(m.0));
                let (oflags, fdflags, rights_base) = (u32::from(c.byte() & 15), u32::from(c.byte() & 31), c.long());
                let parent = rights_of(&mut host, m.0, fd);
                let said = host.path_open(m, fd, p, (oflags, fdflags), rights_base, if wild { c.word() } else { 100 });
                if said.is_ok() && !wild {
                    let new = u32::from_le_bytes(m.0[100..104].try_into().unwrap());
                    if let (Some((pb, pi)), Some((nb, ni))) = (parent, rights_of(&mut host, m.0, new)) {
                        // What is opened has no more than the folder lets below it, and the right to truncate only if the folder itself has it.
                        assert!(nb & !pi == 0 && ni & !pi == 0, "opened with more than the folder lets below it");
                        assert!(pb & SIZE != 0 || (nb | ni) & SIZE == 0, "the right to truncate came back by opening again");
                    }
                }
                said
            }
            1 => {
                let (fd, at) = (c.fd(), if c.byte() & 1 == 0 { None } else { Some(c.long()) });
                m.0[200..204].copy_from_slice(&1000u32.to_le_bytes());
                m.0[204..208].copy_from_slice(&u32::from(c.byte()).to_le_bytes());
                if wild {
                    let (iovs, count, out) = (c.word(), c.word(), c.word());
                    host.fd_read(m, fd, iovs, count, out, at)
                } else {
                    host.fd_read(m, fd, 200, 1, 300, at)
                }
            }
            2 => {
                let (fd, at) = (c.fd(), if c.byte() & 1 == 0 { None } else { Some(c.long()) });
                let n = usize::from(c.byte());
                for i in 0..n {
                    m.0[1000 + i] = c.byte();
                }
                m.0[200..204].copy_from_slice(&1000u32.to_le_bytes());
                m.0[204..208].copy_from_slice(&(n as u32).to_le_bytes());
                if wild {
                    let (iovs, count, out) = (c.word(), c.word(), c.word());
                    host.fd_write(m, fd, iovs, count, out, at)
                } else {
                    host.fd_write(m, fd, 200, 1, 300, at)
                }
            }
            3 => {
                let (fd, offset, whence) = (c.fd(), c.long() as i64, c.byte() % 4);
                host.fd_seek(m, fd, offset, whence, 300)
            }
            4 => host.fd_tell(m, c.fd(), 300),
            5 => {
                let (fd, len, cookie) = (c.fd(), u32::from(c.byte()) * 4, c.long() % 4096);
                if wild {
                    let (buf, len, used) = (c.word(), c.word(), c.word());
                    host.fd_readdir(m, fd, buf, len, cookie, used)
                } else {
                    host.fd_readdir(m, fd, 1000, len, cookie, 300)
                }
            }
            6 => host.fd_close(c.fd()),
            7 => {
                let (from, to) = (c.fd(), c.fd());
                host.fd_renumber(from, to)
            }
            8 => {
                let fd = c.fd();
                host.fd_fdstat_get(m, fd, 400)
            }
            9 => {
                // Rights that are given up never come back: what it says afterwards is within what it said before.
                let fd = c.fd();
                let (base, inherit) = (c.long(), c.long());
                let had = rights_of(&mut host, m.0, fd);
                let said = host.fd_fdstat_set_rights(fd, base, inherit);
                let now = rights_of(&mut host, m.0, fd);
                if let (Some((b, i)), Some((nb, ni))) = (had, now) {
                    assert!(nb & !b == 0 && ni & !i == 0, "rights widened: {b:#x} {i:#x} -> {nb:#x} {ni:#x}");
                    if said.is_ok() {
                        assert!(nb == base && ni == inherit);
                    }
                }
                said
            }
            10 => host.fd_fdstat_set_flags(c.fd(), u32::from(c.byte())),
            11 => {
                let (fd, size) = (c.fd(), c.long() % 100_000);
                host.fd_filestat_set_size(fd, size)
            }
            12 => {
                let fd = c.fd();
                host.fd_filestat_get(m, fd, 400)
            }
            13 => {
                let (fd, p) = (c.fd(), c.path(m.0));
                host.path_filestat_get(m, fd, 0, p, 400)
            }
            14 => {
                let (fd, p) = (c.fd(), c.path(m.0));
                host.path_create_directory(m, fd, p)
            }
            15 => {
                let (fd, p) = (c.fd(), c.path(m.0));
                host.path_remove_directory(m, fd, p)
            }
            16 => {
                let (fd, p) = (c.fd(), c.path(m.0));
                host.path_unlink_file(m, fd, p)
            }
            17 => {
                // Two paths, one after the other in the memory.
                let (from, old) = (c.fd(), c.path(m.0));
                let text = m.0[4000..4000 + old.1 as usize].to_vec();
                m.0[4500..4500 + text.len()].copy_from_slice(&text);
                let (to, new) = (c.fd(), c.path(m.0));
                host.path_rename(m, from, (4500, old.1), to, new)
            }
            18 => {
                let (fd, len) = (c.fd(), u32::from(c.byte()));
                host.fd_prestat_dir_name(m, fd, 1000, len)
            }
            19 => host.fd_allocate(c.fd(), c.long() % 100_000, c.long() % 100_000),
            20 => host.fd_prestat_get(m, c.fd(), 400),
            21 => host.fd_filestat_set_times(c.fd(), c.word()),
            22 => {
                // A subscription of the bytes' own (48 bytes each), and the wait that may follow.
                for i in 0..96 {
                    m.0[2000 + i] = c.byte();
                }
                let count = if wild { c.word() % 200 } else { u32::from(c.byte() % 3) };
                let said = host.poll_oneoff(m, 2000, 3000, count, 400).map(|_| ());
                if host.sleeping() {
                    let _ = host.poll_resume(m);
                }
                said
            }
            23 => {
                let (a, b) = if wild { (c.word(), c.word()) } else { (1000, 1200) };
                let said = host.args_get(m, a, b);
                let _ = host.args_sizes_get(m, a, b);
                said
            }
            24 => {
                let (a, b) = if wild { (c.word(), c.word()) } else { (1000, 1200) };
                let said = host.environ_get(m, a, b);
                let _ = host.environ_sizes_get(m, a, b);
                said
            }
            25 => {
                let (buf, len) = if wild { (c.word(), c.word()) } else { (1000, u32::from(c.byte())) };
                host.random_get(m, buf, len)
            }
            26 => {
                let fd = c.fd();
                let _ = host.fd_sync(fd);
                host.fd_advise(fd, u32::from(c.byte() % 8))
            }
            _ => host.fd_datasync(c.fd()),
        };
    }
    // Nothing outside the folder handed over for writing was touched.
    assert!(outside(&fake, writing) == before, "a change outside the folder handed over for writing");
    assert!(fake.0.lock().unwrap().nodes.get(&kept) == kept_node.as_ref(), "a change of the file `.nacre` in the folder handed over for writing");
});
