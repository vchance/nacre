#!/usr/bin/env python3
"""No `float` or `double` crosses between the C and the Rust of a POSIX program
(docs/design-posix.md 9). The x86_64 Rust target is soft-float and the C is
not: a floating number passed between them lands in the wrong register, and
nothing says so at build time.

    scripts/posix-float.py BUILD_DIR      BUILD_DIR: the `out` directory of a program's build script
    scripts/posix-float.py --self-test

Two checks. What the C objects need and do not define themselves is exactly
a subset of FROM_RUST, which names what Rust provides with integers and
pointers alone; so a C object that came to take `pow` or `__floatsidf` from the
standard library is refused. And no `extern "C"` item of posix/libc names `f32`
or `f64`.
"""

import re
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUST = ROOT / "posix" / "libc" / "src"
# Provided to C by posix/libc, or by the link script: integers and pointers only.
FROM_RUST = {
    "__fini_array_end", "__fini_array_start", "__init_array_end", "__init_array_start", "_exit", "calloc", "clock",
    "close", "environ", "free", "gmtime", "localtime", "lseek", "malloc", "mktime", "open", "read", "realloc",
    "remove", "rename", "strftime", "time", "write",
}


def symbols(data):
    """(defined, needed) global names of a 64-bit little-endian ELF object."""
    assert data[:6] == b"\x7fELF\x02\x01", "not a 64-bit little-endian ELF object"
    shoff, = struct.unpack_from("<Q", data, 0x28)
    shentsize, shnum = struct.unpack_from("<HH", data, 0x3A)
    sections = [struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * shentsize) for i in range(shnum)]
    defined, needed = set(), set()
    for _, kind, _, _, offset, size, link, _, _, entry in sections:
        if kind != 2:
            continue
        names = sections[link][4]
        for at in range(offset, offset + size, entry):
            name, info, _, index = struct.unpack_from("<IBBH", data, at)
            if info >> 4 == 0 or not name:
                continue
            text = data[names + name:data.index(b"\0", names + name)].decode()
            (needed if index == 0 else defined).add(text)
    return defined, needed


def floats_in_rust(text):
    """The `extern "C"` items of `text` that name a floating type."""
    text = re.sub(r"//.*", "", text)
    items = re.findall(r'extern\s+"C"\s*\{.*?\n\}|extern\s+"C"\s+fn\b[^{;]*', text, re.S)
    return [item.strip()[:120] for item in items if re.search(r"\b(f32|f64|c_float|c_double)\b", item)]


def outside(objects):
    """What `objects` (bytes each) need that none of them defines."""
    found = [symbols(data) for data in objects]
    defined = set().union(*(d for d, _ in found))
    return set().union(*(n for _, n in found)) - defined


def self_test():
    assert floats_in_rust('pub extern "C" fn f(x: f64) -> i32 {}')
    assert floats_in_rust('unsafe extern "C" {\n    fn pow(a: c_double) -> c_double;\n}')
    assert not floats_in_rust('pub extern "C" fn f(x: u64) -> i32 { 1.0f64 as i32 }')
    print("posix-float: self-test passed")


def main():
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    objects = sorted(Path(sys.argv[1]).glob("c*.o"))
    if not objects:
        sys.exit(f"posix-float: no C objects in {sys.argv[1]}")
    wrong = [f"the C takes `{name}` from outside, which is not named as integers and pointers"
             for name in sorted(outside([p.read_bytes() for p in objects]) - FROM_RUST)]
    wrong += [f"{path.name}: {item}" for path in sorted(RUST.rglob("*.rs")) for item in floats_in_rust(path.read_text())]
    if wrong:
        sys.exit("posix-float:\n" + "\n".join(wrong))
    print(f"posix-float: {len(objects)} C objects take nothing floating from Rust")


if __name__ == "__main__":
    main()
