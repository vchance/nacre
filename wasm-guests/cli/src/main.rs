//! The test command of part 2b: says its arguments on standard output, a line on standard error, and does what its first
//! argument names: `exit N`, `stdin` (reads a line and says it), `wall` (asks for the date, which it is not given), `trap`.
use std::io::BufRead;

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
        _ => {}
    }
    println!("cli: done");
}
