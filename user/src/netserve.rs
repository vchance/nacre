//! The serving end of the ring between a network driver and its stack
//! (`docs/design-network.md` 4.4, `docs/design-laptop-network.md` 4.3):
//! `ATTACH` and its refusals, the doorbell, what is owed to the stack, the
//! loop that serves it with its sleep, and the unmap notice. `vnet` and `igb`
//! use it; what touches the device is theirs ([`Served`]).

use crate::mapping::Spot;
use core::sync::atomic::{fence, Ordering::{Relaxed, SeqCst}};

use nacre_virtio::net::{mac_word, Action, Attaches, Backlog, Event, Misuse, Passes, BUFFER, POLL_NS};
use ring::{Bell, Descriptor, Region, Server, Word};

use crate::link::vnet::{ATTACH, BAD, GONE, LINK, OK, POOL_PAGES, RING_PAGES, SERVICE, SHUTDOWN, TX_DONE};
use crate::link::net::VNET_BADGE;
use crate::rights::SIGNAL;
use crate::{
    guarded,
    clock, create_reply, delete, derive, map_with_notice, println, receive, reply, signal, wait_until, Error,
    Message, BUDGET, NO_SLOT,
};

/// Where a driver maps the stack's ring and pools. Each is refused if it is
/// longer than what an `ATTACH` claims (`guarded::reaches_past`), so it does
/// not reach over what follows: the driver has armed the guarded copies before
/// it takes an `ATTACH`.
pub const RING_AT: Spot = crate::spot!(0x6000_0000, 16 << 20);
pub const RX_POOL_AT: Spot = crate::spot!(0x6100_0000, 16 << 20);
pub const TX_POOL_AT: Spot = crate::spot!(0x6200_0000, 16 << 20);
const PAGE: usize = 4096;
/// With an interrupt, a driver still wakes this often for its timers.
pub const TICK_NS: u64 = 20_000_000;
/// How long the stack may take to send `ATTACH` after the hand-over.
const ATTACH_NS: u64 = 30_000_000_000;
/// The driver's notification: bit 0 the device's message, bit 1 the stack's
/// doorbell (the cap the stack is given), bit 2 the unmap notice of the
/// stack's ring memory (4.6).
const BIT_DOORBELL: u64 = 2;
const BIT_UNMAP: u64 = 4;
/// How long a faulted ring access waits for the unmap notice that explains it.
const UNMAP_GRACE_NS: u64 = 1_000_000_000;
/// What the stack's own notification is signalled with when the driver has
/// posted completions (the badge on the cap the stack passes).
const WAKE_ALL: u64 = 7;

/// What the loop needs of a driver.
pub trait Served {
    /// The program's name, in front of what it says.
    const NAME: &'static str;
    /// The notification: bit 0 is the device's message.
    fn note(&self) -> u64;
    /// The ring's memory, for the driver's wake flag.
    fn ring_region(&self) -> Region;
    /// Takes what the stack posted. Whether anything came.
    fn serve(&mut self) -> Result<bool, Stop>;
    /// Takes what the device finished. Whether there is more waiting.
    fn device(&mut self, now: u64) -> Result<bool, Stop>;
    /// Whether the device holds transmit buffers and has completed none for
    /// too long (4.5).
    fn stalled(&mut self, now: u64) -> bool;
    /// Resets the device and brings it up again on the same pools (4.7).
    fn recover(&mut self, now: u64) -> Result<(), Stop>;
    /// After a pass of the loop (4.6).
    fn pace(&mut self, woke: bool, progress: bool) -> Action;
    /// Whether the device has a message interrupt.
    fn has_interrupt(&self) -> bool;
    /// The device's message came.
    fn interrupted(&mut self);
    /// Test build only: the fault the stack asked for.
    #[cfg(feature = "net-crash-test")]
    fn alarm(&mut self) -> &mut crate::crashtest::Alarm;
}

/// The ring's two ends live in one thread here, so neither ever sleeps on
/// the other: only the non-blocking calls are used.
/// With the stack in another program, its doorbell is a signal capability;
/// with the self-test in this one there is nobody to wake.
pub struct NoBell(pub Option<u64>);

impl Bell for NoBell {
    type Error = ();
    fn wait(&mut self) -> Result<(), ()> {
        Ok(())
    }
    fn signal(&mut self) -> Result<(), ()> {
        match self.0 {
            Some(bell) => signal(bell).map_err(drop),
            None => Ok(()),
        }
    }
}

/// Why the driver stopped serving.
pub enum Stop {
    /// The device broke a rule and may not be reset again, or did not
    /// finish a reset: retired (4.7).
    Retired(&'static str),
    /// The stack broke the ring protocol (4.4).
    Stack(Misuse),
    /// The ring itself is unusable.
    Ring,
}

/// Takes the stack's `ATTACH` (4.4): the call through the badge only `root`
/// gave `net`, carrying the ring's memory, the two pools and a signal
/// capability for the stack's notification. Maps them (the ring with an
/// unmap notice: the stack ending ends the round). The answer is held until
/// the device is up, because it carries the MAC. `Ok(None)`: the root task
/// asked, with its own unbadged call, for the driver to stop. A stack that
/// attaches more than `MAX_ATTACHES` times in a minute is not taken (4.7).
#[allow(clippy::type_complexity)]
pub fn wait_attach(name: &str, note: u64, attaches: &mut Attaches) -> Result<Option<(u64, (u64, u64, u64), u64)>, &'static str> {
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    // A call that is refused (not an ATTACH, a stack that attaches too often,
    // memory that cannot be mapped) costs the device nothing: it is answered
    // and the driver goes on waiting, so that a buggy or hostile stack cannot
    // end the driver for the next one. Whatever it lent is deleted.
    loop {
        let got = receive(SERVICE, answer, 4, clock().saturating_add(ATTACH_NS)).map_err(|_| "no ATTACH from the stack")?;
        let m = got.message;
        if got.badge == 0 && m.label == SHUTDOWN {
            let _ = reply(answer, &Message::new(OK, [0; 4]));
            let _ = delete(answer);
            return Ok(None);
        }
        let lent = m.slots.map(u64::from);
        let refuse = |what: &str| {
            println!("{name}: refused a call: {what}");
            let _ = reply(answer, &Message::new(BAD, [0; 4]));
            for slot in lent.into_iter().zip(m.slots).filter(|(_, raw)| *raw != NO_SLOT).map(|(slot, _)| slot) {
                let _ = delete(slot);
            }
        };
        let complete = m.slots.iter().all(|&s| s != NO_SLOT);
        if got.badge != VNET_BADGE
            || m.label != ATTACH
            || !complete
            || m.words[0] != 0
            || m.words[1] != POOL_PAGES as u64
            || m.words[2] != POOL_PAGES as u64
            || m.words[3] != RING_PAGES as u64
        {
            refuse("a bad ATTACH");
            continue;
        }
        if !attaches.allow(clock()) {
            refuse("too many ATTACHes in a minute");
            continue;
        }
        let [ring, rx, tx, bell] = lent;
        // One left over from the last stack's memory, deleted since: it would
        // end this stack's round.
        let _ = wait_until(note, BIT_UNMAP, 0);
        // The unmap notice from each: any of the three going is the stack's end.
        let whole = |memory, at: Spot, pages: usize| {
            let bytes = pages * PAGE;
            map_with_notice(memory, at.at(bytes), note, BIT_UNMAP).is_ok()
                // SAFETY: after this object's window nothing is mapped yet but
                // the rest of the object, if it has one.
                && !unsafe { guarded::reaches_past(at.here(), bytes) }
        };
        if !(whole(ring, RING_AT, RING_PAGES) && whole(rx, RX_POOL_AT, POOL_PAGES) && whole(tx, TX_POOL_AT, POOL_PAGES)) {
            refuse("the stack's memory is longer than claimed, or could not be mapped");
            continue;
        }
        return Ok(Some((answer, (ring, rx, tx), bell)));
    }
}

/// Turns down an `ATTACH` whose memory or ring cannot be used, which is the
/// stack's doing: answers it and deletes what it lent. The device must not
/// reach any of it.
pub fn turn_down(name: &str, why: &str, answer: u64, lent: &[u64]) {
    println!("{name}: refused an ATTACH: {why}");
    let _ = reply(answer, &Message::new(BAD, [0; 4]));
    for &slot in lent {
        let _ = delete(slot);
    }
}

/// Answers an `ATTACH` with the driver's doorbell, the MAC and the link.
pub fn answer_attach(name: &str, answer: u64, note: u64, mac: [u8; 6], link_up: bool) -> Result<(), &'static str> {
    let doorbell = derive(note, SIGNAL, BIT_DOORBELL).map_err(|_| "no doorbell")?;
    let mut mac_and_link = Message::new(OK, [mac_word(mac), u64::from(link_up), 0, 0]);
    mac_and_link.slots[0] = doorbell as u16;
    mac_and_link.flags |= crate::flags::MOVE;
    if reply(answer, &mac_and_link).is_err() {
        println!("{name}: the stack did not take the doorbell");
    }
    println!("{name}: the stack is attached");
    Ok(())
}

/// Posts what the stack is owed and the ring had no room for. A ring that is
/// merely full is not an error: the rest stays owed.
pub fn flush(
    backlog: &mut Backlog,
    server: &mut Server<NoBell>,
    tx_tag: &[u64; 256],
    link_up: bool,
    mac: [u8; 6],
    resets: u64,
) -> Result<(), Stop> {
    if backlog.is_empty() {
        return Ok(());
    }
        let mut broken = false;
        backlog.flush(|event| {
            let d = match event {
                Event::TxDone(id) => Descriptor {
                    opcode: TX_DONE,
                    tag: tx_tag[usize::from(id)],
                    pool: 1,
                    offset: u64::from(id) * BUFFER as u64,
                    ..Descriptor::default()
                },
                Event::Link => Descriptor {
                    opcode: LINK,
                    inline: [u64::from(link_up), mac_word(mac), resets, 0],
                    ..Descriptor::default()
                },
                Event::Gone => Descriptor { opcode: GONE, ..Descriptor::default() },
            };
            match server.try_post(&d) {
                Ok(posted) => posted,
                Err(_) => {
                    broken = true;
                    false
                }
            }
        });
        if broken { Err(Stop::Ring) } else { Ok(()) }
}

/// Serves the stack until it ends or the driver stops: ring in, device,
/// ring out. When idle it says so in the ring's wake flag, looks once more,
/// and only then sleeps on the notification (the doorbell protocol of
/// `docs/ipc.md` 4.8). A stack that ends (its ring memory unmapped), or one
/// that breaks the ring protocol, ends the driver after a device reset: its
/// pools are going away, so no buffer may stay posted. Taking a new `ATTACH`
/// is stage N6's (`cycle`).
pub fn serve_stack<D: Served>(driver: &mut D) -> Result<(), &'static str> {
    let mut passes = Passes::default();
    loop {
        #[cfg(feature = "net-crash-test")]
        driver.alarm().check(D::NAME);
        let now = clock();
        let mut busy = match driver.serve() {
            Ok(any) => any,
            Err(stop) => return gone_or_stopped(driver, stop),
        };
        busy |= match driver.device(now) {
            Ok(more) => more,
            Err(stop) => return gone_or_stopped(driver, stop),
        };
        if driver.stalled(now) {
            println!("{}: TX stalled for 5 s; resetting", D::NAME);
            if let Err(stop) = driver.recover(now) {
                return Err(stopped_with(D::NAME, stop));
            }
        }
        let Some(woke) = passes.pass(busy) else {
            // Not asleep yet: say so, then take one more look before sleeping.
            let _ = driver.ring_region().store_at(Word::ServerWake.offset(), 1, Relaxed);
            fence(SeqCst);
            continue;
        };
        let action = driver.pace(woke, busy);
        let deadline = if busy {
            0
        } else {
            let wait = match action {
                Action::Masked(wait) => wait,
                _ if driver.has_interrupt() => TICK_NS,
                _ => POLL_NS,
            };
            clock().saturating_add(wait)
        };
        match wait_until(driver.note(), WAKE_ALL, deadline) {
            Ok(bits) => {
                if bits & BIT_UNMAP != 0 {
                    println!("{}: the stack's memory is gone; device reset", D::NAME);
                    return Ok(());
                }
                if bits & 1 != 0 {
                    passes.woke();
                    driver.interrupted();
                }
            }
            Err(Error::TimedOut) => {}
            Err(_) => return Err("could not wait"),
        }
    }
}

/// A ring access that faulted is the stack's memory going away if the unmap
/// notice follows at once (the stack revoked it, or ended): that is the
/// normal end, not a broken ring (4.7).
fn gone_or_stopped<D: Served>(driver: &D, stop: Stop) -> Result<(), &'static str> {
    if matches!(stop, Stop::Ring) && wait_until(driver.note(), BIT_UNMAP, clock().saturating_add(UNMAP_GRACE_NS)).is_ok() {
        println!("{}: the stack's memory is gone; device reset", D::NAME);
        return Ok(());
    }
    Err(stopped_with(D::NAME, stop))
}

/// What a stop says when it is the stack's doing, not the device's: the round
/// ends, the device is reset and the driver waits for the next `ATTACH`.
pub const STACK_BROKE: &str = "the stack broke the ring protocol";
pub const RING_BROKE: &str = "the ring broke";

/// What a stop of the driver says, for the self-test's result.
pub fn stopped_with(name: &str, stop: Stop) -> &'static str {
    match stop {
        Stop::Stack(misuse) => {
            println!("{name}: WRONG, the stack broke the ring protocol ({misuse:?})");
            STACK_BROKE
        }
        Stop::Ring => RING_BROKE,
        Stop::Retired(why) => {
            println!("{name}: device retired: {why}");
            "the device was retired"
        }
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[RING_AT, RX_POOL_AT, TX_POOL_AT];
