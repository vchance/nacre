#!/usr/bin/env python3
"""Checks, in the linked release kernel, that key material is wiped.

docs/entropy-and-time.md section 3 and review decision 3 (E5 of
docs/review-entropy-and-queue.md): the random number generator overwrites key
material it no longer needs, in two ways (core/src/entropy.rs):

  * named objects, with volatile writes, in `wipe`, `wipe_words` and
    `wipe_registers`, which are never inlined;
  * the stack its work used, which holds what the compiler spilled and copied
    and no source line names, with `scrub_stack`, called after a function that
    is never inlined has done the work.

A compiler is free to drop a store nothing reads, to inline, and to keep a
value where it likes, so the source cannot show that either happened. This
script reads the disassembly of the image that was linked and fails unless:

  A. `wipe`, `wipe_words`, `wipe_registers`, `scrub_stack`, `chacha20_block`
     and `Blake2s::compress` are functions of the image (not inlined, not
     removed).
  B. Each wipe function stores to memory, and `scrub_stack` makes a frame of
     at least SCRUB_BYTES (read from core/src/entropy.rs), at most 16 bytes
     more, and stores into it.
  C. The functions that hold key material call the wipes at least as often as
     the source does (CALLS below), and the image as a whole does (TOTALS).
     A wipe whose stores were dropped, or which became an ordinary `fill`,
     loses its calls or its function, and fails here or at A.
  D. Every chain of direct calls that reaches `chacha20_block` or
     `Blake2s::compress`, and every call of `entropy_answer` and of the
     `*_unscrubbed` functions, passes through a call whose next call, in the
     same function, is of `scrub_stack`.
  E. For each such call, the deepest chain of direct calls under it uses no
     more stack than `scrub_stack` overwrites. Frame sizes are read from each
     function's own instructions (pushes, and constants taken from the stack
     pointer); a function whose frame is not a constant, or a cycle of calls,
     fails.

What it cannot check, and so does not claim:

  * Registers. A value left in a register stays until the register is used
    again; neither wipe clears registers.
  * The frame of a function that calls `scrub_stack`: only what lay under it
    is overwritten. That is why the work is in functions that are never
    inlined; C and D check that they are there and are followed by a scrub,
    not that the scrubbing function itself holds no secret.
  * "Next" is by address within the function, not by control flow: a branch
    between the call and the scrub that skips the scrub would not be seen.
  * Indirect calls and jumps. A call through a pointer under a scrubbed call
    is listed and its depth is not measured; a sensitive function called only
    through a pointer would be missed.
  * The top of the scrubbed area: `scrub_stack`'s own saved registers and
    return address (at most 16 bytes) overwrite it with values that are not
    zero. What was there is the scrubbed function's return address or the
    registers it saved on entry.
  * That the stores in `scrub_stack` reach every word of its frame (the host
    test `a_read_leaves_no_key_or_output_on_the_stack` runs it), debug builds
    (not optimised: frames are larger than the scrub), panics (a panic stops
    the kernel with its stack as it is), and time: this is the image, not a
    run of it.

Each target is built here, in release: the AArch64 image is an ELF file with
its symbol table. The UEFI image has none, so it is linked again with a linker
map (`cargo rustc ... -- -C link-arg=/map:FILE`), and the script fails if the
code of that image is not byte for byte the code of the plain build.

Needs `llvm-objdump` (`rustup component add llvm-tools`), or an `objdump`
that is LLVM's.

Usage: check-wipe.py [--target TRIPLE]... [--features LIST] [-v]
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGETS = ["aarch64-unknown-none-softfloat", "x86_64-unknown-uefi"]

# Functions by a piece of their mangled name, which holds each path segment
# as its length and its text (in both of rustc's manglings).
ENTROPY = "10nacre_core7entropy"
WIPE = ENTROPY + "4wipe"
WIPE_WORDS = ENTROPY + "10wipe_words"
WIPE_REGISTERS = ENTROPY + "14wipe_registers"
SCRUB = ENTROPY + "11scrub_stack"
CHACHA = ENTROPY + "14chacha20_block"
COMPRESS = "7Blake2s8compress"
ANSWER = "14entropy_answer"
UNSCRUBBED = ["14mix_unscrubbed", "17reseed_unscrubbed", "15read_unscrubbed"]

REQUIRED = {
    "wipe": WIPE, "wipe_words": WIPE_WORDS, "wipe_registers": WIPE_REGISTERS, "scrub_stack": SCRUB,
    "chacha20_block": CHACHA, "Blake2s::compress": COMPRESS, "Scheduler::entropy_answer": ANSWER,
    "Entropy::mix_unscrubbed": UNSCRUBBED[0], "Entropy::reseed_unscrubbed": UNSCRUBBED[1],
    "Entropy::read_unscrubbed": UNSCRUBBED[2],
}
# (caller, callee, least calls): as the source has them.
CALLS = [
    (CHACHA, WIPE_WORDS, 2),        # the working state and the initial state
    (COMPRESS, WIPE_WORDS, 2),      # the message words and the working words
    (UNSCRUBBED[2], WIPE, 1),       # the block the output came from
    (ANSWER, WIPE, 1),              # the bytes
    (ANSWER, WIPE_REGISTERS, 1),    # the result words
]
# (callee, least calls in the whole image).
TOTALS = [(WIPE_WORDS, 5), (WIPE, 8), (WIPE_REGISTERS, 1), (SCRUB, 4)]
# Must lie under a scrubbed call, besides whatever reaches the two primitives.
COVERED = [CHACHA, COMPRESS, ANSWER] + UNSCRUBBED
# Callees that do not return: a panic stops the kernel.
NORETURN = re.compile(r"panic|expect_failed|unwrap_failed|slice_.*_fail|_fail\b|9panicking|handle_alloc_error")


class Failure(Exception):
    pass


def run(command, **options):
    done = subprocess.run(command, cwd=ROOT, capture_output=True, text=True, **options)
    if done.returncode != 0:
        raise Failure(f"`{' '.join(map(str, command))}` failed:\n{done.stdout[-2000:]}{done.stderr[-4000:]}")
    return done.stdout


def objdump():
    """LLVM's objdump: the toolchain's own first."""
    sysroot = Path(run(["rustc", "--print", "sysroot"]).strip())
    candidates = sorted(sysroot.glob("lib/rustlib/*/bin/llvm-objdump*"))
    candidates += [shutil.which(name) for name in ("llvm-objdump", "objdump")]
    for candidate in candidates:
        if candidate and "LLVM" in subprocess.run([candidate, "--version"], capture_output=True, text=True).stdout:
            return str(candidate)
    raise Failure("no llvm-objdump: run `rustup component add llvm-tools`")


def sections(tool, image):
    """{name: (size, address)} of the image's sections."""
    found = {}
    for line in run([tool, "-h", image]).splitlines():
        parts = line.split()
        if len(parts) >= 4 and parts[0].isdigit():
            found[parts[1]] = (int(parts[2], 16), int(parts[3], 16))
    return found


def text_bytes(tool, image):
    """The contents of the code section, as objdump prints them."""
    dump = run([tool, "-s", "-j", ".text", image])
    return "\n".join(line for line in dump.splitlines() if line.startswith(" "))


def build(tool, target, features, scratch):
    """Builds the release kernel for `target`; the image and its symbols."""
    cargo = ["cargo", "build", "-p", "kernel", "--release", "--target", target]
    extra = ["--features", features] if features else []
    run(cargo + extra)
    directory = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / target / "release"
    if "uefi" not in target:
        image = directory / "kernel"
        symbols = []
        for line in run([tool, "-t", image]).splitlines():
            parts = line.split()
            if len(parts) >= 4 and ".text" in parts and re.fullmatch(r"[0-9a-f]{8,16}", parts[0]):
                name = parts[-1]
                if not name.startswith(("$", ".")):
                    symbols.append((int(parts[0], 16), name))
        return image, symbols
    # A PE image has no symbol table: link again with a map, and see that the
    # code is the same.
    image = directory / "kernel.efi"
    plain = text_bytes(tool, image)
    map_file = scratch / f"kernel-{target}.map"
    map_file.parent.mkdir(parents=True, exist_ok=True)
    run(["cargo", "rustc", "-p", "kernel", "--release", "--target", target] + extra
        + ["--", "-C", f"link-arg=/map:{map_file}"])
    if text_bytes(tool, image) != plain:
        raise Failure("the image linked with a map does not have the plain build's code")
    size, start = sections(tool, image)[".text"]
    symbols = []
    for line in map_file.read_text().splitlines():
        match = re.match(r"\s*[0-9a-f]{4}:[0-9a-f]{8}\s+(\S+)\s+([0-9a-f]{16})\s", line)
        if match and start <= int(match.group(2), 16) < start + size:
            symbols.append((int(match.group(2), 16), match.group(1)))
    return image, symbols


def readable(mangled):
    """The path segments of a mangled name, which holds each as its length and
    its text: enough to read, not a demangler."""
    # Without the crate disambiguators (`s`, a base-62 number, `_`), whose
    # digits would be read as lengths.
    mangled = re.sub(r"(?<=[CMX])s[0-9A-Za-z]*_(?=[\dN])", "", mangled)
    parts, at = [], 0
    while at < len(mangled):
        match = re.match(r"\d+", mangled[at:])
        if match and int(match.group()) > 1:
            length, begin = int(match.group()), at + len(match.group())
            word = mangled[begin:begin + length].lstrip("_")
            if len(mangled) >= begin + length and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", word):
                parts.append(word)
                at = begin + length
                continue
        at += 1
    return "::".join(parts) or mangled


class Function:
    def __init__(self, name, start):
        self.mangled, self.name, self.start, self.end = name, readable(name), start, start
        self.frame = 0          # bytes of stack its own instructions take
        self.dynamic = False    # the frame is not a constant
        self.calls = []         # (address of the call, address called)
        self.indirect = 0       # calls through a pointer
        self.pointers = []      # where they are
        self.stores = 0         # stores to memory

    def calls_to(self, functions, piece):
        return [at for at, to in self.calls if to in functions and piece in functions[to].mangled]


def number(text):
    return int(text.replace("#", "").replace("$", ""), 16 if "0x" in text else 10)


def read_x86(function, mnemonic, operands, target_of):
    last = operands.rsplit(",", 1)[-1].strip() if operands else ""
    if mnemonic.startswith("push"):
        function.frame += 8
    elif last == "%rsp" and mnemonic in ("subq", "addq", "andq", "leaq", "movq"):
        match = re.match(r"\$(-?0x[0-9a-f]+|-?\d+),", operands)
        if mnemonic == "subq" and match and number(match.group(1)) >= 0:
            function.frame += number(match.group(1))
        elif mnemonic == "addq" and match:
            # Taking from the stack pointer by adding a negative number.
            function.frame += max(0, -number(match.group(1)))
        elif not (mnemonic == "leaq" and re.match(r"-?(0x)?[0-9a-f]*\(%rbp\)", operands)):
            # The stack pointer moved by a register, or aligned: not constant.
            # (Restoring it from the frame pointer is how such a frame ends.)
            function.dynamic = True
    if mnemonic.startswith("call") or mnemonic.startswith("jmp"):
        if operands.startswith("*"):
            # A jump through a pointer is taken to be a jump table.
            if mnemonic.startswith("call"):
                target_of(True, None)
        else:
            target_of(mnemonic.startswith("call"), number(operands.split()[0]))
    elif re.fullmatch(r"mov[bwlq]", mnemonic) and (match := re.match(r"(\$0x0|\$0|%\w+),\s*(.*)", operands)):
        # Zero, or a register, to memory.
        function.stores += "(" in match.group(2)


def read_arm(function, mnemonic, operands, target_of):
    if mnemonic == "sub" and operands.startswith("sp, sp,"):
        match = re.fullmatch(r"sp, sp, #(0x[0-9a-f]+|\d+)(, lsl #12)?", operands)
        if match:
            function.frame += number(match.group(1)) << (12 if match.group(2) else 0)
        else:
            function.dynamic = True
    elif mnemonic in ("stp", "str") and (match := re.search(r"\[sp, #-(0x[0-9a-f]+|\d+)\]!", operands)):
        function.frame += number(match.group(1))
    elif mnemonic == "mov" and operands.startswith("sp,") and not operands.startswith("sp, x29"):
        function.dynamic = True
    if mnemonic in ("bl", "b"):
        target_of(mnemonic == "bl", number(operands.split()[0]))
    elif mnemonic == "blr":
        target_of(True, None)
    if mnemonic in ("str", "strb", "strh", "stp") and "[" in operands:
        function.stores += 1


def disassemble(tool, image, symbols, x86):
    """The functions of the image, by start address."""
    starts = sorted(set(address for address, _ in symbols))
    names = {}
    for address, name in symbols:
        names.setdefault(address, name)
    functions = {address: Function(names[address], address) for address in starts}
    for address, following in zip(starts, starts[1:] + [1 << 64]):
        functions[address].end = following
    arguments = [tool, "-d", "--no-show-raw-insn", "-j", ".text"]
    if x86:
        arguments.append("--x86-asm-syntax=att")
    current, index = None, -1
    read = read_x86 if x86 else read_arm
    for line in run(arguments + [image]).splitlines():
        match = re.match(r"\s*([0-9a-f]+):\s+(\S+)\s*(.*)$", line)
        if not match:
            continue
        at, mnemonic = int(match.group(1), 16), match.group(2)
        operands = re.split(r"\s+(?:#|//)\s", match.group(3))[0].strip()
        while index + 1 < len(starts) and starts[index + 1] <= at:
            index += 1
            current = functions[starts[index]]
        if current is None:
            continue

        def target_of(is_call, to, function=current, at=at):
            if to is None:
                function.indirect += 1
                function.pointers.append(at)
            # A jump out of the function is a call that does not come back.
            elif is_call or not function.start <= to < function.end:
                function.calls.append((at, to))

        read(current, mnemonic, operands, target_of)
    return functions


def owner(functions, starts, address):
    """The start of the function that holds `address`."""
    low, high = 0, len(starts) - 1
    while low < high:
        middle = (low + high + 1) // 2
        if starts[middle] <= address:
            low = middle
        else:
            high = middle - 1
    return starts[low]


def check(tool, target, features, scratch, verbose):
    x86 = target.startswith("x86_64")
    image, symbols = build(tool, target, features, scratch)
    functions = disassemble(tool, image, symbols, x86)
    starts = sorted(functions)
    # Calls into the middle of a function (there are none in Rust's output)
    # count as calls of it.
    for function in functions.values():
        function.calls = [(at, owner(functions, starts, to)) for at, to in function.calls]
    problems = []

    def named(piece):
        return [f for f in functions.values() if piece in f.mangled]

    # A. The functions are there.
    for label, piece in REQUIRED.items():
        if not named(piece):
            problems.append(f"`{label}` is not a function of the image (inlined or removed)")
    if problems:
        return problems

    # B. The wipes store, and the scrub has its frame.
    source = (ROOT / "core/src/entropy.rs").read_text()
    scrub_bytes = int(re.search(r"pub const SCRUB_BYTES: usize = (\d+);", source).group(1))
    for piece in (WIPE, WIPE_WORDS, WIPE_REGISTERS, SCRUB):
        for function in named(piece):
            if not function.stores:
                problems.append(f"`{function.name}` makes no store to memory")
    link = 8 if x86 else 0
    for scrub in named(SCRUB):
        if scrub.dynamic or not scrub_bytes <= scrub.frame <= scrub_bytes + 16:
            problems.append(f"`scrub_stack` takes {scrub.frame} bytes of stack, not SCRUB_BYTES = {scrub_bytes} "
                            "(and at most 16 more)")
        if scrub.calls or scrub.indirect:
            problems.append("`scrub_stack` calls something")

    # C. The wipes are called.
    for caller_piece, callee_piece, least in CALLS:
        for caller in named(caller_piece):
            count = len(caller.calls_to(functions, callee_piece))
            if count < least:
                problems.append(f"`{caller.name}` calls `{callee_piece}` {count} times, not {least} or more")
    for callee_piece, least in TOTALS:
        count = sum(len(f.calls_to(functions, callee_piece)) for f in functions.values())
        if count < least:
            problems.append(f"the image calls `{callee_piece}` {count} times, not {least} or more")

    # D. Who calls whom, and which calls are followed by a scrub.
    def scrubbed(function, at):
        """The next call in the function after the one at `at` is of
        `scrub_stack`: as the source has it, the call and then the scrub."""
        later = [site for site, _ in function.calls if site > at] + [site for site in function.pointers if site > at]
        return bool(later) and min(later) in function.calls_to(functions, SCRUB)

    callers = {}
    for function in functions.values():
        for at, to in function.calls:
            callers.setdefault(to, []).append((function, at))
    under = {}

    def is_under(start, seen=()):
        """Every call of this function is scrubbed after, or is in a function
        of which that is so."""
        if start in under:
            return under[start]
        if start in seen:
            return True     # a cycle adds no way in
        sites = callers.get(start, [])
        answer = bool(sites) and all(
            scrubbed(function, at) or is_under(function.start, seen + (start,)) for function, at in sites)
        if not seen:
            under[start] = answer
        return answer

    for piece in COVERED:
        for function in named(piece):
            if not is_under(function.start):
                loose = [f"{g.name}+{at - g.start:#x}" for g, at in callers.get(function.start, [])
                         if not scrubbed(g, at) and not is_under(g.start)]
                problems.append(f"`{function.name}` is reached by a call with no `scrub_stack` after it: "
                                f"{', '.join(loose) or 'it has no direct caller'}")

    # E. How deep each scrubbed call goes.
    depths = {}

    def depth(start, path=()):
        """(bytes of stack, indirect calls, why it is not known, the chain)"""
        if start in depths:
            return depths[start]
        function = functions[start]
        if SCRUB in function.mangled:
            # A scrub under a scrub: its frame holds zeroes and nothing else.
            return 0, 0, None, ()
        if start in path:
            return 0, 0, f"a cycle of calls through `{function.name}`", ()
        if function.dynamic:
            return 0, 0, f"`{function.name}` has a frame that is not a constant", ()
        deepest, indirect, unknown, chain = 0, function.indirect, None, ()
        for to in sorted(set(to for _, to in function.calls)):
            if NORETURN.search(functions[to].mangled):
                continue
            below, more, why, under_it = depth(to, path + (start,))
            indirect, unknown = indirect + more, unknown or why
            if link + below > deepest:
                deepest, chain = link + below, under_it
        depths[start] = (function.frame + deepest, indirect, unknown, ((function.name, function.frame),) + chain)
        return depths[start]

    measured = []
    for function in functions.values():
        for at, to in function.calls:
            callee = functions[to]
            if SCRUB in callee.mangled or not scrubbed(function, at) or not any(p in callee.mangled for p in COVERED):
                continue
            below, indirect, unknown, chain = depth(to)
            measured.append((below, callee.name, function.name, indirect, chain))
            if unknown:
                problems.append(f"the stack under `{callee.name}` cannot be measured: {unknown}")
            elif below > scrub_bytes:
                problems.append(f"`{callee.name}` (called by `{function.name}`) uses up to {below} bytes of stack; "
                                f"`scrub_stack` overwrites {scrub_bytes}")
    if not measured:
        problems.append("no scrubbed call was found")
    deepest = max(measured, default=(0, "", "", 0, ()))
    print(f"{target}{' +' + features if features else ''}: {len(functions)} functions, "
          f"{len(measured)} scrubbed calls, the deepest {deepest[0]} of {scrub_bytes} bytes (`{deepest[1]}`), "
          f"{sum(m[3] for m in measured)} indirect calls under them not measured")
    if verbose:
        for below, callee, caller, indirect, chain in sorted(measured, reverse=True):
            print(f"  {below:5} bytes under {caller}: "
                  + " > ".join(f"{name.rsplit('::', 1)[-1]} {frame}" for name, frame in chain)
                  + (f" ({indirect} indirect calls not measured)" if indirect else ""))
        for piece in (WIPE, WIPE_WORDS, WIPE_REGISTERS, SCRUB):
            count = sum(len(f.calls_to(functions, piece)) for f in functions.values())
            print(f"  {count:5} calls of {piece}")
    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--target", action="append", help="a target triple (default: both kernels)")
    parser.add_argument("--features", default="", help="kernel features to build with, e.g. shell")
    parser.add_argument("--scratch", default=str(ROOT / "target" / "check-wipe"), help="where the linker map goes")
    parser.add_argument("-v", "--verbose", action="store_true", help="list every scrubbed call and its depth")
    arguments = parser.parse_args()
    failed = False
    try:
        tool = objdump()
        for target in arguments.target or TARGETS:
            for problem in check(tool, target, arguments.features, Path(arguments.scratch), arguments.verbose):
                print(f"check-wipe: {target}: {problem}", file=sys.stderr)
                failed = True
    except Failure as failure:
        print(f"check-wipe: {failure}", file=sys.stderr)
        failed = True
    if failed:
        sys.exit(1)
    print("check-wipe: the wipes and the scrubs are in the image")


if __name__ == "__main__":
    main()
