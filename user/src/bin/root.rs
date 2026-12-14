//! The root task: the one program the kernel starts (docs/domains.md, "Root
//! task"). It holds the embedded images, the device control and a budget of all
//! free memory. It first checks that it can lend a child an endpoint, take it
//! back and end it, then runs the serial test driver to its end, then starts
//! every other program and wires them together, and exits.
#![no_std]
#![no_main]

use abi::boot::{CONTROL_SLOT, ENTRY_WORDS, HEADER_WORDS, INFO_SLOT, MAGIC, MAX_IMAGES};
use user::link::lodger::{HELLO, LOAN, REPORT, TAKEN};
use user::rights::{ALL, CONTROL, GRANT, RECEIVE, SEND, SPEND};
use user::spawn::{Give, Program, spawn};
use user::{
    BUDGET, Error, Message, allocate, clock, create_endpoint, create_notification, create_reply,
    delete, derive, domain_end, domain_info, map, println, receive, reply, revoke, split,
};

/// Where the boot information is mapped, and then the images, each in a region
/// of its own of the largest size a memory object has.
const INFO: usize = 0x4000_9000_0000;
const IMAGES: usize = INFO + REGION;
const REGION: usize = 512 * 4096;

/// Pages each program may have the kernel use for it: 4 MiB.
const PAGES: usize = 1024;
/// The lodger's: far less.
const LODGER_PAGES: usize = 128;
/// How long the lodger has for each step, in nanoseconds.
const PATIENCE: u64 = 10_000_000_000;

/// How many clients of `echo` are started, which `echo` waits for: three
/// `client`s and the `threads` program, whose threads all call it.
const CLIENTS: u64 = 4;
/// Client n's badge is this plus n; `client` checks the server saw it.
const CLIENT_BADGE: u64 = 0xc11e_0000;

user::program!(main);

/// What the kernel handed over.
struct Boot {
    /// The address of kernel code, for the intruder to try to read.
    kernel: u64,
    images: [(&'static [u8], &'static [u8]); MAX_IMAGES],
    count: usize,
}

impl Boot {
    /// Maps the information and the images it lists.
    fn read() -> Result<Boot, Error> {
        map(INFO_SLOT as u64, INFO)?;
        // SAFETY: the page was just mapped read-only, and nothing writes it
        // while this program holds it.
        let info = unsafe { core::slice::from_raw_parts(INFO as *const u64, 4096 / 8) };
        if info[0] != MAGIC || info[2] > MAX_IMAGES as u64 {
            return Err(Error::Invalid);
        }
        let mut boot = Boot {
            kernel: info[1],
            images: [(&[], &[]); MAX_IMAGES],
            count: info[2] as usize,
        };
        for i in 0..boot.count {
            let entry = HEADER_WORDS + i * ENTRY_WORDS;
            let (length, slot) = (info[entry + 2] as usize, info[entry + 3]);
            if length > REGION {
                return Err(Error::Invalid);
            }
            let at = IMAGES + i * REGION;
            map(slot, at)?;
            // SAFETY: the two name words are part of the page above, which
            // stays mapped.
            let name = unsafe {
                core::slice::from_raw_parts((INFO + entry * 8) as *const u8, abi::NAME_BYTES)
            };
            let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
            // SAFETY: the image was just mapped read-only for at least
            // `length` bytes, and nothing writes it.
            let image = unsafe { core::slice::from_raw_parts(at as *const u8, length) };
            boot.images[i] = (name, image);
        }
        Ok(boot)
    }

    /// The image of the program `name`; empty, which no loader accepts, if the
    /// kernel has none by that name.
    fn image(&self, name: &str) -> &'static [u8] {
        self.images[..self.count]
            .iter()
            .find(|(n, _)| *n == name.as_bytes())
            .map_or(&[], |&(_, image)| image)
    }
}

const fn give(from: u64, to: u64, rights: u64, badge: u64) -> Give {
    Give {
        from,
        to,
        rights,
        badge,
    }
}

/// Starts `name` with `capabilities`, and a budget of `pages` of this
/// program's in its budget slot. Returns the capability to its domain, or says
/// why it could not start and returns `None`.
fn start(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
) -> Option<u64> {
    let budget = match split(BUDGET, pages) {
        Ok(slot) => slot,
        Err(error) => {
            println!("root: could not start {name}: no budget: {error:?}");
            return None;
        }
    };
    let mut gives = [give(budget, abi::BUDGET_SLOT as u64, SPEND, 0); 8];
    gives[..capabilities.len()].copy_from_slice(capabilities);
    let program = Program {
        name,
        image: boot.image(name),
        argument,
        capabilities: &gives[..capabilities.len() + 1],
    };
    let started = spawn(&program, budget);
    // The child has its own capability to the budget, if it started.
    let _ = delete(budget);
    match started {
        Ok(spawned) => {
            let _ = delete(spawned.thread);
            Some(spawned.child)
        }
        Err(failure) => {
            println!("root: could not start {name}: {failure:?}");
            None
        }
    }
}

/// Lends a child an endpoint, takes it back with `REVOKE`, and ends the child
/// with `DOMAIN_END`. Says what went wrong, if anything did.
fn lodger(boot: &Boot) -> Result<(), &'static str> {
    let loan = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    // What the lodger gets is derived from `lent`, so revoking that takes it
    // back and leaves this program's own.
    let lent = derive(loan, SEND, 0).map_err(|_| "no derived capability")?;
    let capabilities = [give(lent, LOAN, SEND, 0), give(report, REPORT, SEND, 0)];
    let child = start(boot, "lodger", 0, &capabilities, LODGER_PAGES).ok_or("no lodger")?;
    let hear = |endpoint, label| {
        let got = receive(endpoint, answer, 0, clock() + PATIENCE);
        match got {
            Ok(got) if got.message.label == label => Ok(()),
            _ => Err("the lodger did not call"),
        }
    };
    hear(loan, HELLO)?;
    reply(answer, &Message::new(HELLO, [0; 4])).map_err(|_| "could not answer")?;
    if revoke(lent) != Ok(1) {
        return Err("the revoke did not take one capability");
    }
    hear(report, TAKEN)?;
    let running = domain_info(child).map_err(|_| "no information")?;
    if running.state != abi::domain::state::RUNNING || running.threads != 1 {
        return Err("the lodger was not running");
    }
    domain_end(child).map_err(|_| "could not end the lodger")?;
    let give_up = clock() + PATIENCE;
    let how = loop {
        let info = domain_info(child).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            break info.how;
        }
        if clock() > give_up {
            return Err("the lodger did not end");
        }
    };
    if how != abi::domain::how::ENDED || domain_end(child) != Err(Error::Gone) {
        return Err("the lodger did not end as ended by another");
    }
    for slot in [child, lent, loan, report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// Runs the serial test driver, which is lent the device control, to its end:
/// it takes the serial port, is woken by its interrupts and is ended by the
/// kernel for touching the port after giving it up (docs/devices.md). Before
/// the other programs, so that it needs no domain slot of its own among them.
fn serial(boot: &Boot) -> Result<(), &'static str> {
    let control = [give(CONTROL_SLOT as u64, 0, CONTROL, 0)];
    let child = start(boot, "serial", 0, &control, PAGES).ok_or("no serial driver")?;
    let give_up = clock() + PATIENCE;
    loop {
        let info = domain_info(child).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            if info.how != abi::domain::how::FAULT {
                return Err("the serial driver was not ended for touching its port");
            }
            break;
        }
        if clock() > give_up {
            let _ = domain_end(child);
            return Err("the serial driver did not end");
        }
    }
    delete(child).map_err(|_| "could not delete")
}

/// What the programs are wired with: the slots of this program's objects.
struct Wires {
    channel: u64,
    ring: u64,
    ready: u64,
    space: u64,
    service: u64,
}

fn wires() -> Result<Wires, Error> {
    Ok(Wires {
        channel: create_endpoint(BUDGET)?,
        ring: allocate(1)?,
        ready: create_notification(BUDGET)?,
        space: create_notification(BUDGET)?,
        service: create_endpoint(BUDGET)?,
    })
}

fn main(_: usize) {
    let boot = match Boot::read() {
        Ok(boot) => boot,
        Err(error) => {
            println!("root: could not start anything: boot information: {error:?}");
            return;
        }
    };
    // Before anything else runs, so that a domain slot is certainly free.
    match lodger(&boot) {
        Ok(()) => println!("root: lodger was lent an endpoint, had it revoked and was ended"),
        Err(what) => println!("root: WRONG, {what}"),
    }
    if let Err(what) = serial(&boot) {
        println!("root: WRONG, {what}");
    }
    let w = match wires() {
        Ok(wires) => wires,
        Err(error) => {
            println!("root: could not start anything: no objects: {error:?}");
            return;
        }
    };
    // Slot numbers in the children must match the constants in the programs.
    // The consumer gets only a way to receive; the producer hands it the rest.
    let service = |badge| [give(w.service, 0, SEND, badge)];
    let producer = [
        give(w.channel, 0, SEND | GRANT, 0),
        give(w.ring, 1, ALL, 0),
        give(w.ready, 2, ALL, 0),
        give(w.space, 3, ALL, 0),
    ];
    let programs: [(&str, u64, &[Give]); 13] = [
        ("spinner", 0, &[]),
        ("producer", 0, &producer),
        ("consumer", 0, &[give(w.channel, 0, RECEIVE, 0)]),
        // Its argument is the address of kernel code to try to read.
        ("intruder", boot.kernel, &[]),
        ("heap", 0, &[]),
        // Their arguments seed their random numbers.
        ("fuzzer", 0x5eed, &[]),
        ("fuzzer", 0xc0ffee, &[]),
        ("clock", 0, &[]),
        // The server's argument is how many clients there are; each client's
        // is its number. Each client's capability carries a badge chosen here,
        // which the server sees and the client cannot change.
        ("echo", CLIENTS, &[give(w.service, 0, RECEIVE, 0)]),
        ("client", 1, &service(CLIENT_BADGE + 1)),
        ("client", 2, &service(CLIENT_BADGE + 2)),
        ("client", 3, &service(CLIENT_BADGE + 3)),
        // Several threads of one domain, all calling the server through the
        // one capability, which is badged as client 4.
        ("threads", 0, &service(CLIENT_BADGE + 4)),
    ];
    let mut started = 0;
    let from = clock();
    for (name, argument, capabilities) in programs {
        if let Some(child) = start(&boot, name, argument, capabilities, PAGES) {
            // The program runs on without it.
            let _ = delete(child);
            started += 1;
        }
    }
    println!(
        "root: started {started} of {} programs in {} ms",
        programs.len(),
        (clock() - from) / 1_000_000
    );
    // Exiting drops this program's capabilities; the children keep theirs.
}
