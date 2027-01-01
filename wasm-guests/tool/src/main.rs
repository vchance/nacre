//! Lines of files that match a pattern, as text or as JSON.
use clap::Parser;

#[derive(Parser)]
struct Args {
    pattern: String,
    #[arg(short, long)]
    json: bool,
    files: Vec<String>,
}

#[derive(serde::Serialize)]
struct Hit<'a> {
    file: &'a str,
    line: usize,
    text: &'a str,
}

fn main() {
    let args = Args::parse();
    let re = regex::Regex::new(&args.pattern).expect("pattern");
    for file in &args.files {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for (n, line) in text.lines().enumerate().filter(|(_, l)| re.is_match(l)) {
            if args.json {
                println!("{}", serde_json::to_string(&Hit { file, line: n + 1, text: line }).unwrap());
            } else {
                println!("{file}:{}:{line}", n + 1);
            }
        }
    }
}
