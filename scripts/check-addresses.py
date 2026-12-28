#!/usr/bin/env python3
"""No program names an address it maps at (docs/design-aslr.md).

What holds that is the type: `map`, `map_into`, `map_with_notice` and
`pager::create` take a `mapping::Addr`, which is made by a `Spot`, an offset
from a base drawn at random for each program, or by `Addr::fixed`, which says
it is none. This script keeps the second to the files listed here, however it
is written, and refuses another name for `Addr`. It also keeps the raw system
calls that take an address (`MAP`, `MAP_INTO`, `REGION_CREATE`), which go round
the type, to the files that make them.

It also reads every Rust file under user/src for numbers in program memory,
for pointers made from them without mapping. That part is a net with holes: it
knows hexadecimal numbers and `1 << 46` written out, in a `const` of `u64` or
`usize` or in a line of code, and no address worked out any other way (a shift
of a smaller number, a decimal, `user_base +`, a `static` or `let` built from
parts). `NOWHERE` addresses may be there, below every random place.

Usage: check-addresses.py [--self-test]
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
USER_BASE, USER_END = 0x4000_0000_0000, 0x4000_0000_0000 + (1 << 39)
COMMON = {"GIB": 1 << 30, "MIB": 1 << 20, "KIB": 1 << 10, "PAGE": 4096}
# The only ones beside `NOWHERE`, each with why: (file, what the line holds).
ALLOWED = [
    # Where the heap of a program that is not placed starts.
    ("heap.rs", "const BASE: usize = 0x4040_0000_0000;"),
    # Maps into a domain of no program, up to the kernel's limits of tables.
    ("bin/heap.rs", "let at = 0x4000_0000_0000 + (k + 8) * GIB;"),
    ("bin/heap.rs", "let at = 0x4000_0000_0000 + GIB + mapped * PAGE;"),
    ("bin/heap.rs", "let base = 0x4000_0000_0000 + 40 * GIB;"),
    # Addresses a fuzzer hands the kernel to have refused, or not, anywhere.
    ("bin/fuzzer.rs", "const USER_BASE: u64 = 0x4000_0000_0000;"),
]
# Who may say `Addr::fixed`, and why.
FIXED = {
    "mapping.rs": "where it is defined",
    "spawn.rs": "what the loader worked out",
    "heap.rs": "the heap goes on from where it got to",
    "bin/heap.rs": "tests of the kernel's limits, at addresses of their own choosing",
}
# Who may name a system call that takes an address as a number.
RAW = {
    "lib.rs": "`map` and its relatives",
    "pager.rs": "`pager::create`",
    "bin/fuzzer.rs": "hands the kernel whatever it can",
}
# Ways round the lists, looked for in the whole of a file, comments aside.
UNLISTED = [
    (FIXED, r"\bAddr\s*>?\s*::\s*fixed\b", "an address that is no `Spot`"),
    (FIXED, r"\bAddr\s+as\s+\w|\btype\s+\w+\s*=\s*(?:\w+\s*::\s*)*Addr\b", "another name for `Addr`"),
    (RAW, r"\bcall\s*::\s*(?:(?:MAP|MAP_INTO|REGION_CREATE)\b|\*|\{[^}]*\b(?:MAP|MAP_INTO|REGION_CREATE)\b)", "a raw call that takes an address"),
    (RAW, r"\babi\s*::\s*call\s+as\s+\w", "another name for the system calls' numbers"),
]
NUMBER = r"0x[0-9a-fA-F_]+|\b1(?:u64|usize)?\s*<<\s*46\b"
CONST = re.compile(r"\bconst\s+(\w+)\s*:\s*(?:u64|usize)\s*=\s*([^;]+);")


def lowest_placed():
    """The lowest address anything is put at by random, from loader/src/place.rs."""
    with open(os.path.join(ROOT, "loader", "src", "place.rs")) as f:
        text = f.read()

    def value(name):
        found = re.search(rf"const {name}[^=]*=\s*([^;]+);", text).group(1)
        return eval(found, {"__builtins__": {}}, COMMON)

    return USER_BASE + min(value(name)[0] for name in ("IMAGES", "STACKS", "HEAPS", "WINDOWS"))


def work_out(expression, names):
    """The value of a constant expression, or None."""
    expression = re.sub(r"\bas\s+(u64|usize|u128)\b", "", expression)
    expression = re.sub(r"(?<=\d)_?(u64|usize|u32)\b", "", expression)
    expression = re.sub(r"\b(?:\w+::)+(\w+)", r"\1", expression).replace("/", "//")
    try:
        return eval(expression, {"__builtins__": {}}, names)
    except Exception:
        return None


def problems_of(name, text, low):
    """What is wrong in the file `name` of user/src; `low` is the lowest
    address anything is placed at."""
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
    whole = "\n".join(lines)
    for listed, pattern, what in UNLISTED:
        if name not in listed:
            for match in re.finditer(pattern, whole):
                number = whole.count("\n", 0, match.start()) + 1
                found.append(f"{name}:{number}: {what}, in a file not listed for it: {lines[number - 1]}")
    for number, line in enumerate(lines, 1):
        if any(name == file and held == line for file, held in ALLOWED):
            continue
        constant = CONST.search(line)
        numbers = (work_out(x.rstrip("_"), {}) for x in re.findall(NUMBER, line))
        inside = any(x is not None and USER_BASE <= x < USER_END for x in numbers)
        value = names.get(constant.group(1)) if constant else None
        if constant and "NOWHERE" in constant.group(1):
            if value is None or not USER_BASE <= value < low:
                found.append(f"{name}:{number}: not below every random place: {line}")
        elif inside or (value is not None and USER_BASE <= value < USER_END):
            found.append(f"{name}:{number}: a fixed address; make it a `mapping::Spot`: {line}")
    return found


def self_test():
    low = lowest_placed()
    assert low == USER_BASE + (64 << 30), hex(low)
    bad = [
        "const AT: usize = 0x4000_b000_0000;",
        "const AT: usize = 0x4000_0000_0000 + 128 * GIB;",
        "const B: usize = (1 << 46) + 200 * GIB;",
        "const BASE: usize = 0x4000_0000_0000;\nconst C: usize = BASE + 64 * GIB;",
        "const D: usize = 0x4000_0000_0000 + LATER * GIB;",
        "const NOWHERE: usize = 0x4018_0000_0000;",
        "map(memory, 0x4000_b000_0000)?;",
        "map(memory, 0x4000_0000_0000 + 80 * GIB)?;",
        "let at = 0x4000_0000_0000_usize;",
        "map(memory, Addr::fixed(where_from))?;",
        "map(memory, Addr :: fixed(x))?;",
        "map(memory, <Addr>::fixed(x))?;",
        "map(memory, <user::mapping::Addr>::fixed(x))?;",
        "map(memory, Addr\n    ::fixed(x))?;",
        "use user::mapping::Addr as A;\nmap(memory, A::fixed(x))?;",
        "type Anywhere = user::mapping::Addr;",
        "syscall(call::MAP, [memory, at, 0, 0]);",
        "syscall(abi::call::MAP_INTO, args);",
        "syscall8(call::REGION_CREATE, args);",
        "use abi::call::{MAP, WAIT};",
        "use abi::call::*;",
        "use abi::call as numbers;",
    ]
    for line in bad:
        assert problems_of("x.rs", line, low), line
    good = [
        "const AT: Spot = spot!(0xb000_0000, 4096);",
        "const NOWHERE: usize = 0x4000_dead_0000;",
        "map(memory, AT.at(4096))?; // and not at 0x4020_0000_0000",
        "const MAGIC: u64 = 0x6e61_6372_6500_0000;",
    ]
    good += ["use abi::call;\nsyscall(call::WAIT, args);", "use user::mapping::{Addr, Spot};"]
    for line in good:
        assert not problems_of("x.rs", line, low), line
    assert not problems_of("lib.rs", "syscall(call::MAP, args);", low)
    assert not problems_of("heap.rs", "map(slot, Addr::fixed(end));", low)
    print("check-addresses: self-test passed")


def main():
    if "--self-test" in sys.argv:
        self_test()
        return 0
    low = lowest_placed()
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
            found += problems_of(name, text, low)
            used |= {(name, line.split("//")[0].strip()) for line in text.split("\n")}
    found += [f"{file}: allowed, and not there: {line}" for file, line in ALLOWED if (file, line) not in used]
    for problem in found:
        print(problem)
    if not found:
        print("check-addresses: no program in user/src names an address it maps at")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
