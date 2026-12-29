#!/usr/bin/env python3
"""A look at the machine code of the `tls` program for the instructions that make time depend on a value (docs/design-tls.md 9, "constant time").

    scripts/ct-scan.py tls-ELF [--detail]

For each crate that handles secrets it counts, in the functions the crate's symbols name: the conditional jumps, the divisions (`div`, `idiv`: the
time of those depends on the operands on many CPUs), and the loads whose address has an index register (a table lookup: its time depends on
the index through the cache). `--detail` lists the divisions and the functions with the most jumps.

WHAT THIS DOES NOT SHOW. It is a count, not a proof. A conditional jump in field code may be on a length or a loop counter, which are not secret, and
a branch-free sequence may still be on a secret in a way the count cannot see (a load whose index is secret, a `cmov` the CPU does not make constant
time). Inlining puts a crate's code in another crate's function, where the symbol's name does not say it is. The count has no baseline to compare
with, so nothing here "passes": the use is to look at the numbers when a crate or the compiler changes, and to look at what `--detail` lists. The
timing smoke test (tls-host/tests/tests/timing.rs) is the other half, and it too proves nothing of the sort.

It needs a disassembler (llvm-objdump or objdump). Exit status 1 only when the disassembly gave too little to look at."""
import re
import shutil
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

CRATES = ["curve25519_dalek", "p256", "primeorder", "crypto_bigint", "elliptic_curve", "ecdsa", "rsa", "aes", "polyval", "ghash", "chacha20",
          "poly1305", "sha2", "subtle", "ctutils", "num_bigint_dig", "hmac", "hkdf"]
JUMP = re.compile(r"^j(?!mp)\w+\b|^b\.\w+|^cb(n?z)\b|^tb(n?z)\b")  # x86-64 conditional jumps; AArch64 b.cond, cbz, tbz
DIVIDE = re.compile(r"^(i?div|[us]div)\b")
INDEXED = re.compile(r"\(%\w+,%\w+(,\d)?\)|\[x\d+, x\d+")  # x86-64 base,index; AArch64 register offset


def objdump():
    for name in ("llvm-objdump", "objdump"):
        if shutil.which(name):
            return shutil.which(name)
    sys.exit("no objdump or llvm-objdump")


def functions(text):
    name, body = None, []
    for line in text.splitlines():
        head = re.match(r"^[0-9a-f]+ <(.+)>:$", line)
        if head:
            if name:
                yield name, body
            name, body = head.group(1), []
        elif name and (m := re.match(r"\s*[0-9a-f]+:\s+(\S.*)$", line)):
            body.append(m.group(1).strip())
    if name:
        yield name, body


def crate_of(symbol):
    for crate in CRATES:
        if re.search(rf"\d+{crate}\b|{crate}\d", symbol):
            return crate
    return None


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    if len(args) != 1:
        sys.exit(__doc__)
    text = subprocess.run([objdump(), "-d", "--no-show-raw-insn", args[0]], check=True, capture_output=True, text=True).stdout
    total, by_crate, details = 0, defaultdict(lambda: [0, 0, 0, 0, 0]), []
    for symbol, body in functions(text):
        total += len(body)
        crate = crate_of(symbol)
        if crate is None:
            continue
        jumps = sum(1 for i in body if JUMP.match(i))
        divs = [i for i in body if DIVIDE.match(i)]
        indexed = sum(1 for i in body if INDEXED.search(i) and not i.startswith(("lea", "nop")))
        row = by_crate[crate]
        row[0] += 1
        row[1] += len(body)
        row[2] += jumps
        row[3] += len(divs)
        row[4] += indexed
        if "--detail" in sys.argv:
            details.append((jumps, symbol, divs))
    if total < 1000:
        print(f"{args[0]}: only {total} instructions disassembled; this shows nothing", file=sys.stderr)
        sys.exit(1)
    print(f"{Path(args[0]).name}: {total} instructions")
    print(f"  {'crate':18} {'functions':>9} {'instructions':>12} {'cond. jumps':>11} {'divisions':>9} {'indexed loads/stores':>20}")
    for crate in CRATES:
        if crate in by_crate:
            f, n, j, d, x = by_crate[crate]
            print(f"  {crate:18} {f:9} {n:12} {j:11} {d:9} {x:20}")
    for jumps, symbol, divs in sorted(details, reverse=True)[:25]:
        print(f"    {jumps:5} jumps  {symbol[:110]}")
    for jumps, symbol, divs in details:
        for d in divs:
            print(f"    division  {d}  in {symbol[:100]}")


main()
