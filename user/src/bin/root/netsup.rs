//! The root task as the supervisor of the network services (`docs/restart-n6.md`,
//! stage N6 of `docs/design-network.md` and R6/R7 of `docs/design-restart.md`).
//!
//! The driver (`vnet`, or `igb` in a kernel that carries it; service 0) and
//! `net` (service 1, which depends on the driver) run under
//! `nacre_supervise`'s policy. The root task keeps what outlives an instance:
//!
//! * for `vnet`: the function (`CONTROL`) and its BAR (so that the device is
//!   never "spent" while no driver runs), the endpoint `vnet` receives on, the
//!   link to it that `net` carries (`VNET_BADGE`), and the budget of the
//!   running instance (with `DESTROY`);
//! * for `net`: its endpoint (with `RECEIVE`: it never closes while root
//!   holds it), the root grant, the `STOP` capability, one instance node (a
//!   child of the endpoint, from which the instance's copy is derived and
//!   from which everything the instance derives hangs), one link node (the
//!   same for the link to `vnet`), and the budget.
//!
//! A death is learned of by `DOMAIN_NOTIFY`. `net` dies: its budget is
//! destroyed (its ring and pools go, `vnet` sees its unmap notice, resets the
//! device and waits for the next `ATTACH`), its nodes are revoked (every grant
//! and session capability it derived answers `GONE`), the policy says when to
//! start the next instance. `vnet` dies: the same is done to `net` first (it
//! restarts with `vnet`: a cascade), then the budget of `vnet` is destroyed
//! (its DMA space goes with it), and the new `vnet` resets the device before
//! it attaches a space of its own.
//!
//! Besides the plain run, the `net-restart-test` kernel (the boot options file
//! names `kill-seed`) has the client ask for the end of one of the two
//! services among its requests.

use super::*;

/// The same where the network is a USB adapter and there is no card.
#[path = "netadapter.rs"]
pub mod netadapter;

use nacre_supervise::netkill::{self, Rewire, Target};
use nacre_supervise::{Action, NET_MAX_INSTANCE, Spec, Supervisor, kills};
use user::link::net::{self as wire, ATTACHED, KILL, REATTACH_BADGE, ROOT_BADGE, STOP_BADGE, VNET_BADGE};
use user::link::vnet::{BAR, CONFIG, FUNCTION, OK, PAGES_SHIFT, RESTART_ONCE, SERVICE};

/// `net`'s first stack is built by value a few copies deep before it moves to
/// the heap (about 93 KiB with TCP): room for them.
const NET_STACK_PAGES: u64 = 192;

/// What the root task keeps of the device, from the hand-over.
pub struct Hardware {
    /// The claimed function, with `CONTROL`.
    pub function: u64,
    /// Its BAR.
    pub memory: u64,
    /// The BAR's size in pages.
    pub pages: u64,
    /// The endpoint `vnet` receives on (the root task keeps every right).
    pub service: u64,
    /// The hand-over words (`CONFIG`).
    pub words: [u64; 4],
}

/// The events the root task waits for.
mod ev {
    pub const NET_ENDED: u64 = 1;
    pub const VNET_ENDED: u64 = 2;
    pub const CLIENT_ENDED: u64 = 4;
    pub const KILL: u64 = 8;
}

/// One running `vnet`.
struct Vnet {
    domain: u64,
    budget: u64,
}

/// One running `net`: its budget (kept, with `DESTROY`) and the two nodes the
/// instance's capabilities hang from.
struct Net {
    domain: u64,
    budget: u64,
    node: u64,
    link: u64,
}

/// Everything the supervisor holds, so that every way out can end and reap it.
struct Held {
    events: u64,
    net_ep: u64,
    to_vnet: u64,
    vnet: Option<Vnet>,
    net: Option<Net>,
    client: Option<u64>,
    /// The services were given up on: the endpoints and the device are
    /// already closed.
    closed: bool,
    /// `net` survives an end of `vnet` (`docs/restart-w1.md`); with `false`
    /// the cascade of N6 ends and restarts it.
    rewire: Rewire,
    /// Test: end the driver once more right after its next restart.
    race: bool,
    /// The race happened; after the rewire it spoiled, every rewire is refused
    /// (the test client then expects the cascade).
    raced: bool,
    /// There is no test client: the network is for the shell, for good.
    serving: bool,
    /// The capability that sends `REATTACH` to `net`: the endpoint, badged.
    reattach: u64,
}

/// No capability yet.
const NO_SLOT_U64: u64 = u64::MAX;

/// How long root waits for `net` to attach to the new `vnet` (it waits on
/// `vnet`'s first `cycle`, which exists already: `CONFIG` was answered).
const REWIRE_PATIENCE: u64 = 15_000_000_000;

/// How long root waits for a new `net` to say it attached (its own wait for
/// the driver is 30 s; this is shorter, and a driver that ended meanwhile is
/// noticed after it).
const ATTACH_WAIT: u64 = 10_000_000_000;

const VNET: usize = 0;
const NET: usize = 1;

/// Starts `vnet`, gives it the hand-over and waits for its answer.
fn start_vnet(boot: &Boot, hw: &Hardware, events: u64) -> Option<Vnet> {
    let gives = [
        give(hw.function, FUNCTION, CONTROL, 0),
        give(hw.memory, BAR, READ | user::rights::WRITE, 0),
        give(hw.service, SERVICE, RECEIVE, 0),
    ];
    let driver = network_driver(boot);
    // The test kernels have `igb` stop and start its card once under the first
    // frame, to run that path: not where the test ends the services (its
    // marker is the options), nor beside the shell.
    let once = driver == "igb" && !boot.image("netcheck").is_empty() && boot.image("options").is_empty();
    let argument = hw.pages << PAGES_SHIFT | if once { RESTART_ONCE } else { 0 };
    let (domain, budget) = start_on_kept(boot, driver, argument, &gives, PAGES, DEEP_STACK_PAGES, &mut |_| {})?;
    let running = Vnet { domain, budget };
    if user::domain_notify(domain, events, ev::VNET_ENDED).is_err() {
        println!("root: could not ask to be told of the end of {driver}");
        end_and_reap_vnet(running);
        return None;
    }
    let answer = call(hw.service, &Message::new(CONFIG, hw.words), 0, clock().saturating_add(NET_PATIENCE));
    if !matches!(answer, Ok(ref a) if a.label == OK) {
        println!("root: {driver} refused the hand-over");
        end_and_reap_vnet(running);
        return None;
    }
    Some(running)
}

/// Starts instance `instance` of `net`: the endpoint and the link to `vnet`
/// each through a node of their own, so that revoking the nodes takes
/// everything the instance derived with them.
fn start_net(boot: &Boot, held: &Held, dhcp: bool, instance: u32) -> Option<Net> {
    let node = derive(held.net_ep, ALL, 0).ok()?;
    let Ok(link) = derive(held.to_vnet, SEND | GRANT, 0) else {
        let _ = delete(node);
        return None;
    };
    let gives = [
        give(node, wire::SERVICE, ALL, 0),
        give(link, wire::VNET, SEND | GRANT, 0),
        give(ENTROPY_SLOT as u64, wire::ENTROPY, READ, 0),
    ];
    // The `net-dhcp` kernel's marker makes the service ask DHCP for its
    // address (argument 0); otherwise it is slirp's, given statically. The
    // instance goes in every grant's generation (`docs/design-restart.md` 6.2).
    let argument = if dhcp { wire::argument([0; 4], 0, instance) } else { wire::argument([10, 0, 2, 15], 2, instance) };
    let Some((domain, budget)) = start_on_kept(boot, "net", argument, &gives, PAGES, NET_STACK_PAGES, &mut |_| {}) else {
        let _ = delete(node);
        let _ = delete(link);
        return None;
    };
    let running = Net { domain, budget, node, link };
    if user::domain_notify(domain, held.events, ev::NET_ENDED).is_err() {
        println!("root: could not ask to be told of the end of net");
        end_and_reap_net(running);
        return None;
    }
    Some(running)
}

/// Waits until `deadline` on the events, keeping every bit that comes in
/// `pending` (the main loop handles them next). Returns early, `false`, if
/// `vnet` has ended meanwhile: whatever is being started depends on it.
fn wait_events(events: u64, deadline: u64, pending: &mut u64, vnet: Option<u64>) -> bool {
    loop {
        // What came in is taken before anything is decided, also at the
        // deadline: a death that arrived while root was busy must not be lost
        // to a start that depends on it.
        if let Ok(bits) = wait_until(events, 0, 0) {
            *pending |= bits;
        }
        if *pending & ev::VNET_ENDED != 0 && vnet.is_some_and(|d| domain_info(d).is_ok_and(|i| i.state == abi::domain::state::ENDED)) {
            return false;
        }
        if clock() >= deadline {
            return true;
        }
        match wait_until(events, 0, deadline) {
            Ok(bits) => *pending |= bits,
            Err(_) => return true,
        }
    }
}

/// Ends a domain that may be running and waits (bounded) for the end.
fn end_and_wait(domain: u64) {
    let _ = domain_end(domain);
    let until = clock().saturating_add(10_000_000_000);
    while domain_info(domain).is_ok_and(|info| info.state != abi::domain::state::ENDED) && clock() < until {
        sleep_until(clock().saturating_add(1_000_000));
    }
}

/// An ended `net`: its budget is destroyed (its ring and pools go: `vnet`
/// sees them go, resets the device and waits for the next `ATTACH`; its
/// session memory is unmapped from it), then the nodes are revoked, which
/// takes with them every grant and session capability it derived. The root
/// grant and `STOP` are siblings of the nodes and stay.
fn reap_net(dead: Net) {
    let _ = destroy(dead.budget);
    let _ = revoke(dead.node);
    let _ = revoke(dead.link);
    for slot in [dead.node, dead.link, dead.budget, dead.domain] {
        let _ = delete(slot);
    }
}

fn end_and_reap_net(running: Net) {
    end_and_wait(running.domain);
    reap_net(running);
}

/// An ended `vnet`: its budget is destroyed, which destroys its DMA space
/// (the device is then blocked, and stays so until the next instance attaches
/// a space: the root task's capability keeps the function itself alive).
fn reap_vnet(dead: Vnet) {
    let _ = destroy(dead.budget);
    for slot in [dead.budget, dead.domain] {
        let _ = delete(slot);
    }
}

fn end_and_reap_vnet(running: Vnet) {
    end_and_wait(running.domain);
    reap_vnet(running);
}

/// The network services, supervised until the test client ends. `vnet` has
/// not been started: this starts it as instance 0, and `net` after it.
/// With `given`, the endpoint `net` is to serve, whose root grant somebody else
/// has made and holds, there is no client here and this returns only when the
/// services are given up on.
pub fn run(boot: &Boot, hw: Hardware, given: Option<u64>) -> Result<(), &'static str> {
    if given.is_none() && boot.image("netcheck").is_empty() {
        return Err("no test client in this kernel");
    }
    let events = create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    let (net_ep, to_vnet) = match (given.map_or_else(|| create_endpoint(BUDGET), Ok), derive(hw.service, SEND | GRANT, VNET_BADGE)) {
        (Ok(net_ep), Ok(to_vnet)) => (net_ep, to_vnet),
        _ => return Err("could not make the service's endpoint"),
    };
    let mut held = Held { events, net_ep, to_vnet, vnet: None, net: None, client: None, closed: false, rewire: Rewire::On, race: false, raced: false, serving: given.is_some(), reattach: NO_SLOT_U64 };
    let result = run_held(boot, &hw, &mut held);
    // Whatever happened, nothing of the services or the client stays running.
    if let Some(client) = held.client.take() {
        let _ = domain_end(client);
        let _ = delete(client);
    }
    if let Some(net) = held.net.take() {
        end_and_reap_net(net);
    }
    if let Some(vnet) = held.vnet.take() {
        end_and_reap_vnet(vnet);
    }
    let kept: &[u64] = if held.closed { &[held.events, held.to_vnet] } else { &[held.events, held.net_ep, held.to_vnet, hw.service, hw.function, hw.memory] };
    if held.reattach != NO_SLOT_U64 {
        let _ = delete(held.reattach);
    }
    for &slot in kept {
        let _ = delete(slot);
    }
    result
}

fn run_held(boot: &Boot, hw: &Hardware, held: &mut Held) -> Result<(), &'static str> {
    let events = held.events;
    let dhcp = held.serving || !boot.image("dhcp").is_empty();
    // The root grant (badge 1) and `STOP` are minted here once; `net`'s copy of
    // the endpoint is derived below, an instance at a time.
    let root_grant = derive(held.net_ep, SEND | GRANT, ROOT_BADGE).map_err(|_| "could not mint the root grant")?;
    let stop = derive(held.net_ep, SEND, STOP_BADGE).map_err(|_| "could not mint the STOP capability")?;
    let options = match kills::parse_options(boot.image("options")) {
        Ok(options) => options,
        Err(why) => {
            println!("root: WRONG, the boot options for the restart test: {why}");
            return Err("bad restart-test options");
        }
    };
    let target = netkill::parse_target(boot.image("options")).map_err(|why| {
        println!("root: WRONG, the boot options for the restart test: {why}");
        "bad restart-test options"
    })?;
    held.rewire = netkill::parse_rewire(boot.image("options")).map_err(|why| {
        println!("root: WRONG, the boot options for the restart test: {why}");
        "bad restart-test options"
    })?;
    held.reattach = derive(held.net_ep, SEND, REATTACH_BADGE).map_err(|_| "could not mint the REATTACH capability")?;
    let mut policy = Supervisor::<2>::new([
        Spec { max_instance: NET_MAX_INSTANCE, depends_on: 0 },
        Spec { max_instance: NET_MAX_INSTANCE, depends_on: 1 << VNET },
    ])
    .ok_or("no supervisor")?;
    held.race = netkill::parse_race(boot.image("options")).map_err(|why| {
        println!("root: WRONG, the boot options for the restart test: {why}");
        "bad restart-test options"
    })?;
    if held.rewire != Rewire::Off {
        policy.set_rewirable(NET, VNET);
    }

    held.vnet = Some(start_vnet(boot, hw, events).ok_or(if network_driver(boot) == "igb" { "igb did not start" } else { "vnet did not start" })?);
    held.net = Some(start_net(boot, held, dhcp, 0).ok_or("net did not start")?);
    if !net_attached(held) {
        return Err("net did not attach to vnet");
    }
    policy.ready(VNET, clock());
    policy.ready(NET, clock());

    if held.serving {
        println!("root: the network is up");
    } else {
        start_client(boot, held, root_grant, options, target, dhcp)?;
    }
    let _ = delete(root_grant);

    let give_up = if held.serving { user::NEVER } else { clock().saturating_add(4 * NET_PATIENCE) };
    let seed = options.map_or(0, |o| o.seed);
    let (mut restarts, mut kill_number, mut given_up) = (0u32, 0u32, false);
    let mut wait_failed = false;
    // Events that came in while the root task waited for something else (a
    // kill's delay, a backoff): handled before it waits again.
    let mut pending = 0u64;
    loop {
        let bits = if pending != 0 {
            core::mem::take(&mut pending)
        } else {
            match wait_until(events, 0, give_up) {
                Ok(bits) => bits,
                Err(_) => {
                    wait_failed = true;
                    break;
                }
            }
        };
        if bits & ev::KILL != 0 {
            // Not at once: the client works meanwhile, so that where the end
            // lands among its requests differs from kill to kill.
            kill_number += 1;
            wait_events(events, clock().saturating_add(kills::delay_us(seed, kill_number) * 1000), &mut pending, None);
            match target {
                Target::Net => {
                    if let Some(net) = &held.net {
                        let _ = domain_end(net.domain);
                        println!("root: ended net, as the test asked");
                    }
                }
                Target::Vnet => {
                    if let Some(vnet) = &held.vnet {
                        let _ = domain_end(vnet.domain);
                        println!("root: ended {}, as the test asked", network_driver(boot));
                    }
                }
            }
        }
        // A bit may be left over from an instance that was ended on purpose
        // (the cascade): only an instance that has ended is a death.
        let ended = |domain: u64| domain_info(domain).is_ok_and(|info| info.state == abi::domain::state::ENDED);
        if bits & ev::VNET_ENDED != 0
            && held.vnet.as_ref().is_some_and(|v| ended(v.domain))
            && let Some(dead) = held.vnet.take()
        {
            // Without rewire `net` restarts with `vnet`: it goes first, so that
            // nothing of it is mapped to the device's memory when the driver's
            // budget goes. With it, `net` keeps running and attaches to the new
            // driver (`rewire_net`); the old driver's DMA space goes under it.
            if held.rewire == Rewire::Off {
                if let Some(net) = held.net.take() {
                    end_and_reap_net(net);
                }
            }
            let how = domain_info(dead.domain).map(|info| info.how).unwrap_or(0);
            reap_vnet(dead);
            let plan = policy.died(VNET, clock());
            match restart_plan(boot, hw, held, &mut policy, plan, dhcp, &mut restarts, how, &mut pending) {
                Plan::Done | Plan::Interrupted => {}
                Plan::GivenUp => {
                    given_up = true;
                    give_up_network(hw, held);
                }
            }
        } else if bits & ev::NET_ENDED != 0
            && held.net.as_ref().is_some_and(|n| ended(n.domain))
            && let Some(dead) = held.net.take()
        {
            let how = domain_info(dead.domain).map(|info| info.how).unwrap_or(0);
            reap_net(dead);
            let plan = policy.died(NET, clock());
            match restart_plan(boot, hw, held, &mut policy, plan, dhcp, &mut restarts, how, &mut pending) {
                Plan::Done | Plan::Interrupted => {}
                Plan::GivenUp => {
                    given_up = true;
                    give_up_network(hw, held);
                }
            }
        }
        if bits & ev::CLIENT_ENDED != 0 || held.serving && given_up {
            break;
        }
    }
    if restarts != 0 {
        println!("root: the network services were restarted {restarts} times");
    }
    if wait_failed {
        return Err("the network test client did not end");
    }
    if !held.serving {
        println!("root: netcheck ended");
    }
    // `STOP`: the service revokes the driver's memory, the driver resets the
    // device and waits for another `ATTACH`; then it is asked to stop.
    if let Some(net) = held.net.take() {
        let stopped = call(stop, &Message::new(wire::STOP, [0; 4]), 0, clock().saturating_add(NET_PATIENCE));
        if !matches!(stopped, Ok(ref a) if a.label == 0) {
            println!("root: net did not take STOP");
            let _ = domain_end(net.domain);
        }
        let ended = wait_ended_for(net.domain, "net did not end", NET_PATIENCE);
        reap_net(net);
        println!("root: net ended");
        ended?;
    }
    let _ = delete(stop);
    if let Some(vnet) = held.vnet.take() {
        let stopped = call(hw.service, &Message::new(user::link::vnet::SHUTDOWN, [0; 4]), 0, clock().saturating_add(NET_PATIENCE));
        if !matches!(stopped, Ok(ref a) if a.label == OK) {
            println!("root: {} did not take SHUTDOWN", network_driver(boot));
            let _ = domain_end(vnet.domain);
        }
        let ended = wait_ended_for(vnet.domain, if network_driver(boot) == "igb" { "igb did not end" } else { "vnet did not end" }, NET_PATIENCE);
        reap_vnet(vnet);
        println!("root: {} ended", network_driver(boot));
        ended?;
    }
    if given_up {
        return Err("the network services were given up on");
    }
    Ok(())
}

/// Starts the test client on `root_grant`, as the kernel's markers and the
/// options say.
fn start_client(
    boot: &Boot,
    held: &mut Held,
    root_grant: u64,
    options: Option<kills::Options>,
    target: Target,
    dhcp: bool,
) -> Result<(), &'static str> {
    // The `net-tcp` kernel's marker makes the test client run the TCP checks
    // (argument 2, on the static address); the restart test is its own role.
    let (argument, kill_cap): (u64, &[Give]) = match options {
        Some(o) => {
            let rewire = if held.rewire == Rewire::On && !held.race && target == Target::Vnet { netkill::REWIRE_BIT } else { 0 };
            (netkill::client_argument(o.kills, o.seed, target) | rewire, &[give(held.events, KILL, SIGNAL, ev::KILL)])
        }
        None if dhcp => (1, &[]),
        None if !boot.image("tcp").is_empty() => (2, &[]),
        None => (0, &[]),
    };
    let mut caps = [give(root_grant, wire::GRANT, SEND | GRANT, 0); 2];
    let n = 1 + kill_cap.len();
    caps[1..n].copy_from_slice(kill_cap);
    let client = start_on(boot, "netcheck", argument, &caps[..n], PAGES, NET_STACK_PAGES, &mut |_| {})
        .ok_or("netcheck did not start")?;
    held.client = Some(client);
    user::domain_notify(client, held.events, ev::CLIENT_ENDED).map_err(|_| "could not ask to be told of the client's end")
}

/// How carrying out a plan ended.
enum Plan {
    Done,
    /// `vnet` ended while `net` waited out its backoff: the main loop
    /// handles that death (and restarts both).
    Interrupted,
    GivenUp,
}

/// Carries out a plan of the policy: each service it restarts, in order
/// (`vnet` first), after its backoff. The backoff is waited out on the
/// events, which are kept in `pending`: a death of `vnet` meanwhile ends it.
#[allow(clippy::too_many_arguments)]
fn restart_plan(
    boot: &Boot,
    hw: &Hardware,
    held: &mut Held,
    policy: &mut Supervisor<2>,
    plan: nacre_supervise::Plan<2>,
    dhcp: bool,
    restarts: &mut u32,
    how: u64,
    pending: &mut u64,
) -> Plan {
    let mut vnet_instance = 0;
    for id in [VNET, NET] {
        let mut action = plan[id];
        loop {
            // `net` is running and its driver was just replaced: it is told to
            // attach to the new one rather than restarted. If that fails the
            // policy gives the cascade (`rewire_failed`), which runs below.
            if let Action::Rewire { .. } = action {
                let spoiled = held.raced;
                let alive = held.net.as_ref().is_some_and(|n| domain_info(n.domain).is_ok_and(|i| i.state != abi::domain::state::ENDED));
                if alive && held.rewire == Rewire::On && rewire_net(held) {
                    policy.rewired(id);
                    println!("root: net rewired ({} instance {vnet_instance})", network_driver(boot));
                    break;
                }
                if alive {
                    println!("root: net did not attach to the new {}; ending it, as the cascade does", network_driver(boot));
                    if let Some(net) = held.net.take() {
                        end_and_reap_net(net);
                    }
                    action = policy.rewire_failed(id, clock())[id];
                } else {
                    // `net` died of its own while root waited out the driver's
                    // backoff: that is its death (counted), not a failed rewire.
                    println!("root: net had ended on its own meanwhile; restarting it");
                    if let Some(net) = held.net.take() {
                        reap_net(net);
                    }
                    action = policy.died(id, clock())[id];
                }
                if spoiled {
                    held.rewire = Rewire::Refuse;
                }
            }
            match action {
                Action::None | Action::Rewire { .. } => break,
                Action::GiveUp(why) => {
                    let name = if id == VNET { network_driver(boot) } else { "net" };
                    println!("root: {name} given up after {restarts} restarts ({why:?})");
                    return Plan::GivenUp;
                }
                Action::Restart { instance, not_before_ns, counted } => {
                    let vnet_running = if id == NET { held.vnet.as_ref().map(|v| v.domain) } else { None };
                    if !wait_events(held.events, not_before_ns, pending, vnet_running) {
                        // Not a start of `net` against a dead driver: the policy
                        // sees it as started, so that the death of `vnet` restarts it.
                        policy.started(id);
                        return Plan::Interrupted;
                    }
                    let ok = if id == VNET {
                        held.vnet = start_vnet(boot, hw, held.events);
                        // Test only (`net-race`): the driver ends right after its
                        // restart, before `net` is told or started.
                        if held.race && held.vnet.is_some() {
                            held.race = false;
                            held.raced = true;
                            if let Some(vnet) = &held.vnet {
                                let _ = domain_end(vnet.domain);
                                println!("root: ended {} again right after its restart, as the test asked", network_driver(boot));
                            }
                        }
                        held.vnet.is_some()
                    } else {
                        held.net = start_net(boot, held, dhcp, instance);
                        // Ready only once it has attached; if the driver ended
                        // meanwhile, `net` goes and the main loop handles the
                        // driver's death (restarting both).
                        let attached = held.net.is_some() && net_attached(held);
                        if held.net.is_some() && !attached {
                            if let Some(net) = held.net.take() {
                                end_and_reap_net(net);
                            }
                            let driver_ended = held.vnet.as_ref().is_some_and(|v| domain_info(v.domain).is_ok_and(|i| i.state == abi::domain::state::ENDED));
                            if driver_ended {
                                policy.started(id);
                                return Plan::Interrupted;
                            }
                        }
                        attached
                    };
                    policy.started(id);
                    if ok {
                        if id == VNET {
                            vnet_instance = instance;
                        }
                        policy.ready(id, clock());
                        if counted {
                            *restarts += 1;
                        }
                        let name = if id == VNET { network_driver(boot) } else { "net" };
                        let why = if counted { "after an end of kind" } else { "with vnet, after an end of kind" };
                        println!("root: {name} restarted (instance {instance}, {why} {how})");
                        // Test build only: what a restart left in this table.
                        #[cfg(feature = "net-crash-test")]
                        println!("root: netroot has {} slots free", user::slots::free());
                        break;
                    }
                    // It did not start: a death of that instance, to the policy.
                    let plan = policy.died(id, clock());
                    if plan.iter().any(|a| matches!(a, Action::GiveUp(_))) {
                        println!("root: could not start the network services again");
                        return Plan::GivenUp;
                    }
                    // A cascade the policy added is this loop's own next step.
                    action = plan[id];
                }
            }
        }
    }
    Plan::Done
}

/// Whether `net`, just started, has attached to the driver and serves: the
/// call is taken only after its first `ATTACH` was answered. Without this a
/// service that is still waiting for a driver would be counted ready, and a
/// death of the driver meanwhile would find it neither attached nor ended.
fn net_attached(held: &Held) -> bool {
    let answer = call(held.reattach, &Message::new(ATTACHED, [0; 4]), 0, clock().saturating_add(ATTACH_WAIT));
    matches!(answer, Ok(ref a) if a.label == 0)
}

/// Tells `net` its driver was replaced and waits for its answer, which comes
/// after the new `ATTACH` was answered. `false`: refused, no answer in time,
/// or `net` is gone (the caller ends it and restarts it).
fn rewire_net(held: &Held) -> bool {
    let answer = call(held.reattach, &Message::new(wire::REATTACH, [0; 4]), 0, clock().saturating_add(REWIRE_PATIENCE));
    matches!(answer, Ok(ref a) if a.label == 0)
}

/// The services are given up on: every client's call is `GONE` (the
/// endpoints close with their last `RECEIVE`), and nothing of them runs.
fn give_up_network(hw: &Hardware, held: &mut Held) {
    if let Some(net) = held.net.take() {
        end_and_reap_net(net);
    }
    let _ = delete(held.net_ep);
    if let Some(vnet) = held.vnet.take() {
        end_and_reap_vnet(vnet);
    }
    // Nothing runs: close what is left. Deleting the last capability to the
    // function turns bus mastering off and resets the device at the kernel
    // (`docs/iommu.md` teardown table), so the NIC does not stay a bus master.
    for slot in [hw.service, hw.function, hw.memory] {
        let _ = delete(slot);
    }
    held.closed = true;
}
