#!/usr/bin/env python3
"""Known tools for the WebAssembly runner: programs of other people, built unchanged for `wasm32-wasip1`, on a runner, to see that what
people actually use runs on Nacre (docs/third-party.md, "Known tools").

  known-tools.py fetch DIR      downloads each crate of TOOLS from crates.io, checks its SHA-256 against the table below, and unpacks it
                                into DIR; prints one line for each: `NAME DIR FLAGS...` (the flags `cargo install` is given)
  known-tools.py list           the same table, without the downloads

Nothing of the tools is in the repository: the name, the version and the SHA-256 of the file of the crate are here, and the crates they
depend on are those of the crate's own `Cargo.lock` (`cargo install --locked`, which checks the checksum of each). A crate that is not the
one in the table ends the run before anything is built. No token is used.
"""
import hashlib
import os
import sys
import tarfile
import time
import urllib.request

# name, version, SHA-256 of the `.crate` file (the checksum crates.io gives), flags of `cargo install`.
#  - jaq: without its default feature `mimalloc` (a C allocator: the build needs a C compiler for wasm32-wasip1), and with the profile setting
#    `opt-level="s"` given to cargo (`--config`), so that its compiled program (6.48 MiB, and 8.26 MiB as its authors ship it) is under the 8 MiB
#    the shell reads and the runner takes. The source is not changed (docs/third-party.md, "Known tools").
TOOLS = (
    ("jaq", "3.3.0", "d937448a41dd569c373b6579a12b5392466248c37a1b9f5bd933182f8bfd2477", ("--no-default-features", "--config", 'profile.release.opt-level="s"')),
    ("hexyl", "0.17.0", "e0df0c7b9afa020673c0942ae257a938b257d79e6395d8f1b8b45898f3391c5e", ()),
)


def download(url):
    last = None
    for attempt in range(3):
        try:
            request = urllib.request.Request(url, headers={"User-Agent": "nacre-known-tools"})
            with urllib.request.urlopen(request, timeout=60) as r:
                return r.read()
        except OSError as why:
            last = why
            time.sleep(2 * (attempt + 1))
    raise SystemExit(f"known-tools: {url}: {last}")


def fetch(dest):
    os.makedirs(dest, exist_ok=True)
    for name, version, sha256, flags in TOOLS:
        data = download(f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
        got = hashlib.sha256(data).hexdigest()
        if got != sha256:
            raise SystemExit(f"known-tools: {name} {version} is not the crate in the table: SHA-256 {got}, wanted {sha256}")
        path = os.path.join(dest, f"{name}-{version}.crate")
        with open(path, "wb") as f:
            f.write(data)
        with tarfile.open(path) as tar:
            for member in tar.getmembers():
                # Only regular files and folders, all below `NAME-VERSION/`.
                if not (member.isfile() or member.isdir()) or not member.name.startswith(f"{name}-{version}/") or ".." in member.name.split("/"):
                    raise SystemExit(f"known-tools: {name} {version}: the archive holds {member.name!r}")
            tar.extractall(dest, filter="data")
        print(name, os.path.join(dest, f"{name}-{version}"), *flags)


def main(argv):
    if len(argv) == 3 and argv[1] == "fetch":
        fetch(argv[2])
    elif argv[1:] == ["list"]:
        for name, version, sha256, flags in TOOLS:
            print(name, version, sha256, *flags)
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
