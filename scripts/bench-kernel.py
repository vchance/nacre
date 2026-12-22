#!/usr/bin/env python3
"""Runs the measurement cases of docs/measurements-2026-12-19.md under Apple's
hypervisor, and tabulates them.

Usage: bench-kernel.py --build IMAGE            build a kernel to measure
       bench-kernel.py --runs N IMAGE [IMAGE..] boot each N times, in turn
       bench-kernel.py --report LOG [LOG..]     tabulate logs already taken

The machine is the matrix's Arm one under the hypervisor (scripts/test-matrix.py),
release, with one core for each of the host's fast cores and never more, one at
a time. Several images are booted alternately, so that drift in the
host hits all alike. Nothing else should be running: the load average is
printed beside each boot.
"""
import argparse
import importlib.util
import os
import re
import statistics
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
spec = importlib.util.spec_from_file_location("matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
matrix = importlib.util.module_from_spec(spec)
spec.loader.exec_module(matrix)


def build(image):
    target = os.path.join(ROOT, "target", "bench")
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--features", "bench",
                    "--target", matrix.ARM_TARGET, "--target-dir", target], cwd=ROOT, check=True)
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"),
                    os.path.join(target, matrix.ARM_TARGET, "release", "kernel"), image], check=True)


def host_cores():
    """The host's performance cores: a guest with more cores than the host can
    run at full speed measures the host's scheduler, not the kernel."""
    if os.environ.get("NACRE_BENCH_CORES"):  # more guest cores than fast host cores: noisier
        return min(int(os.environ["NACRE_BENCH_CORES"]), os.cpu_count())
    fast = subprocess.run(["sysctl", "-n", "hw.perflevel0.physicalcpu"],
                          capture_output=True, text=True)
    return int(fast.stdout) if fast.returncode == 0 else os.cpu_count()


def boot(image, name, timeout):
    machine = matrix.arm(name, host_cores(), gic=3, cpu="host", accel="hvf", memory="512M", release=True)
    machine["command"] = [os.path.abspath(image) if a == matrix.ARM_IMAGE_RELEASE else a
                          for a in machine["command"]]
    machine["scale"] = True
    os.makedirs(matrix.OUT, exist_ok=True)
    return matrix.run(machine, 0, timeout)


def parse(path):
    """{(case, cores): {field: value}} of one boot's log."""
    cases, marks, current, mark, tlbi = {}, [], None, {}, {}
    for line in open(path, encoding="utf-8", errors="replace").read().replace("\r", "").split("\n"):
        if m := re.search(r"bench: begin (\S+) (\d+)", line):
            current, marks = (m[1], int(m[2])), []
        elif m := re.search(r"mark lock (\S+) (\S+) holds=(\d+) hold_ns=(\d+) wait_ns=(\d+)", line):
            mark[f"{m[1]} {m[2]}"] = (int(m[3]), int(m[4]))
        elif m := re.search(r"mark shoot sent=(\d+) wait_ns=(\d+)(?: send_ns=(\d+))?", line):
            mark["shoot"] = (int(m[1]), int(m[2]), int(m[3] or 0))
        elif m := re.search(r"mark tlbi pages=(\d+) local_ns=(\d+) broadcast_ns=(\d+)", line):
            tlbi[int(m[1])] = (int(m[2]), int(m[3]))
        elif "mark end" in line:
            marks.append(mark)
            mark = {}
        elif m := re.search(r"bench: end (\S+) (\d+) (.*)", line):
            row = {k: int(v) for k, v in (f.split("=") for f in m[3].split())}
            if len(marks) >= 2:
                before, after = marks[0], marks[-1]
                delta = {k: tuple(a - b for a, b in zip(v, before.get(k, (0,) * len(v)))) for k, v in after.items()}
                sent, waited, sending = delta.pop("shoot", (0, 0, 0))
                row["shootdowns"] = sent
                row["shoot_wait_ns"] = waited
                row["shoot_send_ns"] = sending
                exclusive = {k: v for k, v in delta.items() if k.startswith("exclusive ")}
                total = sum(v[1] for v in exclusive.values())
                row["excl_hold_ns"] = total
                paging = ("fault", "region_map", "region_unmap", "pager_reply")
                row["paging_hold_ns"] = sum(exclusive.get(f"exclusive {k}", (0, 0))[1] for k in paging)
                for kind in paging:
                    holds, ns = exclusive.get(f"exclusive {kind}", (0, 0))
                    if holds:
                        row[f"{kind}_hold_mean_ns"] = ns // holds
            if current and current[0].startswith("unmap-") and tlbi:
                for pages, (local, broadcast) in tlbi.items():
                    row["tlbi_local_ns"], row["tlbi_broadcast_ns"] = local, broadcast
                tlbi = {}
            cases[current] = row
    return cases


def report(groups):
    """`groups`: {label: [log]}. Median and range of each field over the logs."""
    parsed = {label: [parse(p) for p in logs] for label, logs in groups.items()}
    keys = []
    for runs in parsed.values():
        for run in runs:
            keys += [k for k in run if k not in keys]
    for key in keys:
        print(f"\n## {key[0]} x{key[1]}")
        fields = []
        for runs in parsed.values():
            for run in runs:
                fields += [f for f in run.get(key, {}) if f not in fields]
        for field in fields:
            cells = []
            for label, runs in parsed.items():
                values = [r[key][field] for r in runs if key in r and field in r[key]]
                if values:
                    cells.append(f"{label}: {int(statistics.median(values))} "
                                 f"[{min(values)}..{max(values)}] n={len(values)}")
            print(f"  {field:<28} " + " | ".join(cells))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--build", metavar="IMAGE")
    parser.add_argument("--report", action="store_true")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--timeout", type=int, default=150)
    parser.add_argument("files", nargs="*")
    args = parser.parse_args()
    if args.build:
        build(args.build)
        return 0
    label = lambda p: os.path.basename(p).split(".")[0]
    if args.report:
        groups = {}
        for path in args.files:
            groups.setdefault(re.sub(r"(-\d+)?\.log$", "", os.path.basename(path)), []).append(path)
        report(groups)
        return 0
    groups = {label(image): [] for image in args.files}
    failed = 0
    for n in range(1, args.runs + 1):
        for image in args.files:
            load = os.getloadavg()[0]
            result = boot(image, f"{label(image)}-{n}", args.timeout)
            print(f"{result['name']}: {result['seconds']:.1f} s, load {load:.1f}, "
                  f"{'ok' if not result['problems'] else result['problems']}, {result['log']}", flush=True)
            failed += bool(result["problems"])
            groups[label(image)].append(result["log"])
    report(groups)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
