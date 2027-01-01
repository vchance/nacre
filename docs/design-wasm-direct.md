# `run tool.wasm`: a raw WebAssembly file, translated on the first start and kept

Status: **a design, for the owner to read and decide; nothing is built.** Written 2026-12-31 for the owner's goal: *"I want to
make wasm a first class citizen in nacre. No different then running any other program."* It is stage W4 of
`docs/design-wasm-programs.md` (section 3, "the translator, as a program with no rights"), now that its two parts exist:
`translate` (`rust-std/translate`, `docs/plan-rust-std.md` section 9) and the runner (`wasm/runner`, `/bin/wasm-run`). Nothing was
compiled or run for this text on the Mac. Marks: **[R]** read in a file named here; **[M]** measured, in a document named here;
**[G]** a guess or an estimate, with what it rests on.

## Summary, in ten lines

1. `run /bin/tool.wasm a b` works. The first start of a file takes a few seconds (2 to 5 s for a file of 100 to 350 KiB, measured
   on Nacre under QEMU without hardware help **[M]**), prints one line saying so, and Ctrl-C stops it. Every later start is as fast as a
   compiled component's is today.
2. The shell does it all. It reads the file once, hashes it, looks in a **store in `.nacre`** of the pool, and if nothing is there it
   starts `/bin/translate` on the bytes it holds, keeps what comes out, and starts the runner.
3. The store is the shell's alone, like the library list and the remembered policies: no program, and no command but its own,
   can write in `.nacre`. Its list is sealed with the same code.
4. `translate` has no right but its input (read only) and one output object, and no place of its own: it runs in the place the
   job has, **before** the run, and its domain is gone before the runner's is made.
5. A damaged or hostile translator can make native code that runs **with the rights of that one run** and nothing more: the
   rights the person gave that file. A `.wasm` is therefore trusted like a program, never called sandboxed.
6. The translator takes up to 48 MiB of the shell's 64 while it works, so it needs a machine with 512 MiB free or more; on a small
   one the person is told to use `nacre-wasm-compile` elsewhere.
7. A remembered policy pins the `.wasm` and the runner, as today. The translator is not pinned: translating gives no rights.
   After a Nacre update the runner changes, so a remembered policy needs its yes again (strict, as today); the translation is
   done again on its own.
8. The store holds at most 64 entries and 64 MiB, the oldest out first; `translation list` and `translation remove` show and empty it.
9. **No kernel, ABI, disk-format or limit change** is needed, for any stage. About 2,700 lines of Rust in five small pull requests.
10. Still lacking afterwards: core modules with WASI 0.1 (most `.wasm` files in the world **[G]**), a name without a path,
    libraries, and speed (Pulley is 11 to 21 times slower than native **[M]**).

### Decisions for the owner (each with my recommendation; section 10 gives the reasons)

| # | Decision | Recommendation |
|---|---|---|
| D1 | Build it this way: the shell translates, in the job's own place, into a store in `.nacre` | **Yes** |
| D2 | After an update, a remembered policy for a `.wasm` needs a new yes (as a compiled component's does today) | **Keep strict**; add `policy renew` later if it is a nuisance |
| D3 | A machine whose shell has 16 MiB (under 512 MiB free at start) cannot translate: a sentence, no fallback | **Accept** |
| D4 | A `.wasm` over about 2 MB is refused (the 4 MiB an output holds): no limit is raised now | **Accept**; raising is a later, separate yes |
| D5 | `/bin/translate` and `/bin/wasm-run` stay files of the pool, trusted like every `/bin` program; how a fresh pool gets them is open | **Decide the install step** (section 7); no expected hash in the image yet |
| D6 | Raw core modules (WASI 0.1) come in stage T5, when `wasi-01` lands | **Yes**; until then most raw files are refused in words |
| D7 | A translation is given up after 10 minutes | **Yes** (a guess; a number I chose) |

## 1. What is there today (facts)

| Part | What | Where |
|---|---|---|
| The shell tells files by content | `nacre_start::wasm::classify` gives `Native`, `Compiled`, `Plain { component }` or `Other`. `Plain` is refused today with `PLAIN` / `PLAIN_MODULE` (a sentence telling the person to run `nacre-wasm-compile` elsewhere) | **[R]** `start/src/wasm.rs`; `user/src/bin/shell.rs` in `launch`, the arm `File::Plain` |
| The shell reads the program once | Into one object (length, 8 bytes, then the file), up to 8 MiB (`storage::PROGRAM_MOST`); "what is read is what is used" | **[R]** `shell/storage.rs` line 797; `design-wasm-programs.md` part 3 |
| The runner | `/bin/wasm-run`, a file of the pool, 1.4 MiB; read and SHA-256-hashed at **each** start (20 to 120 ms under TCG); a change within a boot is said | **[R]** `shell.rs` `read_runner`, `RUNNER_PATH`; **[M]** part 3 |
| The translator | `/bin/translate`, a native program: `run --mem 48M --input A.wasm --output A.cwasm /bin/translate`. It reads the input object, compiles with `nacre_wasm_engine::config` (the runner's own), writes at most 4 MiB into one output object; exit 0 = result, exit 2 = it says why not. 4.9 MiB stripped at `opt-level s`, 7.7 MiB at 2 **[M]** | **[R]** `rust-std/translate/src/main.rs`; **[M]** `plan-rust-std.md` section 8 |
| `--input`, `--output` | The shell reads the input whole (4 MiB at most, `INPUT_MOST`), makes a 4 MiB output object, and after the program ends with 0 writes the output to a file **through `storage::Incoming`, whole or not at all**; refuses an `--output` that would replace the program, its libraries or the runner | **[R]** `shell.rs` `read_io`, `write_output` |
| Memory | The shell has 64 MiB when 512 MiB or more are free at start (16 MiB otherwise). `--mem` programs are paid from the extra 48 first; the input and output objects come out of the shell's own 16. **`translate` works with `--mem 48M` for any input handed over; `--mem 64M` never starts** | **[R]** `filesystem-service.md` "The shell's memory"; **[M]** `plan-rust-std.md` section 9 |
| `.nacre` | A folder of the pool that only the shell writes: the library list and copies (`.nacre/libraries`, `lib-<hash>`), and on `policy-allow` the policies (`.nacre/policies`, `pol-<hash>`), sealed by `nacre_linker::list::seal`/`unseal` (head, digest; a list that is not whole gives **no** list). Every other command refuses it; no `--write` is handed the top folder or `.nacre`; a component's filesystem answers `no-entry` for it; `restore` of it is refused. A stick's `.nacre` is not looked at | **[R]** `linker/src/list.rs`; `design-shared-libraries.md` 12.3; `design-wasm-programs.md` part 2c; `origin/policy-allow:docs/design-policy-file.md` 5 and 12 |
| Places | The shell has 8 job places (`RUNNING`), 2 with the USB programs (`RUNNING_WITH_USB`). A job takes one place and one kernel domain. The kernel has 16 domains and 64 threads, and `full` uses 13 domains | **[R]** `shell.rs` lines 64 to 69, `free_place`; `design-program-limits.md` section 1 |
| The measured cost of translating | 134 KiB, 340 functions: 2.4 s, 17M worked. 354 KiB, 615 functions: 5.3 s, 35M. 1.8 MiB, 2,261 functions: 21 s, **failed at 54M**. Under QEMU TCG; the same kind of work on Linux is about 15 times faster (1.0 s for a 1 MB made-up file) | **[M]** `plan-rust-std.md` sections 8 and 9 |

## 2. The whole path

```
run [options] /bin/tool.wasm args
 shell  read the file once; classify; it is a plain component                      (today: refused here)
 shell  check up front: a place is free, the run's own --mem would fit, /bin/translate and /bin/wasm-run are there
 shell  hash the .wasm (SHA-256); read `.nacre/translations`; look for  (wasm hash, this translator's hash)
   hit  read the copy, hash it, compare with the list, classify it, `fits()`      -> the file is a compiled component
  miss  say one line; start /bin/translate IN THIS PLACE with those same bytes (read only) and an empty output object;
        wait, watching Ctrl-C and the clock; on exit 0 take the bytes, check them (classify, `fits()`, size);
        keep them (copy first, then the list, one commit); the translator's domain is gone
 shell  go on exactly as for a compiled component: runner read and hashed, policy, --mem, console, folders
```

Three rules of the shape:

- **One read, one file.** The bytes the shell classified are the bytes it hashes and the bytes it hands to the translator. The
  translator is given the **same object** derived read-only, not a second read of the path (`--input` reads by path today;
  this path must not). A file changed while this happens cannot make the hash and the input differ.
- **No new right.** The shell gives the translator what `--input`/`--output` give today and nothing else (section 3).
- **What runs is what was kept.** On a miss the shell runs the bytes it just checked; it does not read the store again.

## 3. The store, and what makes it safe to run from

### 3.1 Where, and under what key (question 1)

**Where:** `.nacre/translations` (a sealed list) and `.nacre/tr-<hex of the wasm's hash>` (the result). The pool only, never a
stick: a `.wasm` on a stick is read from the stick, translated, and kept in the pool under its hash (the stick's identity plays no
part). Every rule that keeps programs away from `.nacre` for the library list holds for this list and these copies, with no change:
no command but `translation`, no `--write`, no component filesystem, no `restore` **[R]** (sources in section 1).

**The entry** (the list is a sibling of `linker/src/list.rs`: `nacre_linker::translations`, about 450 lines, the same head, seal,
"what is read must be what `write` makes"):

```
tr  WASM-SHA256  TRANSLATOR-SHA256  COPY-SHA256  SIZE  NAME-HINT
```

- **The key is the wasm's hash and the translator's hash.** The translator's hash carries everything that changes the output:
  the Wasmtime version (48.0.12), the `Config` (it is `nacre_wasm_engine::config`, compiled into the translator), the target
  (`pulley64`) and later the CPU baseline of a native build (W5, a different translator binary). No separate "configuration" and
  "CPU features" fields are kept: they cannot differ without the binary differing. **[G]** that is enough; the one cost is that any
  rebuild of `translate` (every Nacre update) makes earlier entries stale, so each file is translated again once after an update.
  I accept that cost: it is seconds, and it is the only rule that also replaces code made by a translator with a known bug.
- **Stale entries** (another translator hash) are not used, are shown by `translation list`, and are removed by the next insert.
- **The hit is also checked by the file itself:** `classify(copy).fits()` (Wasmtime's major version, the processor) and the runner's
  own load check (`wasm/runner`: version and settings, again) **[R]** `design-wasm-programs.md` part 3. Three independent answers,
  two of them not the shell's.

### 3.2 Who checks what at each start

| Step | By | Check | Cost |
|---|---|---|---|
| The `.wasm` | shell | SHA-256 of the bytes that will be translated | 0.3 MiB: negligible **[G]** |
| The list | shell | unseal: head, digest, rules of the lines; a list that is not whole is **no list** (every file is translated, nothing kept, said once) | one read of about 10 KiB |
| The translator | shell | SHA-256 of `/bin/translate`, **once per boot** (first use), kept in the shell like `self.runner`; a change within the boot is said, as for the runner | 5 MiB: about 0.1 to 0.5 s under TCG once per boot **[G]** from the runner's 20 to 120 ms per 1.4 MiB **[M]** |
| The copy | shell | SHA-256 equals `COPY-SHA256`; `classify`/`fits` | 0.2 to 3 MiB per start: tens of ms **[G]** |
| The runner | shell, runner | hashed each start (as today); the runner checks version and target again | as today **[M]** |

A fast start costs the reads and hashes above, **[G]** 50 to 150 ms under TCG, less on hardware. It measures nothing yet: the
boot of T3 prints it.

### 3.3 What can reach what (question 1, the attackers)

| Who | What they can do | What stops the rest |
|---|---|---|
| Can write the `.wasm` only (a file in an ordinary folder, a download, a stick) | Make a file that is translated and run with **the rights the person gives that start** | The person starts it, with the options or the policy they choose. A changed file is another hash: a remembered policy for the old one is refused (`it has changed since`). They cannot name a store entry: the key is the file's own hash |
| Can write ordinary folders (a program given `--write`) | Replace or add `.wasm` files; make the person's next start of a known name a different program | Same as for native programs: the same `run /bin/tool` is replaced by a new ELF today. The store is not reachable: `.nacre` is never handed for writing **[R]** |
| Makes the person run very many different `.wasm` | Push good entries out of the store (the cap, section 8) | Costs a translation again. Nothing else |
| Writes the drive from another system | Replace an entry and the list's digest, or `/bin/wasm-run` itself | **Not stopped**, and no worse than replacing any program or the runner: the library list says the same (`design-shared-libraries.md` 12.3). Signed boot (`design-signed-boot.md`) is the answer for all of them together, not for this store alone |
| Compromises `translate` (a bug in Cranelift reached by a crafted `.wasm`) | See 3.4 | See 3.4 |

### 3.4 A compromised translator, plainly

`translate` parses hostile input with the largest and most complex code in the system (Cranelift, about 25 to 40 outside crates
more than the runner **[G]** from `design-wasm-programs.md` section 5), and its output is **native-class code run by the runner**
(Wasmtime trusts the contents of a compiled file; loading checks the version and settings, not that the code is sound; a damaged
or forged file "is not reliably refused" **[R]** `plan-rust-std.md` section 9).

What a compromised `translate` **can** do:

1. Take over its own domain, and with it: its 48M, the one object it reads, the one it writes, the console it was lent (it can
   print, and read a key typed during the translation; section 4 says what the shell does about that), the clock every program has.
2. Write **any bytes** into its output. The shell keeps them under the hash of **that** input, and runs them in the runner.
   So: for that one `.wasm`, **the code that runs is whatever the attacker wants**, with the rights of the run the person
   started: its `--mem`, its console, its `--read` and `--write` folders (and later its network). The same as if the author had
   sent a native ELF with the same `run` line.
3. Make the entry of that one file wrong for good (until removed or the translator changes).

What it **cannot** do, and why:

- **Touch another file's entry, the list, or any other file.** It holds no file service session, no folder, no path. The shell alone
  writes the store, after the exit, from the output object, keyed by the input it gave.
- **Outlive the run.** Its domain ends; its budget is returned; nothing of it stays.
- **Get rights beyond the run's.** A `.wasm` that is run has always been "the program the person chose"; the translator is
  in that file's trust, not above it. `wasm-run` holds exactly what a native program started with those options holds.
- **Be a shortcut around a remembered policy.** The policy pins the `.wasm`'s hash and the runner; a crafted translation is still
  a translation of that hash, run with the policy's rights, no more.

**So the person is told the truth** (as the shell already does for components): a `.wasm` is run as a program, with the
rights of the run; WebAssembly's own isolation is a second wall that may fail with the compiler, never the first.
This is the same sentence `design-wasm-programs.md` part 3 uses for a compiled component: it is not new.

### 3.5 Why the translator gets no right but its input and output

It reads untrusted bytes and nothing it does needs more. It needs no folder (the input is an object), no network, no file
service, no other program's endpoint, no `CONTROL`. It is started by the same code as every program, with a start block that
carries: console, budget, the input (`kind::FILE`, named `input`), the output (`kind::OUTPUT`, named `output`), arguments. That is
what `x86-full-translate` runs today **[R]** `scripts/test-matrix.py` near line 6990.

## 4. What the person sees (question 2)

```
> run /bin/tool.wasm a b
tool.wasm: first start of this file: translating it (340 KiB) and keeping the result. A few seconds; Ctrl-C stops it.
tool.wasm: translated in 5 s and kept (0.7 MiB).
...the program's output...
> run /bin/tool.wasm a b
...the program's output, at once...
```

**Time.** A line before the work, with the size, and no guessed seconds: the measured times go with the number of functions,
which the shell does not know **[M]** (2.4 s for 340 functions, 21 s for 2,261). The one line after says the real time. While it waits the
shell prints nothing more (no dots: a console line the program could interleave with). `translation list` shows what it cost.

**Ctrl-C.** In the shell's wait: the shell polls its console every 20 ms already **[R]** `LOOK_NS`. It ends the translator's
domain, keeps nothing, prints `tool.wasm: translation stopped; nothing was kept`, and is at the prompt. This is the shell's own
job, not the program's, so the rule of `terminal.md` ("a program that neither reads nor watches is not ended by Ctrl-C") does
not apply: the shell ends its child. **[G]** that `attended` can do this while the child holds the console; the shell already
ends a child with `end N`; to be proved by a boot with a typed Ctrl-C.

**The console during the translation.** The translator is lent the console only to print its one line of error and its two lines
of facts. **Recommendation:** lend it the console as any program gets it, and the shell prints its own lines in place of the
translator's (the translator's lines are not forwarded: the shell takes the exit code, and a fixed short text for each code).
The residual (a taken-over translator can print or read a key during the wait) is named in 3.4; cutting it needs a write-only
console capability, which is not in the system today **[G]**, so it is not part of this design.

**When it goes wrong**, each a sentence and no start:

| Case | What the person sees | Notes |
|---|---|---|
| The file is not a component the translator takes | `tool.wasm: cannot be translated: <sanitised compiler line>` (control characters and direction marks replaced, 500 characters, as `translate` does today **[R]**) | exit 2 |
| The memory is not enough **for the translator** | `tool.wasm: too big to translate with the memory free now (48 MiB needed, N free; jobs holding memory: `list`)` | the shell asks for 48M when the file is over 256 KiB, 24M under it, and tries 48M once if the first says "out of memory" (needs a distinct exit code: 3, **one line in `translate`**) |
| The file is too large for the translator's bounds | `...over 4 MiB in, or the result over 4 MiB` | the limits of `INPUT_MOST` and the output, section 6 |
| The shell has 16 MiB (under 512 MiB free at boot) | `this machine's shell cannot translate (it needs 48 MiB of memory for the work): translate elsewhere with nacre-wasm-compile, and run the .cwasm` | D3. The smallest file needed 17M **[M]**, more than the 16 |
| Disk full | The run goes on with the bytes in memory; after it starts: `tool.wasm: could not keep the translation (no space); it will be made again next time` | the shell holds the result whole, so the run does not need the store |
| Read-only pool (`READ_ONLY` after a failure) | the same, `the pool is read-only` | every entry is then always a miss; each start says it |
| No pool (`self.files` false) or files `off` | refused as any file program is: there is no `/bin/translate` to start (`there is no file system`) | a stick alone is not enough: the translator is a file of the pool (section 7) |
| From a stick | works: read from the stick, result kept in the pool | the stick may be removed after the read: the shell holds the bytes |
| From a read-only place (a stick with its switch, a kept file) | works: the translation only reads the file | |
| The `.wasm` is damaged midway | as the first row | |
| Translation takes too long | after 10 minutes: `tool.wasm: gave up after 10 minutes` | D7 |

## 5. Memory (question 3)

Translating and running come out of the same pool of the shell's **64 MiB** (when the machine has the room), **one after the other,
never together**. The shell decides in the order:

1. **Before anything is started**, it checks that the *run* would fit: the component's object (the result is up to 4 MiB, held by the
   job until the end **[R]** part 3), the runner's read, the `--mem` asked (or the component's 8 MiB) against what is free
   **after the translator has returned its own**. A `--mem 70M` is refused **before** a 20-second translation, not after.
2. It asks for the translator's `--mem`: **24M for a file under 256 KiB, else 48M**, less if less is free only when the estimate
   `translate` itself uses (2 bytes per byte of input, 4 KiB per function) still fits. 48M is *all* of the extra 48 MiB that are
   kept for `--mem` programs **[R]**: while it works no other `--mem` program can start (programs that need no `--mem` are
   unaffected: they take from the shell's 16). That is the cost of the design, and it is short.
3. The translator's memory, the input object (the same object as the program read: no second copy) and the output object
   (4 MiB + header, from the shell's own) are given back when it ends.
4. The run then takes its own `--mem` as any component does. **`--mem` is for the program and not for the translation**: a
   person never has to give a larger `--mem` because the file is new.

**Programs that are running at the time** keep what they have; the translator takes only what is free. If it is less than needed
the person is told how much is free and to look at `list`; the shell does not wait, does not end anything, and does not queue.
The running programs go on being scheduled during the translation: the shell waits by polling, as for any foreground program.

**What does not fit:** a file of 1.8 MiB with 2,261 functions failed at 54M **[M]**; a 3,600-function 0.9 MiB file needed 48M;
100,000 operand values need more than 102 MiB. So "a few hundred KiB, up to about a thousand functions" works; beyond, the
sentence above. The bound that `translate` computes before it starts (2 bytes and 4 KiB) is a lower one, so it says "needs at
least". This design cannot widen it without a limit change (shell budget, or `--mem` above 48M): not proposed (D4).

## 6. Places (question 4)

The kernel's 16 domains and 64 threads are given out (`full` uses 13 of 16 domains; the shell keeps 8 places, 2 with USB) **[R]**.
The translator therefore needs **no new place**:

- A `run` takes **one place** (a slot of `jobs`) before it starts anything, as today (`free_place`). The translation is the
  job's **first half**: the place holds `translate`, and when it has ended and the shell has reaped it, the **same place** holds the
  runner. `list` shows `tool.wasm (translating)` and then `tool.wasm`. No second place, no second job number.
- **Domains**: the translator's is created and ended before the runner's is created (the shell waits for the reaped exit; a
  domain's end is stepped and frees its slot in steps **[R]** `limits.md`, "A domain's end is stepped"). If the slot is not free yet,
  the shell retries shortly, as `take_on` does today for any start. The two are never alive together, so the translation costs no more
  than the run would have: one domain, one thread.
- If there is **no free place** the shell says so **before** translating (the check of step 1), so no work is lost to a full table.
  If another program has taken the last domain in between (a driver restart), the result is kept and the person is told:
  `translated and kept; no room to start it now: run it again`.
- The `tls` helper is the model: the shell starts a helper in its own place, for one job, waits, ends it. Nothing here adds a
  program that runs beside the others.

## 7. The translator and the runner: in the image or on the pool (question 7)

| Choice | Size | What it costs | Trust |
|---|---|---|---|
| **Files of the pool** (`/bin/translate`, `/bin/wasm-run`), as the runner is today | 4.9 to 7.7 MiB and 1.4 MiB, **not in the image** | A pool must have them. The program file limit is 8 MiB (`PROGRAM_MOST`), so the 7.7 MiB build just fits and the 4.9 MiB one (`opt-level s`) fits; choose `s` | A file of `/bin`, hashed when used, once per boot (translator) or each start (runner). **What is not caught:** a replacement before the boot or at the first use |
| In the kernel image | +6.3 MiB, and every kernel build would build Wasmtime and Cranelift | `MAX_IMAGES = 24` is a count, not bytes; **the kernel image's byte limit I did not find in the code** **[G]** none named; it is the boot medium that would hold it | Only an image change replaces them |
| An expected hash in the image, files in the pool | 64 bytes | A build that knows the hashes of two files that are built later; a change per release | Closes the gap "replaced before the boot" |

**Recommendation (D5): files of the pool; trust by hash as the runner's; no expected hash yet.** The translator is
in the same trust class as the runner (3.4 point 2): whoever can replace `/bin/translate` could replace `/bin/wasm-run`, and both
run with the run's rights. So: **one decision for both**. The changes that follow from it are small:

- The refusal "`--output` would replace the runner" **also names `/bin/translate`**, and a component's policy may not `--write`
  over it (the same line as for the runner in `policy.rs`), with the same sentence (`the program could change the translator`).
- A boot with no `/bin/translate` says `a WebAssembly file is translated by /bin/translate, which is not on this machine: put it
  in the pool's /bin` (the sentence of `read_runner`, for the other file).
- **Open, and it matters for "first class":** how does a **fresh** pool get `/bin/wasm-run` and `/bin/translate`? I found them
  put there by the test matrix (`scripts/test-matrix.py` near line 6981) and no install step in the code I read. If
  a person must copy two files before `run x.wasm` works, it is not "like any other program". Before T3 is announced, the
  installed pool must carry them (an installer step, or a `nacre` release directory copied on first boot). This is the owner's
  decision: it is a packaging decision, not a kernel one.

## 8. How much is kept, and for how long (question 6)

- **Bounds:** 64 entries, 64 MiB of copies together (a list of 64 lines is under 16 KiB, far under the list code's 96 KiB). **[G]**
  the numbers: a typical copy is 0.2 to 3 MiB **[M]**; the pool's size is not assumed.
- **Thrown away:** the **oldest insert first** (a first-in-first-out order, kept by the order of the lines). There is no "least
  recently used": it would write the list at every fast start. Stale entries (another translator) go first, at the next insert.
  Nothing is removed by age: this system has no clock it may trust (`docs/design-accurate-time` is a separate matter).
- **Commands** (the shell's, refused to everything else; each rewrites the list whole):

```
translation list                 each entry: file hash (first 16 digits), name hint, size, the translator (current / stale), copy ok/damaged
translation remove HASH|stale|all   HASH is the digits printed by list; `all` also sweeps copies nothing names
```

- **History.** The pool keeps old versions of files. A copy is made to be rebuilt, so it must not fill the pool with old
  versions: the shell writes copies with the mark `NO_HISTORY` if its session may set marks, and **[G]** that is not checked here
  (`storage/past.rs` reads the mark; the writer was not looked for): T2 finds out, and if it cannot, says so in its pull request.
- **A power cut.** As the library list: the copy is written first and is whole or absent (`Incoming`); the list is replaced whole in
  one durable commit; a cut leaves the old list and at worst a copy nothing names, swept by the next insert or `remove all`. A copy
  that is torn fails its hash: the entry is a miss, and is replaced. **A cut during the translation** loses only the translation.
- **A damaged list** is no list: each start says so once, translates, keeps nothing, and `translation remove all` sets it aside as
  `translations.damaged` (as `library remove all` does).

## 9. Together with remembered policies (question 5)

From `origin/policy-allow` (`design-policy-file.md` section 12): an entry binds **the program's SHA-256**, the policy's, the
libraries named by path, a `runner SHA-256` line for a component, the volumes and the reach. For a `.wasm`:

| What | Pinned? | Why |
|---|---|---|
| The `.wasm` | **Yes**, as the program (its bytes are what `policy allow` hashed) | it is what the person read and agreed to |
| The runner (`runner SHA-256`) | **Yes**, as for any component | it holds the rights and runs the code |
| The translator | **No** | it holds no rights; a wrong output is bounded by 3.4 and the rights are the policy's |
| The translation's result | **No** | it is a function of (file, translator). Pinning it would force a new yes every time the store is emptied or the translator changes, and would protect nothing the runner's pin does not |

**A new Nacre version means a new runner, hence a new yes** (today's behaviour for a component: "nothing is loosened", **[R]**
section 12). The translation is done again **silently** (one line, the first-start line of section 4), because it carries no right.
So after an update a person sees, for each remembered `.wasm`: the policy is refused, with the sentence that is there today
(`not the file that was allowed with it`, naming the runner), says `policy allow` again or `run --bare`. The cost is a yes per
tool per update. **Recommendation (D2): keep it strict**, and add `policy renew`, which shows one question for all entries whose
only difference is the runner's hash, if this is a nuisance. Loosening (pin the Wasmtime version instead of the runner's hash)
gives up the "same bytes" guarantee for nothing the owner has asked for.

One check for T4: `policy allow FILE /path/tool.wasm` must hash the `.wasm` and write the `runner` line, as it does for a
`.cwasm`; the condition "the program is a component" becomes "a component, compiled or plain". **[G]** no list format change;
T4 confirms by reading `linker/src/policies.rs` on that branch, which this text did not do.

## 10. What "no different from any other program" still lacks (question 8)

| Point | State after T1 to T4 | Next |
|---|---|---|
| Core modules, WASI 0.1 | **Refused.** `translate` compiles components (`precompile_component`) and the runner runs components. Most `.wasm` made by `wasm32-wasip1`, wasi-sdk C, TinyGo, Lua and SQLite builds are core modules **[G]** | **T5**, when `wasi-01` (another agent, being built) gives the host. The shell adds `Plain { component: false }` to the same path; the translator picks `precompile_module` by the header (`01 00 00 00` against `0d 00 01 00`); `translate/src/count.rs` is to be checked for modules; the store needs no change (the copy says which it is) |
| WASI 0.2 | Not taken; only 0.3 **[R]** `design-wasm-programs.md` section 4 | With the adapter, as decided |
| A name without a path | `run tool.wasm` finds nothing: a bare name is an image program (`embedded`); a file is `run /bin/tool.wasm`. Same for every file program today | Not a wasm matter: the same gap as for any file. The store is keyed by content, so any future naming works unchanged |
| `list`, `end`, `access`, Ctrl-C, exit codes, `--mem/--read/--write` | Same as a compiled component (part 3) | none |
| Libraries | `--lib` is refused (a component has none) | by the format |
| A program that starts programs | Not in 0.3; a host interface later | `design-wasm-programs.md` section 1 |
| Speed | Pulley: 11 to 21 times slower than native **[M]** on a real processor; 13 to 85 times under TCG **[M]** | W5: native code mapped by the shell, 1.5 to 3 times native **[G]**, a second translator and a key with the target |
| Threads | one thread for the engine | by the format |
| Files over 4 MiB result | refused with a sentence (D4) | a limit change and its own yes |
| Machines with a 16 MiB shell | cannot translate (D3) | translate elsewhere; a raised pool is the owner's |

## 11. Stages (question 9)

Lines are **[G]**, counted from the size of the comparable pieces (`linker/src/list.rs` 523, `shell/library.rs`).

| Stage | What | Lines | Tests | Boots | Decision |
|---|---|---|---|---|---|
| **T1 list** | `nacre_linker::translations`: the sealed list, its entries, bounds, insert with FIFO and stale sweep, remove | 450 | Host tests: round trip, damage at every byte, bit and cut, bounds, the seal (as `linker/tests/policies.rs`); a fuzz target `translations` (nightly, as `policies`) | none | none |
| **T2 store in the shell** | `shell/translation.rs`: read, write (copy first, list after), `translation list`, `translation remove`; `.nacre/tr-*` refused as `.nacre` is; `NO_HISTORY` if possible; `translate` gets exit 3 for memory (one line) | 550 + 10 | Host tests of the shell-side logic that has none of the kernel (as `posix-logic`); text of the sentences | `x86-full-translation-store`: list, remove, a torn copy, a damaged list, a full pool, a read-only pool, a restart | none |
| **T3 translate in `run`** | The arm `File::Plain { component: true }` in `launch`: the checks of section 5 first, the translator in the job's place with the **same** object, Ctrl-C, the 10-minute limit, the first-start lines, the keep, then the component path as today. `Output` without a path. Refusal of `--write` and `--output` over `/bin/translate`. Sentences of section 4 | 900 | Host tests of the choice of `--mem`, the sentences; `nacre_start::wasm` tests for the new `Plain` use | `x86-full-translate-run`: first start translates and keeps, the second is fast and prints its time; a broken file; Ctrl-C typed; `--mem` too large is refused **before** translating; a pool too full to keep (the run goes on); a restart keeps the entry; a `.wasm` from a stick; the translator replaced within the boot (said). **An extra line prints the time of each fast start**, to settle 3.2 | none |
| **T4 policies** | `policy allow` and a remembered start for a plain component, the `runner` line; the same refusals after an update (a boot that changes the runner) | 150 | the existing `policies` tests, extended | `x86-full-wasm-policy` extended | D2 |
| **T5 core modules** | `precompile_module` in `translate` by the header, the shell's `Plain { component: false }`, the runner's module path from `wasi-01` | 250 in this stage (the runner's part is `wasi-01`'s) | as `x86-full-translate` with a module | `x86-full-translate-run` with a wasip1 `.wasm` | D6 |

Total about 2,300 lines of code here plus tests; about 2,700 with them. **Each PR is useful alone** (T1 and T2 change nothing a
person sees but `translation list`; T3 is the feature).

**No kernel change, no ABI change, no disk-format change, no limit raised, in any stage.** `.nacre` and its files are ordinary
files of the pool; the new list is a new file in a folder that exists. If the owner wants the result larger than 4 MiB, a program
over 8 MiB, a shell over 64 MiB, or a translation over 48M, **each** is a limit and would be named as one.

**The boots run on GitHub's runners, not on the Mac**, as the other boots do; T3 is the only one that needs more than a minute, and
its cost is mostly the translation under TCG (2 to 5 s for the files it uses). Before T3 is merged one figure from the test laptop
(translation time and a fast start on real hardware) would replace the guesses of 3.2 and 4; it needs the owner's word to use it.

## 12. Order of reading, and what I did not read

Read: `design-wasm-programs.md` (all), `plan-rust-std.md` (1 to 9 as needed), `rust-std/translate/src/main.rs`, the parts of
`user/src/bin/shell.rs` for `launch`, `read_io`, `write_output`, `read_runner`, `free_place`, `start/src/wasm.rs` (head),
`linker/src/list.rs` (head), `design-shared-libraries.md` 12.3, `design-policy-file.md` 5 and 12 on `origin/policy-allow`,
`limits.md` and `filesystem-service.md` (the parts named). **Not read:** `linker/src/policies.rs` and `shell/remembered.rs` on
`origin/policy-allow`; how the writer of a file sets `NO_HISTORY`; the byte limit of a kernel image; whether a fresh pool has an
installer for `/bin`; `wasi-01`, which is not on the remote yet. Each is named where it matters.
