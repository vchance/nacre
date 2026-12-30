//! No wake-up is lost between a writer and a console that stops looking:
//! `RUSTFLAGS="--cfg loom" cargo test -p console --release stream_loom`.
#![cfg(loom)]

use console::stream::{Lost, RING, Reader, Shared, Writer};
use loom::sync::Arc;
use loom::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering, fence};
use loom::thread;

struct Memory {
    words: [AtomicU32; 4],
    ring: [AtomicU8; 4],
}

#[derive(Clone)]
struct Side(Arc<Memory>);

impl Shared for Side {
    fn load(&self, at: usize) -> Result<u32, Lost> {
        Ok(self.0.words[at / 64].load(Ordering::Acquire))
    }

    fn store(&self, at: usize, value: u32) -> Result<(), Lost> {
        self.0.words[at / 64].store(value, Ordering::Release);
        Ok(())
    }

    fn fence(&self) {
        fence(Ordering::SeqCst);
    }

    fn read(&self, at: usize, into: &mut [u8]) -> Result<(), Lost> {
        // Four bytes are modelled, at whatever offset: a model that fills the
        // ring is about the positions.
        for (n, byte) in into.iter_mut().enumerate() {
            *byte = self.0.ring[(at + n) % 4].load(Ordering::Relaxed);
        }
        Ok(())
    }

    fn write(&self, at: usize, from: &[u8]) -> Result<(), Lost> {
        if from.len() <= 4 {
            for (n, &byte) in from.iter().enumerate() {
                self.0.ring[(at + n) % 4].store(byte, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

#[test]
fn stream_loom_a_write_is_looked_at_or_called_for() {
    loom::model(|| {
        let memory = Arc::new(Memory {
            words: Default::default(),
            ring: Default::default(),
        });
        let mut reader = Reader::new(Side(memory.clone())).unwrap();
        reader.wake().unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let call = called.clone();
        let writer = thread::spawn(move || {
            Writer::new(Side(memory))
                .write::<()>(b"x", &mut || {
                    call.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .unwrap();
        });
        let slept = reader.sleep().unwrap();
        writer.join().unwrap();
        let to = reader.head().unwrap();
        assert_eq!(to, 1);
        let mut byte = [0];
        assert_eq!(reader.peek(to, &mut byte), Ok(1));
        assert_eq!(&byte, b"x");
        // Asleep, the console comes back only if it is called.
        assert!(!slept || called.load(Ordering::SeqCst));
        reader.take(1).unwrap();
    });
}

/// A writer waiting on a full ring goes on when the console takes, and stops
/// when the console drops the stream instead; never neither.
#[test]
fn stream_loom_a_full_writer_is_let_go_by_a_take_or_a_close() {
    for close in [false, true] {
        loom::model(move || {
            let memory = Arc::new(Memory {
                words: Default::default(),
                ring: Default::default(),
            });
            let mut reader = Reader::new(Side(memory.clone())).unwrap();
            reader.wake().unwrap();
            let mut writer = Writer::new(Side(memory));
            writer.write::<()>(&[0; RING], &mut || Ok(())).unwrap();
            let waiting = thread::spawn(move || {
                writer
                    .write::<()>(b"y", &mut || {
                        thread::yield_now();
                        Ok(())
                    })
                    .map_err(|stopped| (stopped.done, stopped.error))
            });
            let to = reader.head().unwrap();
            if close {
                reader.close();
            } else {
                assert_eq!(reader.until(to), RING);
                reader.take(RING).unwrap();
            }
            let wrote = waiting.join().unwrap();
            assert_eq!(wrote, if close { Err((0, None)) } else { Ok(()) });
        });
    }
}
