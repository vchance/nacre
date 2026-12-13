#!/usr/bin/env python3
"""Measures how much of the kernel is `unsafe` code, and fails above a limit.

The owner's rule (ARCHITECTURE.md section 14): under 10% of kernel lines are
inside `unsafe`, counted per line, and no `static mut`.

Kernel lines: the non-blank, non-comment lines of the Rust files under
kernel/src and core/src, leaving out test code: core/src/tests/,
core/src/loom_tests.rs, core/src/fake.rs, and any item marked `#[cfg(test)]`.
A line that holds only
comments (`//`, `/* */`, doc comments) or only whitespace is not counted.

Unsafe lines: counted lines inside
  * the braces of an `unsafe { ... }` block (including the `unsafe {` line),
  * the body of an `unsafe fn`, from its signature line to the closing brace,
  * the body of an `unsafe impl` or `unsafe trait`,
  * an `asm!`/`global_asm!`/`naked_asm!` invocation (from the macro name to
    its closing parenthesis), whether or not it is inside an unsafe block.
A line is counted once however deeply it is nested. `unsafe extern "C" { }`
blocks are declarations, and `unsafe` in attributes (`#[unsafe(no_mangle)]`)
is not a block, so neither counts.

Assembly files (.s) pulled in with `include_str!` are not Rust lines and are
all unsafe by nature; they are reported separately and left out of the ratio.

The scanner matches braces while skipping strings, raw strings, chars and
comments (including nested block comments). It is not a parser: it is enough
for this code base's formatting (rustfmt).

Usage: unsafe-lines.py [--max PERCENT] [--root DIR]
Exits 1 if the ratio is above --max (default 10.0).
"""
import argparse
import re
import sys
from pathlib import Path

EXCLUDED_FILES = {"core/src/loom_tests.rs", "core/src/fake.rs"}
EXCLUDED_DIRS = ("core/src/tests/",)
MACROS = ("asm", "global_asm", "naked_asm")


def mask(src):
    """Returns (code, has_code): `src` with comments and string/char contents
    replaced by spaces (newlines kept), and per line whether real code
    (including a string literal) is on it."""
    out = list(src)
    n = len(src)
    i = 0
    code_on = {}

    def blank(a, b):
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    def line_of(pos):
        return src.count("\n", 0, pos)

    while i < n:
        c = src[i]
        two = src[i:i + 2]
        if two == "//":
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif two == "/*":
            depth, j = 1, i + 2
            while j < n and depth:
                if src[j:j + 2] == "/*":
                    depth += 1
                    j += 2
                elif src[j:j + 2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c == "r" and re.match(r'r#*"', src[i:i + 8]) and not (i and (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'r(#*)"', src[i:])
            end = '"' + m.group(1)
            j = src.find(end, i + len(m.group(0)))
            j = n if j < 0 else j + len(end)
            blank(i + len(m.group(0)), j - len(end))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            blank(i + 1, j)
            i = j + 1
        elif c == "'":
            m = re.match(r"'(\\.[^']*|[^\\'])'", src[i:])
            if m:  # a char literal, not a lifetime
                blank(i + 1, i + len(m.group(0)) - 1)
                i += len(m.group(0))
            else:
                i += 1
        else:
            i += 1
    code = "".join(out)
    return code


def match_brace(code, open_pos, o="{", c="}"):
    depth = 0
    for k in range(open_pos, len(code)):
        if code[k] == o:
            depth += 1
        elif code[k] == c:
            depth -= 1
            if depth == 0:
                return k
    return len(code) - 1


def line_starts(code):
    starts = [0]
    for m in re.finditer("\n", code):
        starts.append(m.end())
    return starts


def span_lines(starts, a, b):
    """Line indices covered by character range [a, b]."""
    import bisect
    return range(bisect.bisect_right(starts, a) - 1, bisect.bisect_right(starts, b))


def analyse(src):
    """Returns (counted_lines, unsafe_lines) as sets of line indices."""
    code = mask(src)
    starts = line_starts(code)
    lines = code.split("\n")
    counted = {i for i, l in enumerate(lines) if l.strip()}

    # Test code: `#[cfg(test)]` items are not kernel lines.
    for m in re.finditer(r"#\[cfg\(test\)\]", code):
        k = m.end()
        # skip further attributes
        while True:
            m2 = re.match(r"\s*#\[[^\]]*\]", code[k:])
            if not m2:
                break
            k += m2.end()
        brace = code.find("{", k)
        semi = code.find(";", k)
        if brace < 0 or (0 <= semi < brace):
            end = semi if semi >= 0 else k
        else:
            end = match_brace(code, brace)
        counted -= set(span_lines(starts, m.start(), end))

    unsafe = set()
    for m in re.finditer(r"\bunsafe\b", code):
        k = m.end()
        rest = code[k:]
        if re.match(r"\s*extern\b[^{;]*\{", rest):
            continue  # declarations only
        if re.match(r"\s*extern\b", rest) and not re.match(r"\s*extern\s*(\"[^\"]*\"\s*)?fn\b", rest):
            continue
        # attribute `#[unsafe(no_mangle)]`: preceded by `[`
        if code[max(0, m.start() - 1):m.start()] == "[" or re.match(r"\s*\(", rest):
            continue
        brace = code.find("{", k)
        semi = code.find(";", k)
        if brace < 0 or (0 <= semi < brace):
            continue  # unsafe fn / trait method without a body
        end = match_brace(code, brace)
        unsafe.update(span_lines(starts, m.start(), end))

    for m in re.finditer(r"\b(%s)\s*!\s*\(" % "|".join(MACROS), code):
        op = m.end() - 1
        end = match_brace(code, op, "(", ")")
        unsafe.update(span_lines(starts, m.start(), end))

    return counted, unsafe & counted


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--max", type=float, default=10.0, help="largest allowed percentage")
    ap.add_argument("--root", default=str(Path(__file__).resolve().parent.parent))
    args = ap.parse_args()
    root = Path(args.root)

    total = unsafe_total = 0
    per_file = []
    asm_lines = 0
    for base in ("kernel/src", "core/src"):
        for path in sorted((root / base).rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if rel in EXCLUDED_FILES or rel.startswith(EXCLUDED_DIRS):
                continue
            counted, unsafe = analyse(path.read_text())
            total += len(counted)
            unsafe_total += len(unsafe)
            per_file.append((len(unsafe), len(counted), rel))
        for path in (root / base).rglob("*.s"):
            asm_lines += sum(1 for l in path.read_text().splitlines() if l.strip())

    per_file.sort(reverse=True)
    print("Most unsafe lines (unsafe / counted):")
    for u, t, rel in per_file[:10]:
        print(f"  {rel:45} {u:5} / {t:5}  {100.0 * u / t if t else 0:5.1f}%")
    ratio = 100.0 * unsafe_total / total if total else 0.0
    print(f"Assembly files (not in the ratio): {asm_lines} lines")
    print(f"Unsafe lines: {unsafe_total} of {total} = {ratio:.2f}% (limit {args.max:.2f}%)")
    if ratio > args.max:
        print("FAIL: too much unsafe code", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
