//! The test command of part 2b: says its arguments on standard output, a line on standard error, and does what its first
//! argument names: `exit N`, `stdin` (reads a line and says it), `wall` (asks for the date, which it is not given), `trap`,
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
        Some("stuck") => {
            println!("cli: waiting for what cannot come");
            wit_bindgen::block_on(std::future::pending::<()>());
        }
        Some("flood") => loop {
            println!("cli: flood flood flood flood flood flood flood flood");
        },
        Some("fs") => files::run(),
        Some("pause") => {
            println!("cli: pausing");
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        _ => {}
    }
    println!("cli: done");
}
