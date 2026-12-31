#!/usr/bin/env python3
"""The nightly's check that a fuzz target did its work (fuzz/floors.txt).

    fuzz-floor.py TARGET LOG SECONDS   the runs libFuzzer reports are at least the
                                       target's floor, scaled to the seconds it ran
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
                name, runs = line.split()
                table[name] = int(runs)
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
        done = re.findall(r"Done (\d+) runs in (\d+) second", f.read())
    if not done:
        return [f"{target}: libFuzzer said no 'Done N runs' (it did not finish its time)"]
    runs, took = int(done[-1][0]), int(done[-1][1])
    # The seconds it took, not the seconds it was asked for: it stops a second late.
    floor = table[target] * max(took, seconds) // BASE
    if runs < floor:
        return [f"{target}: {runs} runs in {took} s, below its floor of {floor} (fuzz/floors.txt): "
                "idle, stopped at a first check, or far slower than it was"]
    print(f"{target}: {runs} runs in {took} s, floor {floor}")
    return []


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


sys.exit(main(sys.argv))
