//! Plays a hostile peer against the ring library: the input says which
//! operations the honest side performs and what the "peer" writes into the
//! shared memory between them. Every operation must return, with an answer or
//! an error, never panic, and nothing may be written outside the memory.
//!
//! Run with `cargo +nightly fuzz run ring` from the repository root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use ring::{Bell, Client, Descriptor, Pool, Region, Server, Word};

/// 64-byte-aligned memory with a guard line on each side.
#[repr(align(64))]
struct Memory([u8; 64 * 66]);

const OFFSET: usize = 64;
const SIZE: usize = 4096;

/// Refuses to sleep, since no peer thread exists to wake us.
struct NoSleep;

impl Bell for NoSleep {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Err(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    let mut memory = Box::new(Memory([0xa5; 64 * 66]));
    memory.0[OFFSET..OFFSET + SIZE].fill(0);
    // SAFETY: the box outlives every use, and only this thread touches it.
    let region = unsafe { Region::new(memory.0.as_mut_ptr().add(OFFSET), SIZE).unwrap() };
    let (submit, complete) = (1 << (data.first().copied().unwrap_or(0) % 4), 1 << (data.get(1).copied().unwrap_or(0) % 4));
    // Sometimes leave the header to the fuzzer, to attach to garbage.
    if data.get(2).copied().unwrap_or(0) & 1 == 0 {
        ring::init(region, submit, complete).unwrap();
    }
    let rest = data.get(3..).unwrap_or(&[]);
    let (Ok(mut client), Ok(mut server)) = (Client::attach(region, NoSleep, 1), Server::attach(region, NoSleep, 1)) else {
        return;
    };
    let pool = Pool::new(region);
    let mut out = [0; 256];
    let mut bytes = rest.iter().copied();
    while let Some(op) = bytes.next() {
        let mut take = |n: usize| -> u64 { (0..n).fold(0u64, |acc, _| acc << 8 | bytes.next().unwrap_or(0) as u64) };
        let tag = take(2);
        let descriptor = Descriptor { opcode: op as u32, tag, pool: (tag & 3) as u32, length: take(2) as u32, offset: take(2), ..Descriptor::default() };
        match op % 8 {
            0 => drop(client.try_submit(&descriptor)),
            1 => drop(server.try_receive()),
            2 => drop(server.try_post(&descriptor)),
            3 => drop(client.try_complete()),
            4 => drop(client.submit(&descriptor).and(client.drain())),
            5 => drop(server.receive().and(server.post(&descriptor))),
            6 => {
                let _ = pool.copy_out(&descriptor, &mut out);
                let _ = pool.stream_untrusted(&descriptor, |_| {});
            }
            // The peer writes: a whole word of the header, or one byte anywhere.
            _ => {
                let offset = take(2) as usize % SIZE;
                if op & 8 != 0 {
                    let _ = region.store_at(Word::SubmitHead.offset() + (offset % 6) * 64, take(4) as u32, core::sync::atomic::Ordering::Relaxed);
                } else {
                    let _ = region.write_bytes(offset, &[take(1) as u8]);
                }
            }
        }
    }
    assert!(memory.0[..OFFSET].iter().all(|&b| b == 0xa5));
    assert!(memory.0[OFFSET + SIZE..].iter().all(|&b| b == 0xa5));
});
