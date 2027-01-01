//! An ordinary program: nothing in it is Nacre's. `x86-full-std-hello`
//! (scripts/test-matrix.py) runs it from a disk and reads what it says.

use std::collections::HashMap;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    println!("hello from std: {} arguments", args.len());
    for (i, argument) in args.iter().enumerate() {
        println!("argument {i}: [{argument}]");
    }
    match args.get(1).map(String::as_str) {
        Some("panic") => panic!("asked to panic"),
        // Eight blocks of a MiB, each written: more than a program gets when
        // nothing is said, and less than `--mem 16M` gives.
        Some("grow") => {
            let blocks: Vec<Vec<u8>> = (0..8u8).map(|i| vec![i; 1 << 20]).collect();
            println!("grown: {}", blocks.iter().map(|b| b.iter().map(|&x| usize::from(x)).sum::<usize>()).sum::<usize>());
        }
        // Most of `--mem 12M` in small blocks: past what the heap's doubling
        // reaches, where it must still take what is left in few objects.
        Some("fill") => {
            let blocks: Vec<Box<[u8; 1000]>> = (0..10_000).map(|i| Box::new([i as u8; 1000])).collect();
            println!("filled: {}", blocks.iter().map(|b| usize::from(b[999])).sum::<usize>());
        }
        Some(code) => {
            println!("exiting with {code}");
            std::process::exit(code.parse().unwrap_or(2));
        }
        None => {}
    }
    // The heap, freed and used again, and a map, whose keys come from the generator
    // the shell gave this program (`std` draws them with `random_get`).
    let mut words = HashMap::new();
    for word in "one two two three three three".split(' ') {
        *words.entry(word.to_string()).or_insert(0) += 1;
    }
    let mut counted: Vec<(String, u32)> = words.into_iter().collect();
    counted.sort();
    println!("counted: {counted:?}");
    eprintln!("on the error stream: {}", std::env::consts::OS);
    // The clock moves, and never back.
    let from = Instant::now();
    let (mut last, mut back) = (from, false);
    while last.duration_since(from) < Duration::from_millis(10) {
        let now = Instant::now();
        back |= now < last;
        last = now;
    }
    println!("10 ms passed, never backwards: {}", !back);
    // What is not there says so.
    let file = std::fs::File::open("/x").map(drop).map_err(|e| e.kind());
    println!("a file: {file:?}");
    let thread = std::thread::Builder::new().spawn(|| {}).map(drop).map_err(|e| e.kind());
    println!("a thread: {thread:?}");
    let net = std::net::TcpStream::connect("10.0.0.1:80").map(drop).map_err(|e| e.kind());
    println!("a connection: {net:?}");
    let mut line = String::new();
    let input = std::io::stdin().read_line(&mut line).map_err(|e| e.kind());
    println!("input: {input:?}");
    print!("the last line has no end of its own");
}
