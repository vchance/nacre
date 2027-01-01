#!/usr/bin/env python3
"""The programs a full-write laptop stick needs (`scripts/laptop-stick.py --full-write --wasm RUNNER TRANSLATOR ...`, and the `LUA` and
`VECTOR.SO` files beside them), built from the checked-out revision exactly as the boots build them, for GitHub's runners and never for a
person's machine (.github/workflows/stick-programs.yml):

    scripts/stick-programs.py OUTDIR      # needs W1_DIR (scripts/wasm-build.sh) and NACRE_CLANG (scripts/posix-toolchain.py)

It calls the functions of scripts/test-matrix.py (`wasm_tool_files`, `lua_elf`, `plugin_so`), which call scripts/wasm-build.sh, scripts/rust-std.py
and scripts/posix-toolchain.py's clang: there is no second way to build them. Only our own programs and the licence texts that go with Lua, picolibc
and the crates of Wasmtime (THIRD-PARTY-NOTICES, which is of `tls` and `wasm/`), of the translator's own crates and Rust's standard library
(`scripts/rust-std.py notices`, which ends the run if a crate has no licence text) and of Lua and picolibc (posix/THIRD-PARTY-NOTICES) are written; `SHA256SUMS`
holds hash and name as `sha256sum -c` reads them, `SIZES.txt` the sizes, `REVISION` the commit. The files of one artifact belong together (each is
hashed by what puts it on a stick). A file larger than the shell takes (programs PROGRAM_MOST, the plugin LIBRARY_MOST) ends the run.
"""
import hashlib
import importlib.util
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
def limit(name):
    """`storage::PROGRAM_MOST` or `LIBRARY_MOST` as the shell has it (user/src/bin/shell/storage.rs), so that this file keeps no second number."""
    with open(os.path.join(ROOT, "user", "src", "bin", "shell", "storage.rs"), encoding="utf-8") as f:
        found = re.search(r"pub const " + name + r": u64 = (\d+) << (\d+);", f.read())
    if not found:
        raise SystemExit(f"storage.rs: {name} is not said as `N << M` any more: change scripts/stick-programs.py")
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
    most = {"WASMRUN.BIN": limit("PROGRAM_MOST"), "TRANSLAT.BIN": limit("PROGRAM_MOST"), "LUA": limit("PROGRAM_MOST"), "VECTOR.SO": limit("LIBRARY_MOST")}
    runner, translator = matrix.wasm_tool_files()
    files = {"WASMRUN.BIN": runner, "TRANSLAT.BIN": translator, "LUA": matrix.lua_elf(), "VECTOR.SO": matrix.plugin_so("vector")}
    bad = []
    for name, data in files.items():
        if not data:
            bad.append(f"{name} is empty")
        elif len(data) > most[name]:
            bad.append(f"{name} is {len(data)} bytes, and the shell takes at most {most[name]}")
    if bad:
        sys.exit("stick-programs: " + "; ".join(bad))
    translate_notices = os.path.join(out, "TRANSLAT-NOTICES.TXT")
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "rust-std.py"), "notices", os.path.join(ROOT, "rust-std", "translate"), translate_notices], check=True)
    texts = {"LICENCE-LUA.TXT": lua_licence().encode()}
    for name, path in (("NOTICES-POSIX", "posix/THIRD-PARTY-NOTICES"), ("COPYING.PICOLIBC", "posix/third_party/picolibc/COPYING.picolibc"),
                       ("NOTICES-RUNNER", "THIRD-PARTY-NOTICES")):
        with open(os.path.join(ROOT, path), "rb") as f:
            texts[name] = f.read()
    with open(translate_notices, "rb") as f:
        texts["TRANSLAT-NOTICES.TXT"] = f.read()
    revision = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, check=True, capture_output=True, text=True).stdout.strip()
    texts["REVISION"] = (revision + "\n").encode()
    sums, sizes = [], []
    for name, data in {**files, **texts}.items():
        with open(os.path.join(out, name), "wb") as f:
            f.write(data)
        sums.append(f"{hashlib.sha256(data).hexdigest()}  {name}")
        sizes.append(f"{len(data):>9}  {name}")
    with open(os.path.join(out, "SHA256SUMS"), "w", encoding="utf-8") as f:
        f.write("\n".join(sums) + "\n")
    with open(os.path.join(out, "SIZES.txt"), "w", encoding="utf-8") as f:
        f.write("\n".join(sizes) + "\n")
    lines = [f"{h.split()[0]}  {z}" for h, z in zip(sums, sizes)]
    print("\n".join(lines))
    print(f"stick-programs: revision {revision}: {len(files)} programs and {len(texts)} other files written below {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
