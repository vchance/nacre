//! The test command of part 2b: says its arguments on standard output, a line on standard error, and does what its first
//! argument names: `exit N`, `stdin` (reads a line and says it), `wall` (asks for the date, which it is not given), `trap`, `random`, `seed`,
//! `stuck` (waits for what can never come), `flood` (writes for ever) and `pause` (sleeps 30 s).
use std::io::BufRead;

mod files;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    println!("cli: {} arguments", args.len());
    for (i, argument) in args.iter().enumerate() {
        println!("cli: argument {i}: [{argument}]");
    }
    eprintln!("cli: this line is on standard error");
    match args.get(1).map(String::as_str) {
        Some("exit") => std::process::exit(args.get(2).and_then(|n| n.parse().ok()).unwrap_or(0)),
        Some("stdin") => {
            println!("cli: waiting for a line");
            let mut line = String::new();
            let n = std::io::stdin().lock().read_line(&mut line).unwrap_or(0);
            println!("cli: read {n} bytes [{}]", line.trim_end());
        }
        Some("wall") => println!("cli: the date is {:?}", std::time::SystemTime::now()),
        Some("trap") => std::process::abort(),
        // Random bytes from `wasi:random/random`: with no generator on the machine the host traps and says so.
        Some("random") => println!("cli: random bytes: {}", wasip3::random::random::get_random_bytes(8).len()),
        // A `HashMap` takes its keys from `insecure-seed`, which falls back to keys that are no secret where there is no generator.
        Some("seed") => {
            let mut map = std::collections::HashMap::new();
            map.insert("k", 1);
            println!("cli: HashMap seed without a generator: {}", map.len());
        }
        Some("stuck") => {
            println!("cli: waiting for what cannot come");
            wit_bindgen::block_on(std::future::pending::<()>());
        }
        Some("flood") => loop {
            println!("cli: flood flood flood flood flood flood flood flood");
        },
        Some("fs") => files::run(),
        Some("leak") => files::leak(),
        Some("bench") => bench(),
        Some("pause") => {
            println!("cli: pausing");
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        _ => {}
    }
    println!("cli: done");
}

/// Computing only, to compare two builds of the runner (the speed of Pulley's interpreter): a recursion, a loop with memory, a sort.
fn bench() {
    fn fib(n: u32) -> u32 {
        if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
    }
    let t = std::time::Instant::now();
    let a = std::hint::black_box(fib(std::hint::black_box(25)));
    let fib_ms = t.elapsed().as_millis();
    let t = std::time::Instant::now();
    let mut v: Vec<u32> = (0..20_000u32).map(|i| i.wrapping_mul(2_654_435_761) ^ (i >> 3)).collect();
    let mut sum = 0u64;
    for round in 0..40u32 {
        for x in v.iter_mut() {
            *x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345 + round);
            sum += u64::from(*x >> 7);
        }
    }
    let loop_ms = t.elapsed().as_millis();
    let t = std::time::Instant::now();
    v.sort_unstable();
    let sort_ms = t.elapsed().as_millis();
    println!("cli: bench: fib {fib_ms} ms, loop {loop_ms} ms, sort {sort_ms} ms (checks {a} {sum} {})", v[0]);
}
