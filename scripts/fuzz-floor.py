#!/usr/bin/env python3
"""The nightly's check that a fuzz target did its work (fuzz/floors.txt).

    fuzz-floor.py TARGET LOG SECONDS   the runs libFuzzer reports are at least the
                                       target's floor, scaled to the seconds it ran,
                                       and its coverage is at least its floor;
                                       `syscall` has done all it can do, each
                                       thing at least once with success
    fuzz-floor.py TARGET --seeds LOG   the same of what it has done, in the log of a
                                       run over its eight seeds and nothing else
    fuzz-floor.py --whole              every target of fuzz/Cargo.toml and of the
                                       nightly's matrix has a floor, and the other way;
                                       every call of the ABI is one `syscall` makes

Exits 1 with the reason.
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BASE = 300  # the seconds a floor is for


def floors():
    table = {}
    with open(os.path.join(ROOT, "fuzz", "floors.txt")) as f:
        for line in f:
            line = line.strip()
            if line and not line.startswith("#"):
                name, runs, coverage = line.split()
                table[name] = (int(runs), int(coverage))
    return table


def bins():
    with open(os.path.join(ROOT, "fuzz", "Cargo.toml")) as f:
        return set(re.findall(r'^\[\[bin\]\]\s*\nname\s*=\s*"([^"]+)"', f.read(), re.M))


def matrix():
    with open(os.path.join(ROOT, ".github", "workflows", "nightly.yml")) as f:
        text = f.read()
    found = re.search(r"^\s*target:\s*\[([^\]]*)\]", text, re.M)
    return {name.strip() for name in found.group(1).split(",")} if found else set()


def whole():
    table, built, run = set(floors()), bins(), matrix()
    problems = []
    for what, names in (("a target of fuzz/Cargo.toml", built), ("a target of the nightly's matrix", run)):
        for name in sorted(names - table):
            problems.append(f"{name}, {what}, has no floor in fuzz/floors.txt")
        for name in sorted(table - names):
            problems.append(f"{name} has a floor but is not {what}")
    for name in sorted(built - run):
        problems.append(f"{name} is in fuzz/Cargo.toml but the nightly does not run it")
    with open(os.path.join(ROOT, "abi", "src", "lib.rs")) as f:
        abi = f.read()
    with open(os.path.join(ROOT, "fuzz", "fuzz_targets", "syscall", "actions.rs")) as f:
        actions = f.read()
    return problems + unmade(abi, actions)


FIRST = 45  # the calls below this number are made by number (`of` and `other_call`)


def unmade(abi, actions):
    """The calls of the ABI that `actions.rs` does not name, by their constants in the two texts:
    nothing is built, so the pull request that adds a call is told."""
    module = re.search(r"^pub mod call \{\n(.*?)^\}", abi, re.M | re.S)
    numbers = {name: int(number) for name, number in re.findall(
        r"^    pub const (\w+): u64 = (\d+);", module.group(1) if module else "", re.M)}
    if not numbers:
        return ["no call was found in `pub mod call` of abi/src/lib.rs"]
    made = set()
    for what in (r"^const LATER: .*?^\];", r"^pub fn of\(.*?^\}"):
        found = re.search(what, actions, re.M | re.S)
        made |= set(re.findall(r"\bcall::(\w+)", found.group(0))) if found else set()
    problems = [f"call {name} ({number}) of the ABI is never made by the fuzzer: name it in `LATER` of "
                "fuzz/fuzz_targets/syscall/actions.rs"
                for name, number in sorted(numbers.items(), key=lambda item: item[1])
                if number >= FIRST and name not in made]
    last = re.search(r"^pub const LAST: u64 = call::(\w+);", actions, re.M)
    highest = max(numbers, key=numbers.get)
    if not last or last.group(1) != highest:
        problems.append(f"`LAST` of fuzz/fuzz_targets/syscall/actions.rs is not the ABI's highest call, {highest}")
    return problems


def check(target, log, seconds):
    table = floors()
    if target not in table:
        return [f"{target} has no floor in fuzz/floors.txt"]
    with open(log, errors="replace") as f:
        text = f.read()
    done = re.findall(r"Done (\d+) runs in (\d+) second", text)
    if not done:
        return [f"{target}: libFuzzer said no 'Done N runs' (it did not finish its time)"]
    runs, took = int(done[-1][0]), int(done[-1][1])
    # The seconds it took, not the seconds it was asked for: it stops a second late.
    runs_floor = table[target][0] * max(took, seconds) // BASE
    problems = []
    if runs < runs_floor:
        problems.append(f"{target}: {runs} runs in {took} s, below its floor of {runs_floor} (fuzz/floors.txt): "
                        "idle, or far slower than it was")
    # The line libFuzzer ends with: `#N DONE cov: C ft: ...`.
    ended = re.findall(r"DONE\s+cov: (\d+)", text)
    if not ended:
        problems.append(f"{target}: libFuzzer said no 'DONE cov' line")
    else:
        coverage = int(ended[-1])
        if coverage < table[target][1]:
            problems.append(f"{target}: coverage {coverage}, below its floor of {table[target][1]} (fuzz/floors.txt): "
                            "stopped at a first check, or its seeds no longer fit")
        print(f"{target}: {runs} runs in {took} s (floor {runs_floor}), coverage {coverage} (floor {table[target][1]})")
    if target in TELLS_ACTIONS:
        problems += [f"{target}: {problem}" for problem in undone(text)]
    return problems


# The targets that print `actions: ...` whenever what they have not done changes.
TELLS_ACTIONS = {"syscall"}


def undone(text):
    """What the last `actions:` line of a log says was never done, or never with success."""
    lines = re.findall(r"actions: \d+ of \d+ done; never done: (.+?); never with success: (.+)", text)
    if not lines:
        return ["it printed no 'actions:' line (fuzz/fuzz_targets/syscall/actions.rs)"]
    never, failed = (names.strip() for names in lines[-1])
    problems = []
    if never != "none":
        problems.append(f"never did {never}: no input reaches it, so it is not tested")
    if failed != "none":
        problems.append(f"never did with success {failed}: its arguments are never right, so only its refusals are tested")
    return problems


def self_test():
    line = "actions: {} of 3 done; never done: {}; never with success: {}\n"
    last = line.format(3, "none", "none")
    assert undone(line.format(2, "Fault", "Call(4)") + "#7 NEW\n" + last) == []
    assert len(undone(last + line.format(2, "Call(1) Fault", "none"))) == 1
    assert "Call(4) Access" in undone(line.format(3, "none", "Call(4) Access"))[0]
    assert len(undone(line.format(2, "Fault", "Call(4)"))) == 2
    assert len(undone("Done 5 runs in 3 second(s)")) == 1
    abi = ("pub mod call {\n    pub const OLD: u64 = 7;\n    pub const NEW: u64 = 48;\n    pub const NEWER: u64 = 49;\n}\n"
           "pub mod other {\n    pub const ELSE: u64 = 99;\n}\n")
    actions = "pub const LAST: u64 = call::{};\nconst LATER: [u64; 1] = [\n    call::NEW,\n];\npub fn of(n: u8) {{\n    {}\n}}\n"
    assert unmade(abi, actions.format("NEWER", "call::NEWER")) == []
    assert len(unmade(abi, actions.format("NEWER", "0"))) == 1
    assert len(unmade(abi, actions.format("NEW", "call::NEWER"))) == 1
    assert len(unmade("", actions.format("NEWER", "call::NEWER"))) == 1


def main(argv):
    if argv[1:] == ["--whole"]:
        self_test()
        problems = whole()
    elif len(argv) == 4 and argv[2] == "--seeds":
        with open(argv[3], errors="replace") as f:
            problems = [f"{argv[1]}, its eight seeds alone: {problem}" for problem in undone(f.read())]
    elif len(argv) == 4:
        problems = check(argv[1], argv[2], int(argv[3]))
    else:
        print(__doc__)
        return 2
    for problem in problems:
        print(f"::error::{problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
