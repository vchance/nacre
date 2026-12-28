#!/usr/bin/env python3
"""No address a program names by number lies where programs are placed at
random (docs/design-aslr.md): there it would be found taken, in one boot of
many, by the program's own image, stack or heap.

It reads every Rust file under user/src: each `const` whose value is in program
memory, and each other line with such a number in it, with any arithmetic on
it. The ranges are read from loader/src/place.rs.

Usage: check-addresses.py [--self-test]
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
USER_BASE, USER_END = 0x4000_0000_0000, 0x4000_0000_0000 + (1 << 39)
COMMON = {"GIB": 1 << 30, "MIB": 1 << 20, "KIB": 1 << 10, "PAGE": 4096}
# The only ones that may be in the ranges, or that cannot be worked out, each
# with why: (file, what the line holds).
ALLOWED = [
    # Where the heap of a program that is not placed starts.
    ("heap.rs", "const BASE: usize = 0x4040_0000_0000;"),
    # A loop to the 27th GiB.
    ("bin/heap.rs", "let at = 0x4000_0000_0000 + (k + 8) * GIB;"),
    ("bin/heap.rs", "let at = 0x4000_0000_0000 + GIB + mapped * PAGE;"),
    # 40 GiB.
    ("bin/heap.rs", "let base = 0x4000_0000_0000 + 40 * GIB;"),
    # Addresses a fuzzer hands the kernel to have refused, or not, anywhere.
    ("bin/fuzzer.rs", "const USER_BASE: u64 = 0x4000_0000_0000;"),
]
NUMBER = r"0x[0-9a-fA-F_]+|\b1(?:u64|usize)?\s*<<\s*46\b"
CONST = re.compile(r"\bconst\s+(\w+)\s*:\s*(?:u64|usize)\s*=\s*([^;]+);")


def ranges():
    """From where an image may be to where a heap may end, from `USER_BASE`."""
    with open(os.path.join(ROOT, "loader", "src", "place.rs")) as f:
        text = f.read()

    def value(name):
        found = re.search(rf"const {name}[^=]*=\s*([^;]+);", text).group(1)
        return eval(found, {"__builtins__": {}}, COMMON)

    low = min(value("IMAGES")[0], value("STACKS")[0], value("HEAPS")[0])
    high = max(value("IMAGES")[1], value("STACKS")[1], value("HEAPS")[1] + value("HEAP_MOST"))
    return USER_BASE + low, USER_BASE + high


def work_out(expression, names):
    """The value of a constant expression, or None."""
    expression = re.sub(r"\bas\s+(u64|usize|u128)\b", "", expression)
    expression = re.sub(r"(?<=\d)_?(u64|usize|u32)\b", "", expression)
    expression = re.sub(r"\b(?:\w+::)+(\w+)", r"\1", expression).replace("/", "//")
    try:
        return eval(expression, {"__builtins__": {}}, names)
    except Exception:
        return None


def problems_of(name, text, low, high):
    """What is wrong in the file `name` of user/src."""
    lines = [re.sub(r"//.*", "", line).strip() for line in text.split("\n")]
    constants = dict(CONST.findall("\n".join(lines)))
    names = dict(COMMON)
    # Constants may be made of constants, in any order.
    for _ in range(4):
        for constant, expression in constants.items():
            found = work_out(expression, names)
            if isinstance(found, int):
                names[constant] = found
    found = []
    for number, line in enumerate(lines, 1):
        if any(name == file and held == line for file, held in ALLOWED):
            continue
        constant = CONST.search(line)
        literals = [work_out(x, {}) for x in re.findall(NUMBER, line)]
        if constant:
            value = names.get(constant.group(1))
            if value is None and any(USER_BASE <= x < USER_END for x in literals):
                found.append(f"{name}:{number}: cannot work out: {line}")
            elif value is not None and low <= value < high:
                found.append(f"{name}:{number}: {value:#x} is where programs are placed: {line}")
        elif any(USER_BASE <= x < USER_END for x in literals):
            # A number in a line of code: alone it is what it says; with
            # arithmetic the whole of it must be said as a constant.
            if re.search(rf"(?:{NUMBER})\s*(?:\+|-|\||<<)|(?:\+|\|)\s*(?:{NUMBER})", line):
                found.append(f"{name}:{number}: make this a constant: {line}")
            elif any(low <= x < high for x in literals):
                found.append(f"{name}:{number}: where programs are placed: {line}")
    return found


def self_test():
    low, high = ranges()
    assert (low, high) == (USER_BASE + (64 << 30), USER_BASE + (384 << 30)), (hex(low), hex(high))
    bad = [
        "const AT: usize = 0x4000_0000_0000 + 128 * GIB;",
        "const STACK: usize = 0x4000_0000_0000 + 100 * GIB;",
        "const A: u64 = 0x4020_0000_0000;",
        "const B: usize = (1 << 46) + 200 * GIB;",
        "const BASE: usize = 0x4000_0000_0000;\nconst C: usize = BASE + 64 * GIB;",
        "const D: usize = 0x4000_0000_0000 + LATER * GIB;",
        "map(memory, 0x4018_0000_0000)?;",
        "map(memory, 0x4000_0000_0000 + 80 * GIB)?;",
    ]
    for line in bad:
        assert problems_of("x.rs", line, low, high), line
    good = [
        "const AT: usize = 0x4000_0000_0000 + 384 * GIB;",
        "const STACK: usize = 0x4000_0000_0000 + 50 * GIB;",
        "const NOWHERE: usize = 0x4000_dead_0000;",
        "map(memory, 0x4000_b000_0000)?; // and not at 0x4020_0000_0000",
        "const MAGIC: u64 = 0x6e61_6372_6500_0000;",
    ]
    for line in good:
        assert not problems_of("x.rs", line, low, high), line
    print("check-addresses: self-test passed")


def main():
    if "--self-test" in sys.argv:
        self_test()
        return 0
    low, high = ranges()
    found, used = [], set()
    source = os.path.join(ROOT, "user", "src")
    for folder, _, files in os.walk(source):
        for file in sorted(files):
            if not file.endswith(".rs"):
                continue
            path = os.path.join(folder, file)
            name = os.path.relpath(path, source).replace(os.sep, "/")
            with open(path) as f:
                text = f.read()
            found += problems_of(name, text, low, high)
            used |= {(name, line.split("//")[0].strip()) for line in text.split("\n")}
    found += [f"{file}: allowed, and not there: {line}" for file, line in ALLOWED if (file, line) not in used]
    for problem in found:
        print(problem)
    if not found:
        print(f"check-addresses: no address in user/src from {low:#x} to {high:#x}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
