use std::env;
use std::path::PathBuf;
use std::process::Command;

const PROGRAMS: [&str; 44] = [
    "msitest",
    "root", "lodger", "producer", "consumer", "spinner", "intruder", "heap", "fuzzer", "clock",
    "echo", "client", "threads", "serial", "console", "shell", "demo", "hog", "crash", "lazy",
    "stubborn", "scale", "random", "large", "files", "block", "store", "esp", "bound", "nvme",
    "vnet", "igb", "net", "netcheck", "xhci", "usbdisk", "usbkbd",
    "usbread", "usbnet", "startcheck", "desk", "panes", "term", "usbmouse",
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
    // The test image of `tls` (feature `test-image` of the helper, below) is the one build whose shell
    // lends the helper the console, to say its measurements: in no other build.
    if cfg!(feature = "full-tls-test") {
        features.extend(["--features", "tls-test-console"]);
    }
    // The desktop's test kernel (docs/design-ui.md stage 1): in no other build.
    if cfg!(feature = "full-desk-test") {
        features.extend(["--features", "desk-test"]);
    }
    // The test kernel whose disk driver turns down one INFO: in no other build.
    if cfg!(feature = "full-nvme-mute-test") {
        features.extend(["--features", "mute-info-test"]);
    }
    // The test kernel whose USB programs hang when asked: in no other build.
    if cfg!(feature = "usb-restart-test") || cfg!(feature = "full-crash") || cfg!(feature = "full-nvme-crash")
        || cfg!(feature = "full-save-crash") || cfg!(feature = "full-pearl-crash")
    {
        features.extend(["--features", "usb-crash-test"]);
    }
    // The look at an ordinary stick (docs/design-usb.md 10.5).
    if cfg!(feature = "usb-report") {
        features.extend(["--features", "usb-report"]);
    }
    // The same look, saved to a marked stick (10.7).
    println!("cargo:rerun-if-env-changed=NACRE_USB_SAVE_REV");
    println!("cargo:rerun-if-env-changed=NACRE_FULL_REV");
    // The hashes of the libraries the system ships, which the shell holds.
    println!("cargo:rerun-if-env-changed=NACRE_LIBC_SHA256");
    println!("cargo:rerun-if-env-changed=NACRE_LIBM_SHA256");
    // And of the WebAssembly runner and translator (`user/src/bin/shell/wasm_run.rs`): set together, from the files that go beside the image.
    println!("cargo:rerun-if-env-changed=NACRE_WASM_RUNNER_SHA256");
    println!("cargo:rerun-if-env-changed=NACRE_WASM_TRANSLATE_SHA256");
    // The operators of network time where the owner names none: two names, or `none` (the tests' builds).
    println!("cargo:rerun-if-env-changed=NACRE_TIME_SERVERS");
    println!("cargo:rerun-if-changed={}", root.join("third_party").join("ROOTS_DATE").display());
    if cfg!(feature = "nvme-save") {
        features.extend(["--features", "nvme-save"]);
    }
    if cfg!(feature = "usb-save") {
        features.extend(["--features", "usb-save"]);
    }
    println!("cargo:rerun-if-env-changed=NACRE_RT_REPORT_REV");
    // The real-time measurement and its program: in no other build.
    let rt_report = cfg!(feature = "rt-report");
    if rt_report {
        features.extend(["--features", "rt-report"]);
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
    // `full` whose stick file service may write inside an existing Pearl pool: in no other build (docs/design-pearl-sticks.md 7.1).
    if cfg!(feature = "full-pearl") {
        features.extend(["--features", "pearl-writes"]);
    }
    // `full` that saves files to a stick, with `usbput`: in no other build
    // (docs/design-stick-write.md).
    let stick_save = cfg!(feature = "full-save");
    if stick_save {
        features.extend(["--features", "stick-save"]);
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
    check_what_writes(&target_dir.join(target).join("release"), zero, write, usb_write || stick_save || cfg!(feature = "full-pearl"), cfg!(feature = "full-pearl"));
    if cfg!(feature = "shell") {
        // The shell lends the helper a console (and holds this line) in the test image of `tls` and in no other build.
        let shell = std::fs::read(target_dir.join(target).join("release").join("shell")).expect("missing user program");
        let marker = "NACRE-SHELL-LENDS-A-CONSOLE-TO-TLS";
        let lends = shell.windows(marker.len()).any(|at| at == marker.as_bytes());
        assert_eq!(lends, cfg!(feature = "full-tls-test"), "the shell lends the TLS helper a console in a kernel that is not the test image of tls, or does not in the one that is");
        build_tls(target, &root, &out);
    }
    for name in PROGRAMS.into_iter().chain(usb_write.then_some("usbfat")).chain(stick_save.then_some("usbput")).chain(rt_report.then_some("rtlat")) {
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
        "klog",
        "rt",
        "sha256",
        "start",
        "tlswire",
        "timerule",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(library).display());
    }
    // What else decides what the programs are built from, and with.
    for file in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"] {
        println!("cargo:rerun-if-changed={}", root.join(file).display());
    }
}

/// The one marker text of the test image of `tls`, which no other kernel may hold, and the test authority's certificate.
const TLS_TEST_MARKER: &str = "NACRE-TLS-TEST-IMAGE";
/// The same for `time`, which holds the test authority in its test image and says so.
const TIME_TEST_MARKER: &str = "NACRE-TIME-TEST-IMAGE";

/// The environment the `tls` build gets: these and nothing else. What compiles the program's cryptography must not depend on
/// the caller (a `CARGO_TARGET_*_RUSTFLAGS`, a `CARGO_PROFILE_*`, a `RUSTC_WRAPPER` could put vector code or another compiler in it, and
/// the result would stay in the kernels built after): so the list is of what finds the tools, and not of what is taken away.
const TLS_ENV: [&str; 5] = ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "TMPDIR"];

/// The flags the `tls` program is built with, for each bare target, and the same list that is written in `tls/.cargo/config.toml`
/// (compared below, and by `scripts/third-party.py verify`): position independent, no dynamic linker, and the portable
/// backends of every crate that has more than one. They are given as `CARGO_ENCODED_RUSTFLAGS`, which cargo reads before any
/// configuration file, so that no `rustflags` of a file, in any spelling, is added to them.
const TLS_FLAGS: [&str; 10] = [
    "-Crelocation-model=pic",
    "-Clink-arg=-pie",
    "-Clink-arg=--no-dynamic-linker",
    "-Clink-arg=--apply-dynamic-relocs",
    "--cfg=poly1305_backend=\"soft\"",
    "--cfg=aes_backend=\"soft\"",
    "--cfg=polyval_backend=\"soft\"",
    "--cfg=chacha20_backend=\"soft\"",
    "--cfg=sha2_backend=\"soft\"",
    "--cfg=curve25519_dalek_backend=\"serial\"",
];

/// What `tls/Cargo.toml` says of `[profile.release]`, given as the environment variables that cargo reads before any
/// configuration file; the file is compared with this list (`profile_of`).
const TLS_PROFILE: [(&str, &str, &str); 3] = [
    ("CARGO_PROFILE_RELEASE_PANIC", "panic", "abort"),
    ("CARGO_PROFILE_RELEASE_LTO", "lto", "true"),
    ("CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS", "overflow-checks", "true"),
];

/// The strings of `rustflags = [...]` in the table `[target.<target>]` of `text`, in order; `None` if the table or the key is not
/// there or what is there is not a list of plain strings.
fn flags_of(text: &str, target: &str) -> Option<Vec<String>> {
    let mut lines = text.lines().map(str::trim);
    lines.find(|l| *l == format!("[target.{target}]"))?;
    let mut body = String::new();
    for line in lines.by_ref() {
        // A line of the list does not begin with a bracket: the next table does.
        if line.starts_with('[') {
            break;
        }
        body.push_str(line);
        body.push('\n');
    }
    let at = body.find("rustflags")?;
    let rest = body[at..].split_once('[')?.1;
    let mut flags = Vec::new();
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            ']' => return Some(flags),
            '"' => {
                let mut flag = String::new();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => flag.push(chars.next()?),
                        c => flag.push(c),
                    }
                }
                flags.push(flag);
            }
            ',' | ' ' | '\n' => {}
            _ => return None,
        }
    }
}

/// The value of `key` in `[profile.release]` of `text`, as written.
fn profile_of(text: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[profile.release]";
        } else if inside {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == key {
                    return Some(v.split('#').next()?.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// Whether `text`, a cargo configuration file that is not the repository's own for `tls/`, holds nothing but what cannot change
/// what `tls` is built from or with: the lines are read in a form of their own, so narrow that nothing else can be
/// in it: tables named below, keys of one bare word, values of one line (a string, a number, a boolean, or a list on one line). A
/// file that is any other way (a dotted or a quoted key, an inline table, a list over several lines, `include`, `[env]`,
/// `[patch]`, `[source]`, `paths`, `[unstable]`, `[profile.release]`, a `[build]` key beside `jobs`, `target-dir` and `rustc-wrapper` (this build passes its own target folder and an empty wrapper), a `linker`) is refused, and so is
/// what cannot be told with certainty. What it allows is set aside by the environment of the build: `rustflags`, which
/// `CARGO_ENCODED_RUSTFLAGS` goes before.
fn harmless_config(text: &str) -> Result<(), String> {
    let mut table = String::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        let at = |what: &str| format!("line {}: {what}: `{line}`", number + 1);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let (name, after) = rest.split_once(']').ok_or_else(|| at("a table header that is not closed"))?;
            if !(after.trim().is_empty() || after.trim().starts_with('#')) || name.starts_with('[') {
                return Err(at("a table header in a form that is not read"));
            }
            if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) || name.contains("..") || name.is_empty() {
                return Err(at("a table name that is not read"));
            }
            let allowed = matches!(name, "alias" | "term" | "net" | "http" | "cargo-new" | "future-incompat-report" | "build" | "registry" | "registries" | "profile.dev" | "profile.test" | "profile.bench")
                || name.starts_with("registries.")
                || name.strip_prefix("target.").is_some_and(|t| !t.is_empty() && !t.contains('.') && !t.starts_with("cfg"));
            if !allowed {
                return Err(at("a table that may change what is built"));
            }
            table = name.to_string();
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| at("not a key and a value"))?;
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            return Err(at("a key in a form that is not read"));
        }
        if table.is_empty() {
            return Err(at("a key outside every table"));
        }
        if table == "build" && !matches!(key, "jobs" | "target-dir" | "rustc-wrapper") {
            return Err(at("a key of [build] that may change what is built"));
        }
        if table.starts_with("target.") && !matches!(key, "runner" | "rustflags") {
            return Err(at("a key of a target that may change what is built"));
        }
        // The value: one line, its quotes and brackets closed, and a comment after it at most.
        let (mut quoted, mut escaped, mut depth, mut ended) = (false, false, 0i32, false);
        for c in value.trim().chars() {
            if ended && !c.is_whitespace() && c != '#' {
                return Err(at("a value that goes on after its end"));
            }
            if ended && c == '#' {
                break;
            }
            match (quoted, c) {
                (true, _) if escaped => escaped = false,
                (true, '\\') => escaped = true,
                (true, '"') => quoted = false,
                (true, _) => {}
                (false, '"') => quoted = true,
                (false, '[') => depth += 1,
                (false, ']') => depth -= 1,
                (false, '{' | '}' | '\'') => return Err(at("an inline table or a literal string is not read")),
                (false, '#') if depth == 0 => ended = true,
                (false, _) => {}
            }
            if depth < 0 {
                return Err(at("a bracket that is not opened"));
            }
        }
        if quoted || depth != 0 || value.trim().is_empty() {
            return Err(at("a value that does not end on its line"));
        }
    }
    Ok(())
}

/// The cargo configuration files that apply in `tls/`: `.cargo/config.toml` and `.cargo/config` of the folder it is built in and of every
/// folder above it, and of `CARGO_HOME`. `tls/.cargo/config.toml` is the repository's own for this (it names the vendored sources;
/// its flags are compared with `TLS_FLAGS`); every other, whatever folder it is in (a checkout of this repository, a main
/// checkout of a worktree, a folder with a `.git` or without), must be `harmless_config`.
fn check_cargo_config(tls: &std::path::Path) {
    // By its real path: a symlinked folder has the configuration files of the folders it is in, and cargo reads those.
    let real = tls.canonicalize().unwrap_or_else(|e| panic!("cannot find {}: {e}", tls.display()));
    let own = real.join(".cargo").join("config.toml");
    let mut folders: Vec<PathBuf> = real.ancestors().map(|a| a.join(".cargo")).collect();
    if let Some(home) = env::var_os("CARGO_HOME").map(PathBuf::from).or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo"))) {
        folders.push(home);
    }
    for folder in folders {
        for name in ["config.toml", "config"] {
            let path = folder.join(name);
            let Ok(text) = std::fs::read(&path) else { continue };
            println!("cargo:rerun-if-changed={}", path.display());
            if path == own {
                continue;
            }
            let text = String::from_utf8(text).unwrap_or_else(|_| panic!("the cargo configuration {} is not text that can be read", path.display()));
            if let Err(why) = harmless_config(&text) {
                panic!(
                    "the cargo configuration {} may change what the `tls` program is built with ({why}): the build of `tls` reads every \
                     configuration file above it and in CARGO_HOME, and allows only [alias], [term], [net], [http], [registry], [registries], [build] jobs, target-dir and rustc-wrapper, the \
                     runner of a target and the dev, test and bench profiles, each key on one line; take the rest out, or build where it does not apply",
                    path.display()
                );
            }
        }
    }
}

/// Builds the `tls` program (docs/design-tls.md 4, 11) with the compiler `tls/rust-toolchain.toml` names and from the
/// vendored crates, offline: the TLS client's cryptography is not built with whichever compiler built the kernel. Puts it in
/// `out` as `tls`, and fails unless the kernel's features and the program agree about the test authority: the test image's
/// marker is in `full-tls-test` and in no other kernel, a laptop stick and `full` included.
fn build_tls(target: &str, root: &std::path::Path, out: &std::path::Path) {
    let tls = root.join("tls");
    let toolchain = std::fs::read_to_string(tls.join("rust-toolchain.toml")).expect("tls/rust-toolchain.toml");
    let channel = toolchain
        .lines()
        .find_map(|l| l.trim().strip_prefix("channel").and_then(|r| r.split('"').nth(1)))
        .expect("tls/rust-toolchain.toml names no channel")
        .to_string();
    let install = format!(
        "the `tls` program is built with rustc {channel} (tls/rust-toolchain.toml), which this machine does not have; install it with\n    \
         rustup toolchain install {channel} --profile minimal --component clippy --target x86_64-unknown-none --target aarch64-unknown-none --target aarch64-unknown-none-softfloat"
    );
    // The environment: the list above and nothing else, and no download of a compiler in the middle of a build (rustup's
    // auto-install off, so that a machine without the compiler gets the message above and not a wait).
    for name in TLS_ENV {
        println!("cargo:rerun-if-env-changed={name}");
    }
    check_cargo_config(&tls);
    // The flags and the profile of the program, as written in the repository's own files, are the ones given to cargo.
    let own_config = std::fs::read_to_string(tls.join(".cargo").join("config.toml")).expect("tls/.cargo/config.toml");
    assert_eq!(
        flags_of(&own_config, target).as_deref(),
        Some(&TLS_FLAGS.map(String::from)[..]),
        "tls/.cargo/config.toml and kernel/build.rs (TLS_FLAGS) say different flags for {target}"
    );
    let manifest = std::fs::read_to_string(tls.join("Cargo.toml")).expect("tls/Cargo.toml");
    for (_, key, value) in TLS_PROFILE {
        assert_eq!(profile_of(&manifest, key).as_deref(), Some(value), "tls/Cargo.toml and kernel/build.rs (TLS_PROFILE) say different `{key}` for the release profile");
    }
    // The compiler of `tls/rust-toolchain.toml`, by its path, as rustup says it from `tls/`; `cargo` is rustup's too, and picks the same.
    let rustc = Command::new("rustup")
        .args(["which", "rustc"])
        .current_dir(&tls)
        .env_clear()
        .env("RUSTUP_AUTO_INSTALL", "0")
        .envs(TLS_ENV.iter().filter_map(|n| env::var_os(n).map(|v| (*n, v))))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "rustc".to_string());
    let cargo = || {
        let mut c = Command::new("cargo");
        c.current_dir(&tls).env_clear().env("RUSTUP_AUTO_INSTALL", "0");
        for name in TLS_ENV {
            if let Some(value) = env::var_os(name) {
                c.env(name, value);
            }
        }
        // Over what any file says (cargo reads these first): the compiler, no wrapper of it, the flags, the release profile.
        // (Not `RUSTC_WORKSPACE_WRAPPER`, even empty: it gives the crates of the workspace another `-C metadata`, and so another file. No file
        // can set it but `[build] rustc-workspace-wrapper`, which `harmless_config` refuses.)
        c.env("RUSTC", &rustc).env("RUSTC_WRAPPER", "");
        c.env("CARGO_ENCODED_RUSTFLAGS", TLS_FLAGS.join("\x1f"));
        for (name, _, value) in TLS_PROFILE {
            c.env(name, value);
        }
        c
    };
    // Exactly the compiler of the file: `1.97.1 (` and not `1.97.10`, for cargo and for rustc, as rustup picks them in `tls/`.
    for tool in ["cargo", rustc.as_str()] {
        let said = Command::new(tool)
            .arg("--version")
            .current_dir(&tls)
            .env_clear()
            .env("RUSTUP_AUTO_INSTALL", "0")
            .envs(TLS_ENV.iter().filter_map(|n| env::var_os(n).map(|v| (*n, v))))
            .output();
        let said = said.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).to_string());
        assert!(said.as_deref().is_some_and(|v| v.starts_with(&format!("{} {channel} (", if tool == "cargo" { "cargo" } else { "rustc" }))), "{install}\n({tool} said: {said:?})");
    }
    let test_image = cfg!(feature = "full-tls-test");
    // `tls` and `time` are built the same way, from the one workspace; `time` is the shell's helper for network time.
    for (package, name, marker_text) in [("nacre-tls-program", "tls", TLS_TEST_MARKER), ("nacre-time-program", "time", TIME_TEST_MARKER)] {
        // One folder for each, so that the test image and the other never take turns in one.
        let dir = if test_image { format!("{name}-program-test") } else { format!("{name}-program") };
        let mut command = cargo();
        // `cargo rustc`: the linker script of the system's programs goes to the one program's link, and nothing else changes.
        command
            .args(["rustc", "--release", "--locked", "--offline", "--package", package, "--bin", name, "--target", target, "--target-dir"])
            .arg(root.join("target").join(&dir));
        if test_image {
            command.args(["--features", "test-image"]);
        }
        command.arg("--").arg(format!("-Clink-arg=-T{}", root.join("user").join("user.ld").display()));
        let status = command.status().unwrap_or_else(|_| panic!("could not run cargo for the {name} program"));
        assert!(status.success(), "building the {name} program failed (rustc {channel}, target {target}; what cargo said is above; a missing target is installed with `rustup target add {target} --toolchain {channel}`)");
        let built = root.join("target").join(&dir).join(target).join("release").join(name);
        check_loads(&built, if target.starts_with("aarch64") { "aarch64" } else { "x86_64" });
        let bytes = std::fs::read(&built).unwrap_or_else(|_| panic!("missing {name} program"));
        let marks = bytes.windows(marker_text.len()).filter(|at| *at == marker_text.as_bytes()).count();
        // The certificate of the test authority, by its bytes: a kernel that holds it trusts it.
        let root_der = std::fs::read(tls.join("program").join("test-root.der")).expect("tls/program/test-root.der");
        let roots = bytes.windows(root_der.len()).filter(|at| *at == root_der.as_slice()).count();
        let agrees = if test_image { marks > 0 && roots == 1 } else { marks == 0 && roots == 0 };
        assert!(
            agrees,
            "the {name} program and the kernel disagree about the test authority: the test image's marker is in the program {marks} times and the \
             test authority's certificate {roots} times, and this kernel {} a test image (full-tls-test)",
            if test_image { "is" } else { "is not" }
        );
        std::fs::copy(&built, out.join(name)).unwrap_or_else(|_| panic!("could not copy the {name} program"));
    }
    // What the program is made of: `tls/` and the repository's crates it names by path (`tls/Cargo.toml`).
    for name in ["rt", "abi", "loader", "net", "ring", "sha256", "tlswire", "timerule"] {
        println!("cargo:rerun-if-changed={}", root.join(name).display());
    }
    println!("cargo:rerun-if-changed={}", root.join("user").join("user.ld").display());
    println!("cargo:rerun-if-changed={}", tls.join("program").display());
    for part in ["nacre-tls", "nacre-tls-provider", "nacre-nts", "time", "vectors", ".cargo", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml"] {
        println!("cargo:rerun-if-changed={}", tls.join(part).display());
    }
    println!("cargo:rerun-if-changed={}", root.join("third_party").display());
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
    // Outside C is never in a kernel image (docs/design-posix.md 9): every
    // program that is built in passes here.
    assert!(!bytes.windows(15).any(|at| at == b"NACRE-C-PROGRAM"), "{name} is a C program");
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
/// sends `WRITE` to a stick in a `usb-write` or `full-save` kernel and in no
/// other.
fn check_what_writes(built: &std::path::Path, zero: bool, write: bool, writes_sticks: bool, pearl: bool) {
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
    assert_eq!(sends, writes_sticks, "usbdisk can write a stick in a kernel that does not ask for it, or cannot in one that does");
    // The Pearl write build's mark is in `usbdisk` exactly once in `full-pearl` and in no other kernel, beside the code that uses the right.
    let marks = held("usbdisk", "nacre-pearl: writes inside an existing pool only;");
    assert_eq!(marks, usize::from(pearl), "usbdisk holds the Pearl write mark in a kernel that does not ask for it, or not exactly once in one that does");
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
