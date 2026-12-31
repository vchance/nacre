#!/usr/bin/env python3
"""The nightly's check that a fuzz target did its work (fuzz/floors.txt).

    fuzz-floor.py TARGET LOG SECONDS   the runs libFuzzer reports are at least the
                                       target's floor, scaled to the seconds it ran,
                                       and its coverage is at least its floor
    fuzz-floor.py --whole              every target of fuzz/Cargo.toml and of the
                                       nightly's matrix has a floor, and the other way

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
    return problems


def main(argv):
    if argv[1:] == ["--whole"]:
        problems = whole()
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
