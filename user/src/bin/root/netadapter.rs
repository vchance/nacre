//! The network supervisor where the network is a USB adapter and there is no
//! card (`docs/design-one-kernel.md` 10, `docs/design-usb.md` 7.4 "Joining
//! it"). `usbroot` has the controller; this program has the link to it, starts
//! `usbnet` on each session it is offered and `net` on that. What to do and
//! when is `nacre_supervise::adapter`; `net` is under the policy alone.

use super::*;

use nacre_net::proto::Status;
use nacre_supervise::{GiveUpReason, MS};
use nacre_supervise::adapter::{
    blame, still_current, Adapter, Answer, Blame, Limits, CALL, CALL_NS, Do, NET_LIMITS, Reply, Say,
};
use user::link::usb::{adapter as slot, disk};
use user::{Message, NO_SLOT};

/// How often what does not signal the events is looked at: `usbnet`'s report,
/// and, with no `net`, the calls of its clients.
const SLICE_NS: u64 = 250 * MS;
/// How often `usbnet`'s sign of life is looked for, and how many looks without
/// it are a hang.
const BEAT_NS: u64 = 3_000 * MS;
const MISSED: u32 = 2;
/// The bit `usbnet`'s sign of life sets.
const ALIVE_BIT: u64 = 1;
/// How long the end of a `usbnet` that `net` did not attach to is waited for.
const END_NS: u64 = 1_000 * MS;
/// `usbnet` ended.
const USBNET_ENDED: u64 = 16;

/// The capabilities of one session, from `HERE`.
struct Session {
    number: u64,
    endpoint: u64,
    doorbell: u64,
}

impl Session {
    fn delete(self) {
        let _ = delete(self.endpoint);
        let _ = delete(self.doorbell);
    }
}

/// A running `usbnet`.
struct Usbnet {
    domain: u64,
    budget: u64,
    /// Where it reports, and the reply object for that.
    report: u64,
    answer: u64,
    /// It said that its end is no failure.
    again: bool,
}

/// What lasts as long as the supervisor.
struct Fixed<'a> {
    boot: &'a Boot,
    /// The link to `usbroot`: `SEND`.
    link: u64,
    /// What each `usbnet` receives its stack on, and `net` is linked to.
    service: u64,
    alive: u64,
    /// The path of the adapter's port.
    port: u64,
    /// Test only: this program ends once the network is up.
    #[cfg(feature = "net-crash-test")]
    ends_when_up: bool,
    /// Test only: the first session's `usbnet` refuses every `ATTACH`.
    #[cfg(feature = "net-crash-test")]
    refuses: bool,
    /// For the calls of `net`'s clients while there is no `net`.
    answer: u64,
}

struct State {
    adapter: Adapter,
    /// Offered and not started.
    offered: Option<Session>,
    /// The running `usbnet`'s, or the last one's until it is let go.
    session: Option<Session>,
    usbnet: Option<Usbnet>,
    policy: Supervisor<1>,
    /// `net` is to be started: its instance, and not before when.
    pending: Option<(u32, u64)>,
    look_at: u64,
    missed: u32,
    given_up: bool,
    /// `net` was given up on the adapter's session, which is still there.
    set_aside: bool,
    /// The instance of `net` last started.
    instance: u32,
    /// How often `net` has used up its restarts.
    limits: Limits,
    up: bool,
    /// Test only: the session whose `usbnet` refuses, once there is one.
    #[cfg(feature = "net-crash-test")]
    refusing: Option<u64>,
}

/// Supervises the network on the adapter until it is given up.
pub fn run(boot: &Boot, link: u64, service: u64, net_ep: u64, words: [u64; 4]) -> Result<(), &'static str> {
    let port = words[0];
    let events = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let alive = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let answer = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let to_vnet = derive(service, SEND | GRANT, VNET_BADGE).map_err(|_| "could not badge the adapter's endpoint")?;
    let reattach = derive(net_ep, SEND, REATTACH_BADGE).map_err(|_| "could not mint the REATTACH capability")?;
    let policy = Supervisor::<1>::new([Spec { max_instance: NET_MAX_INSTANCE, depends_on: 0 }]).ok_or("no supervisor")?;
    let fixed = Fixed {
        boot,
        link,
        service,
        alive,
        port,
        answer,
        #[cfg(feature = "net-crash-test")]
        ends_when_up: words[1] != 0,
        #[cfg(feature = "net-crash-test")]
        refuses: words[2] != 0,
    };
    let mut held = Held { events, net_ep, to_vnet, vnet: None, net: None, client: None, closed: false, rewire: Rewire::On, race: false, raced: false, serving: true, reattach };
    let mut state = State {
        adapter: Adapter::new(),
        offered: None,
        session: None,
        usbnet: None,
        policy,
        pending: Some((0, 0)),
        look_at: 0,
        missed: 0,
        given_up: false,
        set_aside: false,
        instance: 0,
        limits: Limits::new(),
        up: false,
        #[cfg(feature = "net-crash-test")]
        refusing: None,
    };
    loop {
        check_stack();
        // `LEAVE` is sent until it is answered.
        if drain(&fixed, &mut held, &mut state) && state.given_up {
            return Err("the network services were given up on");
        }
        look(&fixed, &mut held, &mut state);
        let until = state.adapter.due().min(clock().saturating_add(SLICE_NS)).max(clock().saturating_add(MS));
        let _ = wait_until(events, 0, until);
    }
}

fn places() {
    println!("root: netroot has {} slots free, {} at the least so far", user::slots::free(), user::slots::lowest());
}

/// Does what the adapter's state says, until it says no more. `true` once
/// there is to be no adapter for the rest of the boot.
fn drain(fixed: &Fixed, held: &mut Held, state: &mut State) -> bool {
    while let Some(what) = state.adapter.next(clock()) {
        match what {
            Do::Stop => stop(state),
            Do::NetDown => {
                println!("root: the USB network adapter is gone");
                if held.net.is_some() {
                    let _ = call(held.reattach, &Message::new(wire::DETACHED, [0; 4]), 0, clock().saturating_add(ATTACH_WAIT));
                }
            }
            Do::Start => start_usbnet(fixed, held, state),
            Do::Join => join(fixed, held, state),
            Do::Fail => {
                println!("root: usbnet did not start in time");
                end_usbnet(state);
            }
            Do::Call(say, session) => {
                ask(fixed, state, say, session);
            }
            Do::Probe => {
                let lives = state.session.as_ref().is_some_and(probe);
                state.adapter.probed(lives);
            }
            Do::Over => return true,
        }
    }
    false
}

/// What has happened that no call of the adapter's asks for.
fn look(fixed: &Fixed, held: &mut Held, state: &mut State) {
    let ended = |domain: u64| domain_info(domain).is_ok_and(|info| info.state == abi::domain::state::ENDED);
    if let Some(usbnet) = &mut state.usbnet {
        // Looked at before the end: what a driver said before it ended counts.
        let said = receive(usbnet.report, usbnet.answer, 0, clock()).ok().map(|got| got.message.label);
        if said.is_some() {
            let _ = reply(usbnet.answer, &Message::new(user::link::vnet::OK, [0; 4]));
        }
        match said {
            Some(disk::READY) => {
                let _ = wait_until(fixed.alive, 0, 0);
                (state.look_at, state.missed) = (clock().saturating_add(BEAT_NS), 0);
                state.adapter.ready(clock());
            }
            Some(disk::AGAIN) => usbnet.again = true,
            _ => {}
        }
        if ended(usbnet.domain) {
            println!("root: usbnet ended");
            end_usbnet(state);
        } else if said.is_none() && state.adapter.serving() && held.net.is_some() && clock() >= state.look_at {
            // A sign of life is promised only while a stack is attached.
            let spoke = wait_until(fixed.alive, 0, 0).is_ok_and(|bits| bits != 0);
            state.missed = if spoke { 0 } else { state.missed + 1 };
            state.look_at = clock().saturating_add(BEAT_NS);
            if state.missed >= MISSED {
                println!("root: usbnet stopped answering");
                end_usbnet(state);
            }
        }
    }
    if held.net.as_ref().is_some_and(|n| ended(n.domain))
        && let Some(dead) = held.net.take()
    {
        reap_net(dead);
        state.adapter.net_ended();
        let plan = state.policy.died(NET_ALONE, clock());
        planned(fixed, held, state, plan[NET_ALONE]);
    }
    if state.given_up {
        return;
    }
    if state.set_aside && !state.adapter.shelved() {
        again(fixed, held, state);
    }
    if held.net.is_none() {
        if let Some((instance, not_before)) = state.pending {
            if state.adapter.serving() && clock() >= not_before {
                start(fixed, held, state, instance);
            }
        }
        // Only with no `net` and no adapter: a `net` that is about to start
        // answers its clients itself.
        if !state.given_up && held.net.is_none() && !state.adapter.serving() {
            no_adapter(fixed, held.net_ep, state.set_aside);
        }
    }
}

/// The only service of this policy.
const NET_ALONE: usize = 0;

/// What the policy says of `net`.
fn planned(fixed: &Fixed, held: &mut Held, state: &mut State, action: Action) {
    match action {
        Action::Restart { instance, not_before_ns, .. } => state.pending = Some((instance, not_before_ns)),
        // Its restarts are used up, on this connection of the adapter. Which
        // of `net` and `usbnet` was wrong is not known, so no port is turned
        // off and both wait for another connection; but not without end.
        Action::GiveUp(GiveUpReason::Limit) if state.limits.reached() => {
            if let Some(net) = held.net.take() {
                end_and_reap_net(net);
            }
            state.pending = None;
            state.adapter.shelve();
            state.set_aside = !state.adapter.over();
            if state.set_aside {
                println!("root: net given up (Limit) until the adapter is plugged in again or another is");
            } else {
                println!("root: net given up (Limit); USB is gone, so no adapter comes before the next boot");
            }
        }
        Action::GiveUp(why) => {
            if why == GiveUpReason::Limit {
                println!("root: net given up (Limit) for this boot: it has been {NET_LIMITS} times");
            } else {
                println!("root: net given up ({why:?})");
            }
            give_up_for_boot(fixed, held, state);
        }
        Action::None | Action::Rewire { .. } => {}
    }
}

/// Nothing of the network runs from here on: its clients' endpoint closes, and
/// `usbroot` is told.
fn give_up_for_boot(fixed: &Fixed, held: &mut Held, state: &mut State) {
    if let Some(net) = held.net.take() {
        end_and_reap_net(net);
    }
    let _ = delete(held.net_ep);
    let _ = delete(fixed.service);
    state.given_up = true;
    state.adapter.given_up(clock());
}

/// The connection `net` was given up on has ended: it starts afresh, with its
/// limits, at the next instance, once an adapter serves.
fn again(fixed: &Fixed, held: &mut Held, state: &mut State) {
    state.set_aside = false;
    // `usbroot` ended: that was the last connection.
    if state.adapter.over() {
        println!("root: USB is gone: there is no adapter before the next boot, and net is not tried again");
        return;
    }
    let next = state.instance.saturating_add(1);
    match Supervisor::<1>::new_at([Spec { max_instance: NET_MAX_INSTANCE, depends_on: 0 }], next) {
        Some(policy) => {
            println!("root: the adapter's connection ended: net is tried on the next");
            state.policy = policy;
            state.pending = Some((next, 0));
            state.up = false;
        }
        None => {
            println!("root: net given up (InstanceSpace)");
            give_up_for_boot(fixed, held, state);
        }
    }
}

/// Starts instance `instance` of `net` on the serving `usbnet`.
fn start(fixed: &Fixed, held: &mut Held, state: &mut State, instance: u32) {
    // From here a `usbnet` that ends is counted against the adapter: that is
    // what bounds the uncounted restarts below.
    state.adapter.asked();
    let _ = wait_until(fixed.alive, 0, 0);
    let began = clock();
    state.instance = instance;
    held.net = start_net(fixed.boot, held, true, instance);
    state.policy.started(NET_ALONE);
    if held.net.is_some() && net_attached(held) {
        state.pending = None;
        state.policy.ready(NET_ALONE, clock());
        state.adapter.joined();
        (state.look_at, state.missed) = (clock().saturating_add(BEAT_NS), 0);
        if !core::mem::replace(&mut state.up, true) {
            println!("root: the network is up");
        }
        places();
        #[cfg(feature = "net-crash-test")]
        if fixed.ends_when_up {
            println!("root: the network's supervisor ends, as the boot options ask");
            user::exit();
        }
        return;
    }
    // A `net` that could not be started never asked `usbnet` anything.
    let whose = match &held.net {
        // Looked at before anything here ends it.
        Some(net) => {
            let quit = domain_info(net.domain).is_ok_and(|i| i.state == abi::domain::state::ENDED);
            let after = quit.then(|| clock().saturating_sub(began));
            failed_attach(fixed, held, state, after)
        }
        None => Blame::Net,
    };
    if let Some(net) = held.net.take() {
        end_and_reap_net(net);
    }
    let plan = match whose {
        Blame::Net => {
            state.adapter.net_ended();
            state.policy.died(NET_ALONE, clock())
        }
        Blame::Hung => {
            println!("root: usbnet stopped answering");
            end_usbnet(state);
            state.policy.restart(NET_ALONE, clock())
        }
        Blame::Adapter => state.policy.restart(NET_ALONE, clock()),
    };
    state.pending = None;
    planned(fixed, held, state, plan[NET_ALONE]);
    // An uncounted restart is at once: not while `usbroot` may be silent.
    if whose != Blame::Net
        && let Some((_, not_before)) = &mut state.pending
    {
        *not_before = (*not_before).max(clock().saturating_add(END_NS));
    }
}

/// `net` did not attach to the running `usbnet`: whose that was. `usbnet` is
/// given a moment to end, as it does when the adapter is pulled, and `usbroot`
/// is asked whether the session is still the current one.
fn failed_attach(fixed: &Fixed, held: &Held, state: &mut State, net_ended: Option<u64>) -> Blame {
    let until = clock().saturating_add(END_NS);
    let ended = loop {
        let Some(usbnet) = &state.usbnet else { break true };
        if domain_info(usbnet.domain).is_ok_and(|i| i.state == abi::domain::state::ENDED) {
            break true;
        }
        if clock() >= until {
            break false;
        }
        let _ = wait_until(held.events, 0, until.min(clock().saturating_add(50 * MS)));
    };
    let session = state.session.as_ref().map_or(0, |s| s.number);
    let current = !ended && still_current(ask(fixed, state, Say::Ask, session));
    let spoke = wait_until(fixed.alive, 0, 0).is_ok_and(|bits| bits != 0);
    blame(ended, current, net_ended, spoke)
}

/// A new `usbnet` serves: a running `net` attaches to it. One that cannot
/// (another adapter has another MAC) is started again, which is no failure of
/// its own. One whose adapter went meanwhile stays, detached.
fn join(fixed: &Fixed, held: &mut Held, state: &mut State) {
    if held.net.is_none() {
        // `look` starts it.
        return;
    }
    state.adapter.asked();
    let _ = wait_until(fixed.alive, 0, 0);
    if rewire_net(held) {
        println!("root: net rewired (usbnet)");
        places();
        state.adapter.joined();
        (state.look_at, state.missed) = (clock().saturating_add(BEAT_NS), 0);
        return;
    }
    // One that had ended on its own is left to `look`: that is its death.
    if held.net.as_ref().is_none_or(|n| domain_info(n.domain).is_ok_and(|i| i.state == abi::domain::state::ENDED)) {
        return;
    }
    match failed_attach(fixed, held, state, None) {
        Blame::Adapter => {}
        Blame::Hung => {
            println!("root: usbnet stopped answering");
            end_usbnet(state);
        }
        Blame::Net => {
            if let Some(net) = held.net.take() {
                println!("root: net did not attach to the new usbnet; starting it again");
                end_and_reap_net(net);
                state.adapter.net_ended();
                let plan = state.policy.restart(NET_ALONE, clock());
                planned(fixed, held, state, plan[NET_ALONE]);
            }
        }
    }
}

/// One call to `usbroot`, and what came with its answer.
fn ask(fixed: &Fixed, state: &mut State, say: Say, session: u64) -> Reply {
    let message = Message::new(CALL, [say.word(), session, 0, 0]);
    let mut slots = [NO_SLOT; 4];
    let reply = match call(fixed.link, &message, 2, clock().saturating_add(CALL_NS)) {
        Ok(got) => {
            slots = got.slots;
            match Answer::read(got.label, got.words[0]) {
                // An offer without its two capabilities is none.
                Some(Answer::Here(_)) if slots[0] == NO_SLOT || slots[1] == NO_SLOT => Reply::Silent,
                Some(answer) => Reply::Answer(answer),
                None => Reply::Silent,
            }
        }
        Err(user::Error::Gone) => Reply::Gone,
        Err(_) => Reply::Silent,
    };
    state.adapter.answered(say, reply, clock());
    let offered = match reply {
        Reply::Answer(Answer::Here(number)) if state.adapter.offered() == Some(number) => {
            Some(Session { number, endpoint: u64::from(slots[0]), doorbell: u64::from(slots[1]) })
        }
        // Capabilities with anything else are not wanted.
        _ => {
            for &slot in slots.iter().filter(|&&s| s != NO_SLOT) {
                let _ = delete(u64::from(slot));
            }
            None
        }
    };
    let stale = state.offered.as_ref().is_some_and(|o| offered.is_some() || state.adapter.offered() != Some(o.number));
    if stale && let Some(old) = state.offered.take() {
        old.delete();
    }
    if offered.is_some() {
        state.offered = offered;
    }
    reply
}

/// `usbnet` on the offered session.
fn start_usbnet(fixed: &Fixed, held: &Held, state: &mut State) {
    if let Some(old) = state.session.take() {
        old.delete();
    }
    state.session = state.offered.take();
    #[cfg(feature = "net-crash-test")]
    let argument = match &state.session {
        Some(session) if fixed.refuses => u64::from(*state.refusing.get_or_insert(session.number) == session.number),
        _ => 0,
    };
    #[cfg(not(feature = "net-crash-test"))]
    let argument = 0;
    state.usbnet = state.session.as_ref().and_then(|session| spawn(fixed, held, session, argument));
    if state.usbnet.is_none() {
        println!("root: usbnet did not start");
        let lives = state.session.as_ref().is_some_and(probe);
        state.adapter.ended(false, lives, clock());
    }
}

fn spawn(fixed: &Fixed, held: &Held, session: &Session, argument: u64) -> Option<Usbnet> {
    let report = create_endpoint(BUDGET).ok()?;
    let Ok(answer) = create_reply(BUDGET) else {
        let _ = delete(report);
        return None;
    };
    let gives = [
        give(session.endpoint, slot::XHCI, SEND | GRANT, 0),
        give(session.doorbell, slot::DOORBELL, SIGNAL, 0),
        give(fixed.service, slot::SERVICE, RECEIVE, 0),
        give(report, slot::REPORT, SEND, 0),
        give(fixed.alive, slot::ALIVE, SIGNAL, ALIVE_BIT),
    ];
    // The argument is the test's alone: the interface is learned from `ATTACH`.
    let started = start_on_kept(fixed.boot, "usbnet", argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {});
    let Some((domain, budget)) = started else {
        for slot in [report, answer] {
            let _ = delete(slot);
        }
        return None;
    };
    let running = Usbnet { domain, budget, report, answer, again: false };
    if user::domain_notify(domain, held.events, USBNET_ENDED).is_err() {
        println!("root: could not ask to be told of the end of usbnet");
        reap(running);
        return None;
    }
    Some(running)
}

/// Ends and reaps it. No `SHUTDOWN`: it holds no device and no DMA space.
fn reap(usbnet: Usbnet) {
    end_and_wait(usbnet.domain);
    let _ = destroy(usbnet.budget);
    for slot in [usbnet.budget, usbnet.domain, usbnet.report, usbnet.answer] {
        let _ = delete(slot);
    }
}

/// The adapter's state says the session is over.
fn stop(state: &mut State) {
    if let Some(usbnet) = state.usbnet.take() {
        reap(usbnet);
    }
    if let Some(session) = state.session.take() {
        session.delete();
    }
}

/// `usbnet` ended of itself, or is ended here as hung or not started.
fn end_usbnet(state: &mut State) {
    let Some(usbnet) = state.usbnet.take() else { return };
    let again = usbnet.again;
    reap(usbnet);
    let lives = state.session.as_ref().is_some_and(probe);
    state.adapter.ended(again, lives, clock());
    if let Some(session) = state.session.take() {
        session.delete();
    }
}

/// Whether the `xhci` of a session is there. A call whose deadline has passed
/// delivers nothing, and a closed endpoint is looked at before the deadline:
/// `xhci` alone holds `RECEIVE`.
fn probe(session: &Session) -> bool {
    matches!(call(session.endpoint, &Message::new(0, [0; 4]), 0, 0), Err(user::Error::TimedOut))
}

/// Answers what `net`'s clients ask while there is no `net`: there is no
/// adapter, and which port one is waited for on; or, with an adapter that
/// `net` was given up on, that the network is gone.
fn no_adapter(fixed: &Fixed, net_ep: u64, set_aside: bool) {
    for _ in 0..4 {
        let Ok(got) = receive(net_ep, fixed.answer, abi::MAX_ACCEPT, 0) else { return };
        for &slot in got.message.slots.iter().filter(|&&s| s != NO_SLOT) {
            let _ = delete(u64::from(slot));
        }
        let status = if set_aside { Status::Gone } else { Status::NoAdapter };
        let _ = reply(fixed.answer, &Message::new(status.code(), [fixed.port, 0, 0, 0]));
    }
}
