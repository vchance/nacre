//! The stick's server with programs' grants (`stick/`, docs/design-posix.md
//! 8.2): any requests of any badge, on a volume with patches. Nothing may
//! panic; a badge that is no grant's is told nothing but `NoGrant`; there are
//! no more grants than there may be; and on a volume that was not patched, a
//! program gets no byte of what is outside the folder it was handed.
#![no_main]

#[path = "../../fat/tests/common/mod.rs"]
mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use common::{Build, Shape, SMALL};
use libfuzzer_sys::fuzz_target;
use nacre_blk::op as blk;
use nacre_stick::disk::{Disk, Wire};
use nacre_stick::server::{Buffer, Limit, Server, BUFFERS};
use nacre_stick::{op, Status, BUFFER, GRANTS, VERSION};

const INSIDE: &[u8] = b"inside inside";
const OUTSIDE: &[u8] = b"OUTSIDE OUTSIDE";

struct Drive {
    bytes: Rc<Vec<u8>>,
    held: Vec<u8>,
}

impl Wire for Drive {
    fn open(&mut self) -> bool {
        true
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        match label {
            blk::INFO => Some([512, (self.bytes.len() / 512) as u64, BUFFER as u64, 0]),
            blk::READ => {
                let (at, count) = (words[0] as usize * 512, words[1] as usize * 512);
                self.held = self.bytes.get(at..at + count)?.to_vec();
                Some([0; 4])
            }
            _ => panic!("the disk was asked for {label}"),
        }
    }

    fn copy_in(&mut self, into: &mut [u8]) {
        into.copy_from_slice(&self.held[..into.len()]);
    }

    fn unanswered(&mut self) -> bool {
        false
    }
}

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

    fn copy_out(&mut self, from: &[u8]) -> Result<(), ()> {
        if self.1.get() {
            return Err(());
        }
        self.0.borrow_mut()[..from.len()].copy_from_slice(from);
        Ok(())
    }
}

fn volume() -> Vec<u8> {
    let mut b = Build::new(Shape { clusters: 200, ..SMALL });
    let inside = b.dir(2, b"IN         ");
    let out = b.dir(2, b"OUT        ");
    let sub = b.dir(inside, b"SUB        ");
    b.file(inside, b"A       TXT", INSIDE);
    b.file(sub, b"B       TXT", INSIDE);
    b.file(out, b"SECRET  TXT", OUTSIDE);
    b.file(2, b"ROOT    TXT", OUTSIDE);
    b.finish()
}

const PATHS: [&[u8]; 14] = [
    b"", b"A.TXT", b"SUB", b"SUB/B.TXT", b"..", b"../OUT/SECRET.TXT", b"../ROOT.TXT", b".", b"IN", b"OUT", b"IN/SUB", b"ROOT.TXT",
    b"OUT/SECRET.TXT", b"SUB/../A.TXT",
];

fuzz_target!(|data: &[u8]| {
    let (patches, requests) = data.split_at(data.len().min(usize::from(data.first().copied().unwrap_or(0) % 8) * 4 + 1));
    let mut bytes = volume();
    let mut patched = false;
    for patch in patches.get(1..).unwrap_or_default().chunks_exact(4) {
        // In the FAT or the first directories.
        let at = (usize::from(u16::from_le_bytes([patch[0], patch[1]])) * 3) % bytes.len();
        bytes[at] = patch[2];
        patched = true;
    }
    let now = Rc::new(Cell::new(1u64));
    let disk = match Disk::new(Drive { bytes: Rc::new(bytes), held: Vec::new() }) {
        Ok(disk) => RefCell::new(disk),
        Err(_) => return,
    };
    let time = now.clone();
    let clock = move || time.get();
    let limit = Limit::new(&clock);
    let mut server: Server<Disk<Drive>, Memory> = Server::new(&disk, &limit, 77);
    let memories: Vec<Memory> = (0..GRANTS + 1).map(|_| Memory(Rc::new(RefCell::new(vec![0; BUFFER])), Rc::default())).collect();
    // The badges that are grants now: whether each has a folder that was
    // granted as `IN`'s, and which of the memories its program has.
    let mut grants: Vec<(u64, bool, usize)> = Vec::new();
    let mut gone: Vec<u64> = Vec::new();
    let mut numbers = 1000u64;
    for request in requests.chunks_exact(6) {
        let [who, label, path, number, extra, wait] = [request[0], request[1], request[2], request[3], request[4], request[5]];
        now.set(now.get() + u64::from(wait) * 100_000);
        let (badge, memory) = match who % 8 {
            0 | 1 => (0, &memories[0]),
            2..=5 => match grants.get(usize::from(who % 8 - 2)) {
                Some(&(badge, _, memory)) => (badge, &memories[memory]),
                None => (u64::from(who) + 1_000_000_000_000, &memories[1]),
            },
            6 => (gone.last().copied().unwrap_or(u64::MAX), &memories[1]),
            _ => (u64::MAX - u64::from(extra), &memories[1]),
        };
        let label = u32::from(label % 10);
        let path = PATHS[usize::from(path) % PATHS.len()];
        let number = if number % 8 == 0 { 76 } else { 77 };
        let words = match label {
            op::OPEN | op::ATTACH => [if extra % 8 == 0 { u64::from(extra) } else { VERSION }, 0, 0, 0],
            op::LIST => [number, path.len() as u64, u64::from(extra % 4), u64::from(extra / 64)],
            op::FILE => [number, path.len() as u64, u64::from(extra / 64), 0],
            op::READ => [number, u64::from(extra), 64, 0],
            op::GRANT => {
                // Mostly a new number; sometimes one that may be used.
                numbers += 1;
                [number, path.len() as u64 + 2, u64::from(extra % 6), if extra % 16 == 7 { u64::from(extra) } else { numbers }]
            }
            op::UNGRANT => [grants.get(usize::from(extra % 4)).map_or(u64::from(extra), |g| g.0), 0, 0, 0],
            _ => [number, 0, 0, 0],
        };
        {
            let mut held = memory.0.borrow_mut();
            if label == op::GRANT {
                held[..2].copy_from_slice(&(path.len() as u16).to_le_bytes());
                held[2..2 + path.len()].copy_from_slice(path);
            } else {
                held[..path.len()].copy_from_slice(path);
            }
        }
        memory.1.set(extra % 32 == 31);
        let place = server.takes(badge, label);
        assert!(place.is_none_or(|p| p < BUFFERS));
        let (status, answer) = server.handle(badge, label, words, place.map(|_| memory.clone()));
        memory.1.set(false);
        let known = badge == 0 || grants.iter().any(|g| g.0 == badge);
        if !known {
            assert_eq!((status, answer, place), (Status::NoGrant, [0; 4], None));
        }
        if status != Status::Ok {
            continue;
        }
        match (badge, label) {
            (0, op::GRANT) => {
                assert!(answer[0] != 0 && !grants.iter().any(|g| g.0 == answer[0]) && !gone.contains(&answer[0]));
                assert_eq!(answer[0], words[3]);
                let free = (1..=GRANTS).find(|m| grants.iter().all(|g| g.2 != *m)).expect("a memory for each grant");
                grants.push((answer[0], path.eq_ignore_ascii_case(b"IN") || path.eq_ignore_ascii_case(b"IN/SUB"), free));
                assert!(grants.len() <= GRANTS);
            }
            (0, op::UNGRANT) => {
                let i = grants.iter().position(|g| g.0 == words[0]).expect("a grant there was not");
                gone.push(grants.remove(i).0);
            }
            (_, op::READ) if badge != 0 && !patched => {
                let inside = grants.iter().any(|g| g.0 == badge && g.1);
                let got = &memory.0.borrow()[..answer[0] as usize];
                if inside {
                    assert!(INSIDE.windows(got.len().max(1)).any(|w| w == got) || got.is_empty(), "read outside its folder: {got:?}");
                }
            }
            _ => {}
        }
    }
});
