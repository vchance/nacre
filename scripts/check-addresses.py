#!/usr/bin/env python3
"""No program names an address it maps at (docs/design-aslr.md).

What holds that is the type: `map`, `map_into`, `map_with_notice` and
`pager::create` take a `mapping::Addr`, which is made by a `Spot`, an offset
from a base drawn at random for each program, or by `Addr::fixed`, which says
it is none. This script keeps the second to the files listed here, however it
is written, and refuses another name for `Addr`. It also keeps the raw system
calls that take an address (`MAP`, `MAP_INTO`, `REGION_CREATE`), which go round
the type, to the files that make them.

It reads the library as the two folders it is in, `rt/src` (`nacre_rt`, named `rt/<file>` below) and `user/src` (which
re-exports it), and the programs of `user/src/bin` and `tls/program/src/main.rs` (as `bin/tls.rs`). It also reads every one of those files for numbers in program memory,
for pointers made from them without mapping. That part is a net with holes: it
knows hexadecimal numbers and `1 << 46` written out, in a `const` of `u64` or
`usize` or in a line of code, and no address worked out any other way (a shift
of a smaller number, a decimal, `user_base +`, a `static` or `let` built from
parts). `NOWHERE` addresses may be there, below every random place.

The build tells that two spots meet only if both are in one `apart`. So this
script also asks that every `const X: Spot` is named in a `SPOTS` or an
`apart` of its file, that `spot!` is used for nothing else, and that a
program's `apart` names the `SPOTS` of every module it uses that has one: the
library's and its own. It does not follow a library module that maps through
another, nor see whether a `#[cfg]` leaves an entry out.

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
    ("rt/heap.rs", "const BASE: usize = 0x4040_0000_0000;"),
    # Maps into a domain of no program, up to the kernel's limits of tables.
    ("bin/heap.rs", "let at = 0x4000_0000_0000 + (k + 8) * GIB;"),
    ("bin/heap.rs", "let at = 0x4000_0000_0000 + GIB + mapped * PAGE;"),
    ("bin/heap.rs", "let base = 0x4000_0000_0000 + 40 * GIB;"),
    # Addresses a fuzzer hands the kernel to have refused, or not, anywhere.
    ("bin/fuzzer.rs", "const USER_BASE: u64 = 0x4000_0000_0000;"),
]
# Who may say `Addr::fixed`, and why.
FIXED = {
    "rt/mapping.rs": "where it is defined",
    "spawn.rs": "what the loader worked out",
    "rt/heap.rs": "the heap goes on from where it got to",
    "bin/heap.rs": "tests of the kernel's limits, at addresses of their own choosing",
}
# Who may make a `mapping::Base` from a number (the base the program's spots are offsets from; it is public for `spawn`, which
# makes a child's, and for `aslr`, which draws a program's own).
BASE = {
    "rt/aslr.rs": "draws the program's own",
    "spawn.rs": "the child's, from what the loader worked out",
}
# Who may name a system call that takes an address as a number.
RAW = {
    "rt/lib.rs": "`map` and its relatives",
    "pager.rs": "`pager::create`",
    "bin/fuzzer.rs": "hands the kernel whatever it can",
}
# Ways round the lists, looked for in the whole of a file, comments aside.
UNLISTED = [
    (FIXED, r"\bAddr\s*>?\s*::\s*fixed\b", "an address that is no `Spot`"),
    (FIXED, r"\bAddr\s+as\s+\w|\btype\s+\w+\s*=\s*(?:\w+\s*::\s*)*Addr\b", "another name for `Addr`"),
    (BASE, r"\bBase\s*>?\s*::\s*new\b", "a `Base` made from a number"),
    (BASE, r"\bBase\s+as\s+\w|\btype\s+\w+\s*=\s*(?:\w+\s*::\s*)*Base\b", "another name for `Base`"),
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
    """What is wrong in the file `name` (of user/src, or `rt/` and the name under rt/src); `low` is the lowest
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


# A program that uses a module's spots only for another program's addresses.
CHILD_ONLY = {
    ("root", "link::lazy"): "mapped into `lazy` with `in_child`: its addresses, not root's",
}
DECLARED = re.compile(r"\bconst\s+(\w+)\s*:\s*(?:\w+\s*::\s*)*Spot\s*=")


def closed(text, at):
    """The end of the bracket that opens at `at`."""
    depth = 0
    for end in range(at, len(text)):
        depth += text[end] in "([{"
        depth -= text[end] in ")]}"
        if not depth:
            return end
    return len(text)


def lists_of(text):
    """What is inside each `apart(..)` of `text`, and each `SPOTS`' list."""
    aparts = [text[m.end() - 1:closed(text, m.end() - 1)] for m in re.finditer(r"(?<!fn )\bapart\s*\(", text)]
    spots = []
    for m in re.finditer(r"\bconst\s+SPOTS\s*:[^=]*=\s*&\s*\[", text):
        spots.append((m.start(), text[m.end() - 1:closed(text, m.end() - 1)]))
    return aparts, spots


def modules_of(text, at):
    """The inline modules around `at`, outermost first."""
    return [m.group(1) for m in re.finditer(r"\bmod\s+(\w+)\s*\{", text)
            if m.end() <= at <= closed(text, m.end() - 1)]


def used(text):
    """The paths under `user::` or `nacre_rt::` that `text` names, those of a `use` group too."""
    paths = set(re.findall(r"\b(?:user|nacre_rt)::((?:\w+::)*\w+)", text))

    def group(prefix, inside):
        depth, start, parts = 0, 0, []
        for at, c in enumerate(inside + ","):
            depth += c == "{"
            depth -= c == "}"
            if c == "," and not depth:
                parts.append(inside[start:at].strip())
                start = at + 1
        for part in parts:
            head, brace, rest = part.partition("{")
            path = prefix + re.sub(r"\s+as\s+\w+|\s", "", head)
            if brace:
                group(path, rest.rstrip()[:-1])
            elif path:
                paths.add(path)

    for m in re.finditer(r"\b(?:user|nacre_rt)::((?:\w+::)*)\{", text):
        group(m.group(1), text[m.end():closed(text, m.end() - 1)])
    return paths


def list_problems(files):
    """What is missing from the `apart` lists. `files`: name under user/src to
    text."""
    found = []
    files = {name: "\n".join(re.sub(r"//.*", "", line) for line in text.split("\n")) for name, text in files.items()}
    library, programs, own = {}, {}, {}
    for name, text in files.items():
        aparts, spots = lists_of(text)
        named = set(re.findall(r"\w+", " ".join(aparts + [body for _, body in spots])))
        constants = list(DECLARED.finditer(text))
        for m in constants:
            if m.group(1) not in named:
                found.append(f"{name}: `{m.group(1)}` is in no `SPOTS` and no `apart`")
        if name not in ("rt/mapping.rs", "mapping.rs"):
            for m in re.finditer(r"\bspot!\s*\(", text):
                if not re.search(DECLARED.pattern + r"\s*(?:\w+\s*::\s*)*$", text[:m.start()]):
                    found.append(f"{name}: a `spot!` that is no `const X: Spot`")
        if name.startswith("bin/"):
            program = name.split("/")[1].removesuffix(".rs")
            programs.setdefault(program, []).append(name)
            stem = name.rsplit("/", 1)[1].removesuffix(".rs")
            for at, _ in spots:
                modules = modules_of(text, at)
                if modules:
                    own.setdefault(program, set()).add(modules[-1])
                elif stem != program:
                    own.setdefault(program, set()).add(stem)
        else:
            own_name = name.removeprefix("rt/")
            module = [] if own_name == "lib.rs" else own_name.removesuffix(".rs").split("/")
            for at, _ in spots:
                library["::".join(module + modules_of(text, at))] = name
    for program, names in sorted(programs.items()):
        text = "\n".join(files[name] for name in names)
        listed = " ".join(lists_of(text)[0])
        paths = used(text)
        for module, file in sorted(library.items()):
            if module:
                uses = any(path == module or path.startswith(module + "::") for path in paths)
                wanted = rf"(?:user|nacre_rt)::{module}::SPOTS"
            else:
                # The library's own root: the spots it declares, by name.
                uses = bool(paths & set(DECLARED.findall(files[file])))
                wanted = r"(?:user|nacre_rt)::SPOTS"
            if uses and (program, module) not in CHILD_ONLY and not re.search(rf"\b{wanted}\b", listed):
                found.append(f"bin/{program}: uses `user::{module or '*'}` and its `apart` lacks `user::{module + '::' if module else ''}SPOTS`")
        for module in sorted(own.get(program, ())):
            if not re.search(rf"\b{module}::SPOTS\b", listed):
                found.append(f"bin/{program}: its `apart` lacks `{module}::SPOTS`")
    return found


def lists_self_test():
    good = {
        "lib.rs": "pub const RING: mapping::Spot = crate::spot!(0, 1);\npub const SPOTS: &[mapping::Spot] = &[RING];",
        "stick.rs": "const AT: Spot = crate::spot!(1, 1);\npub const SPOTS: &[Spot] = &[AT];",
        "link.rs": "pub mod lazy {\n    pub const P: Spot = crate::spot!(2, 1);\n    pub const SPOTS: &[Spot] = &[P];\n}",
        "bin/a.rs": "use user::{map, stick, link::lazy::P, RING};\nmod m;\nconst B: Spot = user::spot!(3, 1);\n"
                    "const _: () = assert!(user::mapping::apart(&[\n    &[B],\n    m::SPOTS,\n"
                    "    user::SPOTS,\n    user::stick::SPOTS,\n    user::link::lazy::SPOTS,\n]));",
        "bin/a/m.rs": "const C: Spot = user::spot!(4, 1);\npub const SPOTS: &[Spot] = &[C];",
    }
    assert not list_problems(good), list_problems(good)
    for file, old, new in [
        # A new spot that is listed nowhere, and one that is never a constant.
        ("bin/a.rs", "mod m;", "mod m;\nconst NEW: Spot = user::spot!(5, 1);"),
        ("bin/a.rs", "mod m;", "mod m;\nfn f() { map(0, user::spot!(5, 1).at(1)); }"),
        ("stick.rs", "&[AT]", "&[]"),
        # A list that is dropped.
        ("bin/a.rs", "    user::stick::SPOTS,\n", ""),
        ("bin/a.rs", "    user::link::lazy::SPOTS,\n", ""),
        ("bin/a.rs", "    user::SPOTS,\n", ""),
        ("bin/a.rs", "    m::SPOTS,\n", ""),
    ]:
        assert old in good[file], old
        assert list_problems(dict(good, **{file: good[file].replace(old, new)})), (file, old, new)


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
        "set_base(mapping::Base::new(x));",
        "use user::mapping::Base as B;",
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
    lists_self_test()
    tree_self_test()
    assert not problems_of("rt/lib.rs", "syscall(call::MAP, args);", low)
    assert not problems_of("rt/heap.rs", "map(slot, Addr::fixed(end));", low)
    print("check-addresses: self-test passed")


def collect(root):
    """The Rust files read, by name: `user/src` as it is, `rt/src` as `rt/<file>`, and the `tls` program as `bin/tls.rs`."""
    texts = {}
    for prefix, folder in (("", ("user", "src")), ("rt/", ("rt", "src"))):
        source = os.path.join(root, *folder)
        for here, _, files in os.walk(source):
            for file in sorted(files):
                if file.endswith(".rs"):
                    path = os.path.join(here, file)
                    with open(path) as f:
                        texts[prefix + os.path.relpath(path, source).replace(os.sep, "/")] = f.read()
    with open(os.path.join(root, "tls", "program", "src", "main.rs")) as f:
        texts["bin/tls.rs"] = f.read()
    return texts


def check(texts, low, listed=True):
    found, used = [], set()
    for name, text in texts.items():
        found += problems_of(name, text, low)
        used |= {(name, line.split("//")[0].strip()) for line in text.split("\n")}
    found += [f"{file}: allowed, and not there: {line}" for file, line in ALLOWED if listed and (file, line) not in used]
    return found + list_problems(texts)


def tree_self_test():
    """The same walk over a small tree: what is in `rt/src` and in the `tls` program is read."""
    import tempfile
    low = USER_BASE + (64 << 30)
    files = {
        "rt/src/lib.rs": "pub const RING: Spot = crate::spot!(0, 1);\npub const SPOTS: &[Spot] = &[RING];",
        "rt/src/net.rs": "const AT: Spot = crate::spot!(1, 1);\npub const SPOTS: &[Spot] = &[AT];",
        "rt/src/time.rs": "fn now() {}",
        "rt/src/heap.rs": "const BASE: usize = 0x4040_0000_0000;\nmap(s, Addr::fixed(end));",
        "rt/src/mapping.rs": "pub fn apart() {}\nfn f() { Addr::fixed(x); }",
        "user/src/lib.rs": "pub use nacre_rt::*;",
        "user/src/bin/netcheck.rs": "const _: () = assert!(user::mapping::apart(&[\n    user::net::SPOTS,\n    user::SPOTS,\n]));\nfn f() { user::net::x(user::RING); }",
        "tls/program/src/main.rs": "const POOL: Spot = nacre_rt::spot!(2, 1);\nconst _: () = assert!(nacre_rt::mapping::apart(&[&[POOL], nacre_rt::net::SPOTS]));\nfn f() { nacre_rt::net::x(); }",
    }
    def run(changes):
        with tempfile.TemporaryDirectory() as root:
            for name, text in {**files, **changes}.items():
                path = os.path.join(root, *name.split("/"))
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w") as f:
                    f.write(text)
            return check(collect(root), low, listed=False)
    assert not run({}), run({})
    for name, changes in {
        "a fixed address in rt/src/time.rs": {"rt/src/time.rs": "const AT: usize = 0x4000_b000_0000;"},
        "an unlisted spot in rt/src/time.rs": {"rt/src/time.rs": "const T: Spot = crate::spot!(9, 1);"},
        "net::SPOTS taken out of netcheck's apart": {"user/src/bin/netcheck.rs": "const _: () = assert!(user::mapping::apart(&[\n    user::SPOTS,\n]));\nfn f() { user::net::x(user::RING); }"},
        "net::SPOTS taken out of the tls program's apart": {"tls/program/src/main.rs": "const POOL: Spot = nacre_rt::spot!(2, 1);\nconst _: () = assert!(nacre_rt::mapping::apart(&[&[POOL]]));\nfn f() { nacre_rt::net::x(); }"},
        "a fixed address in the tls program": {"tls/program/src/main.rs": "const X: usize = 0x4000_b000_0000;"},
        "an Addr::fixed in rt/src/time.rs": {"rt/src/time.rs": "fn f() { Addr::fixed(1); }"},
    }.items():
        assert run(changes), name


def main():
    if "--self-test" in sys.argv:
        self_test()
        return 0
    found = check(collect(ROOT), lowest_placed())
    for problem in found:
        print(problem)
    if not found:
        print("check-addresses: no program in user/src, rt/src or the tls program names an address it maps at")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
