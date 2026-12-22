//! The root task: the one program the kernel starts (docs/domains.md, "Root
//! task"). It holds the embedded images, the device control and a budget of all
//! free memory. It first checks that it can lend a child an endpoint, take it
//! back and end it, then that destroying the budget of a child that will not
//! exit ends it and gives the pages back, then runs the serial test driver to
//! its end, then starts every other program and wires them together, and exits.
#![no_std]
#![no_main]

use abi::boot::{CLOCK_SLOT, CONTROL_SLOT, ENTROPY_SLOT, INFO_SLOT, SEED_SLOT};
use user::boot::Boot;
use user::device_memory;
use user::link::lazy::{NOWHERE, PAGE_AT};
use user::link::lodger::{HELLO, LOAN, REPORT, TAKEN};
use user::link::{large, stubborn};
#[cfg(target_arch = "x86_64")]
use user::ports_create;
use user::rights::{ALL, CONTROL, EXECUTE, GRANT, READ, RECEIVE, SEND, SIGNAL, SPEND, WAIT};
use user::spawn::{DEEP_STACK_PAGES, Give, Program, STACK_PAGES, spawn_then, spawn_with};
use user::{
    context_bind, context_set, create_context, wait_until,
    BUDGET, Error, Fault, Message, allocate, call, clock, create_endpoint, create_notification,
    create_reply, delete, derive, destroy, domain_ceiling, domain_create, domain_end, domain_give, domain_info, end_faulted_program,
    fault_handler,
    interrupt_create, map_into, println, receive, reply, resume, revoke, signal, split,
};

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
/// The highest priority `threads` may give its threads.
const PRIORITY_CEILING: u64 = 10;
/// The CPU share `threads` is given for its test of budgets
/// (`user::reserve`): a fifth of a core.
const THREADS_SHARE: u64 = 200_000;

user::program!(main);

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
    start_then(boot, name, argument, capabilities, pages, &mut |_| {})
}

/// [`start`] for the file service on a partition, on a deeper stack.
fn start_files(boot: &Boot, argument: u64, capabilities: &[Give]) -> Option<u64> {
    start_on(boot, "files", argument, capabilities, FILES_PAGES, DEEP_STACK_PAGES, &mut |_| {})
}

/// `start`, calling `ready` with the child before it runs.
fn start_then(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    ready: &mut dyn FnMut(u64),
) -> Option<u64> {
    start_on(boot, name, argument, capabilities, pages, STACK_PAGES, ready)
}

fn start_on(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    stack_pages: u64,
    ready: &mut dyn FnMut(u64),
) -> Option<u64> {
    let (child, budget) = start_on_kept(boot, name, argument, capabilities, pages, stack_pages, ready)?;
    // The child has its own capability to the budget.
    let _ = delete(budget);
    Some(child)
}

/// As [`start_on`], keeping the budget (with `DESTROY`) for a supervisor
/// that destroys it after the child has ended (`docs/design-restart.md` 6.1):
/// the child and its budget.
fn start_on_kept(
    boot: &Boot,
    name: &str,
    argument: u64,
    capabilities: &[Give],
    pages: usize,
    stack_pages: u64,
    ready: &mut dyn FnMut(u64),
) -> Option<(u64, u64)> {
    let budget = match split(BUDGET, pages) {
        Ok(slot) => slot,
        Err(error) => {
            println!("root: could not start {name}: no budget: {error:?}");
            return None;
        }
    };
    let mut gives = [give(budget, abi::BUDGET_SLOT as u64, SPEND, 0); abi::SLOTS];
    gives[..capabilities.len()].copy_from_slice(capabilities);
    let program = Program {
        name,
        image: boot.image(name),
        argument,
        capabilities: &gives[..capabilities.len() + 1],
    };
    match spawn_with(&program, budget, stack_pages, ready) {
        Ok(spawned) => {
            let _ = delete(spawned.thread);
            Some((spawned.child, budget))
        }
        Err(failure) => {
            let _ = delete(budget);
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
    // Told of its end, once, instead of polling (`DOMAIN_NOTIFY`).
    let ended = create_notification(BUDGET).map_err(|_| "no notification")?;
    user::domain_notify(child, ended, 1).map_err(|_| "could not ask to be told")?;
    domain_end(child).map_err(|_| "could not end the lodger")?;
    if wait_until(ended, 0, clock() + PATIENCE) != Ok(1) {
        return Err("the lodger's end was not told");
    }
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
    // Not told twice; asking after the end is told at once.
    if wait_until(ended, 0, clock() + 1_000_000) != Err(Error::TimedOut) {
        return Err("the lodger's end was told twice");
    }
    user::domain_notify(child, ended, 2).map_err(|_| "could not ask after the end")?;
    if wait_until(ended, 0, clock() + PATIENCE) != Ok(2) {
        return Err("a late ask was not told");
    }
    for slot in [child, lent, loan, report, answer, ended] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// Puts more copies of a notification in an empty domain's table than one hold
/// of the kernel's lock deletes, and takes them all back with `REVOKE`
/// (docs/revocation.md): the walk is preempted and still gets them all.
fn many_copies() -> Result<(), &'static str> {
    const COPIES: u64 = 20;
    let notification = create_notification(BUDGET).map_err(|_| "no notification")?;
    let budget = split(BUDGET, 16).map_err(|_| "no budget")?;
    let child = domain_create(budget, "copies").map_err(|_| "no domain")?;
    for there in 0..COPIES {
        domain_give(child, notification, there, ALL, 0).map_err(|_| "no copy")?;
    }
    if revoke(notification) != Ok(COPIES) {
        return Err("the revoke did not take every copy");
    }
    signal(notification).map_err(|_| "the revoked capability went too")?;
    destroy(budget).map_err(|_| "could not destroy the domain's budget")?;
    for slot in [child, budget, notification] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// The most pages that can be split from `budget` now: what is left of it.
fn left(budget: u64) -> usize {
    let (mut can, mut cannot) = (0, 1 << 32);
    while cannot - can > 1 {
        let middle = can + (cannot - can) / 2;
        match split(budget, middle) {
            Ok(slot) => {
                let _ = delete(slot);
                can = middle;
            }
            Err(_) => cannot = middle,
        }
    }
    can
}

/// Starts `stubborn` on a budget of its own, which it takes from, and destroys
/// that budget (docs/teardown.md): the program ends, its capability to it here
/// is dead, and every page comes back.
fn stubborn(boot: &Boot) -> Result<(), &'static str> {
    const STUBBORN_PAGES: usize = 256;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    // A first split makes the root task's chunk for budgets, if it has none,
    // so that the two counts are of the same thing.
    let before = left(BUDGET);
    let budget = split(BUDGET, STUBBORN_PAGES).map_err(|_| "no budget")?;
    let capabilities = [
        give(report, stubborn::REPORT, SEND, 0),
        give(budget, abi::BUDGET_SLOT as u64, SPEND, 0),
    ];
    let program = Program {
        name: "stubborn",
        image: boot.image("stubborn"),
        argument: 0,
        capabilities: &capabilities,
    };
    let spawned = spawn_then(&program, budget, &mut |_| {}).map_err(|_| "could not start it")?;
    let got = receive(report, answer, 0, clock() + PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == stubborn::READY) {
        return Err("stubborn did not say it was ready");
    }
    destroy(budget).map_err(|_| "could not destroy its budget")?;
    if domain_info(spawned.child) != Err(Error::Gone) || destroy(budget) != Err(Error::Gone) {
        return Err("something of stubborn is left");
    }
    for slot in [spawned.child, spawned.thread, budget] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let after = left(BUDGET);
    if after != before {
        println!("root: WRONG, {before} pages before stubborn, {after} after");
        return Err("pages did not come back");
    }
    println!("root: destroyed a child that would not exit; its {STUBBORN_PAGES} pages came back");
    for slot in [report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// Starts `large` on a budget that pays for one object of a quarter of the
/// machine's free memory, or of `LARGE_MOST` pages if that is less, and
/// little more (`docs/limits.md` 4.4 step 3), waits
/// while it makes, maps, shares and frees objects of that size, and then
/// destroys the budget under it, with such an object mapped and two threads
/// running: every page comes back.
fn large(boot: &Boot) -> Result<(), &'static str> {
    /// It clears a quarter of the machine three times, on an emulator.
    const LARGE_PATIENCE: u64 = 200_000_000_000;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    /// The most pages of the object: 1.14 GiB, which is past what a tree of
    /// two levels holds (260 608 pages), so a machine with 5 GiB or more has
    /// a tree of three. Not more, because every page the kernel clears is a
    /// page the host of an emulated machine must find, and the matrix runs
    /// several machines at once: a quarter of 16 GiB each was more than a
    /// 16 GiB host has. The kernel has no such limit; raise this to measure.
    const LARGE_MOST: usize = 300_000;
    let before = left(BUDGET);
    let pages = (before / 4).min(LARGE_MOST);
    let cost = abi::memory_cost(pages as u64).ok_or("too large")? as usize;
    // The program itself (its image has 3 MiB of zeroes: 768 pages and their
    // tree), and the page tables of two mappings of the object, one of them
    // in a child: one for every 512 pages and a few above.
    let budget_pages = cost + 2 * (pages / 512 + pages / (512 * 512) + 8) + 512 + 800;
    let budget = split(BUDGET, budget_pages).map_err(|_| "no budget")?;
    let capabilities = [
        give(report, large::REPORT, SEND, 0),
        give(budget, abi::BUDGET_SLOT as u64, SPEND, 0),
    ];
    let program = Program {
        name: "large",
        image: boot.image("large"),
        argument: pages as u64,
        capabilities: &capabilities,
    };
    let spawned = spawn_then(&program, budget, &mut |_| {}).map_err(|_| "could not start it")?;
    // What starting it cost root itself: the page tables of the window it
    // filled the image's 3 MiB segment through, which stay with root's
    // domain (`docs/limits.md` 4.4 step 4). No more than the segment needs.
    let started = left(BUDGET);
    let own = before - budget_pages - started;
    if own > program.image.len() / (512 * 4096) + 1 {
        println!("root: WRONG, starting large cost root {own} pages of its own");
        return Err("the window cost too much");
    }
    let got = receive(report, answer, 0, clock() + LARGE_PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == large::READY) {
        return Err("large did not say it was ready");
    }
    let from = clock();
    destroy(budget).map_err(|_| "could not destroy its budget")?;
    let destroyed = (clock() - from) / 1_000_000;
    if domain_info(spawned.child) != Err(Error::Gone) || destroy(budget) != Err(Error::Gone) {
        return Err("something of large is left");
    }
    for slot in [spawned.child, spawned.thread, budget] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    let after = left(BUDGET);
    if after != started + budget_pages {
        println!("root: WRONG, {started} pages and {budget_pages} of large before, {after} after");
        return Err("pages did not come back");
    }
    println!(
        "root: destroyed the budget of a domain with {pages} pages mapped in {destroyed} ms; all \
         {budget_pages} pages came back"
    );
    for slot in [report, answer] {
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

/// Where the boot seed is mapped while it is read.
const SEED_AT: usize = 0x4000_a000_0000;

/// Takes the boot seed (docs/entropy-and-time.md): 32 bytes from the kernel's
/// generator and their quality, in a page of this program's alone, which it
/// then gives up. A root task that randomised anything of its own would key
/// that with these bytes; this one only says what it was given.
fn boot_seed() -> Result<(), &'static str> {
    user::map(SEED_SLOT as u64, SEED_AT).map_err(|_| "could not map the boot seed")?;
    // SAFETY: the page was just mapped, read only, and nothing writes it.
    let words = unsafe { core::slice::from_raw_parts(SEED_AT as *const u64, abi::boot::SEED_WORDS) };
    let (seed, quality) = (&words[..4], user::entropy::Quality(words[4]));
    let distinct = seed.iter().all(|&w| w != 0) && (1..4).all(|i| seed[i] != seed[0]);
    // The mapping goes with the capability, and the page with both.
    delete(SEED_SLOT as u64).map_err(|_| "could not delete the boot seed")?;
    if !distinct {
        return Err("the boot seed is not random bytes");
    }
    if quality.seeded() {
        println!("root: boot seed of 32 bytes, from a seeded generator");
    } else {
        println!("root: boot seed of 32 bytes, WEAK: the generator has no trusted source");
    }
    Ok(())
}

/// Runs `random`, which may only read the generator and the clock, to its
/// end, and then does what only this program's capabilities allow: adds to
/// the generator, and sets the clock (docs/entropy-and-time.md). Alone, as
/// the checks before it are.
fn entropy_and_time(boot: &Boot) -> Result<(), &'static str> {
    use user::{entropy, time};
    let (generator, wall) = (ENTROPY_SLOT as u64, CLOCK_SLOT as u64);
    let readers = [give(generator, 0, READ, 0), give(wall, 1, READ, 0)];
    let child = start(boot, "random", 0, &readers, PAGES).ok_or("no random")?;
    let give_up = clock() + PATIENCE;
    while domain_info(child).map_err(|_| "no information")?.state != abi::domain::state::ENDED {
        if clock() > give_up {
            let _ = domain_end(child);
            return Err("random did not end");
        }
    }
    delete(child).map_err(|_| "could not delete")?;

    // Input nobody vouches for is mixed in and noted, and seeds nothing.
    let before = entropy::quality(generator).map_err(|_| "no quality")?;
    entropy::add(generator, b"nothing an attacker could not guess", 0).map_err(|_| "could not add")?;
    let after = entropy::quality(generator).map_err(|_| "no quality")?;
    if after.0 & abi::entropy::quality::UNCREDITED == 0 || after.seeded() != before.seeded() {
        return Err("uncredited input changed whether the generator is seeded");
    }
    if !after.seeded() && entropy::fill(generator, &mut [0; 8]) != Err(Error::NotReady) {
        return Err("an unseeded generator gave bytes that were not asked for as weak");
    }

    // The clock: forward an hour and back, or, on a machine with none, set
    // for the first time. Each is a step that readers can see.
    let hour = 3_600_000_000_000;
    let (to, was) = match time::now(wall) {
        Ok(now) => (now.wall + hour, Some(now)),
        Err(Error::NotReady) => (abi::time::EARLIEST + hour, None),
        Err(_) => return Err("could not read the clock"),
    };
    if time::set(wall, abi::time::EARLIEST - 1) != Err(Error::Invalid) {
        return Err("the clock took a time before any it can be");
    }
    time::set(wall, to).map_err(|_| "could not set the clock")?;
    let set = time::now(wall).map_err(|_| "no time after setting it")?;
    let stepped = set.source == time::source::SET
        && set.steps == 1
        && set.wall >= to
        && set.wall - to < PATIENCE
        && was.is_none_or(|was| set.monotonic >= was.monotonic);
    if !stepped {
        return Err("the clock did not read what it was set to");
    }
    match was {
        Some(was) => {
            // Back to where it would have been, by the monotonic clock.
            let now = clock();
            time::set(wall, was.wall + (now - was.monotonic)).map_err(|_| "could not set it back")?;
            let back = time::now(wall).map_err(|_| "no time")?;
            if back.steps != 2 || back.wall.abs_diff(was.wall + (back.monotonic - was.monotonic)) > PATIENCE {
                return Err("the clock did not go back");
            }
            println!("root: set the wall clock forward an hour and back");
        }
        None => println!("root: the machine has no clock; set the wall clock, and it reads back"),
    }
    Ok(())
}

/// Starts `lazy` with a fault handler and answers its two faults: the first
/// by mapping the page it wrote to and resuming it, the second by ending it
/// (docs/faults.md). Alone, as the checks above are.
fn lazy(boot: &Boot) -> Result<(), &'static str> {
    const WHO: u64 = 0x1a2;
    let faults = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let mut handled = Ok(());
    let child = start_then(boot, "lazy", 0, &[], LODGER_PAGES, &mut |child| {
        handled = fault_handler(child, faults, WHO);
    })
    .ok_or("no lazy")?;
    handled.map_err(|_| "could not set the fault handler")?;
    let next = || {
        let got = receive(faults, answer, 0, clock() + PATIENCE).map_err(|_| "no fault")?;
        let fault = Fault::of(&got.message).ok_or("not a fault message")?;
        let ours = got.badge == WHO
            && fault.kind == abi::fault::kind::MEMORY
            && fault.access == abi::fault::access::WRITE;
        if ours { Ok(fault) } else { Err("not the fault expected") }
    };
    if next()?.address != PAGE_AT as u64 {
        return Err("the first fault was elsewhere");
    }
    let memory = allocate(1).map_err(|_| "no memory")?;
    map_into(child, memory, PAGE_AT as u64, abi::access::READ_WRITE)
        .map_err(|_| "could not map the page")?;
    // Reserve a distinct page while the child is stopped on PAGE_AT.
    let source = allocate(1).map_err(|_| "no pager frame")?;
    let region = user::pager::create(child, user::link::lazy::REGION_AT as u64, 1, abi::access::READ_WRITE, PATIENCE)
        .map_err(|_| "could not reserve a region")?;
    user::pager::attach(region, [Some(source), None], faults, WHO).map_err(|_| "could not attach pager")?;
    reply(answer, &resume(0)).map_err(|_| "could not resume it")?;
    println!("root: lazy: mapped the page it wrote to and resumed it");
    let got = receive(faults, answer, 0, clock() + PATIENCE).map_err(|_| "no pager request")?;
    let request = user::pager::Request::of(&got.message).ok_or("expected pager request")?;
    if request.badge != WHO || request.page != 0 || request.access != abi::fault::access::WRITE {
        return Err("wrong pager request");
    }
    user::pager::map(region, 0, 0, 0, 1, abi::access::READ_WRITE).map_err(|_| "pager map failed")?;
    reply(answer, &user::pager::retry()).map_err(|_| "pager retry failed")?;
    if next()?.address != NOWHERE as u64 {
        return Err("the second fault was elsewhere");
    }
    reply(answer, &end_faulted_program()).map_err(|_| "could not end it")?;
    let info = domain_info(child).map_err(|_| "no information")?;
    if info.how != abi::domain::how::FAULT {
        return Err("lazy was not ended for its fault");
    }
    println!("root: lazy: ended it at its second fault");
    for slot in [region, source, child, memory, faults, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// The priority `lazy` runs code at, which keeps `root` off its core.
const CODE_PRIORITY: u64 = 4;
/// Where `root` writes the code: the frame mapped with `MAP_INTO`, the frame
/// mapped by `REGION_MAP`, and the mailbox.
const WRITE_CODE_AT: usize = 0x4000_c000_0000;
const WRITE_MAILBOX_AT: usize = WRITE_CODE_AT + 2 * 4096;

/// Writes at `at` a function that returns `value`.
fn write_code(at: usize, value: u16) {
    #[cfg(target_arch = "aarch64")]
    let words: [u32; 2] = [0x5280_0000 | u32::from(value) << 5, 0xd65f_03c0];
    // `mov eax, value; ret`, and `int3` to the end.
    #[cfg(target_arch = "x86_64")]
    let words: [u32; 2] = {
        let [a, b] = value.to_le_bytes();
        [u32::from_le_bytes([0xb8, a, b, 0]), u32::from_le_bytes([0, 0xc3, 0xcc, 0xcc])]
    };
    for (n, word) in words.into_iter().enumerate() {
        // SAFETY: `at` is the start of a page of this program's, mapped
        // writable, that nothing runs while it is written.
        unsafe { core::ptr::write_volatile((at as *mut u32).add(n), word) };
    }
}

/// A frame one core has run is unmapped, written anew and mapped as code by
/// another, with `MAP_INTO` and with `REGION_MAP`; the first core runs it
/// again and must see the new code (docs/review-2026-12-19.md, D1). `lazy`
/// does the running, on core 1 where there is one, spinning between turns, so
/// that this program maps from another core.
fn code(boot: &Boot) -> Result<(), &'static str> {
    use core::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};
    use user::link::lazy::{AT, CODE_AT, CODE_REGION_AT, DONE, GO, MAILBOX, RUN_CODE, STOP};

    let mail_memory = allocate(1).map_err(|_| "code: no mailbox")?;
    user::map(mail_memory, WRITE_MAILBOX_AT).map_err(|_| "code: no mailbox")?;
    let frames = [
        allocate(1).map_err(|_| "code: no frame")?,
        allocate(1).map_err(|_| "code: no frame")?,
    ];
    for (n, &frame) in frames.iter().enumerate() {
        user::map(frame, WRITE_CODE_AT + n * 4096).map_err(|_| "code: could not map the frame")?;
    }
    let budget = split(BUDGET, LODGER_PAGES).map_err(|_| "code: no budget")?;
    let program = Program {
        name: "lazy",
        image: boot.image("lazy"),
        argument: RUN_CODE,
        capabilities: &[give(budget, abi::BUDGET_SLOT as u64, SPEND, 0)],
    };
    let mut ready = Ok(());
    let started = spawn_then(&program, budget, &mut |child| {
        ready = domain_ceiling(child, CODE_PRIORITY)
            .and_then(|()| map_into(child, mail_memory, MAILBOX as u64, abi::access::READ_WRITE));
    })
    .map_err(|_| "code: could not start lazy")?;
    ready.map_err(|_| "code: could not set lazy up")?;
    let child = started.child;
    // Pinned to core 1 above everything, where there is a core 1.
    let context = create_context(BUDGET).map_err(|_| "code: no context")?;
    let pinned = context_set(context, CODE_PRIORITY, 1).is_ok();
    if pinned {
        context_bind(context, started.thread).map_err(|_| "code: not bound")?;
    }
    let endpoint = create_endpoint(BUDGET).map_err(|_| "code: no endpoint")?;
    let region = user::pager::create(child, CODE_REGION_AT as u64, 1, abi::access::READ_EXECUTE, PATIENCE)
        .map_err(|_| "code: could not reserve a region")?;
    user::pager::attach(region, [Some(frames[1]), None], endpoint, 1).map_err(|_| "code: could not attach")?;

    // SAFETY: the mailbox is mapped there, and used only atomically.
    let mail = unsafe { &*(WRITE_MAILBOX_AT as *const [AtomicU64; 3]) };
    // One core takes turns by time slices: fewer of them there.
    let rounds: u16 = if pinned { 200 } else { 8 };
    let (mut turn, mut stale) = (0u64, [0u32; 2]);
    for round in 0..rounds {
        for (way, at) in [CODE_AT, CODE_REGION_AT].into_iter().enumerate() {
            turn += 1;
            let value = round * 2 + way as u16 + 1;
            write_code(WRITE_CODE_AT + way * 4096, value);
            let through = if way == 0 {
                let through = derive(frames[0], READ | EXECUTE, 0).map_err(|_| "code: could not derive")?;
                map_into(child, through, CODE_AT as u64, abi::access::READ_EXECUTE)
                    .map_err(|_| "code: could not map the code")?;
                Some(through)
            } else {
                user::pager::map(region, 0, 0, 0, 1, abi::access::READ_EXECUTE)
                    .map_err(|_| "code: REGION_MAP failed")?;
                None
            };
            mail[AT].store(at as u64, Relaxed);
            mail[GO].store(turn, Release);
            let give_up = clock() + PATIENCE;
            let answer = loop {
                let done = mail[DONE].load(Acquire);
                if done >> 32 == turn {
                    break done as u32;
                }
                if clock() > give_up {
                    return Err("code: lazy did not run it");
                }
                core::hint::spin_loop();
            };
            stale[way] += u32::from(answer != u32::from(value));
            if let Some(through) = through {
                revoke(through).map_err(|_| "code: could not unmap")?;
                delete(through).map_err(|_| "code: could not delete")?;
            } else {
                while !user::pager::unmap_step(region, 0, 1).map_err(|_| "code: could not unmap")? {}
            }
        }
    }
    mail[GO].store(STOP, Release);
    // It ends on its own at `STOP`, and may have already.
    let _ = domain_end(child);
    if stale != [0, 0] {
        println!("root: WRONG, code: old code ran {} times after MAP_INTO, {} after REGION_MAP", stale[0], stale[1]);
    } else if pinned {
        println!("root: code: a frame remapped as code from another core ran the new code, {rounds} times each way");
    } else {
        println!("root: code: a frame remapped as code ran the new code, {rounds} times each way, on one core");
    }
    // Deleting a memory capability unmaps what was mapped through it.
    for slot in [region, endpoint, context, started.thread, child, budget, frames[0], frames[1], mail_memory] {
        delete(slot).map_err(|_| "code: could not delete")?;
    }
    Ok(())
}

/// Pages of the `scale` program, which measures with them: it needs a machine
/// of 512 MiB.
const SCALE_PAGES: usize = 20_000;

/// Starts `scale`, which alone is built into a kernel that measures, with a
/// copy of its own image to start its parts from, above them in priority.
fn scale(boot: &Boot) -> Result<(), &'static str> {
    let (_, image) = boot
        .entries()
        .find(|&(name, _)| name == "scale")
        .ok_or("no image")?;
    let bytes = boot.image("scale");
    let budget = split(BUDGET, SCALE_PAGES).map_err(|_| "no budget")?;
    let capabilities = [
        give(image, 1, READ, 0),
        give(budget, abi::BUDGET_SLOT as u64, ALL, 0),
    ];
    let program = Program {
        name: "scale",
        image: bytes,
        // As `scale`'s argument: the parent, with the image's length.
        // Its case field asks for the measurement cases.
        argument: (bytes.len() << 24 | usize::from(!boot.image("bench").is_empty()) << 4) as u64,
        capabilities: &capabilities,
    };
    let mut ceiling = Ok(());
    let started = spawn_then(&program, budget, &mut |child| {
        ceiling = domain_ceiling(child, PRIORITY_CEILING);
    })
    .map_err(|_| "could not start it")?;
    ceiling.map_err(|_| "no ceiling")?;
    let context = create_context(BUDGET).map_err(|_| "no context")?;
    context_set(context, SCALE_PRIORITY, 0).map_err(|_| "no priority")?;
    // The context stays bound while this capability does, so it is kept.
    context_bind(context, started.thread).map_err(|_| "not bound")?;
    let never = create_notification(BUDGET).map_err(|_| "no notification")?;
    loop {
        let info = domain_info(started.child).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            return Ok(());
        }
        let _ = wait_until(never, u64::MAX, clock() + 100_000_000);
    }
}

/// Over everything `scale` starts.
const SCALE_PRIORITY: u64 = 6;

/// Pages of the console and of the shell, which pays for what it runs.
const CONSOLE_PAGES: usize = 256;
const SHELL_PAGES: usize = 4096;

/// The serial port: its registers or ports, its interrupt line and the first
/// port (0 for registers).
#[cfg(target_arch = "aarch64")]
fn serial_port(boot: &Boot) -> Result<(u64, u64, u16), &'static str> {
    // The console's UART, as the device tree names it.
    let tree = boot.image("devicetree");
    let (base, line) = fdt::console_uart(tree).ok_or("no serial port in the device tree")?;
    let memory = device_memory(CONTROL_SLOT as u64, base, 1).map_err(|_| "no registers")?;
    let interrupt =
        interrupt_create(CONTROL_SLOT as u64, u64::from(line)).map_err(|_| "no interrupt")?;
    Ok((memory, interrupt, 0))
}

#[cfg(target_arch = "x86_64")]
fn serial_port(_: &Boot) -> Result<(u64, u64, u16), &'static str> {
    // COM1 and its ISA interrupt, which are fixed on a PC: no ACPI tables are
    // read (docs/devices.md). The console finds out whether there is a port.
    const PORT: u16 = 0x3f8;
    const LINE: u64 = 4;
    let ports = ports_create(CONTROL_SLOT as u64, PORT, 8).map_err(|_| "no ports")?;
    let interrupt = interrupt_create(CONTROL_SLOT as u64, LINE).map_err(|_| "no interrupt")?;
    Ok((ports, interrupt, PORT))
}

/// The PS/2 keyboard: its data and command ports and its interrupt, fixed on a
/// PC. The console finds out whether there is a controller.
#[cfg(target_arch = "x86_64")]
fn keyboard() -> Option<[u64; 3]> {
    let control = CONTROL_SLOT as u64;
    Some([
        ports_create(control, 0x60, 1).ok()?,
        ports_create(control, 0x64, 1).ok()?,
        interrupt_create(control, 1).ok()?,
    ])
}

#[cfg(target_arch = "aarch64")]
fn keyboard() -> Option<[u64; 3]> {
    None
}

/// Checks that the device tree this program is given holds no seed.
#[cfg(target_arch = "aarch64")]
fn seeds_erased(boot: &Boot) {
    // The kernel took the seeds a boot loader left in the device tree and
    // removed them before it gave the tree to anyone
    // (docs/entropy-and-time.md): this program is the first to see it. The
    // properties are gone, not zeroed: a seed of zeroes is still a property
    // somebody could take for a seed.
    let tree = boot.image("devicetree");
    if [&b"rng-seed"[..], b"kaslr-seed"].iter().any(|name| fdt::chosen(tree, name).is_some()) {
        println!("root: WRONG, the device tree still holds a seed property");
    } else {
        println!("root: the device tree holds no seed property");
    }
}

/// Starts the console and the shell (docs/terminal.md). The shell gets the
/// images, in the slots the boot information names, and the console.
fn interactive(boot: &Boot) -> Result<(), &'static str> {
    use user::link::console::{self, Argument};
    #[cfg(target_arch = "aarch64")]
    seeds_erased(boot);
    let (device, interrupt, port) = serial_port(boot)?;
    let service = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let mut capabilities = [give(service, console::SERVICE, RECEIVE, 0); 7];
    capabilities[1] = give(device, console::DEVICE, ALL, 0);
    capabilities[2] = give(interrupt, console::INTERRUPT, CONTROL, 0);
    let mut count = 3;
    let mut argument = Argument {
        port,
        ..Argument::default()
    };
    // The screen, without which there is still the serial port.
    if let Some(screen) = boot.screen
        && let Ok(memory) = device_memory(CONTROL_SLOT as u64, screen.base, screen.pages())
    {
        capabilities[count] = give(memory, console::SCREEN, ALL, 0);
        count += 1;
        argument.width = screen.width;
        argument.height = screen.height;
        argument.stride = screen.stride;
        argument.layout = screen.layout;
    }
    if let Some([data, command, line]) = keyboard() {
        for (from, to, rights) in [
            (data, console::KEYBOARD_DATA, ALL),
            (command, console::KEYBOARD_COMMAND, ALL),
            (line, console::KEYBOARD_INTERRUPT, CONTROL),
        ] {
            capabilities[count] = give(from, to, rights, 0);
            count += 1;
        }
        argument.keyboard = true;
    }
    start(
        boot,
        "console",
        argument.pack(),
        &capabilities[..count],
        CONSOLE_PAGES,
    )
    .ok_or("no console")?;
    // The information, the console and the images.
    let mut capabilities = [give(INFO_SLOT as u64, INFO_SLOT as u64, READ, 0); abi::SLOTS - 1];
    capabilities[1] = give(service, user::link::shell::CONSOLE, SEND | GRANT, 0);
    let mut count = 2;
    for (name, slot) in boot.entries() {
        // The shell does not run these, and has slots for better: it keeps two
        // for every program that runs.
        if ["console", "shell", "devicetree"].contains(&name) {
            continue;
        }
        capabilities[count] = give(slot, slot, READ, 0);
        count += 1;
    }
    start(boot, "shell", 0, &capabilities[..count], SHELL_PAGES).ok_or("no shell")?;
    Ok(())
}

/// Pages of the file service: its pool (4 MiB), eight sessions' buffers, a
/// heap of 12 MiB in one piece, and their tables.
const FILES_PAGES: usize = 6144;
/// How long the file service's test may take, on an emulator.
const FILES_PATIENCE: u64 = 120_000_000_000;
/// The grant of the test's clients: every right over the root folder
/// (`nacre_fs::Rights`), and a number above them to tell clients apart.
const FILES_GRANT: u64 = 0x1_0000 | 0x7ff;

/// Starts `name` from the image `image` on a budget of its own, which is
/// kept so that it can be destroyed: the child and the budget.
fn start_kept(boot: &Boot, name: &str, image: &str, argument: u64, capabilities: &[Give], pages: usize) -> Result<(u64, u64), &'static str> {
    start_kept_then(boot, name, image, argument, capabilities, pages, &mut |_| {})
}

fn start_kept_then(boot: &Boot, name: &str, image: &str, argument: u64, capabilities: &[Give], pages: usize,
                   ready: &mut dyn FnMut(u64)) -> Result<(u64, u64), &'static str> {
    let budget = split(BUDGET, pages).map_err(|_| "no budget")?;
    let mut gives = [give(budget, abi::BUDGET_SLOT as u64, SPEND, 0); 4];
    gives[..capabilities.len()].copy_from_slice(capabilities);
    let program = Program {
        name,
        image: boot.image(image),
        argument,
        capabilities: &gives[..capabilities.len() + 1],
    };
    let spawned = spawn_then(&program, budget, ready).map_err(|_| "could not start it")?;
    let _ = delete(spawned.thread);
    Ok((spawned.child, budget))
}

/// The file service on a pool in memory (`docs/filesystem-service.md`), and
/// its test. A client is ended in the middle of a transaction first, by the
/// destruction of its budget. A second client then fills every session and
/// exits on its own, between requests. The test finds the service there,
/// with what each client committed and nothing of what either had open.
/// Alone, as the checks before it are: the clients run one after another,
/// and each is gone before the next starts.
fn files(boot: &Boot) -> Result<(), &'static str> {
    use user::files::wiring;
    let endpoint = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    // What the clients are given is derived from this one, which cannot
    // receive: when the service ends, nothing else holds the endpoint open,
    // and a client that calls is told so.
    let grants = derive(endpoint, SEND | GRANT, 0).map_err(|_| "no capability for grants")?;
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let service = [give(endpoint, wiring::SERVICE, ALL, 0), give(CLOCK_SLOT as u64, wiring::CLOCK, READ, 0)];
    let (served, service_budget) =
        start_kept(boot, "files", "files", wiring::ROLE_SERVICE as u64, &service, FILES_PAGES)?;
    // This program has few slots left beside the images': nothing is kept
    // that is not needed again. The service's budget is what ends it.
    for slot in [endpoint, served] {
        delete(slot).map_err(|_| "could not delete")?;
    }

    let client = [give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT), give(report, wiring::REPORT, SEND, 0)];
    let (victim, victim_budget) = start_kept(boot, "fileclient", "files", wiring::ROLE_VICTIM as u64, &client, PAGES)?;
    let got = receive(report, answer, 0, clock() + FILES_PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == wiring::READY) {
        return Err("the file service's client did not say it was ready");
    }
    reply(answer, &Message::new(wiring::READY, [0; 4])).map_err(|_| "could not answer")?;
    // It writes without pause now. A few milliseconds on, it is gone.
    let until = clock() + 5_000_000;
    while clock() < until {}
    destroy(victim_budget).map_err(|_| "could not destroy the client's budget")?;
    if domain_info(victim) != Err(Error::Gone) {
        return Err("something of the client is left");
    }
    for slot in [victim, victim_budget, report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    println!("root: ended a client of the file service in the middle of a transaction");

    // Every place, then the domain ends while the service is waiting. The
    // budget is destroyed only after the domain has ended: that is cleanup,
    // and the idle rule (60 seconds) has no time to free a place instead.
    let report = create_endpoint(BUDGET).map_err(|_| "no endpoint")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let between_client = [give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT), give(report, wiring::REPORT, SEND, 0)];
    let (between, between_budget) =
        start_kept(boot, "filebetween", "files", wiring::ROLE_BETWEEN as u64, &between_client, PAGES)?;
    let got = receive(report, answer, 0, clock() + FILES_PATIENCE);
    if !matches!(got, Ok(ref got) if got.message.label == wiring::READY) {
        return Err("the client that should exit between requests did not say it was ready");
    }
    reply(answer, &Message::new(wiring::READY, [0; 4])).map_err(|_| "could not answer")?;
    let give_up = clock() + 2_000_000_000;
    loop {
        let info = domain_info(between).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            break;
        }
        if clock() > give_up {
            return Err("the client that should have exited between requests did not");
        }
    }
    destroy(between_budget).map_err(|_| "could not destroy the exited client's budget")?;
    for slot in [between, between_budget, report, answer] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    println!("root: a client of the file service exited between requests");

    let mut reservation = None;
    let (test, test_budget) = start_kept_then(boot, "filetest", "files", wiring::ROLE_TEST as u64,
        &client[..1], PAGES, &mut |child| {
            reservation = Some(user::pager::create(child, wiring::REGION_AT as u64, 1,
                abi::access::READ_ONLY, FILES_PATIENCE).and_then(|region| {
                domain_give(child, region, wiring::REGION, user::rights::PAGE, 0)?;
                Ok(region)
            }));
        })?;
    let region = reservation.ok_or("test not prepared")?.map_err(|_| "no file region")?;
    let give_up = clock() + FILES_PATIENCE;
    loop {
        let info = domain_info(test).map_err(|_| "no information")?;
        if info.state == abi::domain::state::ENDED {
            break;
        }
        if clock() > give_up {
            let _ = destroy(test_budget);
            let _ = destroy(service_budget);
            return Err("the file service's test did not end");
        }
    }
    delete(region).map_err(|_| "could not release file region")?;
    destroy(test_budget).map_err(|_| "could not destroy the test's budget")?;
    // Had the service stopped by itself it would have said so, and the
    // matrix looks for that line.
    destroy(service_budget).map_err(|_| "could not destroy the file service's budget")?;
    for slot in [service_budget, test, test_budget, grants] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    println!("root: the file service ran its test and went with its budget");
    Ok(())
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

/// How long the storage manager may take, including the driver's own waits.
const VIRTIO_PATIENCE: u64 = 60_000_000_000;
/// The longest `wait_ended` sleeps between two looks.
const LONGEST_PAUSE: u64 = 100_000_000;

/// Starts the driver, the storage manager, the EFI updater, and the file
/// service on the data partition.
fn virtio(boot: &Boot) -> Result<(), &'static str> {
    // The NVMe driver's endpoint, until the drive has been shut down: when
    // something fails on the way, the drive is still shut down before this
    // returns, so that a failed run does not end with power cut at a drive
    // with a volatile cache full.
    let mut asked = None;
    let result = virtio_steps(boot, &mut asked);
    if let Some(endpoint) = asked
        && result.is_err()
    {
        let _ = nvme_shutdown(endpoint);
    }
    result
}

fn virtio_steps(boot: &Boot, asked: &mut Option<u64>) -> Result<(), &'static str> {
    use user::files::wiring;
    // The NVMe driver instead, where there is a function it may have
    // (docs/design-nvme.md). The EFI partition of such a disk is another
    // system's: it is handed out read-only and nothing updates it.
    let nvme = !boot.image("nvme").is_empty() && nvme_there();
    let name = if nvme { "nvme" } else { "block" };
    let driver_ep = create_endpoint(BUDGET).map_err(|_| "virtio-blk could not make an endpoint")?;
    let client_ep = create_endpoint(BUDGET).map_err(|_| "could not make a client endpoint")?;
    let files_ep = create_endpoint(BUDGET).map_err(|_| "could not make a files endpoint")?;
    let driver = [
        give(CONTROL_SLOT as u64, 0, CONTROL, 0),
        give(driver_ep, 1, RECEIVE, 0),
    ];
    // The NVMe driver's bring-up is deeper than the usual first stack allows
    // with any margin.
    let block = start_on(boot, name, 0, &driver, PAGES, DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("the disk driver did not start")?;
    if nvme {
        *asked = Some(driver_ep);
    }
    // Reading the disk and validating GPT can outlast a client's first
    // request deadline. Start those clocks only when store can receive.
    let partitions = create_notification(BUDGET).map_err(|_| "no storage readiness notification")?;
    // The clients hold the driver's endpoint badged already: a holder may add
    // a badge once, so an unbadged one could derive the shutdown badge.
    let store_cap = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the driver for the storage manager")?;
    let manager = [
        give(partitions, 2, SIGNAL, 0),
        give(store_cap, 0, SEND | GRANT, 0),
        give(client_ep, 1, RECEIVE, 0),
    ];
    let store = start(boot, "store", u64::from(nvme), &manager, 2048).ok_or("storage manager did not start")?;
    // The child holds its own; this slot is for the next capability.
    delete(store_cap).map_err(|_| "could not release the storage manager's capability")?;
    // `store` makes a handful of driver calls (INFO, OPEN, the table's reads),
    // each answered within `DRIVER_CALL_WAIT_NS` or failed; the first failure
    // ends its discovery. So one call at its longest, then the time to give up
    // and exit, bounds the wait; slow successes are not what this is for.
    wait_until(partitions, 0, clock().saturating_add(2 * nacre_blk::DRIVER_CALL_WAIT_NS))
        .map_err(|_| "storage manager did not finish partition discovery")?;
    delete(partitions).map_err(|_| "could not release storage readiness notification")?;
    let esp_cap = derive(client_ep, SEND | GRANT, 1).map_err(|_| "could not badge the EFI partition")?;
    let data_cap = derive(client_ep, SEND | GRANT, 2).map_err(|_| "could not badge the data partition")?;
    let esp = if nvme {
        None
    } else {
        let esp = start(boot, "esp", 0, &[give(esp_cap, 0, SEND | GRANT, 0)], PAGES);
        Some(esp.ok_or("the EFI updater did not start")?)
    };
    let grants = derive(files_ep, SEND | GRANT, 0).map_err(|_| "no capability for grants")?;
    let service = [
        give(files_ep, wiring::SERVICE, ALL, 0),
        give(data_cap, 2, SEND | GRANT, 0),
    ];
    let files = start_files(boot, wiring::ROLE_DISK_SERVICE as u64, &service).ok_or("the file service did not start")?;
    // The `storage-bench` kernel's marker: the client on the data partition
    // is the bench, not the boot counter (`docs/storage-bench.md`).
    let bench = !boot.image("sbench").is_empty();
    let note = start(
        boot,
        "files",
        if bench { wiring::ROLE_BENCH } else { wiring::ROLE_NOTE } as u64,
        &[give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT)],
        PAGES,
    )
    .ok_or("the data partition client did not start")?;
    if let Some(esp) = esp {
        wait_ended(esp, "the EFI updater did not end")?;
    }
    // A pool the size of a laptop's partition takes the client longer than a
    // test's, in an emulator most of all.
    wait_ended_for(note, "the data partition client did not end", 10 * VIRTIO_PATIENCE)?;
    // The bench's client holds a buffer and a heap: given back now, for the
    // second start of the file service (the other client is small).
    let note = if bench {
        delete(note).map_err(|_| "could not release the bench client")?;
        None
    } else {
        Some(note)
    };
    domain_end(files).map_err(|_| "the file service did not end")?;
    wait_ended(files, "the file service did not end")?;
    // Both ranges, while the storage manager is still the driver's client.
    // A disk with no partition of the pool type has none to hand out.
    let range = match take_range(data_cap) {
        Ok(range) => Some(range),
        Err(what) => {
            println!("root: no range for the data partition ({what}); the file service is not started again");
            None
        }
    };
    let ready = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let go = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let bound_cap = derive(client_ep, SEND | GRANT, 1).map_err(|_| "could not badge the EFI partition")?;
    let bound_driver = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the driver for the range client")?;
    let bound = start(
        boot,
        "bound",
        u64::from(nvme),
        &[
            give(bound_cap, 0, SEND | GRANT, 0),
            give(bound_driver, 1, SEND | GRANT, 0),
            give(ready, 2, SIGNAL, 0),
            give(go, 3, WAIT, 0),
        ],
        PAGES,
    )
    .ok_or("the range client did not start")?;
    delete(bound_driver).map_err(|_| "could not release the range client's capability")?;
    let give_up = clock().saturating_add(VIRTIO_PATIENCE);
    wait_until(ready, 0, give_up).map_err(|_| "the range client did not take its range")?;
    domain_end(store).map_err(|_| "storage manager did not end")?;
    signal(go).map_err(|_| "could not release the range client")?;
    wait_ended(bound, "the range client did not end")?;
    // What the first start and its helpers left is not needed again. This
    // program has few slots, and a supervised service keeps several.
    for held in [files, store, bound, bound_cap, ready, go, client_ep, esp_cap, data_cap].into_iter().chain(esp).chain(note) {
        delete(held).map_err(|_| "virtio-blk could not delete")?;
    }
    // The pool is already on the partition. This start calls the driver, and
    // is supervised: the root task keeps its budget, the endpoint and an
    // instance node, and starts another instance if this one dies
    // (`docs/design-restart.md` 6.1, `docs/restart-r3.md`).
    let mut again = None;
    if let Some(range) = range {
        if bench {
            // The bench's reopen start is not supervised: it measures, and a
            // restart would measure something else (`docs/restart-r3.md`).
            unsupervised_files(boot, files_ep, grants, driver_ep, range, true)?;
        } else {
            supervised_files(boot, files_ep, grants, driver_ep, range)?;
        }
        again = Some(range);
    }
    // An NVMe driver that can write ends the way a drive wants to be ended:
    // flushed and shut down, so that power may be removed. It then ends by
    // itself; one with nothing to shut down is ended here, as the other
    // driver is.
    let shut = nvme && nvme_shutdown(driver_ep).is_ok();
    *asked = None;
    if !shut {
        domain_end(block).map_err(|_| "virtio-blk did not end")?;
    }
    wait_ended(block, "virtio-blk did not end")?;
    for held in [block, driver_ep, files_ep, grants].into_iter().chain(again)
    {
        delete(held).map_err(|_| "virtio-blk could not delete")?;
    }
    Ok(())
}

/// The second start of the file service as it was before R3: no supervision,
/// the client is the bench's reopening one (`bench`) or the second reader. Both
/// the service and the client are given up (deleted) when the client has ended.
fn unsupervised_files(boot: &Boot, files_ep: u64, grants: u64, driver_ep: u64, range: u64, bench: bool) -> Result<(), &'static str> {
    use user::files::wiring;
    let files_driver = derive(driver_ep, SEND | GRANT, nacre_blk::CLIENT_BADGE).map_err(|_| "could not badge the driver for the file service")?;
    let direct = [
        give(files_ep, wiring::SERVICE, ALL, 0),
        give(files_driver, 2, SEND | GRANT, 0),
        give(range, 3, READ, 0),
    ];
    let files = start_files(boot, wiring::argument(wiring::ROLE_DISK_RANGE, 1), &direct)
        .ok_or("the file service did not start again")?;
    delete(files_driver).map_err(|_| "could not release the file service's capability")?;
    let reread = start(
        boot,
        "files",
        if bench { wiring::ROLE_BENCH_REOPEN } else { wiring::ROLE_REREAD } as u64,
        &[give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT)],
        PAGES,
    )
    .ok_or("the second reader did not start")?;
    wait_ended(reread, "the second reader did not end")?;
    domain_end(files).map_err(|_| "the file service did not end")?;
    for slot in [files, reread] {
        delete(slot).map_err(|_| "could not delete")?;
    }
    Ok(())
}

/// What wakes the supervisor of the file service: bits of one notification.
mod ev {
    /// The service's domain ended (`DOMAIN_NOTIFY`, `docs/design-restart.md` 4).
    pub const FILES_ENDED: u64 = 1;
    /// An instance says it serves.
    pub const SERVING: u64 = 2;
    /// The client ended.
    pub const CLIENT_ENDED: u64 = 4;
    /// The restart-test client asks for the service to be ended.
    pub const KILL: u64 = 8;
}

/// One running instance of the supervised file service. Everything the
/// supervisor needs to end it for good: its budget (kept, with `DESTROY`) and
/// the nodes its endpoint and driver capabilities hang from
/// (`docs/design-restart.md` 6.2).
struct FilesInstance {
    domain: u64,
    budget: u64,
    node: u64,
    /// The driver capability's node: revoking it takes the instance's copy
    /// back, so a dead instance holds nothing of the driver.
    driver_node: u64,
}

/// Starts instance `instance` of the file service on the partition's range,
/// through the driver. Its endpoint capability is derived from a node of its
/// own, which derives from the endpoint the root task keeps with `RECEIVE`;
/// the driver capability likewise, badged with `nacre_blk::client_badge`.
fn start_files_instance(
    boot: &Boot,
    files_ep: u64,
    driver_ep: u64,
    range: u64,
    events: u64,
    instance: u32,
) -> Option<FilesInstance> {
    use user::files::wiring;
    let node = derive(files_ep, ALL, 0).ok()?;
    let Ok(driver_node) = derive(driver_ep, SEND | GRANT, nacre_blk::client_badge(instance)) else {
        let _ = delete(node);
        return None;
    };
    let gives = [
        give(node, wiring::SERVICE, ALL, 0),
        give(driver_node, 2, SEND | GRANT, 0),
        give(range, 3, READ, 0),
        give(events, wiring::SERVING, SIGNAL, ev::SERVING),
    ];
    let argument = wiring::argument(wiring::ROLE_DISK_RANGE, instance);
    let Some((domain, budget)) =
        start_on_kept(boot, "files", argument, &gives, FILES_PAGES, DEEP_STACK_PAGES, &mut |_| {})
    else {
        let _ = delete(node);
        let _ = delete(driver_node);
        return None;
    };
    let running = FilesInstance { domain, budget, node, driver_node };
    if user::domain_notify(domain, events, ev::FILES_ENDED).is_err() {
        println!("root: could not ask to be told of the end of the file service");
        end_and_reap_with(running, driver_ep);
        return None;
    }
    Some(running)
}

/// Steps 3 and 4 of a restart, for an instance that has ended: the driver
/// has finished any request of it (one round trip: it serves one at a time),
/// then its budget is destroyed (its buffer goes from the driver's DMA space),
/// then its nodes are revoked, which takes everything the instance derived
/// with them (session and grant capabilities of clients). The files service
/// owns no DMA space, so there is none to check (step 5, which a driver's
/// restart needs).
fn reap_files_instance(dead: FilesInstance, driver_ep: u64) {
    // A request of the dead instance may be in flight in the driver, into a
    // buffer its budget pays for. Destroying the budget under it would fault
    // the transfer; the round trip returns after the driver has finished it.
    let info = Message::new(nacre_blk::op::INFO, [0; 4]);
    if call(driver_ep, &info, 0, clock().saturating_add(nacre_blk::DRIVER_CALL_WAIT_NS)).is_err() {
        println!("root: the driver did not answer before the dead file service's budget was destroyed");
    }
    let _ = destroy(dead.budget);
    let _ = revoke(dead.node);
    let _ = revoke(dead.driver_node);
    for slot in [dead.node, dead.driver_node, dead.budget, dead.domain] {
        let _ = delete(slot);
    }
}

/// Waits until `deadline` on a notification nothing signals.
fn sleep_until(deadline: u64) {
    if let Ok(never) = create_notification(BUDGET) {
        let _ = wait_until(never, u64::MAX, deadline);
        let _ = delete(never);
    }
}

/// What `supervised_files` holds, so that every way out can end and reap it.
struct Supervised {
    events: u64,
    current: Option<FilesInstance>,
    client: Option<u64>,
}

/// The file service on the data partition, through the driver, supervised
/// while its client runs: the second reader, or with the `restart-test`
/// kernel (the boot options file names `kill-seed`) a client that has the
/// service ended among its commits. A death restarts it as instance 2, 3, and
/// so on, by `nacre_supervise`'s policy. Whatever happens, the service and the
/// client are ended and reaped before this returns.
fn supervised_files(boot: &Boot, files_ep: u64, grants: u64, driver_ep: u64, range: u64) -> Result<(), &'static str> {
    let events = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let mut held = Supervised { events, current: None, client: None };
    let result = supervise_loop(boot, files_ep, grants, driver_ep, range, &mut held);
    if let Some(client) = held.client.take() {
        let _ = domain_end(client);
        let _ = delete(client);
    }
    if let Some(running) = held.current.take() {
        end_and_reap_with(running, driver_ep);
    }
    let _ = delete(held.events);
    result
}

/// Ends an instance that may be running, waits (bounded) for the end, and
/// reaps it. For the paths that give up.
fn end_and_reap_with(instance: FilesInstance, driver_ep: u64) {
    let _ = domain_end(instance.domain);
    let until = clock().saturating_add(10_000_000_000);
    while domain_info(instance.domain).is_ok_and(|info| info.state != abi::domain::state::ENDED) && clock() < until {
        sleep_until(clock().saturating_add(1_000_000));
    }
    reap_files_instance(instance, driver_ep);
}

fn supervise_loop(
    boot: &Boot,
    files_ep: u64,
    grants: u64,
    driver_ep: u64,
    range: u64,
    held: &mut Supervised,
) -> Result<(), &'static str> {
    use nacre_supervise::{Action, FILES_MAX_INSTANCE, Spec, Supervisor, kills};
    use user::files::wiring;
    let events = held.events;
    // Instance 1 is the one the first start's number 0 is followed by.
    let spec = Spec { max_instance: FILES_MAX_INSTANCE, depends_on: 0 };
    let mut policy = Supervisor::<1>::new_at([spec], 1).ok_or("no supervisor")?;
    held.current = Some(
        start_files_instance(boot, files_ep, driver_ep, range, events, 1).ok_or("the file service did not start again")?,
    );
    let options = match kills::parse_options(boot.image("options")) {
        Ok(options) => options,
        Err(why) => {
            println!("root: WRONG, the boot options for the restart test: {why}");
            return Err("bad restart-test options");
        }
    };
    let grant = give(grants, wiring::SERVICE, SEND | GRANT, FILES_GRANT);
    let (argument, caps): (u64, &[Give]) = match options {
        None => (wiring::ROLE_REREAD as u64, &[grant]),
        Some(o) if o.stale => (wiring::client_argument(wiring::ROLE_STALE, 1, o.seed), &[grant, give(events, wiring::KILL, SIGNAL, ev::KILL)]),
        Some(o) => (wiring::client_argument(wiring::ROLE_RESTART, o.kills, o.seed), &[grant, give(events, wiring::KILL, SIGNAL, ev::KILL)]),
    };
    let client = start(boot, "files", argument, caps, PAGES).ok_or("the second reader did not start")?;
    held.client = Some(client);
    user::domain_notify(client, events, ev::CLIENT_ENDED).map_err(|_| "could not ask to be told of the client's end")?;
    let give_up = clock().saturating_add(10 * VIRTIO_PATIENCE);
    let (mut restarts, mut given_up, mut kill_number) = (0u32, false, 0u32);
    let seed = options.map_or(0, |o| o.seed);
    loop {
        let bits = wait_until(events, 0, give_up).map_err(|_| "the second reader did not end")?;
        if bits & ev::SERVING != 0 {
            policy.ready(0, clock());
        }
        if bits & ev::KILL != 0 {
            // Not at once: the client commits meanwhile, so that where the end
            // lands among its requests differs from kill to kill.
            kill_number += 1;
            sleep_until(clock().saturating_add(kills::delay_us(seed, kill_number) * 1000));
            if let Some(running) = &held.current {
                let _ = domain_end(running.domain);
                println!("root: ended the file service, as the test asked");
            }
        }
        if bits & ev::FILES_ENDED != 0
            && let Some(dead) = held.current.take()
        {
            let how = domain_info(dead.domain).map(|info| info.how).unwrap_or(0);
            reap_files_instance(dead, driver_ep);
            let mut action = policy.died(0, clock())[0];
            loop {
                match action {
                    Action::Restart { instance, not_before_ns, .. } => {
                        sleep_until(not_before_ns);
                        held.current = start_files_instance(boot, files_ep, driver_ep, range, events, instance);
                        policy.started(0);
                        if held.current.is_some() {
                            restarts += 1;
                            println!("root: files restarted (instance {instance}, after an end of kind {how})");
                            break;
                        }
                        // It did not start: that is a death of that instance, to the policy.
                        action = policy.died(0, clock())[0];
                    }
                    Action::GiveUp(why) => {
                        println!("root: files given up after {restarts} restarts ({why:?})");
                        given_up = true;
                        // The endpoint closes with its last `RECEIVE`: every client's call is `GONE`.
                        let _ = delete(files_ep);
                        break;
                    }
                    Action::None => break,
                }
            }
        }
        if bits & ev::CLIENT_ENDED != 0 {
            break;
        }
    }
    if let Some(running) = held.current.take() {
        end_and_reap_with(running, driver_ep);
    }
    if restarts != 0 {
        println!("root: the file service was restarted {restarts} times");
    }
    if given_up {
        return Err("the file service was given up on");
    }
    Ok(())
}

/// How long `vnet`'s self-test may take, with its own waits.
const NET_PATIENCE: u64 = 60_000_000_000;

/// The virtio-net hand-over (`docs/design-network.md` 4.1, decision 5).
///
/// The root task, not the driver, finds and claims the function, so `vnet`
/// never holds the device control: with `CONTROL_SLOT` a driver could claim
/// any function and take any BAR or interrupt line, and a compromised
/// network driver is the likeliest compromised driver (the network is the
/// attacker, `docs/design-network.md` 3). `vnet` gets exactly three
/// capabilities: the function (`CONTROL`, which attaches a DMA space and asks
/// for its message, and nothing else), the one BAR that holds every virtio
/// structure (read and write, to map it), and an endpoint to receive on. The
/// root task keeps none of the first two.
///
/// Everything that can be refused without spending the function is checked
/// before the claim, as `block` does: the ids (modern virtio-net only), the
/// kernel's mark (`TRUSTED` refused), and that the common, notify and device
/// structures exist and sit in one BAR. A device whose structures span
/// several BARs is refused: QEMU puts them all in one, and one BAR keeps
/// `vnet`'s table and this check small. After the claim the BAR's size is
/// known, and every structure must lie inside it. The features are read by
/// `vnet` after its reset, so a device without `ACCESS_PLATFORM` still costs
/// the function (open question 5).
fn network(boot: &Boot) -> Result<(), &'static str> {
    // With the service (`net`) in the kernel's images, `vnet` serves it; without,
    // `vnet` runs its own self-test (stage N2).
    let with_net = !boot.image("net").is_empty();
    use abi::dma::quality::{CONFINED, TRUSTED, WEAKER};
    use nacre_virtio::net::{is_net, Refuse};
    use user::link::vnet::{BAR, CONFIG, FUNCTION, NO_ISR, OK, PAGES_SHIFT, SELF_TEST, SERVICE};
    let control = CONTROL_SLOT as u64;
    let mut index = 0;
    let function = loop {
        let Some(function) = user::pci_info(control, index, 0).map_err(|_| "no device control")? else {
            return Err("no virtio-net function");
        };
        match is_net(function.vendor, function.device) {
            Ok(()) => break function,
            Err(Refuse::Transitional) => return Err("virtio-net is transitional (0x1000); refused before the claim"),
            Err(_) => index += 1,
        }
    };
    let mark = function.quality & (CONFINED | WEAKER | TRUSTED);
    if mark & TRUSTED != 0 || mark & CONFINED == 0 {
        return Err("virtio-net is not confined; refused before the claim");
    }
    let region = |which| match user::pci_virtio(control, index, which) {
        Ok(Some(region)) if region.length > 0 => Ok(Some(region)),
        Ok(_) => Ok(None),
        Err(_) => Err("no device control"),
    };
    let (Some(common), Some(notify), Some(device)) = (region(1)?, region(2)?, region(4)?) else {
        return Err("virtio-net lacks a common, notify or device structure; refused before the claim");
    };
    let isr = region(3)?;
    let bar = common.bar;
    if notify.bar != bar || device.bar != bar || isr.as_ref().is_some_and(|isr| isr.bar != bar) {
        return Err("virtio-net structures span several BARs; refused before the claim");
    }
    let word = |offset: u64, length: u64| -> Result<u64, &'static str> {
        let (Ok(offset), Ok(length)) = (u32::try_from(offset), u32::try_from(length)) else {
            return Err("virtio-net structure out of range; refused before the claim");
        };
        Ok(u64::from(offset) | u64::from(length) << 32)
    };
    let multiplier = u32::try_from(notify.multiplier).map_err(|_| "virtio-net notify multiplier out of range")?;
    let isr_offset = match &isr {
        Some(isr) => u32::try_from(isr.offset).map_err(|_| "virtio-net ISR out of range")?.into(),
        None => NO_ISR,
    };
    let words = [
        word(common.offset, common.length)?,
        word(notify.offset, notify.length)?,
        word(device.offset, device.length)?,
        isr_offset | u64::from(multiplier) << 32,
    ];

    let (function_cap, claimed) = user::pci_claim(control, function.address).map_err(|_| "virtio-net could not be claimed")?;
    // From here the function is spent if anything fails: say so and stop.
    let handed = (|| {
        if claimed & (CONFINED | WEAKER | TRUSTED) != mark {
            return Err("virtio-net mark changed at the claim");
        }
        let (base, pages) = match user::pci_info(control, index, usize::from(bar)) {
            Ok(Some(info)) => info.bar,
            _ => return Err("virtio-net lost its function"),
        };
        let bytes = (pages as u64).saturating_mul(4096);
        let inside = |offset: u64, length: u64| offset.checked_add(length).is_some_and(|end| end <= bytes);
        // vnet maps its queue windows 128 MiB after the BAR.
        if !nacre_virtio::net::bar_fits(usize::try_from(bytes).unwrap_or(usize::MAX)) {
            return Err("virtio-net BAR is empty or larger than 128 MiB; refused");
        }
        if base == 0
            || pages == 0
            || !inside(common.offset, common.length)
            || !inside(notify.offset, notify.length)
            || !inside(device.offset, device.length)
            || isr.as_ref().is_some_and(|isr| !inside(isr.offset, 1))
        {
            return Err("virtio-net structures do not fit their BAR");
        }
        let memory = device_memory(control, base, pages).map_err(|_| "virtio-net BAR could not be taken")?;
        Ok((memory, pages as u64))
    })();
    let (memory, pages) = match handed {
        Ok(handed) => handed,
        Err(what) => {
            let _ = delete(function_cap);
            return Err(what);
        }
    };
    let Ok(service) = create_endpoint(BUDGET) else {
        // The function is spent and nobody will use it: neither it nor its
        // registers stay with the root task.
        let _ = delete(function_cap);
        let _ = delete(memory);
        return Err("could not make vnet's endpoint");
    };
    let gives = [
        give(function_cap, FUNCTION, CONTROL, 0),
        give(memory, BAR, READ | user::rights::WRITE, 0),
        give(service, SERVICE, RECEIVE, 0),
    ];
    let argument = if with_net { pages << PAGES_SHIFT } else { SELF_TEST | pages << PAGES_SHIFT };
    let started = start_on(boot, "vnet", argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
    // The root task keeps neither the function nor its registers.
    let _ = delete(function_cap);
    let _ = delete(memory);
    let vnet = started.ok_or("vnet did not start")?;
    let answer = call(service, &Message::new(CONFIG, words), 0, clock().saturating_add(NET_PATIENCE));
    if !matches!(answer, Ok(ref a) if a.label == OK) {
        println!("root: vnet refused the hand-over");
    }
    if with_net {
        net_service(boot, vnet, service)?;
    }
    wait_ended_for(vnet, "vnet did not end", NET_PATIENCE)?;
    let _ = delete(vnet);
    let _ = delete(service);
    println!("root: vnet ended");
    Ok(())
}

/// The network service on the driver (`docs/design-network.md` 6.2, stage
/// N3): `net` gets the only unbadged copy of its endpoint, a send right to
/// `vnet`'s endpoint that carries the one badge `vnet` takes an `ATTACH`
/// through, and the right to read the generator. This program keeps the root
/// grant (badge 1, minted here once, before the unbadged copy goes) and
/// gives it to the test client, `netcheck`, which derives what it needs. It
/// keeps `STOP`, a capability with a badge of its own that no grant has.
/// The address is slirp's documented one (8.3); stage N4's DHCP replaces it.
/// When the test client ends, the service is ended, and the driver, which
/// sees its ring memory go, resets the device and stops.
fn net_service(boot: &Boot, vnet: u64, vnet_ep: u64) -> Result<(), &'static str> {
    use user::link::net::{self as wire, ROOT_BADGE, STOP_BADGE, VNET_BADGE};
    // The stack (about 93 KiB with TCP) is built by value, a few copies deep, before it
    // moves to the heap: room for them.
    const NET_STACK_PAGES: u64 = 192;
    // Nothing restarts it yet: the supervisor will count instances from 0 (docs/design-restart.md 6.2).
    const NET_INSTANCE: u32 = 0;
    let _ = vnet;
    let net_ep = create_endpoint(BUDGET).map_err(|_| "could not make the service's endpoint")?;
    let root_grant = derive(net_ep, SEND | GRANT, ROOT_BADGE).map_err(|_| "could not mint the root grant")?;
    let stop = derive(net_ep, SEND, STOP_BADGE).map_err(|_| "could not mint the STOP capability")?;
    let to_vnet = derive(vnet_ep, SEND | GRANT, VNET_BADGE).map_err(|_| "could not badge the driver's endpoint")?;
    let gives = [
        give(net_ep, wire::SERVICE, ALL, 0),
        give(to_vnet, wire::VNET, SEND | GRANT, 0),
        give(ENTROPY_SLOT as u64, wire::ENTROPY, READ, 0),
    ];
    // The `net-dhcp` kernel carries a marker image: the service asks DHCP for
    // its address (argument 0), and the test client waits for it. Otherwise
    // the address is slirp's, given statically.
    let dhcp = !boot.image("dhcp").is_empty();
    let address = if dhcp {
        wire::argument([0; 4], 0, NET_INSTANCE)
    } else {
        wire::argument([10, 0, 2, 15], 2, NET_INSTANCE)
    };
    let net = start_on(boot, "net", address, &gives, PAGES, NET_STACK_PAGES, &mut |_| {}).ok_or("net did not start")?;
    // Only the service holds the unbadged endpoint from here on.
    let _ = delete(net_ep);
    let _ = delete(to_vnet);
    if boot.image("netcheck").is_empty() {
        return Err("no test client in this kernel");
    }
    // The `net-tcp` kernel's marker makes the test client run the TCP checks
    // (argument 2, on the static address).
    let argument = if dhcp { 1 } else if !boot.image("tcp").is_empty() { 2 } else { 0 };
    // The TCP checks keep 2 KiB buffers on the stack: a deeper one than the default.
    let check = start_on(boot, "netcheck", argument, &[give(root_grant, wire::GRANT, SEND | GRANT, 0)], PAGES, NET_STACK_PAGES, &mut |_| {})
        .ok_or("netcheck did not start")?;
    let _ = delete(root_grant);
    let result = wait_ended_for(check, "netcheck did not end", NET_PATIENCE);
    println!("root: netcheck ended");
    // `STOP`: the service revokes the driver's memory, and the driver resets
    // the device and ends.
    let stopped = call(stop, &Message::new(wire::STOP, [0; 4]), 0, clock().saturating_add(NET_PATIENCE));
    if !matches!(stopped, Ok(ref a) if a.label == 0) {
        println!("root: net did not take STOP");
        let _ = domain_end(net);
    }
    let _ = delete(stop);
    let ended = wait_ended_for(net, "net did not end", NET_PATIENCE);
    let _ = delete(check);
    let _ = delete(net);
    println!("root: net ended");
    result.and(ended)
}

/// The read-only report of an NVMe drive (`docs/laptop-measurements.md`):
/// the driver alone, in its report mode. No storage manager, no file service,
/// no client: nothing that could write.
fn nvme_report(boot: &Boot) -> Result<(), &'static str> {
    let unused = create_endpoint(BUDGET).map_err(|_| "could not make an endpoint")?;
    let driver = [give(CONTROL_SLOT as u64, 0, CONTROL, 0), give(unused, 1, RECEIVE, 0)];
    let report = start_on(boot, "nvme", 2, &driver, PAGES, DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("the NVMe driver did not start")?;
    // A controller that does not answer is waited for twice by the driver, at
    // most about two minutes each.
    wait_ended_for(report, "the NVMe report did not end", 6 * VIRTIO_PATIENCE)
}

/// The NVMe zeroing stick (`docs/design-nvme.md` section 15): the driver
/// alone, in its zero mode. No storage manager, no file service, no client.
fn nvme_zero(boot: &Boot) -> Result<(), &'static str> {
    let unused = create_endpoint(BUDGET).map_err(|_| "could not make an endpoint")?;
    let driver = [give(CONTROL_SLOT as u64, 0, CONTROL, 0), give(unused, 1, RECEIVE, 0)];
    let zero = start_on(boot, "nvme", 3, &driver, PAGES, DEEP_STACK_PAGES, &mut |_| {})
        .ok_or("the NVMe driver did not start")?;
    // Zeroing a window of tens of GiB, reading it back, and a drive's shutdown.
    let ended = wait_ended_for(zero, "the NVMe zeroing did not end", 3600 * 1_000_000_000);
    if ended.is_err() {
        // This driver serves no one, so it cannot be asked to shut down: it is
        // stopped. Nothing it writes can leave the window (the gate), but
        // until it is stopped it may still have been zeroing inside it.
        println!("root: the NVMe zeroing did not end in an hour; stopping the driver. It may still have been zeroing inside the window, so the window may be partly zero: run the zeroing stick again");
        let stopped = domain_end(zero).is_ok();
        println!("root: the NVMe driver is {}", if stopped { "stopped" } else { "NOT stopped: do not trust the drive's state" });
    }
    ended
}

/// Asks the NVMe driver to flush and shut its drive down, and waits for the
/// answer. A driver with nothing to shut down says so and goes on. `Ok` when
/// the driver took the request and has ended its session loop.
fn nvme_shutdown(driver_ep: u64) -> Result<(), &'static str> {
    let sender = derive(driver_ep, SEND, nacre_blk::SHUTDOWN_BADGE).map_err(|_| "no capability to ask the driver to shut down")?;
    let message = Message::new(nacre_blk::op::SHUTDOWN, [0; 4]);
    let answer = call(sender, &message, 0, clock().saturating_add(VIRTIO_PATIENCE));
    let _ = delete(sender);
    match answer {
        Ok(answer) if answer.label == nacre_blk::answer::OK => Ok(()),
        _ => Err("the driver did not shut its drive down"),
    }
}

/// Whether there is an NVMe function (class 01 08 02) a driver may claim
/// confined.
fn nvme_there() -> bool {
    let mut index = 0;
    while let Ok(Some(function)) = user::pci_info(CONTROL_SLOT as u64, index, 0) {
        if function.class == 0x01_0802 && function.quality & abi::dma::quality::CONFINED != 0 {
            return true;
        }
        index += 1;
    }
    false
}

/// `HANDOFF` on a badged storage-manager endpoint. The range capability.
fn take_range(endpoint: u64) -> Result<u64, &'static str> {
    let message = Message::new(nacre_blk::op::HANDOFF, [0; 4]);
    match call(endpoint, &message, 1, clock().saturating_add(VIRTIO_PATIENCE)) {
        Ok(answer) if answer.label == nacre_blk::answer::OK && answer.slots[0] != user::NO_SLOT => {
            Ok(u64::from(answer.slots[0]))
        }
        _ => Err("the storage manager gave no range"),
    }
}

fn wait_ended(domain: u64, what: &'static str) -> Result<(), &'static str> {
    wait_ended_for(domain, what, VIRTIO_PATIENCE)
}

fn wait_ended_for(domain: u64, what: &'static str, patience: u64) -> Result<(), &'static str> {
    let give_up = clock().saturating_add(patience);
    // Never signalled: waiting on it is a sleep, so that the program being
    // waited for has the core.
    let never = create_notification(BUDGET).map_err(|_| what)?;
    // The pause doubles. A deadline that comes preempts whatever best-effort
    // work runs, so on a slow enough machine a program woken every
    // millisecond leaves the others no time to run.
    let mut pause = 1_000_000;
    let ended = loop {
        let info = domain_info(domain).map_err(|_| what)?;
        if info.state == abi::domain::state::ENDED {
            break Ok(());
        }
        if clock() > give_up {
            break Err(what);
        }
        let _ = wait_until(never, u64::MAX, clock().saturating_add(pause));
        pause = (pause * 2).min(LONGEST_PAUSE);
    };
    let _ = delete(never);
    ended
}

fn main(_: usize) {
    let boot = match Boot::read() {
        Ok(boot) => boot,
        Err(error) => {
            println!("root: could not start anything: boot information: {error:?}");
            return;
        }
    };
    // The seed is this program's alone: taken and given up before any other
    // program exists.
    if let Err(what) = boot_seed() {
        println!("root: WRONG, {what}");
    }
    // A kernel built with the shell has a shell image and none of the tests'.
    if !boot.image("shell").is_empty() {
        if let Err(what) = interactive(&boot) {
            println!("root: could not start the shell: {what}");
        }
        return;
    }
    if !boot.image("scale").is_empty() {
        if let Err(what) = scale(&boot) {
            println!("root: WRONG, scale: {what}");
        }
        return;
    }
    // The NVMe zeroing stick carries the driver and this marker alone.
    if !boot.image("zero").is_empty() {
        if let Err(what) = nvme_zero(&boot) {
            println!("nvz: STOPPED: {what}");
        }
        return;
    }
    // The NVMe report stick carries the driver and this marker alone.
    if !boot.image("report").is_empty() {
        if let Err(what) = nvme_report(&boot) {
            println!("nvr: status: STOPPED: {what}");
        }
        return;
    }
    // A kernel built with the `net` feature carries `vnet` alone.
    if !boot.image("vnet").is_empty() {
        if let Err(what) = network(&boot) {
            println!("root: WRONG, {what}");
        }
        return;
    }
    // A kernel built with the `block` feature carries that image alone.
    if !boot.image("block").is_empty() {
        if let Err(what) = virtio(&boot) {
            println!("root: WRONG, {what}");
        }
        return;
    }
    // Before anything else runs, so that a domain slot is certainly free.
    match lodger(&boot) {
        Ok(()) => println!("root: lodger was lent an endpoint, had it revoked and was ended"),
        Err(what) => println!("root: WRONG, {what}"),
    }
    if let Err(what) = stubborn(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = large(&boot) {
        println!("root: WRONG, {what}");
    }
    match many_copies() {
        Ok(()) => println!("root: revoked 20 copies of a capability"),
        Err(what) => println!("root: WRONG, {what}"),
    }
    if let Err(what) = serial(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = lazy(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = code(&boot) {
        println!("root: WRONG, {what}");
    }
    if let Err(what) = entropy_and_time(&boot) {
        println!("root: WRONG, {what}");
    }
    // A kernel that carries the file service's image runs its test, after
    // the clock has been set: the service then sees a time somebody set.
    if !boot.image("files").is_empty() {
        println!("root: starting the file service");
        if let Err(what) = files(&boot) {
            println!("root: WRONG, files: {what}");
        }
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
        // The one program given real-time priorities, before it runs.
        let mut ceiling = |child| {
            if name == "threads" && user::domain_share(child, PRIORITY_CEILING, THREADS_SHARE).is_err() {
                println!("root: WRONG, could not give {name} its ceiling");
            }
        };
        // The heap test takes a block of 2.7 MiB beside the rest.
        let pages = if name == "heap" { 2 * PAGES } else { PAGES };
        if let Some(child) = start_then(&boot, name, argument, capabilities, pages, &mut ceiling) {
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
