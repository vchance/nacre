#!/usr/bin/env python3
"""The C compiler the POSIX layer is built with on a runner: Ubuntu 26.04's
clang 22 packages, each by the SHA-256 the archive's signed index gave for it.
The release pocket they are in does not change after the release.

    scripts/posix-toolchain.py DIRECTORY

Downloads into DIRECTORY those that are not there (a runner's cache holds
them), checks each, cached or not, unpacks them there without
installing, and prints what a build sets: NACRE_CLANG and LD_LIBRARY_PATH.
Linux on x86-64 only; elsewhere set NACRE_CLANG to a clang of your own.
"""

import hashlib
import os
import subprocess
import sys
import urllib.request

ARCHIVE = "http://archive.ubuntu.com/ubuntu/pool/universe/"
PACKAGES = (
    ("l/llvm-toolchain-22/clang-22_22.1.2-1ubuntu1_amd64.deb",
     "88e7c3b717fa0573773316d41df8a81487bc1c4be79173a35a73abd352cbd8b3"),
    ("l/llvm-toolchain-22/libclang-common-22-dev_22.1.2-1ubuntu1_amd64.deb",
     "8c390c08cd370b4d3b61ef788622be4f4886ee175d4888620a14cd67d40be964"),
    ("l/llvm-toolchain-22/libclang-cpp22_22.1.2-1ubuntu1_amd64.deb",
     "77800834c5544ab887397c93856d371a03e3e899e3eee585621b48cf07e86f50"),
    ("l/llvm-toolchain-22/libllvm22_22.1.2-1ubuntu1_amd64.deb",
     "c7724b2a524e3bbeadd997beeafccf44349d4b6f704f6af1bf76036223f5b342"),
    ("z/z3/libz3-4_4.13.3-1build1_amd64.deb",
     "40390573227a6965210a477554d6c9aa0ab51edcc0daad51db9352a6b9bfdeb4"),
)


def download(url, file):
    """`url` into `file`, whole or not at all; three tries."""
    for attempt in range(3):
        try:
            with urllib.request.urlopen(url, timeout=60) as answer, open(file + ".part", "wb") as f:
                f.write(answer.read())
            os.replace(file + ".part", file)
            return
        except OSError as error:
            why = error
    sys.exit(f"posix-toolchain: could not download {url}: {why}")


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    directory = os.path.abspath(sys.argv[1])
    root = os.path.join(directory, "root")
    os.makedirs(root, exist_ok=True)
    for path, expected in PACKAGES:
        file = os.path.join(directory, os.path.basename(path))
        if not os.path.exists(file):
            download(ARCHIVE + path, file)
        with open(file, "rb") as f:
            found = hashlib.sha256(f.read()).hexdigest()
        if found != expected:
            os.remove(file)
            sys.exit(f"posix-toolchain: {os.path.basename(path)} has SHA-256 {found}, not the pinned one")
        subprocess.run(["dpkg-deb", "-x", file, root], check=True)
    print(f"NACRE_CLANG={root}/usr/lib/llvm-22/bin/clang")
    print(f"LD_LIBRARY_PATH={root}/usr/lib/llvm-22/lib:{root}/usr/lib/x86_64-linux-gnu")


if __name__ == "__main__":
    main()
