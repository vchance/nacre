//! `usbput`'s server (`report/src/put.rs`, docs/design-stick-write.md): any
//! requests of any badge, on a volume with patches. Nothing may panic; nothing
//! is written before a `COMMIT` of a whole file, nor outside the partition;
//! a refusal leaves the stick as it was, with the files before it; and on a
//! volume that was not patched, "saved" is the file, and every other byte in
//! use is as it was.
#![no_main]

#[path = "../../fat/tests/common/mod.rs"]
mod common;
#[path = "../../report/tests/disk/mod.rs"]
mod disk;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use common::{sound, strict, Build, SMALL};
use disk::{disk, part, Stick};
use libfuzzer_sys::fuzz_target;
use nacre_fat::Volume;
use nacre_report::put::Put;
use nacre_stick::server::{facts, Buffer};
use nacre_stick::{op, Status, BUFFER, VERSION};

/// The room `usbput` has for the file here.
const ROOM: usize = 3000;

/// Saves that finished, whole and on a volume with no patch: a run that has
/// none has tested only refusals.
static SAVED: AtomicU64 = AtomicU64::new(0);
/// Those of them that were not the first of their save.
static LATER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct Memory(Rc<RefCell<Vec<u8>>>, Rc<Cell<bool>>);

impl Buffer for Memory {
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()> {
        if self.1.get() {
            return Err(());
        }
        into.copy_from_slice(&self.0.borrow()[..into.len()]);
        Ok(())
    }

    fn copy_out(&mut self, _: &[u8]) -> Result<(), ()> {
        panic!("usbput wrote to the shell's memory");
    }
}

fn volume() -> Vec<u8> {
    let mut b = Build::new(SMALL);
    b.file(2, b"OTHER   TXT", b"somebody's");
    b.file(2, b"NACRE   RPT", b"");
    b.dir(2, b"DIR        ");
    b.finish()
}

const NAMES: [&[u8]; 9] = [b"NEW.BIN", b"a.b", b"C", b"OTHER.TXT", b"DIR", b"../X", b"", b"\xff.TXT", b"NACRE.RPT"];

fuzz_target!(|data: &[u8]| {
    let plain = volume();
    let told = facts(&mut Volume::open(&mut Stick::new(plain.clone())).unwrap()).unwrap().encode().unwrap();
    let (patches, requests) = data.split_at(data.len().min(usize::from(data.first().copied().unwrap_or(0) % 8) * 4 + 1));
    // Behind another partition's 64 blocks.
    let mut before = disk(&[(0x0C, plain.clone())]);
    let mut patched = false;
    for patch in patches.get(1..).unwrap_or_default().chunks_exact(4) {
        let at = 64 * 512 + usize::from(u16::from_le_bytes([patch[0], patch[1]])) % plain.len();
        before[at] = patch[2];
        patched = true;
    }
    let mut stick = Stick::new(before.clone());
    let mut held = vec![0; ROOM];
    let mut put = Put::new(&mut held, 77);
    let memory = Memory(Rc::new(RefCell::new(vec![0; BUFFER])), Rc::default());
    let (mut sent, mut begun, mut sizes, mut at) = (Vec::new(), false, Vec::new(), 0);
    for request in requests.chunks_exact(5) {
        let [who, label, a, b, extra] = [request[0], request[1], request[2], request[3], request[4]];
        let badge = u64::from(who % 16 == 15) * 5000;
        let size = sizes.get(at).map_or(0, |&size| u64::from(size));
        // Mostly what a save goes through, in its order.
        let label = match label % 16 {
            0..=9 if !begun => op::BEGIN,
            0..=9 if (sent.len() as u64) < size => op::PUT,
            0..=9 => op::COMMIT,
            label => u32::from(label) - 1,
        };
        let some = u64::from(u16::from_le_bytes([a, b]));
        let odd = extra % 16 == 15;
        let words = match label {
            op::BEGIN => {
                let count = 1 + usize::from(extra >> 6) % 3;
                let mut list = Vec::new();
                for n in 0..count {
                    let name = NAMES[(usize::from(extra >> 4) + n * if odd { usize::from(a) } else { 1 }) % if odd { 9 } else { 3 }];
                    let size = (some as u32 >> (3 * n)) % 3500;
                    list.extend(size.to_le_bytes());
                    list.push(name.len() as u8);
                    list.extend(name);
                    if !begun {
                        sizes.truncate(n);
                        sizes.push(size);
                    }
                }
                let words = [VERSION, count as u64, list.len() as u64, told.len() as u64];
                list.extend(&told);
                let mut memory = memory.0.borrow_mut();
                memory[..list.len()].copy_from_slice(&list);
                if odd {
                    memory[usize::from(b) % 64] ^= a;
                    // As `usbput` will read it, if it does.
                    if let Some(files) = nacre_stick::decode_files(&memory[..words[2] as usize], words[1]).filter(|_| !begun) {
                        sizes = files.iter().map(|&(_, size)| size).collect();
                    }
                }
                words
            }
            op::PUT => {
                memory.0.borrow_mut()[..ROOM].fill(a);
                [77, if odd { some } else { sent.len() as u64 }, if odd { some } else { (some % 1500).min(size - sent.len() as u64) }, at as u64]
            }
            op::COMMIT => [77, if odd { some } else { size }, at as u64, 0],
            _ => [some, 0, 0, 0],
        };
        memory.1.set(who % 32 == 14);
        let brought = put.takes(badge, label).then(|| memory.clone());
        // A failure at some operation of the stick's.
        if label == op::COMMIT && who % 4 == 3 {
            stick.mem.fail_after = Some(usize::from(a));
        }
        let (status, answer) = put.handle(&mut stick, badge, label, words, brought, || 77);
        memory.1.set(false);
        assert!(stick.wide);
        if badge != 0 {
            assert_eq!((status, answer), (Status::NoGrant, [0; 4]));
        }
        match (status, label) {
            (Status::Ok, op::BEGIN) => begun = true,
            (Status::Ok, op::PUT) => sent.extend_from_slice(&memory.0.borrow()[..words[2] as usize]),
            (Status::Ok, op::COMMIT) => {
                assert_eq!((sent.len() as u64, answer[0]), (size, size));
                if !patched {
                    let after = part(&stick.mem.bytes, 0);
                    assert!(sound(&after).files.values().any(|file| *file == sent));
                    // No file of the name was there, whichever it is.
                    strict(&part(&before, 0), &after, &["NEW.BIN"], "a save");
                    let later = LATER.fetch_add(u64::from(at > 0), Relaxed) + u64::from(at > 0);
                    let saved = SAVED.fetch_add(1, Relaxed) + 1;
                    if saved.is_power_of_two() {
                        eprintln!("stick_put: {saved} saves finished, {later} of them after another, this one of {size} bytes");
                    }
                }
                before.clone_from(&stick.mem.bytes);
                sent.clear();
                at += 1;
                assert_eq!(put.over(77), at == sizes.len());
            }
            (Status::Broken | Status::Mismatch, op::COMMIT) => {}
            _ => assert!(stick.mem.bytes == before, "{status:?} after a change"),
        }
        // Whatever the table says of itself, nothing outside the partition.
        assert!(stick.mem.bytes[..64 * 512] == before[..64 * 512]);
        if status != Status::Ok && badge == 0 && status != Status::Switching {
            assert!(put.over(77));
        }
        if label == op::COMMIT && badge == 0 && (status != Status::Ok || at == sizes.len()) {
            break;
        }
    }
});
