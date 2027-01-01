#!/usr/bin/env python3
"""The official WASI test suite (https://github.com/WebAssembly/wasi-testsuite), the prebuilt tests for `wasm32-wasip1` of its
assemblyscript and C directories, at one commit and with the SHA-256 of every file, for the boot `x86-full-wasm-testsuite`
(docs/design-wasm-programs.md, stage W2). For GitHub's runners: the files are downloaded from raw.githubusercontent.com at the
commit named below (a commit names its whole tree), and a file whose SHA-256 is not the one in the table ends the run. Nothing is
executed from the download here, and no secret or token is used or sent.

    scripts/wasi-testsuite.py fetch DIR      writes the files below DIR, keeping their paths (`c/testsuite/wasm32-wasip1/lseek.wasm`)

To move to another commit: change COMMIT, rerun with `--print-table` on a runner and check the diff of the table like any other change.
"""
import hashlib
import os
import sys
import time
import urllib.request

COMMIT = "3db7f5d1bf71ef31024aa153807e2f243b2e6d24"
URL = "https://raw.githubusercontent.com/WebAssembly/wasi-testsuite/" + COMMIT + "/tests/"

# path below tests/ : SHA-256
FILES = {
    "assemblyscript/testsuite/wasm32-wasip1/args_get-multiple-arguments.json": "b696924892fb4656d56d966f495883407f1160632982b822a6566eeb33cbc24e",
    "assemblyscript/testsuite/wasm32-wasip1/args_get-multiple-arguments.wasm": "3f95f3c4447f009a001c4fd345e5833c1c20d4e695861e47456a468e638dc968",
    "assemblyscript/testsuite/wasm32-wasip1/args_sizes_get-multiple-arguments.json": "b696924892fb4656d56d966f495883407f1160632982b822a6566eeb33cbc24e",
    "assemblyscript/testsuite/wasm32-wasip1/args_sizes_get-multiple-arguments.wasm": "7ca27e126048e02f20db7fbecd705fd1ab5eabbe2c581e8d4e24fb2a3f6d799a",
    "assemblyscript/testsuite/wasm32-wasip1/args_sizes_get-no-arguments.wasm": "d8d0180476cc3dfcc456dba6c30906c2663c74bba0f3582ea8c630ab8780c937",
    "assemblyscript/testsuite/wasm32-wasip1/environ_get-multiple-variables.json": "2a775cc527cd483a613c8fde975adbf3d618019ae2c0a5ddfef7050635ed99ad",
    "assemblyscript/testsuite/wasm32-wasip1/environ_get-multiple-variables.wasm": "ea009aea81c2a153ed08f4bf7379ab9c3fc760b86c2b074703df06dbb59755d9",
    "assemblyscript/testsuite/wasm32-wasip1/environ_sizes_get-multiple-variables.json": "4901634e709b64bb93df9d5124f998fcaa9f018c531a5764008bab2bc1556efd",
    "assemblyscript/testsuite/wasm32-wasip1/environ_sizes_get-multiple-variables.wasm": "1908bf269b186f10ee9cb7b31c9e5bf9a08fe9efc235a14c5f894a48dd2e066f",
    "assemblyscript/testsuite/wasm32-wasip1/environ_sizes_get-no-variables.wasm": "6602b4e0e6693ef7d3b0c1d3f794ccecb6f2bf25ffaa773ae5137e4d3dcd3458",
    "assemblyscript/testsuite/wasm32-wasip1/fd_write-to-invalid-fd.wasm": "2c84d694471776e7c49fd9edfd233162621ed49a9d5148c400108239c7719617",
    "assemblyscript/testsuite/wasm32-wasip1/fd_write-to-stdout.json": "ff10809a08143886ca7382293be505b0a2241ea698818234ff251f9b48b511c9",
    "assemblyscript/testsuite/wasm32-wasip1/fd_write-to-stdout.wasm": "e1415baf0775740e1869ceb96b39fdb8afcae78b34e0b572d2682232e8a953b7",
    "assemblyscript/testsuite/wasm32-wasip1/proc_exit-failure.json": "4cfb7267e375ac9e5cab2dc34f6584abd9768dac102d66d900337c6fcb2c522c",
    "assemblyscript/testsuite/wasm32-wasip1/proc_exit-failure.wasm": "922778bf601d35ce3f400d72e10646a8a86612f23a76e4e88079b8af680bf9de",
    "assemblyscript/testsuite/wasm32-wasip1/proc_exit-success.wasm": "083e6cbca1bf4c89a14d08954c75078774a3aed70c55a9cc79291f9da75284f9",
    "assemblyscript/testsuite/wasm32-wasip1/random_get-non-zero-length.wasm": "a6d97d2fce30e9b9df191311e3a6ceaf9bf40fc9f6666416e9ab0e0922e4f916",
    "assemblyscript/testsuite/wasm32-wasip1/random_get-zero-length.wasm": "a4130b148fc1a32591b7cc2318f565aedac17414c2fa93481e39f996ff0e87fb",
    "c/testsuite/wasm32-wasip1/clock_getres-monotonic.wasm": "57c973b892fb589fe06727b8993cf1272b43fb6f56b95ce7f88a5f2acb0a6a73",
    "c/testsuite/wasm32-wasip1/clock_getres-realtime.wasm": "158a91656ef5fd583c819aa695f6bfd5c6076d819fa41f0d86dd263faf471441",
    "c/testsuite/wasm32-wasip1/clock_gettime-monotonic.wasm": "e16766bc3aaf1a6cb91c15b6c0ff10ea39386533817474f136af4e319bf43a05",
    "c/testsuite/wasm32-wasip1/clock_gettime-realtime.wasm": "6b5861072a0c40a9569f3c793c5afe83140d5ff83819027aa84de1f51aecd68d",
    "c/testsuite/wasm32-wasip1/fdopendir-with-access.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/fdopendir-with-access.wasm": "d0de79f588efe18612ee64dbdd081737536a6dd57588c71164d5ed4e3e920ff6",
    "c/testsuite/wasm32-wasip1/fopen-with-access.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/fopen-with-access.wasm": "1ffbf3b661b3e87d36c375a4e3dee58d48b3b89688192b5c93f065cb56144f00",
    "c/testsuite/wasm32-wasip1/fopen-with-no-access.wasm": "20c9f5a367ae9e93482dc4b922184d28f6c362f992b4c5987ba7ff642136958d",
    "c/testsuite/wasm32-wasip1/fs-tests.dir/file": "7f83b1657ff1fc53b92dc18148a1d65dfc2d4b1fa3d677284addd200126d9069",
    "c/testsuite/wasm32-wasip1/fs-tests.dir/fopendir.dir/file-0": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "c/testsuite/wasm32-wasip1/fs-tests.dir/fopendir.dir/file-1": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "c/testsuite/wasm32-wasip1/fs-tests.dir/lseek.txt": "924592b9b103f14f833faafb67f480691f01988aa457c0061769f58cd47311bc",
    "c/testsuite/wasm32-wasip1/fs-tests.dir/pread.txt": "f29a78e2b8fd00d8a58cf6ad12636eacd28bdc44cb6353ee31987eaeac60af66",
    "c/testsuite/wasm32-wasip1/fs-tests.dir/writeable/.gitignore": "240a3e0d37d2e86b614063f5347eb02d4f99ca6c254de6b82871ff8d95532a7d",
    "c/testsuite/wasm32-wasip1/lseek.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/lseek.wasm": "a266d4eb0c48697885d46990a57ee6eaf0b2386528119371d6c3d6691ffe3e34",
    "c/testsuite/wasm32-wasip1/pread-with-access.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/pread-with-access.wasm": "f04f2c577680c94b574f7f36a13ff9285c8c880226a4c4680c65500f09c594c2",
    "c/testsuite/wasm32-wasip1/pwrite-with-access.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/pwrite-with-access.wasm": "b3078a4a94b58ada50283b6bc223040b94aca7352a1c9bdfa9d669195e22cab9",
    "c/testsuite/wasm32-wasip1/pwrite-with-append.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/pwrite-with-append.wasm": "1dda9f3b4c4b30354db0ff46a433f0d1b487c7a6e3bb21a6f983cf13336b1b7e",
    "c/testsuite/wasm32-wasip1/sock_shutdown-invalid_fd.wasm": "3b6ca9b9e26492787565d5bf2c1cff19f0c7f2e93a6872096a9f730d47936c8f",
    "c/testsuite/wasm32-wasip1/sock_shutdown-not_sock.wasm": "56fc3340145d6dd0b3b1bcbef2e5ebf26bad4af3932f245dd78446536766e3fe",
    "c/testsuite/wasm32-wasip1/stat-dev-ino.json": "de68d6ae0e28dec1eb27a56a01a9fb95827e4fb48e74d5c43e52ca1809bb8ed0",
    "c/testsuite/wasm32-wasip1/stat-dev-ino.wasm": "6f27b3b7afc0012c0a00a448336447bbf6cb01b6f2ffb1f00e59f4daecbf427f",
}


def get(path):
    """The file, tried three times (a download can fail for a moment); the last failure is raised."""
    for attempt in (1, 2, 3):
        try:
            with urllib.request.urlopen(URL + path, timeout=60) as answer:
                return answer.read()
        except OSError:
            if attempt == 3:
                raise
            time.sleep(5 * attempt)


def wasm_count():
    """How many modules the table holds: a run that has fewer is not the suite."""
    return sum(path.endswith(".wasm") for path in FILES)


def main(argv):
    if len(argv) == 3 and argv[1] == "fetch":
        out = argv[2]
        for path, want in sorted(FILES.items()):
            data = get(path)
            got = hashlib.sha256(data).hexdigest()
            if got != want:
                sys.exit(f"wasi-testsuite: {path}: SHA-256 {got}, not the {want} of the table: not used")
            target = os.path.join(out, path)
            os.makedirs(os.path.dirname(target), exist_ok=True)
            with open(target, "wb") as f:
                f.write(data)
        print(f"wasi-testsuite: {len(FILES)} files of {COMMIT[:12]} written below {out}")
        return 0
    if len(argv) == 2 and argv[1] == "--print-table":
        for path in sorted(FILES):
            print(f'    "{path}": "{hashlib.sha256(get(path)).hexdigest()}",')
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
