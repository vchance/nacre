#!/usr/bin/env python3
"""The outside C of the POSIX layer (docs/design-posix.md 9): picolibc and Lua
in posix/third_party, only the files a build reads, unmodified.

    scripts/posix-third-party.py vendor [--cache DIR]   write posix/third_party from posix/files.txt
    scripts/posix-third-party.py verify [--cache DIR]   every file there is the release's, and no other is there
    scripts/posix-third-party.py licences               every notice is one that was read and accepted
    scripts/posix-third-party.py notices [--check]      posix/THIRD-PARTY-NOTICES
    scripts/posix-third-party.py --self-test

The releases are pinned by SHA-256 and downloaded from the projects' own
places; nothing of them is run here.

The licence check is an allow-list: each comment of a file that speaks of
copyright or licence, with its lines of holders left out, has to be one of
posix/licences.txt, by its SHA-256, under a class of ACCEPTED. A notice nobody
has read is refused, whatever it says. A file with no such comment is named
there too. What is accepted asks only that a notice is kept: no advertising or
acknowledgement clause, no GPL, LGPL or AGPL.
"""

import hashlib
import io
import os
import re
import sys
import tarfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
POSIX = ROOT / "posix"
TREE = POSIX / "third_party"
FILES = POSIX / "files.txt"
LICENCES = POSIX / "licences.txt"
NOTICES = POSIX / "THIRD-PARTY-NOTICES"
# Name in the tree -> the release's version, address and SHA-256.
RELEASES = {
    "picolibc": ("1.8.12",
                 "https://github.com/picolibc/picolibc/releases/download/1.8.12/picolibc-1.8.12.tar.xz",
                 "64e8c412e1c40fa6eb1a72d2b5cdbcbfe6ceca4cbea454edbad54557ffc747fa"),
    "lua": ("5.4.8", "https://www.lua.org/ftp/lua-5.4.8.tar.gz",
            "4f18ddae154e793e46eeab727c59ef1c0c0c2b744e7b94219710d76f530629ae"),
}
ACCEPTED = {
    "BSD-3-Clause", "BSD-2-Clause", "keep-notice", "MIT",
    # A comment that points at a notice another file holds, or only has one of the words.
    "pointer", "not-a-notice",
    # No comment: under picolibc's `Files: *`, a BSD-3-Clause text (COPYING.picolibc).
    "no-notice",
}
DEFAULT_TEXT = TREE / "picolibc" / "COPYING.picolibc"
COMMENT = re.compile(r"/\*.*?\*/|(?:^[ \t]*//[^\n]*\n)+", re.S | re.M)
WORD = re.compile(r"copyright|permission|redistribut|licen[cs]|SPDX|public domain|freely|advertis|acknowledg|warrant"
                  r"|\b[AL]?GPL|\bGNU\b", re.I)
# Words that no line of a file may hold outside an accepted notice, unless that
# line was read and is named in posix/licences.txt.
FORBIDDEN = re.compile(r"(?i:advertis|acknowledg|\bwarrant)|\b[AL]?GPL|\bGNU\b|General Public")
# What makes a line that names a holder more than that: it then stays among the
# notice's words, and the notice is another one.
TERMS = re.compile(r"(?i:permission|redistribut|licen[cs]|public domain|freely|advertis|acknowledg|warrant)"
                   r"|\b[AL]?GPL|\bGNU\b|General Public")
HOLDER = re.compile(r"\s*(copyright\b|\(c\)\s|all rights reserved)", re.I)


class Refused(Exception):
    pass


def normal(comment):
    """A comment's words, without its marks and its lines of holders."""
    lines = [re.sub(r"^\s*(/\*+|\*+/?|//+)?\s?", "", line).replace("*/", "") for line in comment.splitlines()]
    lines = [line for line in lines if not HOLDER.match(line) or TERMS.search(line)]
    return " ".join(" ".join(lines).split())


def notices_of(text):
    """(digest, comment) of each comment of `text` that speaks of a licence."""
    found = []
    for match in COMMENT.finditer(text):
        comment = match.group(0)
        if WORD.search(comment) and (words := normal(comment)):
            found.append((hashlib.sha256(words.encode()).hexdigest(), comment))
    return found


def line_digest(line):
    return hashlib.sha256(" ".join(line.split()).encode()).hexdigest()


def holders(text):
    """The comments of `text` that name a holder of copyright."""
    return [match.group(0).rstrip() for match in COMMENT.finditer(text)
            if re.search(r"copyright|\(c\) *[0-9]", match.group(0), re.I)]


def accepted(path):
    """posix/licences.txt: ({digest: class}, {files with no notice}, {(file, digest of a line)})."""
    digests, bare, read = {}, set(), set()
    for line in Path(path).read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        what, kind, *rest = line.split()
        if kind == "words-read":
            read.add((rest[0], what))
            continue
        if kind not in ACCEPTED:
            raise Refused(f"{path}: {kind!r} is no class that is accepted")
        if kind == "no-notice":
            bare.add(what)
        else:
            digests[what] = kind
    return digests, bare, read


def outside_notices(text, digests):
    """`text` without its accepted notices."""
    for digest, comment in notices_of(text):
        if digest in digests:
            text = text.replace(comment, "\n")
    return text


def judge(name, text, digests, bare, read=frozenset()):
    """What is wrong with the licence of the file `name`."""
    found = notices_of(text)
    wrong = [f"{name}: a notice that was not accepted ({digest}): {normal(comment)[:200]}"
             for digest, comment in found if digest not in digests]
    if not found and name not in bare:
        wrong.append(f"{name}: no notice, and it is not named as a file without one")
    wrong += [f"{name}: a line that was not read ({line_digest(line)}): {line.strip()[:200]}"
              for line in outside_notices(text, digests).splitlines()
              if FORBIDDEN.search(line) and (name, line_digest(line)) not in read]
    return wrong


def listed():
    return [line for line in FILES.read_text().splitlines() if line]


def in_tree():
    """Every file of the tree; a link or an executable is refused."""
    found = []
    for path in sorted(TREE.rglob("*")):
        name = path.relative_to(TREE).as_posix()
        if path.is_symlink():
            raise Refused(f"{name}: a link")
        if path.is_dir():
            continue
        if not path.is_file() or path.stat().st_mode & 0o111:
            raise Refused(f"{name}: not a plain file without an executable bit")
        found.append(name)
    return found


def release(name, cache):
    """{path in the tree: bytes} of the release `name`, its hash checked."""
    version, url, pinned = RELEASES[name]
    base = url.rsplit("/", 1)[1]
    if cache and (Path(cache) / base).exists():
        data = (Path(cache) / base).read_bytes()
    else:
        with urllib.request.urlopen(url, timeout=120) as answer:
            data = answer.read()
    if (found := hashlib.sha256(data).hexdigest()) != pinned:
        raise Refused(f"{base} has SHA-256 {found}, not the pinned {pinned}")
    files = {}
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        for member in archive:
            if member.isfile():
                inner = member.name.split("/", 1)[1]
                files[f"{name}/{inner}"] = archive.extractfile(member).read()
    return files


def releases(cache):
    return {path: data for name in RELEASES for path, data in release(name, cache).items()}


def vendor(cache):
    theirs = releases(cache)
    for name in listed():
        if ".." in name.split("/") or name not in theirs:
            raise Refused(f"{name}: not a file of a release")
        (TREE / name).parent.mkdir(parents=True, exist_ok=True)
        (TREE / name).write_bytes(theirs[name])
    print(f"posix-third-party: {len(listed())} files written")


def verify(cache):
    theirs = releases(cache)
    here, wanted = in_tree(), listed()
    wrong = [f"{name}: in the tree, not in posix/files.txt" for name in sorted(set(here) - set(wanted))]
    wrong += [f"{name}: in posix/files.txt, not in the tree" for name in sorted(set(wanted) - set(here))]
    wrong += [f"{name}: not as the release has it" for name in here if theirs.get(name) != (TREE / name).read_bytes()]
    sources = [line for line in (POSIX / "sources.txt").read_text().splitlines() if line]
    wrong += [f"{name}: a source to compile that is not in the tree" for name in sources if name not in here]
    if wrong:
        raise Refused("\n".join(wrong))
    print(f"posix-third-party: {len(here)} files are the releases', {len(sources)} of them compiled")


def read_files():
    """(name, text) of every file whose licence is judged."""
    return [(name, (TREE / name).read_text(errors="replace")) for name in in_tree() if TREE / name != DEFAULT_TEXT]


def licences():
    digests, bare, read = accepted(LICENCES)
    files = read_files()
    wrong = [problem for name, text in files for problem in judge(name, text, digests, bare, read)]
    if wrong:
        raise Refused("\n".join(wrong))
    print(f"posix-third-party: the notices of {len(files)} files are accepted ones")


def default_licence():
    """The text COPYING.picolibc names `Default-1`."""
    lines = DEFAULT_TEXT.read_text(errors="replace").splitlines()
    for at, line in enumerate(lines):
        if line == "License: Default-1" and lines[at + 1].startswith(" "):
            body = []
            for line in lines[at + 1:]:
                if not line.startswith(" "):
                    break
                body.append("" if line == " ." else line[1:])
            return "\n".join(body)
    raise Refused("COPYING.picolibc has no Default-1 text")


def notices_text():
    by_notice = {}
    bare = []
    for name, text in read_files():
        found = [comment.rstrip() for _, comment in notices_of(text)]
        if not found:
            bare.append(name)
        # Every holder's line goes with the binaries, a licence's words by it or not.
        for comment in dict.fromkeys(found + holders(text)):
            by_notice.setdefault(comment, []).append(name)
    out = ["Notices of the outside C of the POSIX layer. Written by scripts/posix-third-party.py notices.", ""]
    out += [f"{name} {version}: {url}" for name, (version, url, _) in sorted(RELEASES.items())]
    for comment, names in sorted(by_notice.items(), key=lambda item: item[1]):
        out += ["", "=" * 78, "In " + ", ".join(sorted(set(names))), "", comment]
    out += ["", "=" * 78, "Files with no licence text of their own, under picolibc's: " + ", ".join(bare), "",
            default_licence(), ""]
    return "\n".join(out)


def notices(check):
    text = notices_text()
    if not check:
        NOTICES.write_text(text)
    elif not NOTICES.exists() or NOTICES.read_text() != text:
        raise Refused("posix/THIRD-PARTY-NOTICES is stale: run scripts/posix-third-party.py notices")


def self_test():
    digests, bare, _ = accepted(LICENCES)
    good = "/* Permission to use, copy, modify, and distribute this software is freely\n * granted, provided that this notice is preserved. */\n"
    known = {notices_of(good)[0][0]: "keep-notice"}
    assert not judge("a.c", good, known, set())
    # Another holder is the same notice.
    assert not judge("a.c", good.replace("/* ", "/* Copyright 1999 Someone\n * "), known, set())
    for added in ("All advertising materials must display an acknowledgement.",
                  "Under the GNU General Public License."):
        assert judge("a.c", good.replace("preserved.", "preserved. " + added), known, set()), added
        assert judge("a.c", good + f"// {added} Copyright\n", known, set()), added
    # A forbidden notice beside an accepted one, in each shape it can take.
    for added in ("/* Copyright 2020 X, licensed under the GNU General Public License v2 */\n",
                  good.replace("/* ", "/* Copyright 2020 X. All advertising materials must display an acknowledgement.\n * "),
                  "/* GPL-2.0-only */\n",
                  "/* All advertising materials mentioning this must display: X */\n",
                  "int x; // Licensed under the GNU General Public License\n",
                  "# Licensed under the GNU GPL\n"):
        text = added if added.startswith("/* Copyright 2020 X.") else good + added
        assert judge("a.c", text, known, set()), added
    # A line that was read is accepted by its file and its words, and only so.
    line = "int x; // as GNU does"
    assert judge("a.c", good + line + "\n", known, set())
    assert not judge("a.c", good + line + "\n", known, set(), {("a.c", line_digest(line))})
    assert judge("b.c", good + line + "\n", known, set(), {("a.c", line_digest(line))})
    assert not judge("a.c", good + "#if __GNUC__\n#endif\n", known, set())
    # A holder is shipped with the notices, whether or not a licence's words stand by it.
    assert holders("/* Copyright (c) 2002 Someone */\n") == ["/* Copyright (c) 2002 Someone */"]
    assert judge("a.c", "int x;\n", known, set())
    assert not judge("a.c", "int x;\n", known, {"a.c"})
    assert set(digests.values()) | {"no-notice"} <= ACCEPTED and bare
    print("posix-third-party: self-test passed")


def main():
    arguments = sys.argv[1:]
    cache = None
    if "--cache" in arguments:
        at = arguments.index("--cache")
        cache = arguments[at + 1]
        del arguments[at:at + 2]
    try:
        match arguments:
            case ["vendor"]:
                vendor(cache)
            case ["verify"]:
                verify(cache)
            case ["licences"]:
                licences()
            case ["notices"]:
                notices(False)
            case ["notices", "--check"]:
                notices(True)
            case ["--self-test"]:
                self_test()
            case _:
                sys.exit(__doc__)
    except Refused as why:
        sys.exit(f"posix-third-party: {why}")


if __name__ == "__main__":
    main()
