#!/usr/bin/env python3
"""The official WASI test suite (https://github.com/WebAssembly/wasi-testsuite), the prebuilt tests for `wasm32-wasip1` of its
assemblyscript, C and Rust directories, at one commit and with the SHA-256 of every file, for the boot `x86-full-wasm-testsuite`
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
    "rust/testsuite/wasm32-wasip1/big_random_buf.wasm": "8320840bf525ffc64b6398b57423708a1f96b7f8a66797c429989f1a96e287ec",
    "rust/testsuite/wasm32-wasip1/clock_time_get.wasm": "d91ddb5b4d6386ceb3f121401fa265f6da0d3814526258375f3f4cf726cd411a",
    "rust/testsuite/wasm32-wasip1/close_preopen.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/close_preopen.wasm": "0ef9b28a899847f520b63e5266ab9fcfdc09ed1ce8488a03a0f5b7b3c3e2465e",
    "rust/testsuite/wasm32-wasip1/dangling_fd.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/dangling_fd.wasm": "62c299f001f25f5baef2280db12fbf6e6c3ba3f1ef79cef599ddd52ef2955d99",
    "rust/testsuite/wasm32-wasip1/dangling_symlink.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/dangling_symlink.wasm": "7ec924ec35ed9da6012a4bf5fc7e7c7d59a425bb563d1dda4d2ddc97330cd54a",
    "rust/testsuite/wasm32-wasip1/dir_fd_op_failures.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/dir_fd_op_failures.wasm": "dc1a0d4351f2728e029489fb5ef7e37364e1413430f88b33f84394238e63d455",
    "rust/testsuite/wasm32-wasip1/directory_seek.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/directory_seek.wasm": "4b6020ece01d40972b9f3999bca108d22d2e4252b61d64765806969074a5ffc5",
    "rust/testsuite/wasm32-wasip1/fd_advise.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/fd_advise.wasm": "84518a4c82657ad56ab881303de4cfa4c263ff855b413fd6e50f57f9075bd7a7",
    "rust/testsuite/wasm32-wasip1/fd_fdstat_set_rights.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/fd_fdstat_set_rights.wasm": "587a42c60e4e480c521b67abb8c937f365d1c491fe71d5a4f6a7380acc0fe116",
    "rust/testsuite/wasm32-wasip1/fd_filestat_set.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/fd_filestat_set.wasm": "73dc0d61f3224b99e09ca45969ea485b645814196ca45b1541fcb6433f870fcd",
    "rust/testsuite/wasm32-wasip1/fd_flags_set.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/fd_flags_set.wasm": "06649cef0d83bc04bc2d51977012da107454dac58ced27ecb5176dff51ffa8e4",
    "rust/testsuite/wasm32-wasip1/fd_readdir.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/fd_readdir.wasm": "d63f50d3fc6d2c9ee48926078b180af40daad1d1aa74e12f77c32642544e0617",
    "rust/testsuite/wasm32-wasip1/file_allocate.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/file_allocate.wasm": "729fa0c0b0e3abb2b885af102fb2eeeab0594000c7430dab14298aaa0aa48a9e",
    "rust/testsuite/wasm32-wasip1/file_pread_pwrite.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/file_pread_pwrite.wasm": "52e834dd0d1eba3685f709c0be5e4eedcd31b515d0edd292781738f224dfce55",
    "rust/testsuite/wasm32-wasip1/file_seek_tell.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/file_seek_tell.wasm": "3f73c21f244c3a70c423635c2e8f8234546b0d3c5c7e25e7f5838d20ff598ed2",
    "rust/testsuite/wasm32-wasip1/file_truncation.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/file_truncation.wasm": "e406e5b8c0f802994fc3f93fdc02f55423aea4299c2f3a8118f469841e2b574a",
    "rust/testsuite/wasm32-wasip1/file_unbuffered_write.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/file_unbuffered_write.wasm": "017d34241301075ed21ae78d18527027c39592a2085ad47f9d2c547e6b6830e7",
    "rust/testsuite/wasm32-wasip1/fs-tests.dir/.keep": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "rust/testsuite/wasm32-wasip1/fstflags_validate.json": "e2a1da5d27afa217538785f472bf79183eb3caa7ea527cc85d038fd7048167cc",
    "rust/testsuite/wasm32-wasip1/fstflags_validate.wasm": "67a3954e13a778a898b453a235135529e43adb1c61fbf3fc9273b4804003b535",
    "rust/testsuite/wasm32-wasip1/interesting_paths.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/interesting_paths.wasm": "ab523920bcc7ffaf5e8536c004acaa177e5f2a888e9b86c3c6ade195ec82c916",
    "rust/testsuite/wasm32-wasip1/isatty.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/isatty.wasm": "4b3252cb937ee5b83fc6a0720b6bfb37546b197166a1a17aaab840db0dde3aef",
    "rust/testsuite/wasm32-wasip1/nofollow_errors.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/nofollow_errors.wasm": "cc3b229e71d65ca5c773c3c6bf5bf36d01061f2b84ed1f3cba3444375b9b6890",
    "rust/testsuite/wasm32-wasip1/overwrite_preopen.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/overwrite_preopen.wasm": "b1c835f98b7f70478c0adecb3322e990e7fd660d45f170e0a8be2fce2a8e7767",
    "rust/testsuite/wasm32-wasip1/path_exists.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_exists.wasm": "30efd783d9768697c5ab3275512a982cc96b0bde878a8045b69e29fe1a6dcdfe",
    "rust/testsuite/wasm32-wasip1/path_filestat.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_filestat.wasm": "d2558965d6912c22e22ad66c77730c2ca4a196eea00dd71ffe30a41af2ea8792",
    "rust/testsuite/wasm32-wasip1/path_link.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_link.wasm": "34544eeaf5392f57aca7df05d068e1b27119edc0c81cc91f70b6ce4dfddd48b1",
    "rust/testsuite/wasm32-wasip1/path_open_create_existing.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_open_create_existing.wasm": "9f16843b707cff7aaac734cd9c7b1ce29aacef2b38c976c975720bf7bdba8abc",
    "rust/testsuite/wasm32-wasip1/path_open_dirfd_not_dir.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_open_dirfd_not_dir.wasm": "b6c7cc5ad3f9c6195cd954adfa8dca5cc8ef79404a7c8420784b4ee79795e387",
    "rust/testsuite/wasm32-wasip1/path_open_missing.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_open_missing.wasm": "48d29326646378d0bbdeec923f7e3b66b6faebfe07e7fdf88af54cf930d6254e",
    "rust/testsuite/wasm32-wasip1/path_open_nonblock.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_open_nonblock.wasm": "75179ba3ca7a31854b46d79f953a95e22b575892d788fa9093913fa33d37676c",
    "rust/testsuite/wasm32-wasip1/path_open_preopen.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_open_preopen.wasm": "e90478d3d52e31bfcce92264d285a41ca164ac1411c95f9cf25ee0031d9a9793",
    "rust/testsuite/wasm32-wasip1/path_open_read_write.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_open_read_write.wasm": "c0678d6d5e5a94f8d232eb74b09a7fc7fb2e85fd97daadc67e9cd02ff702ab58",
    "rust/testsuite/wasm32-wasip1/path_rename.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_rename.wasm": "5d81b345de8f47d22d4cecd0d54cd7f9ea2e875f17b45f9c201658d8c81a8f66",
    "rust/testsuite/wasm32-wasip1/path_rename_dir_trailing_slashes.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_rename_dir_trailing_slashes.wasm": "f4581f001603b62595caad2209b5f39a9bf373d92fa4e214b6224ac29f2f3131",
    "rust/testsuite/wasm32-wasip1/path_symlink_trailing_slashes.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/path_symlink_trailing_slashes.wasm": "3ee2dbc172a9374b988f1e6edb20faf339012647e203606f4a54817903b0702a",
    "rust/testsuite/wasm32-wasip1/poll_oneoff_stdio.wasm": "b28b3b204a75712c641e638d2e19e20d0ea238603479f276822a720dbb352cce",
    "rust/testsuite/wasm32-wasip1/readlink.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/readlink.wasm": "89c9b9092e877c77ca1cb56f2f71a101210c85bcac9f58f437a7f4e2bb87b53f",
    "rust/testsuite/wasm32-wasip1/remove_directory_trailing_slashes.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/remove_directory_trailing_slashes.wasm": "81ffd606742e00b2bbe76ae403a79cab0e9c9893b07baf35d67db7b2f17b0407",
    "rust/testsuite/wasm32-wasip1/remove_nonempty_directory.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/remove_nonempty_directory.wasm": "8f0b989cfbe171c6101597702e6ec8dea018e3ef1929d7e3168f45f7cf355016",
    "rust/testsuite/wasm32-wasip1/renumber.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/renumber.wasm": "8460a2176f01216d96bccf5f9648b92368f9b42d99de27082a9f6084779f6b79",
    "rust/testsuite/wasm32-wasip1/sched_yield.wasm": "edf27b2ed7211563fff74c5e5edebe9110c50a1957aba5e4405678f68bd4f979",
    "rust/testsuite/wasm32-wasip1/stdio.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/stdio.wasm": "44f647139bb4e26fcf5759ac5710cef82ae86493f28ab27544ee556e6d7d72a7",
    "rust/testsuite/wasm32-wasip1/symlink_create.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/symlink_create.wasm": "7077b0423b2ec80d3a821d8cb50bd46b884254992ed9c37944657c8678ea2ff3",
    "rust/testsuite/wasm32-wasip1/symlink_filestat.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/symlink_filestat.wasm": "47f733eafc29981fffe515ce427caeb7ec76d98989904d8b31555275e40fed6b",
    "rust/testsuite/wasm32-wasip1/symlink_loop.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/symlink_loop.wasm": "58371727f9300aa8a0b5cbcc76732da9885fe5032f1c33153733913821c3f5dc",
    "rust/testsuite/wasm32-wasip1/truncation_rights.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/truncation_rights.wasm": "d706633f958de49304c9d3550416e9e08fd4436bab25e0e54f2051cec988e3c3",
    "rust/testsuite/wasm32-wasip1/unlink_file_trailing_slashes.json": "aa5bc17cab12ed0c3fc20bc95ee1017d2b50b551882e3ec82e9e8f60dc407b11",
    "rust/testsuite/wasm32-wasip1/unlink_file_trailing_slashes.wasm": "03ee5cbbf13be61a88252d3c2b8c05ed28a01239387266d8704892beb5ef77d4",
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


def wasm_count(*langs):
    """How many modules the table holds (of these languages, or all): a run that has fewer is not the suite."""
    return sum(path.endswith(".wasm") and (not langs or path.split("/")[0] in langs) for path in FILES)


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
