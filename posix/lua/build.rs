//! Compiles the C of a program with the pinned `clang` and hands the linker
//! the objects, as an archive's members are: taken if something needs them.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let posix = manifest.parent().unwrap().to_owned();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    println!("cargo:rerun-if-env-changed=NACRE_CLANG");
    // Clippy checks the Rust and links nothing: no C, and no compiler for it.
    println!("cargo:rerun-if-env-changed=RUSTC_WORKSPACE_WRAPPER");
    if std::env::var("RUSTC_WORKSPACE_WRAPPER").is_ok_and(|wrapper| wrapper.contains("clippy")) {
        return;
    }
    for path in ["c", "third_party", "sources.txt"] {
        println!("cargo:rerun-if-changed={}", posix.join(path).display());
    }
    let clang = std::env::var("NACRE_CLANG")
        .expect("NACRE_CLANG names the pinned clang: see scripts/posix-toolchain.py and docs/design-posix.md");
    let third = posix.join("third_party");
    let list = std::fs::read_to_string(posix.join("sources.txt")).expect("the list of C sources");

    // `ours`: our own C, built so that no loop of it becomes a call to itself.
    let mut sources: Vec<(PathBuf, bool)> = ["string.c", "process.c", "files.c"].iter().map(|f| (posix.join("c").join(f), true)).collect();
    let other = if arch == "x86_64" { "/machine/aarch64/" } else { "/machine/x86/" };
    for line in list.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        // AArch64 has its own `strnlen`, and with every object taken there
        // may not be two.
        let replaced = arch == "aarch64" && line == "picolibc/libc/string/strnlen.c";
        if !line.contains(other) && !replaced {
            sources.push((third.join(line), false));
        }
    }

    let picolibc = third.join("picolibc");
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    let objects: Vec<PathBuf> = (0..sources.len()).map(|i| out.join(format!("c{i}.o"))).collect();
    let jobs = std::env::var("NUM_JOBS").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((source, ours)) = sources.get(i) else { break };
                    let mut compile = Command::new(&clang);
                    compile
                        .arg(format!("--target={arch}-unknown-none-elf"))
                        .args(["-ffreestanding", "-nostdlibinc", "-fPIE", "-O2", "-fno-stack-protector"])
                        .args(["-fno-asynchronous-unwind-tables", "-ffunction-sections", "-fdata-sections", "-w"])
                        .arg("-I")
                        .arg(posix.join("c"))
                        .arg("-isystem")
                        .arg(picolibc.join("libc/include"));
                    if source.starts_with(third.join("lua")) {
                        compile.args(["-DLUA_COMPAT_5_3", "-DLUA_USE_DLOPEN"]).arg("-I").arg(third.join("lua/src"));
                    } else {
                        compile.arg("-D_LIBC");
                        let beside = source.parent().unwrap_or(Path::new("."));
                        compile.arg("-I").arg(beside);
                        for folder in ["libc/stdio", "libm/common", "libc/stdlib", "libc/string", "libc/ctype", "libc/locale", "libc/time"] {
                            compile.arg("-I").arg(picolibc.join(folder));
                        }
                    }
                    if *ours {
                        compile.arg("-fno-builtin");
                    }
                    compile.arg("-c").arg(source).arg("-o").arg(&objects[i]);
                    let done = compile.output().expect("could not run NACRE_CLANG");
                    if !done.status.success() {
                        failed.lock().unwrap().push(format!("{}: {}", source.display(), String::from_utf8_lossy(&done.stderr)));
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "{} C sources did not compile:\n{}", failed.len(), failed.join("\n"));

    println!("cargo:rustc-link-arg-bins=-T{}", posix.join("c/user-c.ld").display());
    println!("cargo:rustc-link-arg-bins=--gc-sections");
    println!("cargo:rustc-link-arg-bins=-Map={}", out.join("link.map").display());
    // Who defines and who refers to each name, at the end of that map: scripts/posix-float.py reads it.
    println!("cargo:rustc-link-arg-bins=--cref");
    // It lends its names to the libraries it is handed
    // (docs/design-shared-libraries.md, stage 1): every one is in its table of
    // dynamic symbols, and all of the C library is in it, whether or not Lua
    // calls it.
    println!("cargo:rustc-link-arg-bins=--export-dynamic");
    // As a library of the program's own, which the linker is given before the
    // standard library's: the Rust target is soft-float, and its
    // `compiler_builtins` has `pow`, `floor` and their like by the same names,
    // taking their numbers in other registers. The C's own are to be found
    // first. scripts/posix-float.py checks that they were.
    archive(&out.join("libnacre-c.a"), &objects);
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static:+whole-archive,-bundle=nacre-c");
}

/// Writes `objects` as an `ar` archive, without an index: the linker reads the
/// members' own symbols, and nothing has to be installed to make it.
fn archive(path: &Path, objects: &[PathBuf]) {
    let mut archive = b"!<arch>\n".to_vec();
    for (i, object) in objects.iter().enumerate() {
        let data = std::fs::read(object).expect("an object just compiled");
        // Name, time, owner, group, mode, size.
        let header = format!("{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", format!("c{i}.o/"), 0, 0, 0, 644, data.len());
        archive.extend_from_slice(header.as_bytes());
        archive.extend_from_slice(&data);
        if data.len() % 2 == 1 {
            archive.push(b'\n');
        }
    }
    std::fs::write(path, archive).expect("the archive of the C objects");
}
