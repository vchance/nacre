//! The kernel's own services as capabilities (`docs/entropy-and-time.md`):
//! the random number generator and the wall clock. Each is one object, made
//! at boot and given to the root task, which hands on capabilities with fewer
//! rights.
//!
//! None of the four calls takes the world lock. Each looks its capability up
//! in the caller's table, lets the table go, and then works on state that has
//! its own synchronisation: a core's generator, behind a lock only that core
//! takes on this path, or the clock's two atomic words. A capability deleted
//! by another thread between the check and the answer was held when the call
//! was made, which is all a call promises. Nothing reads or writes the
//! caller's memory: the bytes are argument and result words.

use super::*;
use crate::entropy::Entropy;
use crate::object::Service;
use crate::wallclock::WallClock;

impl<H: Host> Scheduler<H> {
    /// The random number generator, for the kernel's boot code to seed.
    pub fn entropy(&self) -> &Entropy {
        &self.entropy
    }

    /// The wall clock, for the kernel's boot code to start.
    pub fn wall_clock(&self) -> &WallClock {
        &self.wall_clock
    }

    /// Thread `i`'s capability in `slot` names `service` and has `needed`.
    fn service(&self, i: usize, slot: u64, needed: Rights, service: Service) -> Result<Capability, u64> {
        let table = self.table(self.domain_of(i));
        // Which service first: a capability to the other one is not a
        // capability to this one with too few rights.
        let capability = ipc_capability(&table, slot, 0, Kind::Service)?;
        if capability.slot != service as Slot {
            return Err(status::NO_CAPABILITY);
        }
        if capability.rights & needed != needed {
            return Err(status::NOT_PERMITTED);
        }
        Ok(capability)
    }

    /// `CONSOLE_WRITE`, under the caller's table lock and the console's: no
    /// world lock, and nothing of the caller's memory. Not inlined: inside the
    /// dispatch it made the IPC round trip about 5% slower.
    #[inline(never)]
    pub(super) fn console_program(&self, i: usize, args: [u64; WORDS]) -> Flow {
        let [slot, length, low, high, ..] = args;
        let results = self.serial_write(i, slot, length, [low, high]);
        self.answer(i, results.unwrap_or_else(|status| short([status, 0, 0, 0])));
        Flow::Ran
    }

    fn serial_write(&self, i: usize, slot: u64, length: u64, words: [u64; 2]) -> Result<Results, u64> {
        // Held over the write, so that nothing goes out once a `REVOKE` of the
        // capability has answered.
        let table = self.table(self.domain_of(i));
        let capability = table.get(slot).map_err(status_of)?;
        if capability.kind == Kind::Dead {
            return Err(status::GONE);
        }
        if !matches!(capability.kind, Kind::Ports | Kind::DeviceMemory)
            || u32::from(capability.slot) != self.console_device.load(Acquire)
        {
            return Err(status::NO_CAPABILITY);
        }
        if capability.rights & rights::WRITE == 0 {
            return Err(status::NOT_PERMITTED);
        }
        let mut bytes = [0; abi::serial::WRITE_MAX];
        for (to, word) in bytes.chunks_exact_mut(8).zip(words) {
            to.copy_from_slice(&word.to_le_bytes());
        }
        let bytes = usize::try_from(length).ok().and_then(|n| bytes.get(..n)).ok_or(status::INVALID)?;
        // Nothing is waited for with the table held: a busy console takes
        // nothing now and signals its interrupt once it is free.
        let (taken, cut) = match self.console.try_lock() {
            Some(mut console) => {
                let done = console.program(bytes, H::serial_try_write);
                // Counted for admission only now that it has written, and
                // with the console let go, whose rank is above the count's.
                drop(console);
                self.console_write();
                done
            }
            None => (0, false),
        };
        Ok(short([status::OK, taken as u64, u64::from(cut), 0]))
    }

    /// `ENTROPY_READ`.
    ///
    /// The bytes pass through this call's stack on their way to the caller's
    /// saved registers. `entropy_answer` wipes the copies it names, and the
    /// stack it and everything under it used is scrubbed after it, for the
    /// copies it cannot name (`entropy::scrub_stack`).
    pub(super) fn entropy_read(&self, i: usize, slot: u64, flags: u64) -> Flow {
        let flow = self.entropy_answer(i, slot, flags);
        crate::entropy::scrub_stack();
        flow
    }

    /// `ENTROPY_READ`, leaving on the stack what the work left there. Never
    /// inlined: see `entropy::scrub_stack`.
    #[inline(never)]
    fn entropy_answer(&self, i: usize, slot: u64, flags: u64) -> Flow {
        let mut bytes = [0; abi::entropy::BYTES];
        let mut results = self
            .service(i, slot, rights::READ, Service::Entropy)
            .and_then(|_| {
                if flags & !abi::entropy::ALLOW_WEAK != 0 {
                    return Err(status::INVALID);
                }
                let weak = flags & abi::entropy::ALLOW_WEAK != 0;
                Ok(match self.entropy.read_into(H::core(), H::now(), weak, H::fresh_entropy, &mut bytes) {
                    Ok(quality) => {
                        let mut results = [status::OK, quality, 0, 0, 0, 0, 0, 0];
                        for (word, bytes) in results[2..6].iter_mut().zip(bytes.chunks_exact(8)) {
                            *word = u64::from_le_bytes(bytes.try_into().expect("8 bytes"));
                        }
                        results
                    }
                    Err(quality) => short([status::NOT_READY, quality, 0, 0]),
                })
            })
            .unwrap_or_else(|status| short([status, 0, 0, 0]));
        self.answer(i, results);
        crate::entropy::wipe(&mut bytes);
        crate::entropy::wipe_registers(&mut results);
        Flow::Ran
    }

    /// `ENTROPY_ADD`.
    pub(super) fn entropy_add(&self, i: usize, args: [u64; WORDS]) -> Flow {
        let [slot, what, words @ ..] = args;
        let length = what & 0xffff_ffff;
        let credit = what >> abi::entropy::CREDIT_SHIFT;
        let needed = if credit == 0 { rights::WRITE } else { rights::WRITE | rights::CONTROL };
        let reply = self.service(i, slot, needed, Service::Entropy).and_then(|_| {
            if length > abi::entropy::BYTES as u64 || credit > 8 * length {
                return Err(status::INVALID);
            }
            let mut bytes = [0; abi::entropy::BYTES];
            for (bytes, word) in bytes.chunks_exact_mut(8).zip(words) {
                bytes.copy_from_slice(&word.to_le_bytes());
            }
            // What the call does not take must be zero, so that it can be
            // given a meaning later: the bytes past `length`, and the two
            // argument words after the four of bytes.
            if bytes[length as usize..].iter().any(|&byte| byte != 0) || words[4] != 0 || words[5] != 0 {
                return Err(status::INVALID);
            }
            let source = if credit == 0 {
                abi::entropy::quality::UNCREDITED
            } else {
                abi::entropy::quality::DRIVER
            };
            self.entropy.mix(source, &bytes[..length as usize], credit);
            DONE
        });
        self.complete(i, reply)
    }

    /// `TIME_READ`.
    pub(super) fn time_read(&self, i: usize, slot: u64) -> Flow {
        let results = self.service(i, slot, rights::READ, Service::WallClock).map(|_| {
            match self.wall_clock.read(H::now()) {
                Some(time) => {
                    self.wall_clock.count_read();
                    [status::OK, time.wall, time.monotonic, time.info, time.boot, 0, 0, 0]
                }
                None => short([status::NOT_READY, 0, 0, 0]),
            }
        });
        self.answer(i, results.unwrap_or_else(|status| short([status, 0, 0, 0])));
        Flow::Ran
    }

    /// `TIME_SET`.
    pub(super) fn time_set(&self, i: usize, slot: u64, wall: u64) -> Flow {
        let reply = self.service(i, slot, rights::WRITE, Service::WallClock).and_then(|_| {
            if !self.wall_clock.set(wall, H::now()) {
                return Err(status::INVALID);
            }
            DONE
        });
        self.complete(i, reply)
    }
}
