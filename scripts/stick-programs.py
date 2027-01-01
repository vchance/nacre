#!/usr/bin/env python3
"""The programs a full-write laptop stick needs (`scripts/laptop-stick.py --full-write --wasm RUNNER TRANSLATOR ...`, and the `LUA` and
`VECTOR.SO` files beside them), built from the checked-out revision exactly as the boots build them, for GitHub's runners and never for a
person's machine (.github/workflows/stick-programs.yml):

    scripts/stick-programs.py OUTDIR      # needs W1_DIR (scripts/wasm-build.sh) and NACRE_CLANG (scripts/posix-toolchain.py)

It calls the functions of scripts/test-matrix.py (`wasm_tool_files`, `lua_elf`, `plugin_so`), which call scripts/wasm-build.sh, scripts/rust-std.py
and scripts/posix-toolchain.py's clang: there is no second way to build them. Only our own programs and the licence texts that go with Lua, picolibc
and the crates of Wasmtime are written, with a line each of name, size and SHA-256 in `SHA256SUMS`. A file larger than the shell takes ends the run.
"""
import hashlib
import importlib.util
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# The shell reads a program of at most `storage::PROGRAM_MOST` (user/src/bin/shell/storage.rs) and the runner as such; a plugin is a program's library.
PROGRAM_MOST = 8 << 20


def programs_limit():
    """PROGRAM_MOST as the shell has it, so that this file does not keep a second number."""
    with open(os.path.join(ROOT, "user", "src", "bin", "shell", "storage.rs"), encoding="utf-8") as f:
        found = re.search(r"pub const PROGRAM_MOST: u64 = (\d+) << (\d+);", f.read())
    if not found:
        raise SystemExit("storage.rs: PROGRAM_MOST is not said as `N << M` any more: change scripts/stick-programs.py")
    return int(found.group(1)) << int(found.group(2))


def lua_licence():
    """The permission notice at the end of lua.h, as plain text."""
    with open(os.path.join(ROOT, "posix", "third_party", "lua", "src", "lua.h"), encoding="utf-8") as f:
        text = f.read()
    block = re.findall(r"/\*{20,}\n(\* Copyright \(C\) 1994-\d+ Lua\.org.*?)\*{20,}/", text, re.S)
    if len(block) != 1:
        raise SystemExit("lua.h: the licence block was not found (once)")
    return "\n".join(line[1:].lstrip(" ") if line.startswith("*") else line for line in block[0].splitlines()).strip() + "\n"


def main(argv):
    if len(argv) != 2:
        sys.exit(__doc__)
    out = argv[1]
    os.makedirs(out, exist_ok=True)
    spec = importlib.util.spec_from_file_location("test_matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
    matrix = importlib.util.module_from_spec(spec)
    sys.modules["test_matrix"] = matrix
    spec.loader.exec_module(matrix)
    limit = programs_limit()
    runner, translator = matrix.wasm_tool_files()
    files = {"WASMRUN.BIN": runner, "TRANSLAT.BIN": translator, "LUA": matrix.lua_elf(), "VECTOR.SO": matrix.plugin_so("vector")}
    bad = []
    for name, data in files.items():
        if not data:
            bad.append(f"{name} is empty")
        elif len(data) > limit:
            bad.append(f"{name} is {len(data)} bytes, and the shell takes a program of at most {limit}")
    if bad:
        sys.exit("stick-programs: " + "; ".join(bad))
    texts = {"LICENCE-LUA.TXT": lua_licence().encode()}
    for name, path in (("COPYING.PICOLIBC", "posix/third_party/picolibc/COPYING.picolibc"), ("THIRD-PARTY-NOTICES", "THIRD-PARTY-NOTICES")):
        with open(os.path.join(ROOT, path), "rb") as f:
            texts[name] = f.read()
    lines = []
    for name, data in {**files, **texts}.items():
        with open(os.path.join(out, name), "wb") as f:
            f.write(data)
        lines.append(f"{hashlib.sha256(data).hexdigest()}  {len(data):>9}  {name}")
    with open(os.path.join(out, "SHA256SUMS"), "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print("\n".join(lines))
    print(f"stick-programs: {len(files)} programs (each at most {limit} bytes) and {len(texts)} licence files written below {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
