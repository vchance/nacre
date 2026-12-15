//! The cost of the counters (`nacre_core::metrics`) on the IPC round trip.
//!
//! One client `CALL`s a server on the same core and the server answers with
//! `REPLY_RECEIVE`, which is the same-core fast path: two system calls and two
//! direct switches per round trip, the path whose cost matters most
//! (`docs/metrics.md` section 1, decision 4). It runs on the simulated machine,
//! so it measures the scheduler's work and the counters', not a CPU's traps.
//!
//! Run it twice, with and without the counters, and compare:
//!
//! ```text
//! cargo bench -p nacre-core --features fake --bench ipc_round_trip
//! cargo bench -p nacre-core --features fake,no-metrics --bench ipc_round_trip
//! ```
//!
//! `scripts/bench-metrics.py` does both, interleaved, several times. The output
//! is one line: `ipc_round_trip <counters|no-counters> <ns per round trip>`,
//! the best of several samples.

use std::hint::black_box;
use std::time::Instant;

use nacre_core::cap::rights;
use nacre_core::fake::{Fake, FakeContext, World};
use nacre_core::object::Object;
use nacre_core::scheduler::{After, BUDGET_SLOT, Event, NONE, Scheduler, call};
use nacre_core::space::USER_BASE;
use nacre_core::timer::NEVER;

const ROUNDS: u64 = 100_000;
const SAMPLES: usize = 7;
const REPLY: u64 = 1;

/// A little ELF image with one executable page at `USER_BASE`.
fn program() -> Vec<u8> {
    let mut image = vec![0u8; 64 + 56];
    image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    image[16..18].copy_from_slice(&2u16.to_le_bytes());
    image[18..20].copy_from_slice(&183u16.to_le_bytes());
    image[24..32].copy_from_slice(&(USER_BASE as u64).to_le_bytes());
    image[32..40].copy_from_slice(&64u64.to_le_bytes());
    image[54..56].copy_from_slice(&56u16.to_le_bytes());
    image[56..58].copy_from_slice(&1u16.to_le_bytes());
    let h = 64;
    image[h..h + 4].copy_from_slice(&1u32.to_le_bytes());
    image[h + 4..h + 8].copy_from_slice(&1u32.to_le_bytes());
    image[h + 8..h + 16].copy_from_slice(&120u64.to_le_bytes());
    image[h + 16..h + 24].copy_from_slice(&(USER_BASE as u64).to_le_bytes());
    image[h + 32..h + 40].copy_from_slice(&8u64.to_le_bytes());
    image[h + 40..h + 48].copy_from_slice(&8u64.to_le_bytes());
    image.extend_from_slice(b"nacre!!!");
    image
}

fn finish(
    scheduler: &Scheduler<Fake>,
    thread: usize,
    number: u64,
    args: [u64; 8],
) -> After<FakeContext> {
    scheduler.finish(
        scheduler.id(thread),
        FakeContext::default(),
        Event::Syscall { number, args },
        0,
    )
}

fn main() {
    let world = World::new(2048);
    let scheduler = Box::new(Scheduler::<Fake>::new());
    let keep = |object| {
        let id = scheduler.create_unowned(object);
        scheduler.global().objects.acquire_id(id);
        id
    };
    let endpoint = keep(Object::endpoint());
    let (budget_c, budget_s) = (keep(Object::budget(300, 300)), keep(Object::budget(300, 300)));
    let image = program();
    let client = scheduler
        .spawn("client", &image, 0, &[(endpoint, rights::SEND, 0)], budget_c)
        .expect("spawn");
    let server = scheduler
        .spawn("server", &image, 0, &[(endpoint, rights::RECEIVE, 0)], budget_s)
        .expect("spawn");
    drop(world.take_runs());
    // The server's reply object, in its slot 1 (the caller names the slot).
    match finish(&scheduler, server, call::CREATE, [BUDGET_SLOT as u64, 2, REPLY, 0, 0, 0, 0, 0]) {
        After::Continue(context) => assert_eq!(context.result.expect("answered")[0], 0),
        _ => panic!("create blocked"),
    }
    // The server waits for the first call.
    let wait = [REPLY << 16, 0, NONE, NEVER, 0, 0, 0, 0];
    assert!(matches!(finish(&scheduler, server, call::RECEIVE, wait), After::Stop));
    assert!(scheduler.park(scheduler.id(server)).is_none());

    let message = [0, 1, NONE, NEVER, 1, 2, 3, 4];
    let answer = [REPLY << 16, 2, NONE, NEVER, 5, 6, 7, 8];
    let round = |count: u64| {
        for _ in 0..count {
            // The client calls and the server is handed the CPU, then the server
            // answers and waits again, and the client is handed it back.
            let After::Switch(run) = finish(&scheduler, client, call::CALL, black_box(message)) else {
                panic!("the call was not handed over");
            };
            black_box(&run);
            assert!(scheduler.park(scheduler.id(client)).is_none());
            let After::Switch(run) = finish(&scheduler, server, call::REPLY_RECEIVE, black_box(answer)) else {
                panic!("the reply was not handed over");
            };
            black_box(&run);
            assert!(scheduler.park(scheduler.id(server)).is_none());
        }
    };
    round(ROUNDS / 10);
    let mut best = f64::MAX;
    for _ in 0..SAMPLES {
        let start = Instant::now();
        round(ROUNDS);
        best = best.min(start.elapsed().as_nanos() as f64 / ROUNDS as f64);
    }
    let kind = if cfg!(feature = "no-metrics") { "no-counters" } else { "counters" };
    println!("ipc_round_trip {kind} {best:.2}");
}
