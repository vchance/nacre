//! A hostile stick behind the bulk-only transport (`docs/design-usb.md`,
//! stage U5): every answer, every length and every failure of the pipe comes
//! from the input. Mostly it keeps to the protocol, so that the start and the
//! reads and writes are reached.
//!
//! Nothing may panic, and no call may outlast its budget. A read that succeeds
//! holds only bytes the device sent in this call, one that fails holds zeros,
//! and a write that succeeds was taken whole. After the disk has ended nothing
//! is sent.
//!
//! Run with `cargo +nightly fuzz run usbstor_answers` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nacre_usbstor::{CALL_BUDGET_NS, Dir, Disk, Error, Pipe, PipeError};

/// The byte every block read holds.
const DATA: u8 = 0x11;

struct Stick<'a> {
    input: &'a [u8],
    at: usize,
    clock: u64,
    /// Operation code, tag and length of the command in hand.
    op: u8,
    tag: [u8; 4],
    length: u32,
    /// The data stage is still to come.
    data: bool,
    moved: u32,
    requests: u64,
}

impl Stick<'_> {
    /// The next byte of the input, 0 when it has run out: the honest choice.
    fn byte(&mut self) -> u8 {
        let b = self.input.get(self.at).copied().unwrap_or(0);
        self.at += 1;
        b
    }

    fn fill(&mut self, out: &mut [u8]) {
        for o in out {
            *o = self.byte();
        }
    }

    fn step(&mut self, timeout: u64) -> Result<(), PipeError> {
        assert!(timeout > 0);
        self.requests += 1;
        let choice = self.byte();
        // A transfer takes at most its time limit, and one that times out all of it.
        let slow = if choice & 0x80 == 0 {
            0
        } else {
            u64::from(self.byte()) * 100_000_000
        };
        self.clock += if choice & 0x7f == 2 {
            timeout
        } else {
            slow.clamp(1, timeout)
        };
        match choice & 0x7f {
            1 => Err(PipeError::Stall {
                moved: usize::from(self.byte()) * 9,
            }),
            2 => Err(PipeError::Timeout),
            3 => Err(PipeError::Babble),
            4 => Err(PipeError::Transaction),
            5 => Err(PipeError::Gone),
            _ => Ok(()),
        }
    }

    /// What an honest stick of 64 blocks would answer, or bytes of the input.
    fn answer(&mut self, out: &mut [u8]) -> usize {
        let mut honest = [0u8; 36];
        let n = match self.op {
            0x12 => 36,
            0x03 => {
                honest[0] = 0x70;
                honest[2] = self.byte();
                honest[12] = [0, 4, 0x20, 0x21, 0x28, 0x29, 0x3a, 0x27][usize::from(self.byte() % 8)];
                18
            }
            0x25 => {
                honest[3] = 63;
                honest[6] = 2;
                8
            }
            0x9e => {
                honest[7] = 63;
                honest[10] = 2;
                32
            }
            0x1a => 4,
            0x28 | 0x88 => {
                out.fill(DATA);
                return out.len();
            }
            _ => 0,
        };
        let n = n.min(out.len());
        out[..n].copy_from_slice(&honest[..n]);
        if matches!(self.op, 0x12 | 0x25 | 0x9e | 0x1a) && self.byte() & 1 != 0 {
            self.fill(&mut out[..n]);
        }
        n
    }
}

impl Pipe for Stick<'_> {
    fn control(&mut self, setup: [u8; 8], data: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        self.step(timeout_ns)?;
        self.data = false;
        self.length = 0;
        if setup[1] == 0xfe {
            data.fill(self.byte());
        }
        Ok(data.len())
    }

    fn bulk_in(&mut self, out: &mut [u8], timeout_ns: u64) -> Result<usize, PipeError> {
        let stepped = self.step(timeout_ns);
        if self.data {
            self.data = false;
            // A stall may still have moved data.
            let n = self.answer(out);
            let short = match self.byte() {
                0 => n,
                b => n.saturating_sub(usize::from(b)),
            };
            // What did not move is not the device's: mark it as not sent.
            for o in &mut out[short..] {
                *o = 0xaa;
            }
            self.moved = short as u32;
            return match stepped {
                Ok(()) => Ok(short),
                Err(PipeError::Stall { .. }) => Err(PipeError::Stall { moved: short }),
                Err(e) => Err(e),
            };
        }
        stepped?;
        let mut status = [0u8; 13];
        status[..4].copy_from_slice(b"USBS");
        status[4..8].copy_from_slice(&self.tag);
        status[8..12].copy_from_slice(&self.length.saturating_sub(self.moved).to_le_bytes());
        let mut n = 13;
        match self.byte() {
            1 => status[12] = 1,
            2 => status[12] = self.byte(),
            3 => self.fill(&mut status),
            4 => n = usize::from(self.byte() % 14),
            5 => self.fill(&mut status[8..12]),
            6 => return Ok(usize::from(self.byte()) * 100),
            _ => {}
        }
        let n = n.min(out.len());
        out[..n].copy_from_slice(&status[..n]);
        Ok(n)
    }

    fn bulk_out(&mut self, data: &[u8], timeout_ns: u64) -> Result<usize, PipeError> {
        self.step(timeout_ns)?;
        if self.data {
            self.data = false;
            let n = data.len().saturating_sub(usize::from(self.byte()));
            self.moved = n as u32;
            return Ok(n);
        }
        assert_eq!(data.len(), 31);
        self.tag.copy_from_slice(&data[4..8]);
        self.length = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        assert!(self.length as usize <= nacre_usbstor::COMMAND_MAX);
        self.op = data[15];
        self.data = self.length > 0;
        self.moved = 0;
        Ok(match self.byte() {
            0xff => usize::from(self.byte()),
            _ => 31,
        })
    }

    fn clear_halt(&mut self, _: Dir, timeout_ns: u64) -> Result<(), PipeError> {
        self.step(timeout_ns)
    }

    fn max_transfer(&self) -> usize {
        8192
    }

    fn now_ns(&mut self) -> u64 {
        self.clock
    }

    fn sleep_ns(&mut self, ns: u64) {
        self.clock += ns;
    }
}

fn ended(e: Error) -> bool {
    matches!(e, Error::Removed | Error::Changed | Error::NoMedium | Error::Failed)
}

fuzz_target!(|input: &[u8]| {
    let stick = Stick {
        input,
        at: 0,
        clock: 0,
        op: 0,
        tag: [0; 4],
        length: 0,
        data: false,
        moved: 0,
        requests: 0,
    };
    let mut disk = Disk::new(stick, 0);
    let before = disk.pipe().clock;
    let started = disk.start();
    assert!(disk.pipe().clock - before <= CALL_BUDGET_NS);
    assert!(disk.pipe().requests < 100_000);
    if started.is_err() {
        return;
    }
    let mut buffer = vec![0u8; 40 * 4096];
    let mut end = None;
    for _ in 0..16 {
        let what = disk.pipe().byte();
        let block = u64::from(disk.pipe().byte() % 70);
        let count = usize::from(disk.pipe().byte() % 40);
        let size = disk.info().map_or(512, |i| i.block_size as usize);
        let part = &mut buffer[..count * size];
        let (before, requests) = (disk.pipe().clock, disk.pipe().requests);
        let error = match what % 4 {
            0 => {
                part.fill(0x33);
                match disk.read(block, part) {
                    Ok(()) => {
                        assert!(part.iter().all(|b| *b == DATA), "bytes the device did not send");
                        None
                    }
                    Err(e) => {
                        assert!(part.iter().all(|b| *b == 0));
                        Some(e)
                    }
                }
            }
            1 => match disk.write(block, part) {
                Ok(()) => None,
                Err(e) => {
                    assert!(e.done <= count as u64);
                    Some(e.error)
                }
            },
            2 => disk.flush().err(),
            _ => disk.check().err(),
        };
        assert!(disk.pipe().clock - before <= CALL_BUDGET_NS);
        if let Some(was) = end {
            assert_eq!(disk.pipe().requests, requests, "sent after the end");
            assert!(count == 0 || error.is_none() || error == Some(was));
        }
        if let Some(e) = error.filter(|e| ended(*e)) {
            end = Some(e);
        }
    }
});
