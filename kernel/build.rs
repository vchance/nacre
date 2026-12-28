use std::env;
use std::path::PathBuf;
use std::process::Command;

const PROGRAMS: [&str; 38] = [
    "root", "lodger", "producer", "consumer", "spinner", "intruder", "heap", "fuzzer", "clock",
    "echo", "client", "threads", "serial", "console", "shell", "demo", "hog", "crash", "lazy",
    "stubborn", "scale", "random", "large", "files", "block", "store", "esp", "bound", "nvme",
    "vnet", "igb", "net", "netcheck", "xhci", "usbdisk", "usbkbd",
    "usbread", "usbnet",
];

const PIE: &str = "-Crelocation-model=pic\x1f-Clink-arg=-pie\x1f-Clink-arg=--no-dynamic-linker\x1f-Clink-arg=--apply-dynamic-relocs";

fn main() {
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    if arch == "aarch64" && os == "none" {
        println!(
            "cargo:rustc-link-arg=-T{}/src/arch/aarch64/linker.ld",
            dir.display()
        );
        // The kernel relocates itself at boot (see boot.s), so it can run
        // wherever it is loaded.
        for arg in [
            "-pie",
            "--no-dynamic-linker",
            "-znotext",
            "--no-apply-dynamic-relocs",
        ] {
            println!("cargo:rustc-link-arg={arg}");
        }
    }
    println!("cargo:rerun-if-changed=src/arch/aarch64/linker.ld");
    build_programs(&arch, &dir);
}

/// Builds the `user` crate for the kernel's architecture, as position
/// independent executables that `kmain.rs` embeds.
fn build_programs(arch: &str, dir: &std::path::Path) {
    // Programs are position independent executables, so that a parent can load
    // one anywhere (docs/design-aslr.md). The linker writes into the bytes what
    // each relocation gives where it was linked, which is where the kernel
    // loads the root task.
    let (target, flags) = match arch {
        // Hard float: programs may use FP and SIMD; the kernel saves their
        // registers when it switches programs, and never uses them itself.
        "aarch64" => ("aarch64-unknown-none", PIE),
        "x86_64" => ("x86_64-unknown-none", PIE),
        other => panic!("no program target for {other}"),
    };
    // Which features the kernel has is asked of `cfg!` alone: cargo sets
    // `CARGO_FEATURE_*` for the features that are on, and passes on whatever
    // else of that name the caller's environment holds.
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target_dir = out.join("user");
    let root = dir.parent().unwrap();
    // A separate target directory, so the outer build's lock is not needed.
    // The NVMe write build (docs/design-nvme.md section 5.2).
    // `full-nvme-write` is `full` with the same driver; `full` alone has the
    // one that cannot write.
    let write = cfg!(feature = "nvme-write") || cfg!(feature = "full-nvme-write");
    let zero = cfg!(feature = "nvme-zero");
    for name in ["SERIAL", "NSID", "BLOCK", "FIRST", "COUNT", "EXPECT_SERIAL"] {
        println!("cargo:rerun-if-env-changed=NACRE_NVME_{name}");
    }
    // The kernel that ends its own NVMe driver for a test is for QEMU's test
    // drive alone (docs/restart-r5.md): its gate must name that serial.
    if cfg!(feature = "nvme-restart-test") {
        let serial = env::var("NACRE_NVME_SERIAL").unwrap_or_default();
        assert!(
            serial.starts_with("NACRE-QEMU-"),
            "nvme-restart-test is for QEMU's test drive (serial NACRE-QEMU-...), not for {serial:?}"
        );
    }
    // And the `full` kernel that ends its NVMe driver: its programs have test
    // hooks, and it may write.
    if cfg!(feature = "full-nvme-crash") {
        let serial = env::var("NACRE_NVME_SERIAL").unwrap_or_default();
        assert!(
            serial.starts_with("NACRE-QEMU-"),
            "full-nvme-crash is for QEMU's test drive (serial NACRE-QEMU-...), not for {serial:?}"
        );
    }
    if cfg!(feature = "full-nvme-mute-test") {
        let serial = env::var("NACRE_NVME_SERIAL").unwrap_or_default();
        assert!(
            serial.starts_with("NACRE-QEMU-"),
            "full-nvme-mute-test is for QEMU's test drive (serial NACRE-QEMU-...), not for {serial:?}"
        );
    }
    // The zeroing stick's driver includes the write build's; the serving
    // stick's has neither the zero mode nor its text.
    let mut features: Vec<&str> = match (zero, write) {
        (true, _) => vec!["--features", "nvme-zero"],
        (false, true) => vec!["--features", "nvme-write"],
        (false, false) => vec![],
    };
    // The test kernels whose storage code obeys the boot options
    // (docs/restart-r3.md): in no other build, whatever options it carries.
    if cfg!(feature = "restart-test") {
        features.extend(["--features", "restart-test"]);
    }
    // The test kernel whose network services fault when asked
    // (docs/design-net-supervisor.md): in no other build.
    if cfg!(feature = "full-crash") {
        features.extend(["--features", "net-crash-test"]);
    }
    // The laptop's writing build formats nothing: plain use must never make a
    // pool over whatever its partition holds by then.
    if cfg!(feature = "full-nvme-write") {
        features.extend(["--features", "never-format"]);
    }
    // The test kernel whose disk driver turns down one INFO: in no other build.
    if cfg!(feature = "full-nvme-mute-test") {
        features.extend(["--features", "mute-info-test"]);
    }
    // The test kernel whose USB programs hang when asked: in no other build.
    if cfg!(feature = "usb-restart-test") || cfg!(feature = "full-crash") || cfg!(feature = "full-nvme-crash") {
        features.extend(["--features", "usb-crash-test"]);
    }
    // The look at an ordinary stick (docs/design-usb.md 10.5).
    if cfg!(feature = "usb-report") {
        features.extend(["--features", "usb-report"]);
    }
    // The same look, saved to a marked stick (10.7).
    println!("cargo:rerun-if-env-changed=NACRE_USB_SAVE_REV");
    println!("cargo:rerun-if-env-changed=NACRE_FULL_REV");
    if cfg!(feature = "usb-save") {
        features.extend(["--features", "usb-save"]);
    }
    // The test kernel whose root task writes a stick: in no other build.
    if cfg!(feature = "usb-write-test") {
        features.extend(["--features", "usb-write-test"]);
    }
    // The test kernel with a sender of reports: in no other build.
    if cfg!(feature = "usb-report-test") {
        features.extend(["--features", "usb-report-test"]);
    }
    // The write build of the USB stack: `usbfat` is built in no other
    // (docs/design-usb.md stage U8).
    let usb_write = cfg!(feature = "usb-write");
    if usb_write {
        features.extend(["--features", "usb-write"]);
    }
    // `report` is built with `user`'s features, so it is looked at too.
    for sources in ["user/src", "report/src"] {
        only_esp_replaces_files(&root.join(sources), &root.join("user/src/bin/esp.rs"));
    }
    // The test kernel whose programs are at the same addresses every boot.
    if cfg!(feature = "fixed-layout") {
        features.extend(["--features", "fixed-layout"]);
    }
    // The test kernel of the copying block session: in no other build.
    if cfg!(feature = "ramdisk-test") {
        features.extend(["--features", "ramdisk-test"]);
    }
    let status = Command::new(env::var("CARGO").unwrap())
        .current_dir(root)
        .args(["build"])
        .args(&features)
        .args([
            "--release",
            "--package",
            "user",
            "--target",
            target,
            "--target-dir",
        ])
        .arg(&target_dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .status()
        .expect("could not run cargo");
    assert!(status.success(), "building the user programs failed");
    check_what_writes(&target_dir.join(target).join("release"), zero, write, usb_write);
    for name in PROGRAMS.into_iter().chain(usb_write.then_some("usbfat")) {
        let built = target_dir.join(target).join("release").join(name);
        check_loads(&built, arch);
        std::fs::copy(&built, out.join(name)).expect("missing user program");
    }
    println!("cargo:rerun-if-changed={}", root.join("user").display());
    // The programs use these libraries too.
    for library in [
        "abi",
        "console",
        "fdt",
        "font",
        "loader",
        "ring",
        "fs",
        "files",
        "blk",
        "nvme",
        "virtio",
        "igb",
        "net",
        "supervise",
        "fat",
        "gpt",
        "store",
        "report",
        "usb",
        "usbstor",
        "usbnic",
        "xhci",
        "stick",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(library).display());
    }
    // What else decides what the programs are built from, and with.
    for file in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"] {
        println!("cargo:rerun-if-changed={}", root.join(file).display());
    }
}

/// Fails the build unless `program` is one the loader takes, position
/// independent, with every relocated address already in its bytes: the kernel
/// loads the root task with none applied.
fn check_loads(program: &std::path::Path, arch: &str) {
    let bytes = std::fs::read(program).expect("missing user program");
    let machine = match arch {
        "aarch64" => loader::machine::AARCH64,
        _ => loader::machine::X86_64,
    };
    let name = program.display();
    let image = loader::parse(&bytes, machine, &loader::Limits::NACRE)
        .unwrap_or_else(|error| panic!("{name}: the loader refuses it: {error:?}"));
    assert!(image.position_independent(), "{name} is not position independent");
    for segment in image.segments() {
        for (at, value) in segment.relocations.iter() {
            let at = at as usize;
            assert_eq!(segment.data[at..at + 8], value.to_le_bytes(), "{name}: a relocation is not applied");
        }
    }
}

/// Fails the build unless the programs that can write a disk or a stick are
/// the ones the kernel's features call for, by the lines they hold: `nvme`
/// exactly its build's line and no other, `usbdisk` the mark of the code that
/// sends `WRITE` to a stick in a `usb-write` kernel and in no other.
fn check_what_writes(built: &std::path::Path, zero: bool, write: bool, usb_write: bool) {
    let held = |program: &str, line: &str| {
        let data = std::fs::read(built.join(program)).expect("missing user program");
        data.windows(line.len()).filter(|at| *at == line.as_bytes()).count()
    };
    let wanted = match (zero, write) {
        (true, _) => [0, 0, 1],
        (false, true) => [0, 1, 0],
        (false, false) => [1, 0, 0],
    };
    let found = ["driver build: read-only (", "driver build: write (", "driver build: zero ("].map(|line| held("nvme", line));
    assert_eq!(found, wanted, "the nvme driver's build lines (read-only, write, zero) are not the ones this kernel calls for");
    let sends = held("usbdisk", "nacre-usbstor: this image can send WRITE(10) to a stick") != 0;
    assert_eq!(sends, usb_write, "usbdisk can write a stick in a kernel that does not ask for it, or cannot in one that does");
}

/// `nacre-fat`'s feature `own-volume` lets a program replace a file, and
/// write a dirty volume. `esp` needs it for the system's own partition. The
/// programs are one crate, so cargo turns it on for all of them: this is what
/// keeps it from a program that writes a stick (docs/fat.md).
fn only_esp_replaces_files(dir: &std::path::Path, esp: &std::path::Path) {
    for entry in std::fs::read_dir(dir).expect("could not read the programs' sources") {
        let path = entry.expect("could not read the programs' sources").path();
        if path.is_dir() {
            only_esp_replaces_files(&path, esp);
        } else if path != esp && path.extension().is_some_and(|x| x == "rs") {
            let text = std::fs::read_to_string(&path).expect("could not read a program's source");
            // The name itself, however the call is spelled: `Volume::<_>::install`
            // or a name bound to it passed a search for the call.
            let word = text
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .find(|&word| word == "install" || word == "install_on_dirty");
            assert!(
                word.is_none(),
                "{}: `{}` is for esp alone, even as a word in a comment (docs/fat.md)",
                path.display(),
                word.unwrap_or_default()
            );
        }
    }
}
