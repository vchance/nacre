//! Every program this repository builds parses and plans, on both
//! architectures, and so do damaged copies of them without harm.
//!
//! The test builds the programs itself, with the flags `kernel/build.rs` uses,
//! into its own target directory. It needs the targets `rust-toolchain.toml`
//! lists.

use std::path::{Path, PathBuf};
use std::process::Command;

use loader::{Access, Limits, Plan, Stack, StepKind, machine, parse};

fn build(target: &str, flags: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("programs");
    let status = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["build", "--release", "--package", "user", "--bins"])
        // `usbfat` and `rtlat` are in no other build, nor is `usbput`, and are
        // to parse and plan as the rest: `rt-report` has the first two.
        .args(["--features", "rt-report,stick-save"])
        .args(["--target", target, "--target-dir"])
        .arg(&target_dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .status()
        .expect("could not run cargo");
    assert!(
        status.success(),
        "building the programs for {target} failed"
    );
    target_dir.join(target).join("release")
}

/// The programs: one for each file of `user/src/bin`.
fn names() -> Vec<String> {
    let bins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../user/src/bin");
    let mut names: Vec<String> = std::fs::read_dir(bins)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .map(|p| p.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

fn check_programs(target: &str, flags: &str, machine: u16) {
    let built = build(target, flags);
    let limits = Limits::NACRE;
    let names = names();
    assert!(names.len() >= 10, "{names:?}");
    for name in names {
        let bytes = std::fs::read(built.join(&name)).unwrap();
        let image = parse(&bytes, machine, &limits).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let plan = Plan::new(&image, Stack::at_default(&limits, 4), &limits)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert!(image.position_independent(), "{name}");
        // Moved, every relocated address moves with it, and the entry.
        let slide = 0x10_0000_3000;
        let moved = image.slid(slide).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(moved.entry(), image.entry() + slide);
        for (here, there) in image.segments().zip(moved.segments()) {
            assert_eq!(there.address, here.address + slide);
            assert_eq!(here.access, there.access);
            let there: Vec<_> = there.relocations.iter().collect();
            let here: Vec<_> = here.relocations.iter().map(|(at, value)| (at, value + slide)).collect();
            assert_eq!(here, there, "{name}");
        }

        let code = plan.steps().find(|s| s.access == Access::ReadExecute);
        assert_eq!(code.map(|s| s.address), Some(limits.user_base), "{name}");
        assert_eq!(plan.steps().last().unwrap().kind, StepKind::Stack);

        // Each byte of the headers damaged, and the image cut short: it must
        // return.
        let headers = 64 + 56 * usize::from(u16::from_le_bytes([bytes[56], bytes[57]]));
        let mut damaged = bytes.clone();
        for at in 0..headers {
            for value in [0, 1, 0x40, 0xff, bytes[at] ^ 0x80] {
                damaged[at] = value;
                if let Ok(image) = parse(&damaged, machine, &limits) {
                    let _ = Plan::new(&image, Stack::at_default(&limits, 4), &limits);
                }
            }
            damaged[at] = bytes[at];
        }
        for length in (0..bytes.len()).step_by(61) {
            let _ = parse(&bytes[..length], machine, &limits);
        }
    }
}

/// As `kernel/build.rs`.
const PIE: &str = "-Crelocation-model=pic\x1f-Clink-arg=-pie\x1f-Clink-arg=--no-dynamic-linker\x1f-Clink-arg=--apply-dynamic-relocs";

#[test]
fn the_aarch64_programs() {
    check_programs("aarch64-unknown-none", PIE, machine::AARCH64);
}

#[test]
fn the_x86_64_programs() {
    check_programs("x86_64-unknown-none", PIE, machine::X86_64);
}
