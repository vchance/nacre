#!/usr/bin/env python3
"""Compares `ipc_round_trip` between two built binaries on one machine.

Runs them in turn, so that drift in the machine hits both alike, and prints
for each the median, the quartiles and the extremes of its runs.

It measures the scheduler's own path, hosted, on a simulated machine: no
processor enters the kernel or leaves it, no page tables change, and nothing
it says is about what a real processor's traps cost.

Usage: bench-compare.py BASE_BINARY BRANCH_BINARY [--runs N]
"""
import argparse
import statistics
import subprocess


def run(binary):
    out = subprocess.run([binary, "--bench"], check=True, capture_output=True, text=True).stdout
    for line in out.splitlines():
        if line.startswith("ipc_round_trip "):
            return float(line.split()[2])
    raise SystemExit(f"{binary} printed no result")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("base")
    parser.add_argument("branch")
    parser.add_argument("--runs", type=int, default=15)
    args = parser.parse_args()
    times = {"base": [], "branch": []}
    for n in range(args.runs):
        # Which goes first alternates too.
        order = ("base", "branch") if n % 2 == 0 else ("branch", "base")
        for name in order:
            times[name].append(run(getattr(args, name)))
        print(f"run {n + 1}: base {times['base'][-1]:.2f} ns, branch {times['branch'][-1]:.2f} ns")
    for name, values in times.items():
        low, _, high = statistics.quantiles(values, n=4)
        print(
            f"{name}: median {statistics.median(values):.2f} ns, quartiles {low:.2f} to {high:.2f}, "
            f"all {min(values):.2f} to {max(values):.2f}"
        )
    change = statistics.median(times["branch"]) / statistics.median(times["base"]) - 1
    print(f"branch against base, medians: {change:+.1%}")
    print("Hosted, on a simulated machine: not the cost of a real processor's traps.")


if __name__ == "__main__":
    main()
