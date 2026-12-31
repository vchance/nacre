#!/usr/bin/env python3
"""`std` for Nacre (docs/plan-rust-std.md, S0).

The library source is the `rust-src` component of the release that
rust-std/rust-toolchain.toml names. It is checked against a digest of the whole
tree, copied to target/rust-std/library, edited in the places below (each found
exactly once, or nothing is built) and given the files of rust-std/sys/. No
library source is in the repository.

  rust-std.py prepare          make the copy
  rust-std.py build [DIR ...]  make the copy and build the program in DIR
                               (rust-std/hello; further words go to cargo);
                               prints the program's path
  rust-std.py verify           each outside crate of that build is the archive
                               crates.io has, by the library's lock file
  rust-std.py digest           the digest of rust-src's library/ (to raise the pin)
"""

import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HOME = os.path.join(ROOT, "rust-std")
OUT = os.path.join(ROOT, "target", "rust-std")
COPY = os.path.join(OUT, "library")
# The file's name is the target's, as build scripts read it: `target-lexicon`, which Cranelift and Wasmtime use,
# refuses an unknown system (`x86_64-unknown-nacre`) and takes an unknown vendor. `target_os` is "nacre" either way.
TARGET = os.path.join(HOME, "x86_64-nacre-none.json")
# The digest of the pinned release's library/, and the outside crates its
# build compiles: name, version, licence (their checksums are in the library's
# Cargo.lock, which the digest covers).
DIGEST = os.path.join(HOME, "library.sha256")
CRATES = os.path.join(HOME, "crates.txt")

NACRE = 'target_os = "nacre"'


def arm(module, use="pub use"):
    return f'    {NACRE} => {{\n        mod nacre;\n        {use} nacre::*;\n    }}\n'


def fallback(use="pub use"):
    return f'    _ => {{\n        mod unsupported;\n        {use} unsupported::*;'


# (file below library/std, what is there exactly once, what replaces it)
EDITS = [
    ("build.rs", '|| target_os == "vexos"\n', '|| target_os == "vexos"\n        || target_os == "nacre"\n'),
    # Filled in below: its selector re-exports with `self::`.
    None,
    ("src/sys/alloc/mod.rs", '        use zkvm as imp;\n    }\n',
     f'        use zkvm as imp;\n    }}\n    {NACRE} => {{\n        mod nacre;\n        use nacre as imp;\n    }}\n'),
    ("src/sys/stdio/mod.rs", fallback(), arm("stdio") + fallback()),
    ("src/sys/args/mod.rs", fallback(), arm("args") + fallback()),
    ("src/sys/args/mod.rs", '    target_os = "xous",\n))]\nmod common;', f'    target_os = "xous",\n    {NACRE},\n))]\nmod common;'),
    ("src/sys/exit.rs", '        target_os = "xous" => crate::os::xous::ffi::exit(code as u32),\n',
     f'        target_os = "xous" => crate::os::xous::ffi::exit(code as u32),\n        {NACRE} => crate::sys::pal::sys::exit(code),\n'),
    # No random source: `HashMap`'s keys from addresses, and `fill_bytes` panics.
    ("src/sys/random/mod.rs", '        target_os = "l4re",\n    ) => {', f'        target_os = "l4re",\n        {NACRE},\n    ) => {{'),
    ("src/sys/random/mod.rs", '\n    target_os = "l4re",\n)))]', f'\n    target_os = "l4re",\n    {NACRE},\n)))]'),
    ("src/sys/io/error/mod.rs", 'any(target_os = "vexos", ', f'any({NACRE}, target_os = "vexos", '),
    # One thread, so thread locals are statics.
    ("src/sys/thread_local/mod.rs", '        target_os = "vexos",\n    ) => {\n        mod no_threads;',
     f'        target_os = "vexos",\n        {NACRE},\n    ) => {{\n        mod no_threads;'),
    ("src/sys/thread_local/mod.rs", '            target_os = "vexos",\n        ) => {\n            pub(crate) fn enable() {',
     f'            target_os = "vexos",\n            {NACRE},\n        ) => {{\n            pub(crate) fn enable() {{'),
    ("src/sys/env_consts.rs", '#[cfg(target_os = "zkvm")]\npub mod os {',
     f'#[cfg({NACRE})]\npub mod os {{\n' + "".join(
         f'    pub const {name}: &str = "{value}";\n' for name, value in (
             ("FAMILY", ""), ("OS", "nacre"), ("DLL_PREFIX", "lib"), ("DLL_SUFFIX", ".so"), ("DLL_EXTENSION", "so"),
             ("EXE_SUFFIX", ""), ("EXE_EXTENSION", "")))
     + '}\n\n#[cfg(target_os = "zkvm")]\npub mod os {'),
    # One thread, though the target has atomics: `std`'s single-threaded
    # pieces refuse that unless excused, as VEXos is. Threads are S1.
    *((f"src/sys/{name}/no_threads.rs", 'not(target_os = "vexos"),', f'not(any(target_os = "vexos", {NACRE})),')
      for name in ("sync/condvar", "sync/mutex", "sync/once", "sync/rwlock", "thread_local")),
]
_PAL = "    _ => {\n        mod unsupported;\n        pub use self::unsupported::*;"
EDITS[1] = ("src/sys/pal/mod.rs", _PAL,
            f"    {NACRE} => {{\n        mod nacre;\n        pub use self::nacre::*;\n    }}\n" + _PAL)

# (from the repository, to below library/std/src/sys)
FILES = [
    ("rust-std/sys/pal.rs", "pal/nacre/mod.rs"),
    ("rust-std/sys/sys.rs", "pal/nacre/sys.rs"),
    ("abi/src/lib.rs", "pal/nacre/abi.rs"),
    ("start/src/lib.rs", "pal/nacre/start.rs"),
    ("rt/src/blocks.rs", "pal/nacre/blocks.rs"),
    ("rust-std/sys/alloc.rs", "alloc/nacre.rs"),
    ("rust-std/sys/stdio.rs", "stdio/nacre.rs"),
    ("rust-std/sys/args.rs", "args/nacre.rs"),
]


def environment():
    env = dict(os.environ)
    # What would choose another compiler or other flags than the pinned ones.
    for name in ("RUSTUP_TOOLCHAIN", "RUSTC", "RUSTDOC", "RUSTFLAGS", "CARGO", "CARGO_ENCODED_RUSTFLAGS",
                 "RUSTC_WRAPPER", "CARGO_TARGET_DIR", "NACRE_TEST_OLD_ABI"):
        env.pop(name, None)
    return env


def rust_src():
    """rust-src's library/ of the pinned release, installed if it is not."""
    env = environment()
    subprocess.run(["rustup", "toolchain", "install"], cwd=HOME, env=env, check=True, stdout=sys.stderr)
    sysroot = subprocess.run(["rustc", "--print", "sysroot"], cwd=HOME, env=env, check=True,
                             capture_output=True, text=True).stdout.strip()
    library = os.path.join(sysroot, "lib", "rustlib", "src", "rust", "library")
    if not os.path.isfile(os.path.join(library, "Cargo.lock")):
        raise SystemExit(f"no rust-src at {library}")
    return library


def digest(tree):
    """One SHA-256 over every file of `tree`: its path and its SHA-256."""
    lines = []
    for folder, folders, files in os.walk(tree):
        for name in files + [f for f in folders if os.path.islink(os.path.join(folder, f))]:
            path = os.path.join(folder, name)
            if os.path.islink(path):
                raise SystemExit(f"rust-src has a link, which is not expected: {path}")
            with open(path, "rb") as f:
                lines.append(f"{hashlib.sha256(f.read()).hexdigest()}  {os.path.relpath(path, tree)}\n")
    lines.sort(key=lambda line: line.split("  ", 1)[1])
    return hashlib.sha256("".join(lines).encode()).hexdigest()


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def prepare():
    source = rust_src()
    want, have = read(DIGEST).split()[0], digest(source)
    if want != have:
        raise SystemExit(f"rust-src's library is not the pinned one: digest {have}, pinned {want}")
    shutil.rmtree(COPY, ignore_errors=True)
    shutil.copytree(source, COPY)
    std = os.path.join(COPY, "std")
    for name, old, new in EDITS:
        path = os.path.join(std, name)
        text = read(path)
        if text.count(old) != 1:
            raise SystemExit(f"std/{name}: expected once, found {text.count(old)} times: {old!r}")
        write(path, text.replace(old, new))
    sys_dir = os.path.join(std, "src", "sys")
    for name, to in FILES:
        # A crate's own `no_std` has no place in a module of `std`.
        write(os.path.join(sys_dir, to), re.sub(r"(?m)^#!\[no_std\]\n", "", read(os.path.join(ROOT, name))))
    place = read(os.path.join(ROOT, "loader", "src", "place.rs"))
    consts = [re.search(rf"(?m)^(?:pub )?const {name}: [^\n]*;$", place) for name in ("BLOCK", "MAGIC")]
    if not all(consts):
        raise SystemExit("loader/src/place.rs: BLOCK or MAGIC is not where it was")
    write(os.path.join(sys_dir, "pal", "nacre", "consts.rs"),
          "//! From `loader/src/place.rs`.\n" + "".join(f"pub {c[0].removeprefix('pub ')}\n" for c in consts))


def build(program, more=()):
    """Builds `program` for the target; its path, and the packages compiled."""
    prepare()
    env = environment()
    # The flags of the other programs that are files (scripts/test-matrix.py,
    # POSIX_PIE), and their link script.
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join((
        "-Crelocation-model=pic", "-Clink-arg=-pie", "-Clink-arg=--no-dynamic-linker",
        "-Clink-arg=--apply-dynamic-relocs", "-Clink-arg=-T" + os.path.join(ROOT, "user", "user.ld")))
    # A stable release asked for the two things a custom `std` needs.
    env["RUSTC_BOOTSTRAP"] = "1"
    env["__CARGO_TESTS_ONLY_SRC_ROOT"] = COPY
    target_dir = os.path.join(OUT, "build", os.path.basename(program))
    command = ["cargo", "build", "--release", "--locked", "--target", TARGET, "-Zjson-target-spec",
               "-Zbuild-std=std,panic_abort", "-Zbuild-std-features=compiler-builtins-mem",
               "--target-dir", target_dir, "--message-format=json-render-diagnostics", *more]
    done = subprocess.run(command, cwd=program, env=env, stdout=subprocess.PIPE, text=True)
    if done.returncode:
        raise SystemExit(f"cargo build of {program} failed")
    packages, made = {}, None
    for line in done.stdout.splitlines():
        said = json.loads(line)
        if said.get("reason") != "compiler-artifact":
            continue
        packages[said["package_id"]] = os.path.dirname(said["manifest_path"])
        made = said.get("executable") or made
    return made, packages


def outside(packages):
    """{(name, version): folder} of the compiled packages that are from
    crates.io."""
    found = {}
    for package, folder in packages.items():
        if package.startswith("registry+"):
            name, version = package.rsplit("#", 1)[1].rsplit("@", 1)
            found[name, version] = folder
    return found


def licence(folder):
    said = re.search(r'(?m)^license = "([^"]*)"', read(os.path.join(folder, "Cargo.toml")))
    return said[1] if said else "none said"


def check_crates(packages):
    have = [f"{name} {version} {licence(folder)}" for (name, version), folder in sorted(outside(packages).items())]
    want = [line for line in read(CRATES).splitlines() if line and not line.startswith("#")]
    if have != want:
        raise SystemExit("the outside crates of the build are not those of rust-std/crates.txt:\n" + "\n".join(have))


def checksums():
    text = read(os.path.join(COPY, "Cargo.lock"))
    return {(name, version): sum_ for name, version, sum_ in re.findall(
        r'(?m)^name = "([^"]+)"\nversion = "([^"]+)"\nsource = "[^"]+"\nchecksum = "([0-9a-f]{64})"$', text)}


def verify():
    """Downloads each outside crate and holds what was compiled to it."""
    _, packages = build(os.path.join(HOME, "hello"))
    check_crates(packages)
    pinned = checksums()
    for (name, version), folder in sorted(outside(packages).items()):
        url = f"https://static.crates.io/crates/{name}/{name}-{version}.crate"
        request = urllib.request.Request(url, headers={"User-Agent": "crate-verify"})
        with urllib.request.urlopen(request, timeout=60) as answer:
            data = answer.read()
        have = hashlib.sha256(data).hexdigest()
        if have != pinned[name, version]:
            raise SystemExit(f"{name} {version}: crates.io's archive is {have}, the lock says {pinned[name, version]}")
        different, count = [], 0
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
            for member in archive:
                if not member.isfile():
                    continue
                relative = member.name.split("/", 1)[1]
                path = os.path.join(folder, relative)
                count += 1
                if not os.path.isfile(path):
                    different.append(f"{relative} is missing")
                    continue
                with open(path, "rb") as f:
                    if f.read() != archive.extractfile(member).read():
                        different.append(f"{relative} differs")
        print(f"{name} {version}: {licence(folder)}; archive {have}; {count} files, "
              f"{len(different)} unlike the archive's: {', '.join(different[:8])}")
        print(f"  compiled from {folder}")


def main():
    what = sys.argv[1] if len(sys.argv) > 1 else ""
    if what == "digest":
        print(digest(rust_src()))
    elif what == "prepare":
        prepare()
    elif what == "build":
        program = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else os.path.join(HOME, "hello")
        made, packages = build(program, sys.argv[3:])
        if program == os.path.join(HOME, "hello"):
            check_crates(packages)
        print(made)
    elif what == "verify":
        verify()
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main()
