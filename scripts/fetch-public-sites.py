#!/usr/bin/env python3
"""`fetch https://` in QEMU against public web sites. NOT PART OF CI, and not to be made
part of it: a test must not depend on other people's servers, which change their
certificates, pages and rules without asking us.

It builds `full`, boots it once on QEMU's user network with an empty disk image (and the
seeded CPU the network needs, as every network boot of scripts/test-matrix.py), types
one `fetch` for each address and prints what the shell answered. The guest trusts its
real list of authorities and reads the host's clock. Each request is a plain GET with
the headers of `net/src/http.rs`, which say nothing of this machine.

Run it by hand, and not in a loop:

    scripts/fetch-public-sites.py                          # the list below
    scripts/fetch-public-sites.py https://example.com/     # these instead
    scripts/fetch-public-sites.py --refused                # sites that must be refused
    scripts/fetch-public-sites.py --rtc 2035-01-01T00:00:00 https://example.com/
                                                           # another clock: "expired"
    scripts/fetch-public-sites.py --sha256 https://example.com/
                                                           # what is in each file on the disk, to set beside a download on the host

It needs what the x86 boots of scripts/test-matrix.py need, and the network. It exits 1
only if the boot itself failed: a site's answer is for the reader.
"""
import argparse
import hashlib
import importlib.util
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# Chosen to differ (docs/design-tls.md, "Public sites"). A site's certificates and page change.
SITES = [
    "https://example.com/",                        # small page, ECDSA, an SSL.com chain of four
    "https://www.google.com/robots.txt",           # Google Trust Services, a length
    "https://www.google.com/",                     # no length, and no close_notify
    "https://letsencrypt.org/robots.txt",          # Let's Encrypt, ECDSA P-384 authorities
    "https://github.com/robots.txt",               # IPv4 only, 30 KB
    "https://www.cloudflare.com/robots.txt",       # CDN, long header lines, dual stack elsewhere
    "https://aws.amazon.com/robots.txt",           # Amazon, RSA
    "https://www.microsoft.com/robots.txt",        # RSA 4096 authorities, the largest chain, CNAMEs
    "https://en.wikipedia.org/robots.txt",         # large for a robots.txt
    "https://www.kernel.org/finger_banner",        # GlobalSign, RSA, a small text file
    "https://www.rfc-editor.org/rfc/rfc2606.txt",  # an answer the server would send in chunks to HTTP/1.1
    "https://mozilla.org/",                        # redirects, to another name and then a path
    # A release file on github.com: a redirect to another host with a signed address of some hundreds of bytes.
    "https://github.com/jqlang/jq/releases/download/jq-1.7.1/sha256sum.txt",
    "https://nginx.org/robots.txt",                # TLS 1.2 only: a sound refusal
]

# badssl.com. These speak no TLS 1.3, so what they show is only that they are not fetched.
REFUSED = [
    "https://expired.badssl.com/",
    "https://wrong.host.badssl.com/",
    "https://self-signed.badssl.com/",
    "https://untrusted-root.badssl.com/",
]


def matrix():
    spec = importlib.util.spec_from_file_location("test_matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def sha256_on(m, disk, path):
    """The SHA-256 of the file `path` of the pool on `disk`."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(m.pool_partition(disk))
    cat = subprocess.run([m.NACRE_FS, "cat", image, path], capture_output=True)
    os.remove(image)
    return f"sha256 {hashlib.sha256(cat.stdout).hexdigest()}" if cat.returncode == 0 else "(nacre-fs did not read it)"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("urls", nargs="*")
    parser.add_argument("--refused", action="store_true", help="the sites that must be refused")
    parser.add_argument("--no-build", action="store_true", help="boot the `full` kernel that is there")
    parser.add_argument("--rtc", help="the guest's clock, YYYY-MM-DDTHH:MM:SS UTC (the host's if not said)")
    parser.add_argument("--sha256", action="store_true", help="say the SHA-256 of each file fetched, as `nacre-fs` reads it on the host")
    parser.add_argument("--pcap", help="write every frame the guest sends and receives to this file")
    args = parser.parse_args()
    urls = args.urls or (REFUSED if args.refused else SITES)
    # The shell takes one line of words: nothing else may be typed into it.
    for url in urls:
        if not url.startswith("https://") or not url.isascii() or not url.isprintable() or " " in url:
            parser.error(f"not an https address: {url!r}")

    m = matrix()
    kernel = m.in_nvme_target(m.X86_KERNEL, "full")
    stick = m.nvme_file(m.STICK, "full")
    if not args.no_build:
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", m.X86_TARGET, "--features", "full",
                        "--target-dir", m.nvme_target("full")], cwd=ROOT, check=True)
    if args.sha256:
        subprocess.run(["cargo", "build", "-q", "-p", "nacre-fs", "--bin", "nacre-fs"], cwd=ROOT, check=True)
    os.makedirs(m.OUT, exist_ok=True)
    m.make_stick(kernel, stick)
    machine = m.shell_net_machine()
    disk = os.path.join(m.OUT, "public-sites-disk.img")
    log = os.path.join(m.OUT, "public-sites.log")
    with open(disk, "wb") as f:
        f.write(m.virtio_gpt())
    command = m.on_disk(machine, disk)
    if args.rtc:
        command += ["-rtc", f"base={args.rtc}"]
    if args.pcap:
        command += ["-object", f"filter-dump,id=d0,netdev=n0,file={args.pcap}"]

    def files_ready():
        with open(log, "rb") as f:
            return b"sessions at most" in f.read()

    done = []

    def mark():
        done.append(len(m.log_text(log)))
        return True

    script = [(["nacre shell; type help", "> "], ("wait", files_ready)), ([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], None)]
    for n, url in enumerate(urls):
        script += [([], ("wait", mark)), ([], f"fetch {url} f{n}\r"), ([f"f{n}\n", "> "], None), ([], ("wait", mark))]
    script += [([], "files\r"), (["> "], None)]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            # A fetch ends by its own limits (design-tls.md 8); this is for a machine that is stuck.
            problem = m.type_script(process, log, 120 + 60 * len(urls), script=script)
        finally:
            process.kill()
            process.wait()
    text = m.log_text(log)
    for n, url in enumerate(urls):
        if 2 * n >= len(done):
            print(f"{url}\n    (not asked)")
            continue
        said = text[done[2 * n]:done[2 * n + 1] if 2 * n + 1 < len(done) else len(text)]
        # The shell colours a refusal; the colours are not part of what it says.
        lines = [line.lstrip("> ").rstrip() for line in re.sub(r"\x1b\[[0-9;]*m", "", said).split("\n")]
        answer = [line for line in lines
                  if line.startswith(("fetched ", "fetch:", "the ", "https ", "there is", "no ", "that ", "not ", "too long", "it "))]
        if args.sha256 and any(line.startswith("fetched ") for line in answer):
            answer.append(sha256_on(m, disk, f"f{n}"))
        print(f"{url}\n    " + "\n    ".join(answer or ["(no answer that is known; see the log)"]))
    print(f"the whole log: {log}")
    if not problem:
        os.remove(disk)
    if problem or m.PANIC.search(text):
        print(f"the boot failed: {problem or m.PANIC.search(text).group(0)}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
