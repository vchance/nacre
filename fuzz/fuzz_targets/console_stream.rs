#![no_main]
//! The console's side of the rings (`console::stream`), with writers that lie:
//! the words hold what the input says, change between any two calls, and the
//! memory goes. Nothing panics, nothing is read outside the ring, what is
//! taken is bounded, and a closing stream ends.

use std::cell::Cell;

use console::stream::{CLOSED, HEAD, IDLE, Lost, RING, Shared, Step, Streams, TAIL};
use libfuzzer_sys::fuzz_target;

#[derive(Default)]
struct Memory {
    words: [Cell<u32>; 4],
    gone: Cell<bool>,
}

impl<'a> Shared for &'a Memory {
    fn load(&self, at: usize) -> Result<u32, Lost> {
        assert!([HEAD, TAIL, IDLE, CLOSED].contains(&at));
        (!self.gone.get())
            .then(|| self.words[at / 64].get())
            .ok_or(Lost)
    }

    fn store(&self, at: usize, value: u32) -> Result<(), Lost> {
        assert!(
            [TAIL, IDLE, CLOSED].contains(&at),
            "the console writes its words only"
        );
        (!self.gone.get())
            .then(|| self.words[at / 64].set(value))
            .ok_or(Lost)
    }

    fn fence(&self) {}

    fn read(&self, at: usize, into: &mut [u8]) -> Result<(), Lost> {
        assert!(at + into.len() <= RING);
        (!self.gone.get()).then(|| into.fill(at as u8)).ok_or(Lost)
    }

    fn write(&self, _: usize, _: &[u8]) -> Result<(), Lost> {
        unreachable!("the console writes no text");
    }
}

#[derive(Debug)]
enum Do {
    Insert { lent: bool },
    Head { of: u8, head: u32 },
    Ahead { of: u8, by: u16 },
    Word { of: u8, word: u8, value: u32 },
    Gone { of: u8 },
    Mark,
    Step { takes: u16 },
    Looked,
    CloseLent,
    DropLent,
    Reap,
}

/// Six bytes a step: what, whose, and a number.
fn step(bytes: &[u8]) -> Do {
    let (what, of) = (bytes[0] % 11, bytes[1]);
    let value = u32::from_le_bytes(bytes[2..6].try_into().unwrap());
    match what {
        0 => Do::Insert { lent: of & 1 != 0 },
        1 => Do::Head { of, head: value },
        2 => Do::Ahead {
            of,
            by: value as u16,
        },
        3 => Do::Word {
            of,
            word: of >> 2,
            value,
        },
        4 => Do::Gone { of },
        5 => Do::Mark,
        6 => Do::Step {
            takes: value as u16,
        },
        7 => Do::Looked,
        8 => Do::CloseLent,
        9 => Do::DropLent,
        _ => Do::Reap,
    }
}

fuzz_target!(|input: &[u8]| {
    let memories: [Memory; 4] = Default::default();
    let mut table: Streams<&Memory, 4> = Streams::new();
    let memory = |of: u8| &memories[usize::from(of) % 4];
    for step in input.chunks_exact(6).map(step) {
        match step {
            Do::Insert { lent } => {
                if let Some(place) = table.free(lent) {
                    memories[place].gone.set(false);
                    memories[place].words[0].set(0);
                    let _ = table.insert(place, &memories[place], lent);
                }
            }
            Do::Head { of, head } => memory(of).words[HEAD / 64].set(head),
            Do::Ahead { of, by } => {
                let m = memory(of);
                m.words[HEAD / 64].set(m.words[TAIL / 64].get().wrapping_add(u32::from(by)));
            }
            Do::Word { of, word, value } => memory(of).words[usize::from(word) % 4].set(value),
            Do::Gone { of } => memory(of).gone.set(true),
            Do::Mark => table.mark(),
            Do::Step { takes } => {
                let mut buffer = [0; 256];
                let mut offered = 0;
                let got = table.step((takes & 1 != 0).then_some(takes & 2 != 0), &mut buffer, &mut |b| {
                    offered = b.len();
                    b.len().min(usize::from(takes))
                });
                if let Step::Took(n) | Step::Blocked(n) = got {
                    assert!(n <= offered && offered <= 256);
                }
            }
            Do::Looked => {
                table.looked();
                let _ = table.is_awake();
            }
            Do::CloseLent => table.close_lent(),
            Do::DropLent => table.drop_lent(),
            Do::Reap => while table.reap().is_some() {},
        }
        assert!(table.pending() <= 4 * RING);
    }
    // Whatever the writers did, taking ends.
    table.mark();
    let mut buffer = [0; 256];
    let mut steps = 0;
    while table.step(None, &mut buffer, &mut |b| b.len()) != Step::Done {
        steps += 1;
        assert!(steps <= 4 * (RING / 256 + 2), "taking does not end");
    }
});
