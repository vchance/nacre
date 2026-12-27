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

/// Builds the `user` crate for the kernel's architecture, as static executables
/// that `kmain.rs` embeds.
fn build_programs(arch: &str, dir: &std::path::Path) {
    // Programs live above 2 GiB, beyond x86's default absolute addressing, so
    // x86 uses position-independent code, linked at a fixed address.
    let (target, flags) = match arch {
        // Hard float: programs may use FP and SIMD; the kernel saves their
        // registers when it switches programs, and never uses them itself.
        "aarch64" => ("aarch64-unknown-none", "-Crelocation-model=static"),
        "x86_64" => (
            "x86_64-unknown-none",
            "-Crelocation-model=pic\x1f-Clink-arg=--no-pie",
        ),
        other => panic!("no program target for {other}"),
    };
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target_dir = out.join("user");
    let root = dir.parent().unwrap();
    // A separate target directory, so the outer build's lock is not needed.
    // The NVMe write build (docs/design-nvme.md section 5.2).
    // `full-nvme-write` is `full` with the same driver; `full` alone has the
    // one that cannot write.
    let write = env::var_os("CARGO_FEATURE_NVME_WRITE").is_some() || env::var_os("CARGO_FEATURE_FULL_NVME_WRITE").is_some();
    let zero = env::var_os("CARGO_FEATURE_NVME_ZERO").is_some();
    for name in ["SERIAL", "NSID", "BLOCK", "FIRST", "COUNT"] {
        println!("cargo:rerun-if-env-changed=NACRE_NVME_{name}");
    }
    // The kernel that ends its own NVMe driver for a test is for QEMU's test
    // drive alone (docs/restart-r5.md): its gate must name that serial.
    if env::var_os("CARGO_FEATURE_NVME_RESTART_TEST").is_some() {
        let serial = env::var("NACRE_NVME_SERIAL").unwrap_or_default();
        assert!(
            serial.starts_with("NACRE-QEMU-"),
            "nvme-restart-test is for QEMU's test drive (serial NACRE-QEMU-...), not for {serial:?}"
        );
    }
    // And the `full` kernel that ends its NVMe driver: its programs have test
    // hooks, and it may write.
    if env::var_os("CARGO_FEATURE_FULL_NVME_CRASH").is_some() {
        let serial = env::var("NACRE_NVME_SERIAL").unwrap_or_default();
        assert!(
            serial.starts_with("NACRE-QEMU-"),
            "full-nvme-crash is for QEMU's test drive (serial NACRE-QEMU-...), not for {serial:?}"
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
    if env::var_os("CARGO_FEATURE_RESTART_TEST").is_some() {
        features.extend(["--features", "restart-test"]);
    }
    // The test kernel whose network services fault when asked
    // (docs/design-net-supervisor.md): in no other build.
    if env::var_os("CARGO_FEATURE_SHELL_NET_CRASH").is_some() {
        features.extend(["--features", "net-crash-test"]);
    }
    // The test kernel whose USB programs hang when asked: in no other build.
    if ["USB_RESTART_TEST", "FULL_CRASH", "FULL_NVME_CRASH"].iter().any(|name| env::var_os(format!("CARGO_FEATURE_{name}")).is_some()) {
        features.extend(["--features", "usb-crash-test"]);
    }
    // The look at an ordinary stick (docs/design-usb.md 10.5).
    if env::var_os("CARGO_FEATURE_USB_REPORT").is_some() {
        features.extend(["--features", "usb-report"]);
    }
    // The same look, saved to a marked stick (10.7).
    println!("cargo:rerun-if-env-changed=NACRE_USB_SAVE_REV");
    if env::var_os("CARGO_FEATURE_USB_SAVE").is_some() {
        features.extend(["--features", "usb-save"]);
    }
    // The test kernel whose root task writes a stick: in no other build.
    if env::var_os("CARGO_FEATURE_USB_WRITE_TEST").is_some() {
        features.extend(["--features", "usb-write-test"]);
    }
    // The test kernel with a sender of reports: in no other build.
    if env::var_os("CARGO_FEATURE_USB_REPORT_TEST").is_some() {
        features.extend(["--features", "usb-report-test"]);
    }
    // The write build of the USB stack: `usbfat` is built in no other
    // (docs/design-usb.md stage U8).
    let usb_write = env::var_os("CARGO_FEATURE_USB_WRITE").is_some();
    if usb_write {
        features.extend(["--features", "usb-write"]);
    }
    // `report` is built with `user`'s features, so it is looked at too.
    for sources in ["user/src", "report/src"] {
        only_esp_replaces_files(&root.join(sources), &root.join("user/src/bin/esp.rs"));
    }
    // The test kernel of the copying block session: in no other build.
    if env::var_os("CARGO_FEATURE_RAMDISK_TEST").is_some() {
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
    for name in PROGRAMS.into_iter().chain(usb_write.then_some("usbfat")) {
        let built = target_dir.join(target).join("release").join(name);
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
