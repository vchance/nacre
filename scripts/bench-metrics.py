#!/usr/bin/env python3
"""Measures what the counters cost on the IPC round trip (docs/metrics.md).

Builds the `ipc_round_trip` benchmark of nacre-core twice, with the counters
and with `no-metrics` (which compiles their increments out), then runs the two
binaries alternately, so that drift in the machine hits both alike. Each run
prints the best of several samples; this takes the median over the runs of each
build and reports the difference.

Usage: bench-metrics.py [--runs N] [--max PERCENT] [--gate]

Without --gate it only reports (exit 0). With --gate it exits 1 if the
overhead is above PERCENT (default 2.0) *and* the runs' own spread is under
half of it, so a noisy machine fails nothing: it says the measurement is not
trustworthy and exits 0.
"""
import argparse
import json
import statistics
import subprocess
import sys


def build(features):
    out = subprocess.run(
        ["cargo", "bench", "-p", "nacre-core", "--features", features,
         "--bench", "ipc_round_trip", "--no-run", "--message-format=json"],
        check=True, capture_output=True, text=True,
    ).stdout
    for line in out.splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if message.get("reason") == "compiler-artifact" and message.get("executable") \
                and message["target"]["name"] == "ipc_round_trip":
            return message["executable"]
    sys.exit("no benchmark binary built")


def run(binary):
    out = subprocess.run([binary, "--bench"], check=True, capture_output=True, text=True).stdout
    return float(out.split()[-1])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--runs", type=int, default=15)
    parser.add_argument("--max", type=float, default=2.0)
    parser.add_argument("--gate", action="store_true")
    args = parser.parse_args()
    on, off = build("fake"), build("fake,no-metrics")
    times = {"counters": [], "no-counters": []}
    for _ in range(args.runs):
        times["no-counters"].append(run(off))
        times["counters"].append(run(on))
    on_median = statistics.median(times["counters"])
    off_median = statistics.median(times["no-counters"])
    overhead = (on_median / off_median - 1) * 100
    # How far each build's runs scatter, as a share of its median.
    spread = max(
        (max(v) - min(v)) / statistics.median(v) * 100 for v in times.values()
    )
    print(f"counters    median {on_median:.2f} ns per round trip")
    print(f"no-counters median {off_median:.2f} ns per round trip")
    print(f"overhead {overhead:+.2f}% (spread of the runs {spread:.2f}%, {args.runs} runs each)")
    if args.gate and overhead > args.max:
        if spread > args.max / 2:
            print("the runs scatter too much to trust this measurement; not failing")
            return 0
        print(f"FAIL: the counters cost more than {args.max}%")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
