#!/usr/bin/env python3
"""The sysroot of C programs and libraries, and zlib built against it from its
own `configure` and `make`, unchanged (docs/design-shared-libraries.md, stage
2): what the `x86-full-lib-needed` line boots.

    NACRE_CLANG=clang scripts/lib-needed.py [DIRECTORY]

zlib is outside C that is not in this tree: its release is downloaded from its
own project, checked by its SHA-256, and built in DIRECTORY (target/lib-needed
unless said). Prints what the kernel's build takes: the hashes of the shipped
libraries.
"""

import hashlib
import os
import shutil
import subprocess
import sys
import tarfile
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ZLIB = "zlib-1.4"
ZLIB_URL = "https://github.com/madler/zlib/releases/download/v1.4/zlib-1.4.tar.gz"
ZLIB_SHA256 = "02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584"
# What the line puts on its disk: the path there, and where it is built.
FILES = {
    "bin/example": os.path.join(ZLIB, "examplesh"),
    "bin/minigzip": os.path.join(ZLIB, "minigzipsh"),
    "lib/libz.so.1.4": os.path.join(ZLIB, "libz.so.1.4"),
    "lib/libc.so.1": os.path.join("sysroot", "lib", "libc.so.1"),
    "lib/libm.so.1": os.path.join("sysroot", "lib", "libm.so.1"),
}
# The variables the kernel's build reads.
HASHES = {"NACRE_LIBC_SHA256": "lib/libc.so.1", "NACRE_LIBM_SHA256": "lib/libm.so.1"}


def digest(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def fetch(out):
    """zlib's release, whose content is checked whether it was there or not."""
    path = os.path.join(out, ZLIB + ".tar.gz")
    if not os.path.exists(path):
        with urllib.request.urlopen(ZLIB_URL, timeout=60) as answer, open(path + ".part", "wb") as f:
            f.write(answer.read(16 << 20))
        os.replace(path + ".part", path)
    if digest(path) != ZLIB_SHA256:
        raise SystemExit(f"{path}: not the {ZLIB} this tree names")
    return path


def build(out):
    """Everything, anew, in `out`."""
    os.makedirs(out, exist_ok=True)
    archive = fetch(out)
    sysroot = os.path.join(out, "sysroot")
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "posix-sysroot.py"), sysroot], check=True,
                   stdout=subprocess.DEVNULL)
    source = os.path.join(out, ZLIB)
    shutil.rmtree(source, ignore_errors=True)
    with tarfile.open(archive) as tar:
        tar.extractall(out, filter="data")
    # As a person who cross-compiles would: CC, AR, RANLIB and the system's
    # name. Nothing of zlib's is changed.
    env = dict(os.environ, CHOST="x86_64-nacre", CC=os.path.join(sysroot, "bin", "nacre-clang"),
               AR=os.path.join(sysroot, "bin", "nacre-ar"), RANLIB="true")
    for command in (["./configure"], ["make"]):
        said = subprocess.run(command, cwd=source, env=env, capture_output=True, text=True)
        if said.returncode:
            raise SystemExit(f"zlib: {command[0]} failed:\n{said.stdout}{said.stderr}")
    for name in FILES.values():
        if not os.path.isfile(os.path.join(out, name)):
            raise SystemExit(f"zlib: no {name} was made")


def hashes(out):
    return {name: digest(os.path.join(out, FILES[path])) for name, path in HASHES.items()}


def main():
    if len(sys.argv) > 2:
        raise SystemExit(__doc__)
    out = os.path.abspath(sys.argv[1] if len(sys.argv) == 2 else os.path.join(ROOT, "target", "lib-needed"))
    build(out)
    # The join, as the shell makes it, of what was built.
    for program, libraries in (("bin/example", ["libz.so.1.4", "libc.so.1"]),
                               ("bin/minigzip", ["libz.so.1.4", "libc.so.1", "libm.so.1"])):
        names = [program, *("lib/" + name for name in libraries)]
        env = dict(os.environ, NACRE_LIB_FILES=":".join(os.path.join(out, FILES[name]) for name in names))
        subprocess.run(["cargo", "test", "--locked", "-q", "-p", "nacre-linker", "--test", "real"], cwd=ROOT,
                       env=env, check=True, stdout=sys.stderr)
    for name, value in hashes(out).items():
        print(f"{name}={value}")


if __name__ == "__main__":
    main()
