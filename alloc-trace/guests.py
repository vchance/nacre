import os, subprocess, sys, tempfile, shutil
GUESTS = {
    "HELLO.WSM": ("", """use std::collections::BTreeMap;
fn main() {
    let mut seen = BTreeMap::new();
    for (i, a) in std::env::args().enumerate() { *seen.entry(a).or_insert(0usize) += i; }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    let mut words: Vec<&str> = line.split_whitespace().collect();
    words.sort_unstable();
    println!("hello {seen:?} {words:?}");
}
"""),
    "JSON.WSM": ('serde = { version = "1", features = ["derive"] }\nserde_json = "1"\n', """use serde::{Deserialize, Serialize};
#[derive(Debug, Serialize, Deserialize)]
struct Item { name: String, count: u32, tags: Vec<String>, price: Option<f64> }
fn main() {
    let text = std::io::read_to_string(std::io::stdin()).unwrap_or_default();
    match serde_json::from_str::<Vec<Item>>(&text) {
        Ok(items) => println!("{}", serde_json::to_string_pretty(&items).unwrap()),
        Err(e) => eprintln!("bad input: {e}"),
    }
}
"""),
    "TOOL.WSM": ('clap = { version = "4", features = ["derive"] }\nregex = "1"\nserde = { version = "1", features = ["derive"] }\nserde_json = "1"\n', """use clap::Parser;
#[derive(Parser)]
struct Args { pattern: String, #[arg(short, long)] json: bool, files: Vec<String> }
#[derive(serde::Serialize)]
struct Hit<'a> { file: &'a str, line: usize, text: &'a str }
fn main() {
    let args = Args::parse();
    let re = regex::Regex::new(&args.pattern).expect("pattern");
    for file in &args.files {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for (n, line) in text.lines().enumerate().filter(|(_, l)| re.is_match(l)) {
            if args.json { println!("{}", serde_json::to_string(&Hit { file, line: n + 1, text: line }).unwrap()); }
            else { println!("{file}:{}:{line}", n + 1); }
        }
    }
}
"""),
}


def measure_guests():
    """{name: component}: ordinary Rust programs for wasm32-wasip2, built as anyone would."""
    made = {}
    base = tempfile.mkdtemp()
    env = dict(os.environ, RUSTUP_TOOLCHAIN="1.101.0")
    subprocess.run(["rustup", "toolchain", "install", "1.101.0", "--profile", "minimal", "--target", "wasm32-wasip2"], check=True)
    for name, (deps, source) in GUESTS.items():
        crate = name.split(".")[0].lower()
        where = os.path.join(base, crate)
        os.makedirs(os.path.join(where, "src"))
        with open(os.path.join(where, "Cargo.toml"), "w") as f:
            f.write(f'[package]\nname = "{crate}"\nversion = "0.0.0"\nedition = "2024"\n\n[dependencies]\n{deps}\n[workspace]\n')
        with open(os.path.join(where, "src", "main.rs"), "w") as f:
            f.write(source)
        subprocess.run(["cargo", "build", "--release", "--target", "wasm32-wasip2"], cwd=where, env=env, check=True)
        with open(os.path.join(where, "target", "wasm32-wasip2", "release", crate + ".wasm"), "rb") as f:
            made[name] = f.read()
    return made


for name, data in measure_guests().items():
    with open(os.path.join(sys.argv[1], name), "wb") as f:
        f.write(data)
