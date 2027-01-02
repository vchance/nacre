# Files on disk: a pool that survives a reboot

Status: **accepted** by the owner, 2026-12-20, with all three
recommendations of section 10: the system formats, under the guarded rule
of section 5; a Nacre pool partition type, chosen by type and not by
position; the crash test in CI with three kills a run. **Built**, stages P1
to P4; section 11 says where the code differs from this note.

The note was written against `f5cbb52` and later (`2e9b4af`); sections 1 to
9 describe the code **before** this work. Checked again at `8544cef`: the
claims hold, except that `root.rs`, `kmain.rs` and `test-matrix.py` had
moved by some lines (the root task's sequence is `virtio()`, not lines
818-908).

Goal (owner, "let's do 1"): a file written in one boot is read back in
the next, under QEMU on x86-64, on a virtio-blk disk.

## 1. What exists, from the code

More is built than the status lines say. Inside **one** boot, the file
service already formats a pool on a real virtio-blk partition, writes a
file, is ended, starts again through a kernel range and reads it back.

| Piece | Where | What it does today |
|---|---|---|
| Driver `block` | `user/src/bin/block.rs` | One session, `INFO`/`READ`/`WRITE`/`FLUSH` as calls; `FLUSH` is `T_FLUSH` (`block.rs:429`). Refuses writes on a volatile cache with no flush (`blk/src/admit.rs:125`); a `FLUSH` the device does not offer is `UNSUPPORTED` (`blk/src/call.rs:203`) |
| Storage manager `store` | `user/src/bin/store.rs` | Reads the **whole disk into memory** (`store.rs:71`), parses GPT, keeps writable partitions in disk order (`store.rs:86`), needs at least two (`store.rs:87`). Badge *n* is the *n*th writable partition (`store.rs:114`); the type GUID is carried (`store/src/lib.rs:50`) and never looked at. Byte-wise copies through one page (`store.rs:234`) |
| `files`, disk roles | `user/src/bin/files.rs` | `ROLE_DISK_SERVICE` talks to `store` (`files.rs:396`); `ROLE_DISK_RANGE` talks to the driver with a kernel range (`files.rs:172`, `408`). `DiskDevice` moves up to 64 KiB (16 blocks) per call before storage S1, up to 512 KiB (128 pages) after it (`files.rs`, `DISK_PAGES`; see `docs/design-storage-perf.md` and `docs/storage-waits.md`) and claims `flush: true, volatile_cache: false` whatever the device said (`files.rs:231-240`) |
| Open or format | `files.rs:470-482` | `Fs::open`; on `NotFormatted` it **formats**. Any other error prints `WRONG` and stops |
| Clients | `files.rs:654` (`note`), `665` (`reread`) | `note` creates `/note` = `nacre` durably; `reread` checks it. `note` fails if `/note` already exists |
| Root's sequence | `user/src/bin/root.rs:818-908` | block → store → esp, files(store path) + note → end files → bound → end store → files(range path) + reread → end all |
| Images | `kernel/src/kmain.rs:38-45` | The `block` kernel embeds 5 images (`block`, `store`, `esp`, `files`, `bound`); `MAX_IMAGES` is 17 (`abi/src/lib.rs:1137`). The 17-image test kernel has no room and is untouched |
| Test line | `scripts/test-matrix.py:580-616` | `x86-virtio-blk-q35`, disk made fresh every run (`test-matrix.py:111`), **`snapshot=on`** (`test-matrix.py:597`): QEMU discards every write at exit |
| Engine | `fs/src/fs.rs` | Format zeroes labels, then rings, then writes labels, each flushed (`fs.rs:298-317`), then the first checkpoint (`fs.rs:383`). A checkpoint flushes before and after the root record (`fs.rs:1287`, `1314`) whatever `volatile_cache` says. Power-cut harness: section 24.1 of `docs/filesystem.md` |
| Host tool | `fs/src/bin/nacre-fs.rs` | `mkfs` (new file only), `check`, `ls`, `cat`, read-only by default |

## 2. The gap

1. **Nothing persists.** `snapshot=on` and a disk rebuilt every run.
2. **The format rule is unsafe.** `NotFormatted` means only "no valid
   Nacre label at the first or last block" (`fs/src/format.rs:311`). A
   partition holding FAT, ext4 or anything else is `NotFormatted` and
   would be overwritten (`files.rs:470-482`). Which partition is "data"
   is decided by order, not type (`store.rs:114`); the test disk even
   gives both partitions the ESP type (`test-matrix.py:132`).
3. **The clients cannot run twice.** `note` refuses an existing file.
4. **A second open that finds trouble stops** instead of opening
   read-only, which `docs/filesystem-service.md` section 10 promises
   ("Opening finds only an older root readable": read-only,
   `ROLLED_BACK`).
5. **No crash test at the system level.** The engine's power-cut tests
   are thorough on the host; nothing kills a machine mid-write.
6. **Device facts are invented.** `DiskDevice` hard-codes flush and
   cache (`files.rs:231-240`); `store`'s `INFO` does not pass the
   driver's flags. A write-through device with no `FLUSH` would fail
   every checkpoint (`blk/src/call.rs:203`).
7. **Disk size is capped by `store`'s memory**: it reads the whole disk
   (`store.rs:71`) on a 2048-page budget (`root.rs:836`), so about 6 MiB.

## 3. The first slice

Smallest change that writes in boot 1 and reads in boot 2:

- `files`: replace the open-or-format rule (section 5). Rename `note`
  to a **boot counter**: look up `/boots`; absent means 0; write n+1
  as a durable transaction; print `files: boot n+1 of this pool`.
  `reread` reads `/boots` through the range path and prints the same
  number. Both are existing roles; **no new image**, no kernel change.
- `store`: pick the data partition by a Nacre pool type GUID, not by
  position. The ESP stays badge 1 by the ESP type.
- `test-matrix.py`: give the data partition the Nacre type. Add a line
  `x86-virtio-blk-persist`: copy the disk to a scratch file, run it
  with `snapshot=off` twice; expect `boot 1` and `serving` the first
  time, `boot 2` and `opened` the second. Afterwards extract the data
  partition and run `nacre-fs check` on it on the host: an oracle that
  does not share the boot's code path.

The existing `snapshot=on` line keeps passing unchanged (it always sees
boot 1).

### Embedding

The `block` kernel carries 5 of 17 images (`kmain.rs:38-45`); this
slice adds none (roles of `files`, argument-selected,
`user/src/files.rs:40-53`). The test kernel stays at 17 and does not get
the block programs. Root already chooses the block path when the
`block` image is present (`root.rs:960`). A future slice that wants the
file service in the shell kernel must build a third feature set or
raise `MAX_IMAGES`; not needed here.

## 4. Durability and crash behaviour promised

The contract is `docs/filesystem.md` 10.2, unchanged:

- A commit answered `DURABLE` survives a crash.
- A commit answered without it survives once the next checkpoint
  completes: at most 5 s (`files/src/service.rs:46`), or at once on
  `SYNC`. A crash before that loses it, and only with everything after
  it (prefix rule).
- After any crash the pool opens at its newest complete checkpoint,
  with nothing replayed, and passes `check`.
- Root ends the service with `domain_end` (`root.rs:859`, `901`); that
  is a crash as far as the pool is concerned. Clients that need their
  writes kept use `DURABLE` or `SYNC`, as the boot counter does. A clean
  shutdown request is deferred.

**Cache and flush.** The engine orders by waiting for each write and
then flushing (`fs.rs:1287`, `1314`); it never relies on `FUA`
(`DiskDevice` says `fua: false`). QEMU's default `cache=writeback`
offers a volatile cache and `FLUSH`, which the driver negotiates. The
slice reads the real flags (gap 6): volatile and no flush → open
read-only (driver already refuses writes); write-through and no flush →
`flush()` is a no-op; read-only range → read-only open.

## 5. First-time formatting, without touching anything else

The service formats a partition only when all of these hold:

1. **Type.** `store` handed it out as the Nacre pool type GUID (a new
   GUID, minted once, written in `nacre-store` and the test disk). A
   partition of any other type is never offered to `files` as data. It is
   also the only partition of that type on the disk: with two, none is
   formatted (`docs/storage.md`, since stage S0 of `docs/design-strands.md`).
2. **Blank, or an interrupted format of ours.** Read the two label
   blocks (0 and last) and both root-record rings (blocks 1..65 and the
   65 before the last; `fs/src/format.rs:254-258`, 520 KiB). Allowed:
   every label block is zero or a valid Nacre label, and **every ring
   slot is zero**. That is exactly "never formatted" or "format cut
   before its first checkpoint" (labels are written at `fs.rs:313`, the
   first root record at `fs.rs:383`). A pool that ever checkpointed has
   a non-zero slot and is opened, never formatted.
3. Anything else (a foreign label, damaged label, `Version`, `Corrupt`,
   non-zero rings with no readable root) → **refuse**, log why, serve
   nothing. Recovery is a person's job with the host tool.

The rule is a pure function, `may_format(type_ok, labels, rings)`, in
`nacre-files` with host tests. A format is logged with the
`EXPERIMENTAL` warning (`docs/filesystem.md` 23.2 item 4).

## 6. How it is tested

| Test | Where | Checks |
|---|---|---|
| `may_format` table | host, `nacre-files` | zero disk; FAT boot sector; foreign bytes in ring area only; valid label + zero rings; valid label + one slot; damaged label |
| Type selection | host, `nacre-store` | data chosen by GUID regardless of order; none of that type → no data badge |
| Two boots | `x86-virtio-blk-persist` | `boot 1` then `boot 2`; `serving` then `opened`; host `nacre-fs check` passes on the extracted partition |
| Foreign partition | same line, third boot on a copy whose data partition was overwritten with a FAT volume | `files` refuses with its reason; the FAT bytes are unchanged afterwards (host compares) |
| **Kill mid-write** | `x86-virtio-blk-crash` (section 6.1) | durable commits acknowledged before the kill are present; pool checks clean |

### 6.1 Killing QEMU mid-write

Every boot, after the counter, the client runs a **churn**: 200 durable
commits, each overwriting `/churn` with `(k, blake3(k))`, printing `files: durable k` after each answer. At start it
first reads `/churn` and prints `files: churn found k` (or `none`).

The harness boots, waits for `files: durable K` with K drawn from a
printed seed, sends `SIGKILL` to QEMU, boots again from the same file,
and requires `churn found k` with **k ≥ K** and a matching hash, then
`nacre-fs check` on the host. Any `WRONG`, a refused open, or k < K
fails. Run 3 kills per CI run; `--kills N` locally.

What this proves and does not: killing QEMU drops requests it has not
yet passed to the host, at any point in the service's sequence of
synchronous writes, so it tests the integration (driver, `store`, range
path, engine, durable acknowledgement) under a cut at an arbitrary
moment. The host keeps what QEMU already wrote, so it does **not**
reorder or tear writes the way a power cut can. That half is the
engine's host power-cut harness (394,750 cut disks, `docs/filesystem.md`
24.1), which runs on the same `BlockDevice` contract.

## 7. Memory and size limits

| Limit | Value | Source | Effect |
|---|---|---|---|
| Disk `store` can read | ~6 MiB | whole-disk read `store.rs:71`, 2048 pages `root.rs:836` | Slice 4 reads only the GPT sectors (LBA 0–33 and the last 33) |
| Pool minimum | 256 blocks, 1 MiB | `fs/src/format.rs:51` | The test partition is exactly this; slice 4 makes it 32 MiB |
| `files` budget / heap | 6144 pages / 12 MiB | `root.rs:658`, `files.rs:90` | Node cache 512 nodes (`fs/src/store.rs:209`); free runs held whole in memory (`fs/src/store.rs:19-28`) |
| Transaction | 2 MiB, 4096 items | `docs/filesystem-service.md` 8 | Unchanged |
| Transfer | up to 128 pages (512 KiB) per call since S1 (64 KiB before), two hops on the store path, one request in flight | `files.rs` `DISK_PAGES`, `store.rs` `MAX_PAGES` (both `nacre_blk::SESSION_PAGES`) | Correct; vectored calls and queue depth above 1 are staged in `docs/design-storage-perf.md` |

The slice promises pools up to 256 MiB; larger is measured before it is
promised (free-table and checker cost grow with the pool).

## 8. Deferred

Rings instead of calls; multi-block transfers; one long-lived `files`
instead of two starts a boot; a clean-shutdown request; restart of a
dead service (`docs/filesystem.md` 17.4); booting from the pool (F5);
encryption, mirrors, scrub at boot (F2); NVMe and real hardware (no
function behind a bridge is handed out, `docs/filesystem.md` 4.2); a
GPT writer; AArch64.

## 9. Stages

Line counts are estimates, code then tests.

| Stage | Change | Lines | Test |
|---|---|---|---|
| P1 | Nacre type GUID; `store` selects by type; `may_format`; `files` uses it, and opens read-only on `OlderRoot` (gap 4) | 120 + 150 | host tables; existing block line with the typed disk |
| P2 | Boot counter in `note`/`reread`; persist line; host `check` on the extracted partition; foreign-partition boot | 80 + 120 (Python) | `x86-virtio-blk-persist` |
| P3 | Churn and verify in the client; kill harness with seed | 120 + 120 (Python) | `x86-virtio-blk-crash` |
| P4 | Real device flags through `store` `INFO` and the range path; `store` reads only GPT sectors (`nacre-gpt` gets a reader instead of the whole disk); 32 MiB test disk | 150 + 120 | gpt fuzz/host tests; both QEMU lines on the bigger disk |

P1–P2 meet the goal. P3 is the crash promise. P4 lifts the size cap;
if 200 durable commits crowd the 1 MiB pool's history, do P4 before P3.

## 10. Decisions for the owner

1. **Where the first format happens.** In the system under the rule of
   section 5, or only by the host tool (`nacre-fs mkfs`, extended to a
   partition offset) with the system never formatting.
   *Recommend:* in the system, guarded; an installer needs it later and
   the rule is small and host-tested.
2. **A Nacre pool partition type GUID**, and selecting partitions by
   type rather than order. Changes the test disk and `store`.
   *Recommend:* yes.
3. **Crash test in CI.** Three kills per run (about a minute under KVM)
   or local only. *Recommend:* three in CI, seed printed.

## 11. As built (2026-12-20)

Differences from the sections above.

- **The rule** (`nacre_files::open::may_format`) takes the device and reads
  it, rather than the label and ring bytes. It is stricter than section 5 in
  two ways: a label must be exactly what format writes, for a partition of
  this size; and when **neither** label is there, the **whole** partition
  must be zero, not only the rings, since nothing then says it is ours. A
  first format therefore reads the partition once (32 MiB in the test; 256
  MiB is 65,536 reads and was not measured). A format cut twice, once during
  its first checkpoint and again between zeroing and writing the labels, is
  refused and left to a person.
- **What the rule cannot tell apart**: a format cut before its first
  checkpoint, and a pool both of whose root rings have since been zeroed.
  The second would be formatted, as section 5 accepts.
- **The second start** (through the driver's range) never formats.
- **A refused partition** is served to nobody: the service stays and
  answers `FAILED` to every call, so that its clients are told and do not
  wait. With no partition of the pool type the root task skips the second
  start.
- **The test disk** is 34 MiB (a 32 MiB pool). P4 was built before P3: a
  durable commit keeps about four blocks of history (measured on the host), so
  200 of them would crowd the 126 data blocks of a 1 MiB pool.
- **`x86-virtio-blk-persist`** boots five times: two counted boots, then a
  FAT volume and random bytes in the pool's partition, then a blank
  partition of another type; the last three must leave the partition byte for
  byte.
- **`x86-virtio-blk-crash`** continues one churn across the kills, so each
  boot both checks the last kill and is the next one's target. `--kills N`,
  `--seed N`. It also runs `nacre-fs check` on the pool as the kill left it.
- **In CI** the three machines with a disk run once a day (`daily.yml`), under TCG, not
  KVM: the machine has VT-d, and that under KVM was not tried.

Found on the way, and changed:

- The programs' heap did not merge free large blocks. A file service on a
  pool with history took one more memory object at a time until its
  capability slots were full, and stopped with `Full`
  (`user/src/heap.rs` now merges them).
- The file service on a partition overflowed its 16 KiB first stack; it has
  64 KiB (`user::spawn::DEEP_STACK_PAGES`). The service on a pool in memory
  has the same since its test came within a page of 16 KiB and recovery of a
  pool is deeper than that.
- The root task spun while it waited for a program on the disk, on the one
  core; it sleeps.

Not proven: anything on real hardware; a device with no flush, or a
read-only partition, in QEMU (the flag logic is host-tested); the older-root
read-only open in QEMU (host-tested); pools above 32 MiB; power cuts that
reorder or tear writes at this level (section 6.1).
