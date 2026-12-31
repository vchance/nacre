#!/usr/bin/env python3
"""The sysroot that C programs and shared libraries are built against
(docs/design-shared-libraries.md, stage 2): `libc.so.1`, `libm.so.1`, the
start code, the headers, and `nacre-clang`, the compiler to give a
`configure` as CC.

    NACRE_CLANG=clang scripts/posix-sysroot.py DIRECTORY

It makes DIRECTORY/{bin,include,lib} and prints CC, AR and RANLIB as a
`configure` takes them. x86-64 only so far.
"""

import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
POSIX = os.path.join(ROOT, "posix")
PICOLIBC = os.path.join(POSIX, "third_party", "picolibc")
TARGET = "x86_64-unknown-none-elf"
RUST_TARGET = "x86_64-unknown-none"


def run(*args, **more):
    subprocess.run(list(args), check=True, **more)


def lld():
    """The linker of the Rust toolchain, which every build here has."""
    said = lambda *args: subprocess.run(["rustc", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout
    host = next(line.split()[1] for line in said("-vV").splitlines() if line.startswith("host:"))
    return os.path.join(said("--print", "sysroot").strip(), "lib", "rustlib", host, "bin", "gcc-ld", "ld.lld")


def sources():
    """The C of the library: (file, ours, of libm)."""
    with open(os.path.join(POSIX, "sources.txt")) as f:
        listed = [line.strip() for line in f if line.strip() and not line.startswith("#")]
    found = [(os.path.join(POSIX, "c", name), True, False) for name in ("string.c", "process.c", "shared.c")]
    for line in listed:
        if line.startswith("picolibc/") and "/machine/aarch64/" not in line:
            # What `printf` asks of a number is the C library's, so that it
            # needs no other.
            math = line.startswith("picolibc/libm/") and os.path.basename(line) not in ("s_fpclassify.c", "s_isnan.c")
            found.append((os.path.join(POSIX, "third_party", line), False, math))
    return found


def compile_c(clang, source, out, extra):
    include = [os.path.join(PICOLIBC, "libc", folder)
               for folder in ("stdio", "stdlib", "string", "ctype", "locale", "time")]
    run(clang, f"--target={TARGET}", "-ffreestanding", "-nostdlibinc", "-fPIC", "-O2", "-fno-stack-protector",
        "-fno-asynchronous-unwind-tables", "-ffunction-sections", "-fdata-sections", "-w", "-D_LIBC", *extra,
        "-I", os.path.join(POSIX, "c"), "-isystem", os.path.join(PICOLIBC, "libc", "include"),
        "-I", os.path.dirname(source), "-I", os.path.join(PICOLIBC, "libm", "common"),
        *[flag for folder in include for flag in ("-I", folder)], "-c", source, "-o", out)


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    clang = os.environ.get("NACRE_CLANG") or sys.exit("NACRE_CLANG names the clang: see scripts/posix-toolchain.py")
    out = os.path.abspath(sys.argv[1])
    bin_dir, include, lib, objects = (os.path.join(out, name) for name in ("bin", "include", "lib", "obj"))
    for folder in (bin_dir, include, lib, objects):
        shutil.rmtree(folder, ignore_errors=True)
        os.makedirs(folder)

    libc_objects, libm_objects = [], []
    for number, (source, ours, math) in enumerate(sources()):
        made = os.path.join(objects, f"{number}-{os.path.basename(source)}.o")
        compile_c(clang, source, made, ["-fno-builtin"] if ours else [])
        (libm_objects if math else libc_objects).append(made)

    target_dir = os.path.join(ROOT, "target", "posix-sysroot")
    env = dict(os.environ)
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    # So that the library, and with it its hash, is the same from any checkout.
    env["CARGO_ENCODED_RUSTFLAGS"] = f"--remap-path-prefix={ROOT}=nacre"
    run("cargo", "rustc", "--locked", "-q", "--release", "-p", "nacre-libc", "--features", "shared", "--target", RUST_TARGET,
        "--target-dir", target_dir, "--crate-type", "staticlib", cwd=POSIX, env=env)
    rust = os.path.join(target_dir, RUST_TARGET, "release", "libnacre_libc.a")

    linker = lld()
    shared = ["-shared", "-z", "now", "-z", "relro", "-z", "text", "-z", "noexecstack", "-z", "separate-code",
              "--hash-style=sysv", "--gc-sections", "--build-id=none"]
    # The mathematics first: the Rust archive has `pow` and its like by the
    # same names, taking their numbers in other registers. Its `errno` is the
    # C library's, which it needs; the C library calls nothing of it.
    libm = os.path.join(lib, "libm.so.1")
    libc = os.path.join(lib, "libc.so.1")
    # The C library exports C's names, and none of Rust's.
    hidden = os.path.join(objects, "libc.ver")
    with open(hidden, "w") as f:
        f.write("{ local: _R*; _ZN*; rust_*; __rust*; nacre_guarded_*; };\n")
    run(linker, *shared, "-soname", "libc.so.1", "--version-script", hidden, "-T", os.path.join(POSIX, "c", "libc-so.ld"),
        "--whole-archive", *libc_objects, "--no-whole-archive", rust, "-o", libc)
    run(linker, *shared, "-soname", "libm.so.1", *libm_objects, libc, "-o", libm)
    os.symlink("libc.so.1", os.path.join(lib, "libc.so"))
    os.symlink("libm.so.1", os.path.join(lib, "libm.so"))

    compile_c(clang, os.path.join(POSIX, "c", "crt1.c"), os.path.join(lib, "crt1.o"), [])
    shutil.copy(os.path.join(POSIX, "c", "program.ld"), lib)
    shutil.copytree(os.path.join(PICOLIBC, "libc", "include"), include, dirs_exist_ok=True)
    for name in os.listdir(os.path.join(POSIX, "c")):
        if name.endswith(".h"):
            shutil.copy(os.path.join(POSIX, "c", name), include)

    for name in ("nacre-clang", "nacre-ar"):
        with open(os.path.join(POSIX, "tools", name)) as f:
            text = f.read().replace("@CLANG@", os.path.abspath(shutil.which(clang) or clang)).replace("@LLD@", linker)
        path = os.path.join(bin_dir, name)
        with open(path, "w") as f:
            f.write(text)
        os.chmod(path, 0o755)

    print(f"CC={os.path.join(bin_dir, 'nacre-clang')}")
    print(f"AR={os.path.join(bin_dir, 'nacre-ar')}")
    print("RANLIB=true")


if __name__ == "__main__":
    main()
