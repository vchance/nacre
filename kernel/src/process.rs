//! Processes and a round-robin scheduler, on one core. Portable.
//!
//! Messages are a single word that the kernel copies from sender to receiver,
//! and both sides wait for each other. This is a stepping stone: the design's
//! channels (ARCHITECTURE.md section 9) carry data in shared-memory rings.
#![forbid(unsafe_code)]

use core::fmt::{self, Write};

use crate::arch::{self, Context, Trap};
use crate::cap::{self, Capability, EndpointId, Right};
use crate::elf;
use crate::mm::{Kind, PAGE};
use crate::space::{AddressSpace, USER_BASE};

const MAX_PROCESSES: usize = 8;
const STACK_PAGES: usize = 4;
const STACK_TOP: usize = USER_BASE + (1 << 30);

/// System calls: a number, up to three arguments, and two results, the first
/// of which is a status. They must match the `user` crate.
mod call {
    pub const WRITE: u64 = 0;
    pub const EXIT: u64 = 1;
    pub const SEND: u64 = 2;
    pub const RECEIVE: u64 = 3;
}

mod status {
    pub const OK: u64 = 0;
    pub const NO_CAPABILITY: u64 = 1;
    pub const NOT_PERMITTED: u64 = 2;
    pub const BAD_ADDRESS: u64 = 3;
}

const MAX_WRITE: usize = 256;

#[derive(Clone, Copy)]
enum State {
    Ready,
    Receiving(EndpointId),
    /// `since` orders waiting senders, so the longest waiting goes first.
    Sending {
        endpoint: EndpointId,
        message: u64,
        since: u64,
    },
}

struct Process {
    name: &'static str,
    space: AddressSpace,
    context: Context,
    capabilities: cap::Table,
    state: State,
    preemptions: u64,
}

pub struct Scheduler {
    processes: [Option<Process>; MAX_PROCESSES],
    endpoints: usize,
    clock: u64,
}

impl Scheduler {
    pub fn new() -> Self {
        Scheduler {
            processes: [const { None }; MAX_PROCESSES],
            endpoints: 0,
            clock: 0,
        }
    }

    pub fn endpoint(&mut self) -> EndpointId {
        self.endpoints += 1;
        EndpointId(self.endpoints - 1)
    }

    /// Loads `image`, gives it `capabilities` in its first slots, and makes it
    /// ready to start with `argument` in its first argument register.
    pub fn spawn(
        &mut self,
        name: &'static str,
        image: &[u8],
        argument: usize,
        capabilities: &[Capability],
    ) -> Result<(), &'static str> {
        let slot = self
            .processes
            .iter_mut()
            .find(|p| p.is_none())
            .ok_or("too many processes")?;
        let mut space = AddressSpace::new().ok_or("out of memory")?;
        let entry = elf::load(image, &mut space)?;
        for i in 1..=STACK_PAGES {
            space
                .map(STACK_TOP - i * PAGE, Kind::Data, |_| {})
                .ok_or("out of memory")?;
        }
        *slot = Some(Process {
            name,
            space,
            context: Context::new(entry, STACK_TOP, argument),
            capabilities: cap::Table::new(capabilities),
            state: State::Ready,
            preemptions: 0,
        });
        Ok(())
    }

    /// Runs until no process is ready. Processes still waiting then can never
    /// continue, and are stopped.
    pub fn run(&mut self) {
        let kernel = arch::paging::active_root();
        let mut next = 0;
        while let Some(i) = self.next_ready(next) {
            next = i + 1;
            let process = self.process(i);
            arch::paging::switch(process.space.root());
            let trap = arch::run(&mut process.context);
            arch::paging::switch(kernel);
            match trap {
                Trap::Timer => self.process(i).preemptions += 1,
                Trap::Fault(fault) => self.end(i, format_args!("killed: {fault:x?}")),
                Trap::Syscall { number, args } => self.syscall(i, number, args),
            }
        }
        for i in 0..MAX_PROCESSES {
            if self.processes[i].is_some() {
                self.end(
                    i,
                    format_args!("stopped: waiting for a message that cannot come"),
                );
            }
        }
    }

    fn next_ready(&self, from: usize) -> Option<usize> {
        (0..MAX_PROCESSES)
            .map(|k| (from + k) % MAX_PROCESSES)
            .find(|&i| matches!(&self.processes[i], Some(p) if matches!(p.state, State::Ready)))
    }

    fn process(&mut self, i: usize) -> &mut Process {
        self.processes[i].as_mut().expect("no such process")
    }

    fn end(&mut self, i: usize, why: fmt::Arguments) {
        if let Some(process) = self.processes[i].take() {
            // A failed console write has nowhere to be reported.
            let _ = writeln!(arch::Console, "[kernel] {} {why}", process.name);
        }
    }

    fn reply(&mut self, i: usize, status: u64, value: u64) {
        self.process(i).context.set_result([status, value]);
    }

    fn syscall(&mut self, i: usize, number: u64, [a, b, _]: [u64; 3]) {
        match number {
            call::WRITE => {
                let status = self.write(i, a as usize, b as usize);
                self.reply(i, status, 0);
            }
            call::EXIT => {
                let preemptions = self.process(i).preemptions;
                self.end(i, format_args!("exited, preempted {preemptions} times"));
            }
            call::SEND | call::RECEIVE => {
                let right = if number == call::SEND {
                    Right::Send
                } else {
                    Right::Receive
                };
                match self.process(i).capabilities.endpoint(a, right) {
                    Ok(endpoint) if number == call::SEND => self.send(i, endpoint, b),
                    Ok(endpoint) => self.receive(i, endpoint),
                    Err(cap::Error::NoCapability) => self.reply(i, status::NO_CAPABILITY, 0),
                    Err(cap::Error::NotPermitted) => self.reply(i, status::NOT_PERMITTED, 0),
                }
            }
            _ => self.end(i, format_args!("killed: no system call {number}")),
        }
    }

    fn write(&mut self, i: usize, address: usize, length: usize) -> u64 {
        let mut buffer = [0; MAX_WRITE];
        let Some(text) = buffer.get_mut(..length) else {
            return status::BAD_ADDRESS;
        };
        if !self.process(i).space.read(address, text) {
            return status::BAD_ADDRESS;
        }
        for &byte in text.iter() {
            let _ = arch::Console.write_char(char::from(byte));
        }
        status::OK
    }

    fn send(&mut self, i: usize, endpoint: EndpointId, message: u64) {
        let receiver = (0..MAX_PROCESSES).find(|&j| {
            matches!(&self.processes[j], Some(p) if matches!(p.state, State::Receiving(e) if e == endpoint))
        });
        if let Some(j) = receiver {
            self.process(j).state = State::Ready;
            self.reply(j, status::OK, message);
            self.reply(i, status::OK, 0);
        } else {
            self.clock += 1;
            self.process(i).state = State::Sending {
                endpoint,
                message,
                since: self.clock,
            };
        }
    }

    fn receive(&mut self, i: usize, endpoint: EndpointId) {
        let sender = (0..MAX_PROCESSES)
            .filter_map(|j| match self.processes[j].as_ref()?.state {
                State::Sending {
                    endpoint: e,
                    message,
                    since,
                } if e == endpoint => Some((since, j, message)),
                _ => None,
            })
            .min();
        if let Some((_, j, message)) = sender {
            self.process(j).state = State::Ready;
            self.reply(j, status::OK, 0);
            self.reply(i, status::OK, message);
        } else {
            self.process(i).state = State::Receiving(endpoint);
        }
    }
}
