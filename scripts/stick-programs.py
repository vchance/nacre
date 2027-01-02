#!/usr/bin/env python3
"""The programs a full-write laptop stick needs (`scripts/laptop-stick.py --full-write --wasm RUNNER TRANSLATOR ...`, and the `LUA` and
`VECTOR.SO` files beside them), built from the checked-out revision exactly as the boots build them, for GitHub's runners and never for a
person's machine (.github/workflows/stick-programs.yml):

    scripts/stick-programs.py OUTDIR      # needs W1_DIR (scripts/wasm-build.sh, run with WASM_TOOLS=1) and NACRE_CLANG (scripts/posix-toolchain.py)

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


def input_most():
    """The most that the shell reads of a `.wasm` for the translator (`INPUT_MOST` in user/src/bin/shell.rs)."""
    with open(os.path.join(ROOT, "user", "src", "bin", "shell.rs"), encoding="utf-8") as f:
        found = re.search(r"^const INPUT_MOST: usize = (\d+) << (\d+);", f.read(), re.M)
    if not found:
        raise SystemExit("shell.rs: INPUT_MOST is not said as `N << M` any more: change scripts/stick-programs.py")
    return int(found.group(1)) << int(found.group(2))


def doc_licence(tool):
    """The licence text that docs/third-party.md quotes for `tool` (the block after "**The licence of TOOL**"), or None."""
    with open(os.path.join(ROOT, "docs", "third-party.md"), encoding="utf-8") as f:
        lines = f.read().splitlines()
    for i, line in enumerate(lines):
        if line.startswith(f"- **The licence of {tool}**"):
            quoted = []
            for after in lines[i + 1:]:
                if after.strip().startswith(">"):
                    quoted.append(after.strip()[1:].strip())
                elif after.strip() and quoted:
                    break
            holder = re.search(r"copyright holder is named in its `Cargo.toml`: ([^)]+)\)", line)
            said = f"Copyright holder: {holder.group(1)} (named in the Cargo.toml of {tool}).\n" if holder else ""
            return said + " ".join(quoted) if quoted else None
    return None


def known_tools(inputs, most):
    """What is built of the known tools (scripts/known-tools.py, built by scripts/wasm-build.sh with WASM_TOOLS=1) and goes on the stick, by the names the
    stick has (8.3): hexyl as a compiled file (HEXYL.CWM) and, if the translator takes it, as the plain `.wasm` (HEXYL.WSM); jaq as a compiled file only
    (JAQ.CWM: its `.wasm` is over what the translator takes); each with the licence texts of its crates (NOTE-HEX.TXT, NOTE-JAQ.TXT); and the two small
    files that the boots give them to read (SAMPLE.BIN, ORDERS.JSN). Returns (programs, texts, said)."""
    folder = os.path.join(os.environ.get("W1_DIR", ""), "tools")
    if not os.path.isdir(folder):
        raise SystemExit(f"stick-programs: {folder} is not there: scripts/wasm-build.sh must run with WASM_TOOLS=1")

    def read(name):
        path = os.path.join(folder, name)
        if not os.path.exists(path):
            refused = os.path.join(folder, name.split(".")[0] + ".refused")
            why = open(refused, errors="replace").read()[-400:] if os.path.exists(refused) else "not built"
            raise SystemExit(f"stick-programs: {name} was not built: {why}")
        with open(path, "rb") as f:
            return f.read()

    programs, texts, said = {}, {}, []
    programs["HEXYL.CWM"] = read("hexyl.cwasm")
    programs["JAQ.CWM"] = read("jaq.cwasm")
    plain = read("hexyl.wasm")
    if len(plain) <= input_most():
        programs["HEXYL.WSM"] = plain
    else:
        said.append(f"HEXYL.WSM is left out: the plain hexyl.wasm is {len(plain)} bytes, the translator takes at most {input_most()}")
    for tool, name in (("hexyl", "NOTE-HEX.TXT"), ("jaq", "NOTE-JAQ.TXT")):
        text = read(tool + ".notices")
        if b"===== " + tool.encode() + b": LICENSE" not in text:
            # A crate's package need not hold the licence file (jaq's is at the top of its repository, not in the crate): the text that
            # docs/third-party.md quotes for it, as the notice that goes with the program, and said to be so.
            quoted = doc_licence(tool)
            if not quoted:
                raise SystemExit(f"stick-programs: {tool}.notices holds no licence file of {tool} itself, and docs/third-party.md quotes none")
            text = (f"===== {tool}: licence (the crate's package holds no licence file; this is the text docs/third-party.md quotes, of the file "
                    f"LICENSE-MIT of its repository) =====\n{quoted}\n\n").encode() + text
        # Rust's standard library is compiled into every program of this kind: its licence texts (MIT OR Apache-2.0) are those of TRANSLAT-NOTICES.TXT of
        # the same artifact (`scripts/rust-std.py notices`), which goes beside the notes.
        text += (f"\n===== The Rust standard library is compiled into {tool} as well: its licence texts are in TRANSLAT-NOTICES.TXT of the same artifact "
                 f"(keep that file beside this one) =====\n").encode()
        texts[name] = text
    texts["SAMPLE.BIN"] = inputs["in/sample.bin"]
    texts["ORDERS.JSN"] = inputs["in/data.json"]
    for name, data in programs.items():
        if len(data) > most:
            raise SystemExit(f"stick-programs: {name} is {len(data)} bytes, and the shell takes at most {most}")
    return programs, texts, said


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
    # The known tools: hexyl and jaq, built on this runner from the sources pinned by SHA-256 (scripts/known-tools.py), and what they are given to read.
    tool_programs, tool_texts, left_out = known_tools(matrix.TOOLS_INPUT, limit("PROGRAM_MOST"))
    files.update(tool_programs)
    texts.update(tool_texts)
    for line in left_out:
        print("stick-programs: " + line)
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
