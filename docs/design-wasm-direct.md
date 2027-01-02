# `run tool.wasm`: a raw WebAssembly file, translated on the first start and kept

Status: **decided by the owner on 2026-12-31: built this way, translated files kept automatically, each step merged once it
passes. All recommendations of the table below hold (D1 to D9); D5 is way C (hashes of the runner and translator in the image, the
files on the stick, copied by the shell itself at the first need). Not approved: native code (W5), a higher limit, a kernel, ABI or
disk-format change, any looser right.** Nothing was built when this was written. Written 2026-12-31 for the owner's goal: *"I want to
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
   starts the translator on the bytes it holds, keeps what comes out, and starts the runner.
3. The store is the shell's alone, like the library list and the remembered policies: no program, and no command but its own,
   can write in `.nacre`. Its list is sealed with the same code.
4. `translate` has no right but its input (read only) and one output object, **not even the console** (as `tls`), and no place of
   its own: it runs in the place the job has, **after** every refusal and every yes, and its domain is gone before the runner's is made.
5. **The trust, said truly.** A crafted `.wasm` that takes over the translator chooses the code that runs for **that file's hash**, now
   and at every later start of it, from any path, with whatever rights that start has, also under a remembered policy, until the entry
   or the translator changes. A first try with no rights proves nothing about a later run with `--write`. It cannot reach another
   file's entry or anything else. A `.wasm` is therefore trusted like a program, never called sandboxed, and this design **reverses**
   a rule of `plan-rust-std.md` section 9 (D9).
6. The translator takes up to 48 MiB of the shell's 64 while it works, so it needs a machine with 512 MiB free or more; on a small
   one the person is told to use `nacre-wasm-compile` elsewhere.
7. A remembered policy pins the `.wasm` and the runner, as today. The translator is not pinned: translating gives no rights.
   After a Nacre update the runner changes, so a remembered policy needs its yes again (strict, as today); the translation is
   done again on its own.
8. The store holds at most 64 entries and 64 MiB, the oldest out first; `translation list` and `translation remove` show and empty it.
9. **No kernel code, ABI, disk-format or limit change** is needed. The recommended delivery (D5, C) puts only two SHA-256 values in
   the signed `BOOTX64.EFI`; the runner and translator are files the shell starts only if their bytes have that hash. About 3,000
   lines in five small pull requests.
10. Still lacking afterwards: core modules with WASI 0.1 (most `.wasm` files in the world **[G]**), a name without a path,
    libraries, and speed (Pulley is 11 to 21 times slower than native **[M]**).

### Decisions for the owner (each with my recommendation; the sections after it give the reasons). **Owner, 2026-12-31: every recommendation taken.**

| # | Decision | Recommendation |
|---|---|---|
| D1 | Build it this way: the shell translates, in the job's own place, into a store in `.nacre` | **Yes** |
| D2 | After an update, a remembered policy for a `.wasm` needs a new yes (as a compiled component's does today) | **Keep strict**; add `policy renew` later if it is a nuisance |
| D3 | A machine whose shell has 16 MiB (under 512 MiB free at start) cannot translate: a sentence, no fallback | **Accept** |
| D4 | A `.wasm` over about 2 MB is refused (the 4 MiB an output holds): no limit is raised now | **Accept**; raising is a later, separate yes (**given 2027-01-02: 8 MiB**, section 5) |
| D5 | How the runner and translator reach a machine and an update: **A** inside `BOOTX64.EFI`, **B** pool files copied by a command, **C** only their hashes in the image, files on the stick (the shell copies them to the pool by itself). The real choice: C needs the stick once on a fresh machine and after each update; only A asks nothing, for about 12.6 MiB of RAM and Cranelift in the signed file | **C** (section 7); A later if sticks prove a burden |
| D6 | Raw core modules (WASI 0.1) come in stage T5, when `wasi-01` lands | **Yes**; until then most raw files are refused in words |
| D7 | A translation is given up after 10 minutes | **Yes** (a guess; a number I chose) |
| D8 | Speed: Pulley is 11 to 21 times slower than native, so "first class" is not reached by T1 to T4 | Accept for now; W5 (section 11a) only when a workload needs it |
| D9 | **Reverse a rule**: `plan-rust-std.md` section 9 says "the system never keeps or shares a compiled file by itself: one exists because a person asked for it". This design keeps one on the first start of any `.wasm`, and runs it at every later start | **Yes, with conditions**: only after the person's own `run` or a policy yes; only in the shell's sealed store; never before the policy's question; the run's rights are never widened by it (3.4) |

## 1. What is there today (facts)

| Part | What | Where |
|---|---|---|
| The shell tells files by content | `nacre_start::wasm::classify` gives `Native`, `Compiled`, `Plain { component }` or `Other`. `Plain` is refused today with `PLAIN` / `PLAIN_MODULE` (a sentence telling the person to run `nacre-wasm-compile` elsewhere) | **[R]** `start/src/wasm.rs`; `user/src/bin/shell.rs` in `launch`, the arm `File::Plain` |
| The shell reads the program once | Into one object (length, 8 bytes, then the file), up to 8 MiB (`storage::PROGRAM_MOST`); "what is read is what is used" | **[R]** `shell/storage.rs` line 797; `design-wasm-programs.md` part 3 |
| The runner | `/bin/wasm-run`, a file of the pool, 1.4 MiB; read and SHA-256-hashed at **each** start (20 to 120 ms under TCG); a change within a boot is said | **[R]** `shell.rs` `read_runner`, `RUNNER_PATH`; **[M]** part 3 |
| The translator | `/bin/translate`, a native program: `run --mem 48M --input A.wasm --output A.cwasm /bin/translate`. It reads the input object, compiles with `nacre_wasm_engine::config` (the runner's own), writes at most 4 MiB into one output object; exit 0 = result, exit 2 = it says why not. 4.9 MiB stripped at `opt-level s`, 7.7 MiB at 2 **[M]** | **[R]** `rust-std/translate/src/main.rs`; **[M]** `plan-rust-std.md` section 8 |
| `--input`, `--output` | The shell reads the input whole (4 MiB at most, `INPUT_MOST`), makes a 4 MiB output object, and after the program ends with 0 writes the output to a file **through `storage::Incoming`, whole or not at all**; refuses an `--output` that would replace the program, its libraries or the runner | **[R]** `shell.rs` `read_io`, `write_output` |
| Memory | The shell has 64 MiB when 512 MiB or more are free at start (16 MiB otherwise). `--mem` programs are paid from the extra 48 first; the input and output objects come out of the shell's own 16. **`translate` works with `--mem 48M` for any input handed over; `--mem 64M` never starts** | **[R]** `filesystem-service.md` "The shell's memory"; **[M]** `plan-rust-std.md` section 9. Since then the shell's budget grows with the computer (`filesystem-service.md`) |
| `.nacre` | A folder of the pool that only the shell writes: the library list and copies (`.nacre/libraries`, `lib-<hash>`), and on `policy-allow` the policies (`.nacre/policies`, `pol-<hash>`), sealed by `nacre_linker::list::seal`/`unseal` (head, digest; a list that is not whole gives **no** list). Every other command refuses it; no `--write` is handed the top folder or `.nacre`; a component's filesystem answers `no-entry` for it; `restore` of it is refused. A stick's `.nacre` is not looked at | **[R]** `linker/src/list.rs`; `design-shared-libraries.md` 12.3; `design-wasm-programs.md` part 2c; `origin/policy-allow:docs/design-policy-file.md` 5 and 12 |
| Places | The shell has 8 job places (`RUNNING`), 2 with the USB programs (`RUNNING_WITH_USB`). A job takes one place and one kernel domain. The kernel has 16 domains and 64 threads, and `full` uses 13 domains | **[R]** `shell.rs` lines 64 to 69, `free_place`; `design-program-limits.md` section 1 |
| The measured cost of translating | 134 KiB, 340 functions: 2.4 s, 17M worked. 354 KiB, 615 functions: 5.3 s, 35M. 1.8 MiB, 2,261 functions: 21 s, **failed at 54M**. Under QEMU TCG; the same kind of work on Linux is about 15 times faster (1.0 s for a 1 MB made-up file) | **[M]** `plan-rust-std.md` sections 8 and 9 |

## 2. The whole path

```
run [options] /bin/tool.wasm args
 1 refusals that need no work, all before anything is compiled or kept: the option parser (`--mem 70M` on a 64 MiB shell, `--lib`,
   `--input/--output`), a free place, the run's own `--mem` against what would be free, the runner and translator present with
   the right hash (section 7), a file over 4 MiB
 2 the policy and the yes: a plain `run` is the person's own yes; with `--policy` or a remembered policy the shell shows the question
   and waits. **`policy allow` of a `.wasm` hashes it and pins it and the runner; it translates nothing.**
 3 the translation: hash the .wasm; read `.nacre/translations`; look for (wasm hash, translator hash)
   hit  read the copy, hash it, compare with the list, classify it, `fits()`      -> the file is a compiled component
  miss  say one line; start the translator IN THIS PLACE with those same bytes (read only), no console, an empty output object;
        wait, watching Ctrl-C and the clock; on exit 0 take the bytes, check them (classify, `fits()`, size);
        keep them (copy first, then the list, one commit); the translator's domain is gone
 4 the start: go on exactly as for a compiled component: runner hashed, --mem, console, folders
```

**Nothing is compiled or stored before a yes.** This order is what lets a remembered policy mean what it says: a file that
is refused, or whose question is answered "n", has never reached Cranelift.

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
tr  WASM-SHA256  TRANSLATOR-SHA256  COPY-SHA256  SIZE  SECS  NAME-HINT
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
| The translator | shell | With way C (section 7) its identity is the constant in the image: a **hit needs no hash of it**. When it is started (a miss) the shell hashes **the bytes it starts**, each time, against that constant (5 MiB: about 0.1 to 0.5 s under TCG **[G]** from the runner's 20 to 120 ms per 1.4 MiB **[M]**, against a translation of seconds) | none on a hit |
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
| Writes the drive from another system | Replace an entry and the list's digest (the runner that runs it is held by hash under way C, so it is not what they change) | **Not stopped**, and no worse than replacing any program: the library list says the same (`design-shared-libraries.md` 12.3). Signed boot (`design-signed-boot.md`) is the answer for all of them together, not for this store alone |
| Compromises `translate` (a bug in Cranelift reached by a crafted `.wasm`) | See 3.4 | See 3.4 |

### 3.4 A compromised translator, plainly

`translate` parses hostile input with the largest and most complex code in the system (Cranelift, about 25 to 40 outside crates
more than the runner **[G]** from `design-wasm-programs.md` section 5), and its output is **native-class code run by the runner**
(Wasmtime trusts the contents of a compiled file; loading checks the version and settings, not that the code is sound; a damaged
or forged file "is not reliably refused" **[R]** `plan-rust-std.md` section 9).

What a compromised `translate` **can** do:

1. Take over its own domain, and with it: its 48M, the one object it reads, the one it writes, the clock every program has. It is
   given **no console** (as `tls` is given none): it can neither print nor read a key, and the Ctrl-C of the person goes to the shell alone.
2. Write **any bytes** into its output. The shell keeps them under the hash of **that** input, and runs them in the runner.
   So: **a crafted `.wasm` that takes over the translator chooses the code that runs for that file's hash, now and at every later
   start of it, from any path, with whatever rights that start has: also under a remembered policy** (the policy pins the
   `.wasm`, and the entry is of that `.wasm`), **until the entry or the translator changes.** The same as if the author had
   sent a native ELF, with one difference that matters: the person may have tried the file once with no rights, seen it
   harmless, and later run it with `--write`. **A first try without rights proves nothing about a later run.** What the
   run may do is the rights of that run; what it does is the attacker's choice.
3. Make the entry of that one file wrong for good (until removed or the translator changes).

What it **cannot** do, and why:

- **Touch another file's entry, the list, or any other file.** It holds no file service session, no folder, no path. The shell alone
  writes the store, after the exit, from the output object, keyed by the input it gave.
- **Outlive the run.** Its domain ends; its budget is returned; nothing of it stays.
- **Get rights beyond the run's.** A `.wasm` that is run has always been "the program the person chose"; the translator is
  in that file's trust, not above it. `wasm-run` holds exactly what a native program started with those options holds.
- **Reach another file's entry**, or any file, or the person's console (it has none).

**What it does not cost the policy, and what it does.** A remembered policy still limits the **rights** of every later start; it
does **not** limit what the code does with them, for that one `.wasm`. The policy says what a program may touch; it never
promised that the program is the one its author wrote, and for a native program it never could. The new fact is only that the
compiler is now part of what the person trusts, and is a much larger part than the loader is.

**So the person is told the truth** (as the shell already does for components): a `.wasm` is run as a program, with the
rights of the run; WebAssembly's own isolation is a second wall that may fail with the compiler, never the first.
This is the sentence `design-wasm-programs.md` part 3 uses for a compiled component. **Its rule is not the one of
`plan-rust-std.md` section 9**, which said the system never keeps or shares a compiled file by itself, so that a compiled file
exists only because a person asked for it. This design keeps one on its own, so that rule is **reversed**: decision D9. Its
conditions: kept only after the person's own `run` or a policy yes (section 2), only in the shell's sealed store, and it
widens no run's rights.

### 3.5 Why the translator gets no right but its input and output

It reads untrusted bytes and nothing it does needs more. It needs no folder (the input is an object), no network, no file
service, no other program's endpoint, no `CONTROL`, **no console**. It is started by the same code as every program, with a start
block that carries: budget, the input (`kind::FILE`, named `input`), the output (`kind::OUTPUT`, named `output`), arguments.
`x86-full-translate` runs it today **with** a console **[R]** `scripts/test-matrix.py` near line 6990; without one is the `tls`
precedent (the shell lends that helper a console only in its test image, `kernel/build.rs` line 206 **[R]**), and it is what T3 does.
**Its words go into the output object:** on exit 2 or 3 the output holds the error text instead of a result (a status word and up to
500 bytes; about 30 lines in `translate` and the shell's read of it). The shell sanitises it as `translate` does now (control
characters and direction marks replaced) and prints it as **its own** line; no second "started N" line is printed for the helper.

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
not apply: the shell ends its child, and the child has no console to take the key. **[G]** that `attended` can do this; the shell
already ends a child with `end N`; to be proved by a boot with a typed Ctrl-C.

**The console during the translation: none.** The translator is not lent the console (as `tls`), so a taken-over one can neither
take the person's Ctrl-C nor print anything. It puts its error text into the output object (3.5); the shell sanitises it and prints
it as its own line, and prints no "started N" for the helper. The shell is the only reader of the keyboard during the wait, which
also settles the Ctrl-C question above.

**When it goes wrong**, each a sentence and no start:

| Case | What the person sees | Notes |
|---|---|---|
| The file is not a component the translator takes | `tool.wasm: cannot be translated: <sanitised compiler line>` (control characters and direction marks replaced, 500 characters, as `translate` does today **[R]**) | exit 2 |
| The memory is not enough **for the translator** | `tool.wasm: too big to translate with the memory free now (48 MiB needed, N free; jobs holding memory: `list`)` | the shell asks for 24M when the file is under 256 KiB, else 48M, and asks for 48M once more if the first ends with exit 3 (memory). Exit 3 must be given **in both places where `translate` runs out**: its own check before the work (`sys::memory_for`) and an allocation failure in the middle |
| The file is too large for the translator's bounds | `...over 4 MiB in, or the result over 8 MiB` | the limits of `INPUT_MOST` and the output, section 6 |
| The shell has 16 MiB (under 512 MiB free at boot) | `this machine's shell cannot translate (it needs 48 MiB of memory for the work): translate elsewhere with nacre-wasm-compile, and run the .cwasm` | D3. The smallest file needed 17M **[M]**, more than the 16 |
| Disk full | The run goes on with the bytes in memory; after it starts: `tool.wasm: could not keep the translation (no space); it will be made again next time` | the shell holds the result whole, so the run does not need the store |
| Read-only pool (`READ_ONLY` after a failure) | the same, `the pool is read-only` | every entry is then always a miss; each start says it |
| No pool (`self.files` false) or files `off` | refused as any file program is (`there is no file system`): with way C the runner and translator are files of `.nacre` | no pool, no `.wasm`; a stick alone has no store either |
| From a stick | works: read from the stick, result kept in the pool | the stick may be removed after the read: the shell holds the bytes |
| From a read-only place (a stick with its switch, a kept file) | works: the translation only reads the file | |
| The `.wasm` is damaged midway | as the first row | |
| Translation takes too long | after 10 minutes: `tool.wasm: gave up after 10 minutes` | D7 |

## 5. Memory (question 3)

Translating and running come out of the same pool of the shell's **64 MiB** (when the machine has the room), **one after the other,
never together**. The shell decides in the order:

1. **Before anything is started**, it checks that the *run* would fit: the component's object (the result is up to 8 MiB, held by the
   job until the end **[R]** part 3), the runner's read, the `--mem` asked (or the component's 8 MiB) against what is free
   **after the translator has returned its own**. A `--mem 70M` on a 64 MiB shell is refused by the option parser, before any of
   this, and `take_on` does not retry a refusal, so a later "no room" is not waited out: it is a sentence.
2. It asks for the translator's `--mem`: **24M for a file under 256 KiB, else 48M**, less if less is free only when the estimate
   `translate` itself uses (2 bytes per byte of input, 4 KiB per function) still fits. 48M is *all* of the extra 48 MiB that are
   kept for `--mem` programs **[R]**: while it works no other `--mem` program can start (programs that need no `--mem` are
   unaffected: they take from the shell's 16). The translator's memory **counts as asked for** (as `--mem`: paid from the extra first).
   That is the cost of the design, and it is short.
3. The translator's memory, the input object (the same object as the program read: no second copy) and the output object
   (8 MiB + header where there is room for it, else 4 MiB, from the shell's own) are given back when it ends.
4. The run then takes its own `--mem` as any component does. **`--mem` is for the program and not for the translation**: a
   person never has to give a larger `--mem` because the file is new.

**Programs that are running at the time** keep what they have; the translator takes only what is free. If it is less than needed
the person is told how much is free and to look at `list`; the shell does not wait, does not end anything, and does not queue.
The running programs go on being scheduled during the translation: the shell waits by polling, as for any foreground program.

**What does not fit:** a file of 1.8 MiB with 2,261 functions failed at 54M **[M]**; a 3,600-function 0.9 MiB file needed 48M;
100,000 operand values need more than 102 MiB. So "a few hundred KiB, up to about a thousand functions" works; beyond, the
sentence above. The bound that `translate` computes before it starts (2 bytes and 4 KiB) is a lower one, so it says "needs at
least". This design cannot widen it without a limit change (shell budget, or `--mem` above 48M): not proposed (D4).

**Since the shell's budget grows with the computer** (`docs/filesystem-service.md`, "The shell's memory"), the translator is
given what is free, less 2 MiB, up to 192 MiB, and not under 24M (a file under 256 KiB) or 48M; it is no longer started
again. Measured on Nacre (run 53224527137 and two before it; the translator's peak of heap, and it needs about 10 MiB more
of `--mem`):

| Input | Output | Peak of heap |
|---|---|---|
| hexyl, 782 KiB | 1.5 MiB | 24 MiB (30M failed, 34M worked) |
| 3,600 small functions, 910 KiB | 1.9 MiB | 27 MiB (33M failed, 37M worked) |
| 6,500, 1.6 MiB | 3.5 MiB | 49 MiB (54M worked) |
| 10,800, 2.7 MiB | 5.8 MiB, over the limit | 79 MiB (89M failed) |
| jaq 3.3.0, 3.5 MiB | 6.5 MiB, over the limit | 65 MiB (71M failed, 75M worked) |

(The sizes "over the limit" are against the 4 MiB of then.)

**A translation may be 8 MiB** (owner, 2027-01-02: D4's later yes), so that jaq is translated as it is. One constant,
`TRANSLATION_MOST` (`start/src/translation_most.rs`), for the translator, the shell and the list of kept copies (`COPY_MOST`);
as much as the runner takes. Nothing else is raised: the input stays 4 MiB, an `--output` stays 4 MiB (so `/bin/translate` run
by hand makes at most 4 MiB, and says that `run FILE.wasm` takes more), and the shell's budgets stay.

* **Memory.** The shell makes the 8 MiB object only where that leaves the translator its least (24 or 48 MiB) and itself
  2 MiB; else it makes 4 MiB as before, so that a file that could be translated there still is. A larger result is then
  refused, with both numbers.
* **Which computers.** jaq needs a translator of about 75 MiB: a shell of 512 MiB (1 GiB of RAM) has it; a shell of 64 MiB
  (512 MiB free) does not, and says "too big to translate with the memory this shell has". A shell of 16 MiB refuses any
  `.wasm` before anything is read: "this computer has too little memory to translate it".
* **Running it.** Where nothing is said of the memory, a translated program now gets what a compiled file of the same size
  gets (jaq 12 MiB, not 8, which it does not run in). Under a policy it stays at what the person was asked about: a policy for
  jaq says `memory = "16MiB"` or more.

## 6. Places (question 4)

The kernel's 16 domains and 64 threads are given out (`full` uses 13 of 16 domains; the shell keeps 8 places, 2 with USB) **[R]**.
The translator therefore needs **no new place**:

- A `run` takes **one place** (a slot of `jobs`) before it starts anything, as today (`free_place`). The translation is the
  job's **first half**: the place holds `translate`, and when it has ended and the shell has reaped it, the **same place** holds the
  runner. `list` shows `tool.wasm (translating)` and then `tool.wasm`. No second place, no second job number.
- **Domains**: the translator's is created and ended before the runner's is created (the shell waits for the reaped exit; a
  domain's end is stepped and frees its slot in steps **[R]** `limits.md`, "A domain's end is stepped"). If the slot is not free yet,
  the start is refused in a sentence (`take_on` does not retry), and the result is already kept. The two are never alive together, so the translation costs no more
  than the run would have: one domain, one thread.
- If there is **no free place** the shell says so **before** translating (the check of step 1), so no work is lost to a full table.
  If another program has taken the last domain in between (a driver restart), the result is kept and the person is told:
  `translated and kept; no room to start it now: run it again`.
- The `tls` helper is the model: the shell starts a helper in its own place, for one job, waits, ends it. Nothing here adds a
  program that runs beside the others.

## 7. How the translator and the runner reach a machine, and how an update replaces them (question 7, D5)

**The gap.** Today the runner is a file, `/bin/wasm-run`, and only the test matrix puts it (and `/bin/translate`) in a pool
(`scripts/test-matrix.py` near line 6981 **[R]**); I found no install step. On the owner's laptop `run x.wasm` would fail until a person
copied two files by hand, and after every kernel update a stale runner would meet a new shell (the runner has a version-mismatch exit code, `0x7fff_fe00`
**[R]** `design-wasm-programs.md` part 2b; whether every mismatch is caught I did not check). That is not "like any other program".

**Facts about what the system holds (all [R] unless marked):**

- **The system is one signed file.** `BOOTX64.EFI` holds the kernel, the root task and every embedded program as
  `include_bytes!` (`kernel/src/kmain.rs` line 86, `mod programs`); `kernel/build.rs` builds each program, checks it is position
  independent and parses it with `loader::parse(.., Limits::NACRE)` (lines 583 to 589); a signed boot signs that one file
  (`design-signed-boot.md` line 17). An update is a new `BOOTX64.EFI` on the stick's boot partition. `scripts/make-image.py` only turns
  an Arm64 kernel into a flat image; it sets no limit.
- **Limits of the image: a count, `abi::boot::MAX_IMAGES = 24` (`abi/src/lib.rs` 1655), and no byte limit in the code I read.** **Every embedded image is copied into a
  memory object at boot** (`Object::memory_holding`, `core/src/object.rs` line 490, called from `kernel/src/kmain.rs` line 610), so 6.3 MiB in the
  file are at least 6.3 MiB of RAM for as long as the machine runs, and about 12.6 MiB while the firmware's copy of the file is
  also held (for the whole uptime: the image's own bytes are `include_bytes!` in the running kernel, nothing gives them back, and `memory_holding` makes the second copy; `forget_images` frees neither while the shell holds its capability). Root can give an image up (`forget_images`, `user/src/bin/root.rs` line 1510, as it does for `tls`
  and `shell`), so both images would have to be on its list. An embedded program gets a **16 KiB stack** (`user::spawn::STACK_PAGES = 4`); only `tls` is given more
  (`shell.rs` near 991), and `translate` was measured at **132 KiB** of 512 KiB **[M]**, so it needs that exception too. A program that is
  a *file* already gets `FILE_STACK_PAGES` (same place). What I did not find: the size of today's `BOOTX64.EFI`, or of the boot partition
  (`scripts/laptop-stick.py` copies an `EFI` folder to a FAT32 stick). **[G]** `full` is near 19 of the 24 (it was 18 of 18 when the
  limit was raised, `design-cap-table.md` line 27); A reviewer counts 22 or 23 of 24 with two more, leaving two or one. Tight, and **any** more would be an ABI change. **Count it at T3.**
- **Sizes:** runner 1.4 MiB **[M]**; translator 4.9 MiB at `opt-level s`, 7.7 MiB at 2, stripped **[M]** `plan-rust-std.md` section 8. Together
  **6.3 MiB** (the `s` build), 9.1 MiB at 2. A program file on the pool may be 8 MiB (`PROGRAM_MOST`), so either fits as a file too.
- **The shell already starts a program from the image** without a file: the `tls` helper (`self.boot.image("tls")`, `shell.rs`
  near line 2174) and every embedded program (`embedded`, `Start.image`). The runner's start from a file is one path of `launch`;
  the image path is the other, existing one.
- **The shell already copies files between volumes:** `copy` from a stick to the pool, any size a program may be (`design-volumes.md`
  line 271; a 5 MiB case in `x86-full-copy`).

**C (a reviewer's addition): the image holds only the expected SHA-256 of the runner and of the translator** (64 bytes in the signed file).
The two files lie on the boot stick (or the pool); the shell starts **only bytes whose hash is that constant**, and starts those very bytes.

| | **A. Inside `BOOTX64.EFI`** | **B. Pool files, copied by a command, hash checked by a list in the pool** | **C. Hashes in the image, files on the stick or pool** | **M. Mixture: runner in the image, translator by hash** |
|---|---|---|---|---|
| Fresh machine | nothing to do | a command, by hand | **the stick with the two files must be in once**; the shell then copies them by itself at the first `run x.wasm`, with one line (T3), no question | as C for the translator |
| Update | one file, the system, the runner and the translator always agree | the command again; until then a sentence | a new `BOOTX64.EFI` brings new hashes; old files are refused in words until the new ones are put; **cannot drift apart** | the runner agrees, the translator may lag |
| Swap by an attacker | signature covers it | a program with `--write` over `/bin`, or a raw write, can swap them; the list is the pool's, not signed | **the programs cannot be swapped** as far as the image itself is checked (without signed boot, whoever writes the boot partition changes the constants too). **The store is not covered**: whoever writes the drive from another system can replace a `tr-` copy and the list's digest, and the trusted runner runs it (3.3) | as C for the translator |
| Signed file | +6.3 MiB, **Cranelift in the signed file** | unchanged | +64 bytes | +1.4 MiB |
| RAM for the whole uptime | +6.3 to +12.6 MiB (copied at boot) | none | none | +1.4 to 2.8 MiB |
| Images of the 24 | 22 or 23 of 24: any more is an ABI change | 0 | 0 | 1 more |
| Stack | both need the `tls` exception and a `forget_images` entry | a file gets `FILE_STACK_PAGES` | same as B | runner: exception |
| Build | a kernel feature and two built files in the kernel build | none | the kernel build takes the **hashes** of two files built elsewhere (env variable) | both |
| Hashing per start | runner once per boot | runner each start (20 to 120 ms TCG) | runner each start; translator only when started | runner once per boot |
| Without the stick and the pool | works | fails | fails until the files are copied | translator fails |

**Recommendation (D5): C.** It keeps the one property that matters most ("the runner, the translator and the shell are one
version, and nobody can swap them") at 64 bytes of signed image and no RAM, no image slot and no ABI risk, and it keeps Cranelift out of
the signed file. A is simpler to use and costs image slots, RAM and a heavier signed file, with one or two free image slots left. B lacks the
property. M buys little over C. **The one real choice in D5:** C needs a stick once on a fresh machine and after each update that changes these two
files (the shell does the copy); **only A asks nothing of the person after an update**, for about 12.6 MiB of RAM for the whole uptime,
Cranelift in the signed file and one or two image slots left. If sticks prove a burden, A is the later step, and nothing else changes.

**How the files get there (C).** `scripts/laptop-stick.py` writes `target/laptop/<name>/EFI` and an `.img` (from
`matrix.make_stick`), and a person copies the folder to the top of a FAT32 stick **[R]**. Both outputs need the two files
beside `EFI`; the model is `put_program` (line 806), which already puts a program "beside EFI" for `--full-write`. About 60 lines **[G]**. The shell already reads
files from a stick volume (`run STICK:/bin/x`, `copy` from a stick to the pool) **[R]**; that it reads *this* stick, the one the machine
booted from, when it boots from USB is **[G], to be shown by a boot in T3**, and a machine that boots from its own drive's boot
partition has no such stick at all. So: **the shell copies them by itself, as part of T3.** On the first `run x.wasm`, if the
files of the image's hashes are not in the pool and a stick that holds them is in, the shell copies both into **`.nacre/wasm-*`**
(after checking each against the image's hash; the hash is the trust, so no question is asked) and says one line. A command
**`wasm setup`** does the same by hand. Where no stick has them, `run x.wasm` says once: `a WebAssembly file needs the runner and
translator of this Nacre (1a2b...): put the stick it was made with in, and run it again`. **So C needs the stick once on a fresh machine and
once after every update that changes the runner or translator; that is the one thing it asks of the person, and where A asks nothing.**
The files are named by their hash, flat in `.nacre` (`.nacre/wasm-run-<hash>`, `.nacre/wasm-tr-<hash>`: a name of its own, as the kept translations' sweep takes `tr-`; the file service makes one folder at a time), **one version is kept**: a file of another hash is of no use, so the others are removed at the next copy, and going back to an older stick copies again. Each is written with `NO_HISTORY`, so an update does not leave 6.3 MiB
of old versions in the pool. They live in `.nacre`, so no `--write` can even delete them; a swapped file is refused by hash in any case.
**Which sticks hold the files (owner, 2026-12-31; found by reading the code).** The shell never opens an EFI system partition:
`fat::Volume::open` refuses a lone one (`SystemPartition`, shown as "a boot stick, which is not read"), and an ESP beside a data
FAT32 gives `Several` **[R]** `fat/src/volume.rs` 58 to 69, `stick/src/server.rs` 176. That rule stays. So the two files go on an ordinary FAT32 stick
with the copied `EFI` folder (MBR, or a GPT basic-data partition): `laptop-stick.py` puts them beside `EFI` for the folder copy, and
the `.img` (GPT with an ESP) **does not get them**; the install sentence says so. That the shell reads the stick the machine booted from is
**to be shown by a boot of its own before T3 is built on it.** **Open point:** for a stick with a boot partition and a Pearl partition
the files would lie on the Pearl partition; that is designed on branch `pearl-sticks` and is taken up when it lands.

**A kernel built without the hashes** (feature `wasm` off) refuses a `.wasm` in words and **never falls back to a `/bin` file**.
The boots that put a runner in `/bin` (`scripts/test-matrix.py` near lines 6981, 8426, 8788 to 8844) are changed in T3 to the new place, or
stay with their own kernel that has the runner path (named in T3).

**How the image gets the hashes.** A kernel feature `wasm`, off by default; two environment variables with the **paths** of the two built
files (made by `scripts/wasm-build.sh` and `rust-std.py` on a GitHub runner); **`build.rs` checks each file as it checks any program
(position independent, `loader::parse`, under 8 MiB), hashes it, and puts the hash in the image**, so a hash and a file cannot be of
two builds. It declares `rerun-if-env-changed` for both (they change the image), and a release build fails in words if the
feature is on and a path is not set. **[G]** about 80 lines. No Wasmtime source is compiled by the kernel's build.

**As built in T3 (the owner's condition: no person and no second build supplies a value).** The image holds the **hashes**, not paths, as it holds
those of the shipped libraries: `NACRE_WASM_RUNNER_SHA256` and `NACRE_WASM_TRANSLATE_SHA256`, both or neither, 64 lower-case digits each (a value of
another form, or one without the other, fails the build: `const` checks in `shell/wasm_run.rs`). There is no feature `wasm`: a build without them
says so in the image (`nacre-wasm: none;`) and refuses a `.wasm` with the words it always had (`nacre_start::wasm::PLAIN`); one with them says
`nacre-wasm: runner=<digits>; translate=<digits>;`. Each hash is made **from the very file** that goes beside the image, in the same run: the
matrix reads the runner and the translator once (`wasm_tool_files`), puts those bytes on the pool of `x86-full-translate-run` and hashes them for the
kernel of that boot alone (`fullwasm`); `make_stick` refuses the hashes in any other kernel, and `laptop-stick.py` (whose builder keeps no
`NACRE_*` variable, and whose check refuses the mark unless the stick is made with the two files, T3b) makes no stick that holds them by accident, which `scripts/test-build-env.py` shows with a stray
value in a dirty environment. A compiled component (`.cwasm`) is not touched: it runs from `/bin/wasm-run` in every build, as before.
The command for copying the two files from a stick is **`wasm setup`** (the word `install` is the ESP's alone, `kernel/build.rs`).
**As built in T3b:** `scripts/laptop-stick.py --full-wasm RUNNER TRANSLATOR REVISION` reads the two files once, hashes them, builds the plain
read-only `full` with exactly those hashes (`wasm_environment`: no other `NACRE_*` of the caller's), refuses an image that does not hold that
pair exactly once (`check_full_image(..., wasm=hashes)`; `--full` still refuses any image that holds a pair), and leaves `WASMRUN.BIN` and
`TRANSLAT.BIN` beside `EFI` in `fullwasm-<rev>/`; the `.img` holds neither. Other sticks that hold the pair are refused, as before.
**Limit, in the script's output, its usage text and here: that stick's NVMe driver has no Write command, so on a computer whose pool lies on an NVMe
drive nothing can be copied into it; `wasm setup` and `run x.wasm` end in "the file system takes no writes" and no `.wasm` starts. It works where the
pool takes writes (a virtio disk, as in the boots).** The laptop's everyday stick is the writing one, so `--full-write --wasm RUNNER TRANSLATOR
NVMEREPORT REVISION` gives it the same hashes and files (`fullwritewasm-<rev>/`, `check_full_write_image(..., wasm=hashes)`); it is code and tests
only: nobody builds or writes that stick here, and whether the next laptop stick gets it is the owner's decision. Host tests in
`scripts/test-write-stick.py`. Boots: `x86-full-translate-torn` (a runner of the right name with half the bytes, a half-written translator copy, a
translator copy and a runner of another hash, and `.nacre/keep`; files whole on the stick: the runner is refused by its hash, `wasm setup` mends both,
sweeps the leftovers of other hashes and keeps `.nacre/keep`); `x86-full-translate-nvme` (`full-nvme-write` with the hashes, a QEMU NVMe drive with a
made-up serial: `wasm setup`, a `.wasm` translated, kept and run, the pool read back on the host); `x86-full-translate-nvme-ro` (the read-only `full` on
that drive: `wasm setup` says the file system takes no writes and not a byte of the drive changes). A full pool is not tested: the shell has no host
seam, and its refusal is the file service's own ("the disk is full").

**How A would be built (for the record, if chosen).** The runner needs the pinned toolchain of `wasm/` (Rust 1.101, Wasmtime 48),
the translator the patched `std` (`scripts/rust-std.py`, nightly, `-Z build-std`): neither should run inside `kernel/build.rs`, which
builds the small programs itself. So a **feature `wasm` of the kernel, off by default**, and two paths taken from the environment
(`NACRE_WASM_RUNNER`, `NACRE_WASM_TRANSLATE`), made by `scripts/wasm-build.sh` and `rust-std.py` on a GitHub runner; `build.rs` runs the
same checks on them as on any program (position independent, `loader::parse`) and fails, in words, when the feature is on and a
path is not set. The release image is built with it; every other boot is unchanged. **[G]** about 150 lines in `kmain.rs`, `build.rs`
and the matrix; no source of Wasmtime is compiled by the kernel's build.

**What changes in the shell for C** (about 250 lines, in T3): `RUNNER_PATH` becomes a place in `.nacre/wasm-*` read through the shell's
own grant; the runner is read and hashed at each start as today, but **against the image's constant**, so the policy's `runner` line
holds that value and an update changes it (D2); the translator's identity in the store's key is the same constant, so a hit needs no
hash of it; `wasm setup`; the sentences. The "`--output`/policy may not replace the runner" refusals are not needed for the
files in `.nacre`, and stay for any `/bin/wasm-run` a person has (it is never started for a `.wasm`; a compiled `.cwasm` still runs from it).

**What an update does, end to end (C).** A new `BOOTX64.EFI` brings new constants. On the next boot a `.wasm` start finds the files
of `.nacre/wasm-*` refused by hash, and says so with the install sentence; after `wasm setup` from the new stick the store's entries
are stale (another translator constant), so each `.wasm` is translated once more on its first start, and a remembered policy for
a `.wasm` needs its yes again (section 9). Nothing is migrated, and nothing old runs.

**Owner's decision D5** is therefore C, A, B or "later"; if "later", T3 must not be called finished: it would work only on a machine
someone copied two files to.

## 8. How much is kept, and for how long (question 6)

- **Bounds:** 64 entries, 64 MiB of copies together (a list of 64 lines is under 16 KiB, far under the list code's 96 KiB). **[G]**
  the numbers: a typical copy is 0.2 to 3 MiB **[M]**; the pool's size is not assumed.
- **Thrown away:** the **oldest insert first** (a first-in-first-out order, kept by the order of the lines). There is no "least
  recently used": it would write the list at every fast start. Stale entries (another translator) go first, at the next insert.
  Nothing is removed by age: the shell has no clock it may trust for that.
- **Commands** (the shell's, refused to everything else; each rewrites the list whole):

```
translation list                 each entry: file hash (first 16 digits), name hint, size, the translator (current / stale), copy ok/damaged
translation remove HASH|stale|all   HASH is the digits printed by list; `all` also sweeps copies nothing names
```

- **History.** The pool keeps old versions of files. A copy is made to be rebuilt, so it must not fill the pool with old
  versions: the shell writes copies with the mark `NO_HISTORY` through `Incoming::start_marked` (`shell/storage.rs` line 520) **[R]**.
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
| The translator | **Yes, T4 (the owner's decision after this text was first written)**, with the runner, as one value | the entry names and pins what is really started: a changed translator is a changed start |
| The translation's result | **Through its key**: the kept copy that starts is the one made by exactly that translator from exactly that `.wasm` (the store's key, and the copy's size and SHA-256 as the list says; else it is made again), checked after the pin in the same start | it is a function of (file, translator), so pinning both names it. The limit, as for the store everywhere: the copy is checked against the size and SHA-256 in `.nacre/translations`, whose seal has no key, so someone who writes the drive from another system can change the copy and the list together and the start by the policy runs it; no program on Nacre can |

**A new Nacre version means a new runner, hence a new yes** (today's behaviour for a component: "nothing is loosened", **[R]**
section 12). The translation is done again **silently** (one line, the first-start line of section 4), because it carries no right.
So after an update a person sees, for each remembered `.wasm`: the policy is refused, with the sentence that is there today
(`not the file that was allowed with it`, naming the runner), says `policy allow` again or `run --bare`. The cost is a yes per
tool per update. **Recommendation (D2): keep it strict**, and add `policy renew`, which shows one question for all entries whose
only difference is the runner's hash, if this is a nuisance. Loosening (pin the Wasmtime version instead of the runner's hash)
gives up the "same bytes" guarantee for nothing the owner has asked for.

One check for T4: `policy allow FILE /path/tool.wasm` must hash the `.wasm` and write the `runner` line, as it does for a
`.cwasm`; the condition "the program is a component" becomes "a component, compiled or plain". **Read on `origin/policy-allow`
(head after its format change): no list format change is needed.** An entry is keyed by the path, holds the program's hash (the `.wasm`),
the copy's hash, `volume`, `reach`, `lib` and one optional `runner` line (`Entry.runner: Option<Hash>`, `linker/src/policies.rs`
lines 73 to 77, parsed at 269); `Entry::differs` compares libs, runner, reach and sticks and names `Difference::Runner`. The shell sets the
runner from `showing.runner` and `self.runner_read` (`shell/policy.rs` lines 307 to 336). T4 therefore only has to set `showing.runner`
and the runner's hash for a plain component too. With way C the runner's hash is the image's constant.

**As built in T4.** The `runner` line of a `.wasm` entry holds `wasm_pin(runner hash, translator hash)` (`linker/src/policies.rs`): SHA-256 of
`"nacre-wasm-direct 1\n"` and the two hashes of this image, 32 bytes each (fixed fields). No format change. A compiled component's entry holds the hash
of a runner *file*, a hash of another message, so the two kinds never share an entry; and which kind a file is, is told by its bytes (`classify`), never
its name. `policy allow x.wasm` hashes the `.wasm`, shows the screen and keeps the entry; **it translates nothing**, and a start by a remembered policy
asks the policy first (the `.wasm`'s hash: `hashed`; then the pin: `same_as_allowed`), and only then looks for the kept translation. After a change the
start is **refused** (not asked in the middle of it): the `.wasm` by its own hash ("has changed since"), the runner and the translator together as
"this version of Nacre runs WebAssembly with other programs than those it was allowed with", and `policy allow` again is the way on. The screen says, before
the question, that a new version of Nacre ends the permission for `.wasm` programs. The refusal that a policy may not let the program change the
runner covers the runner and translator files of the pool too. Tests: `linker/tests/policies.rs` (the value), and the boot `x86-full-translate-policy`
(allow, a start whose kept copy is not its entry's bytes and is made again, the kept copy taken, a changed `.wasm` refused, put back, and a second
kernel that holds other hashes refusing the same start).

## 10. What "no different from any other program" still lacks (question 8)

| Point | State after T1 to T4 | Next |
|---|---|---|
| Core modules, WASI 0.1 | **Refused until T5, which is built (see "As built in T5").** `translate` compiles components (`precompile_component`) and the runner runs components. Most `.wasm` made by `wasm32-wasip1`, wasi-sdk C, TinyGo, Lua and SQLite builds are core modules **[G]** | **T5**, when `wasi-01` (another agent, being built) gives the host. The shell adds `Plain { component: false }` to the same path; the translator picks `precompile_module` by the header (`01 00 00 00` against `0d 00 01 00`); `translate/src/count.rs` is to be checked for modules; the store needs no change (the copy says which it is) |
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
| **T1 list** (needs #274 merged: `seal_whole`, `unhex` and the list code `policies.rs` also uses) | `nacre_linker::translations`: the sealed list, its entries, bounds, insert with FIFO and stale sweep, remove | 450 | Host tests: round trip, damage at every byte, bit and cut, bounds, the seal (as `linker/tests/policies.rs`); a fuzz target `translations` (nightly, as `policies`) | none | none |
| **T2 store in the shell** | `shell/translation.rs`: read, write (copy first, list after), `translation list`, `translation remove`; `.nacre/tr-*` refused as `.nacre` is; copies marked `NO_HISTORY`; `wasm setup` and the hashes of way C (about 60 lines in `build.rs`); `translate` gets exit 3 for memory in both places and puts its error text in the output object (about 40) | 650 + 40 | Host tests of the shell-side logic that has none of the kernel (as `posix-logic`); text of the sentences | `x86-full-translation-store`: list, remove, a torn copy, a damaged list, a full pool, a read-only pool, a restart | none |
| **T3 translate in `run`** | The arm `File::Plain { component: true }` in `launch`: the checks of section 5 first, the translator in the job's place with the **same** object, Ctrl-C, the 10-minute limit, the first-start lines, the keep, then the component path as today. `Output` without a path. Sentences of section 4. With way C (section 7): both files read from `.nacre/wasm-*` and started only against the image's hashes, the translator with no console and a larger stack like `tls` (about 250 of the 900) | 900 | Host tests of the choice of `--mem`, the sentences; `nacre_start::wasm` tests for the new `Plain` use | `x86-full-translate-run`: first start translates and keeps, the second is fast and prints its time; a broken file; Ctrl-C typed; `--mem` too large is refused **before** translating; a pool too full to keep (the run goes on); a restart keeps the entry; a `.wasm` from a stick; the translator replaced within the boot (said). **An extra line prints the time of each fast start**, to settle 3.2 | none |
| **T4 policies** | `policy allow` and a remembered start for a plain component, the `runner` line; the same refusals after an update (a boot that changes the runner) | 150 | the existing `policies` tests, extended | `x86-full-wasm-policy` extended | D2 |
| **T5 core modules** | `precompile_module` in `translate` by the header, the shell's `Plain { component: false }`, the runner's module path from `wasi-01` | 250 in this stage (the runner's part is `wasi-01`'s) | as `x86-full-translate` with a module | `x86-full-translate-run` with a wasip1 `.wasm` | D6 |

**As built in T5 (2027-01-01).** The translator already picked `precompile_module` or `precompile_component` by the header itself
(`rust-std/translate`), and the runner already ran a compiled module (`wasi-01`, `wasi-02`, `wasi-03`); what was left is the shell. The arm of
`launch` is `Plain { component }` for both kinds, and the same start screen, policy and 8 MiB default apply. The kind is part of what a kept copy
must be: after its size and SHA-256, `nacre_start::wasm::copy_is_of_kind` says it is compiled for this Wasmtime and processor **and of the kind of
the source** (and the same is asked of a fresh translation), so a module is never started as a component, nor the other way round, whatever the
list says; no new field in the store, since the kind follows from the bytes the key hashes. A core module that exports no `_start` is a library:
`module_exports_start` reads the export section (every length checked) and the shell says so before anything is translated or kept. A module that
asks for what WASI 0.1 does not give is named, all of it, by the runner at its start (its translation is kept like any other's). Tests: host
(`start/tests/wasm_file.rs`: the kind check on copies of the other kind, the export reader on cut and false bytes) and the boot
`x86-full-translate-module`.

Total about 2,300 lines of code here plus tests; about 2,700 with them. **Each PR is useful alone** (T1 and T2 change nothing a
person sees but `translation list`; T3 is the feature).

When T2 builds the exit code 3 of `translate` (memory ran out), the owner of `rust-std/translate` is to be told then, not before.

**No kernel code change, no ABI change, no disk-format change, no limit raised, in any stage** (way C of section 7 adds a build feature that puts two hashes in the image; way A would use 2 of the last free image slots and is an ABI change beyond them). `.nacre` and its files are ordinary
files of the pool; the new list is a new file in a folder that exists. If the owner wants the result larger than 4 MiB, a program
over 8 MiB, a shell over 64 MiB, or a translation over 48M, **each** is a limit and would be named as one.

**The boots run on GitHub's runners, not on the Mac**, as the other boots do; T3 is the only one that needs more than a minute, and
its cost is mostly the translation under TCG (2 to 5 s for the files it uses). Before T3 is merged one figure from the test laptop
(translation time and a fast start on real hardware) would replace the guesses of 3.2 and 4; it needs the owner's word to use it.

## 11a. Speed in plain words, and W5 as an outlook (D8)

**What this design gives.** A translated file runs in **Pulley**, Wasmtime's interpreter: 11 to 21 times slower than the same Rust
code compiled natively, on a real processor (Linux, and Nacre under KVM) **[M]**, and 13 to 85 times under QEMU TCG, which slows an
interpreter more **[M]**. A tool that reads a file and prints a line will not notice; a compressor, a formatter over a large tree or
a build will. So **after T1 to T4 the start is first class and the speed is not**. That is a fact of the form, not of the store.

**What W5 (native code) needs on top of this store**, from `design-wasm-programs.md` sections 3.1 and 3.2 and the kernel facts there **[R]**:

1. **A second translator** for the target (`x86_64`, later `aarch64`) with a baseline feature set, so one file runs on any machine. Its
   hash is a different translator hash, so the store holds both forms with no new field (3.1). The result is larger.
2. **Who maps it: the shell.** The runner cannot (no `CONTROL` on its own domain). Wasmtime's `CustomCodeMemory` (`publish_executable`) asks
   the shell over an endpoint; the shell **copies** the range into an object of its own, derives a capability without `WRITE`, and
   `MAP_INTO`s it read-execute into the runner. The runner never held a capability to the copy, so the object, not only each
   mapping, is never writable where it is executable. About 300 to 500 lines in the shell **[G]**.
3. **What can be checked before made code becomes executable, said plainly.** Wasmtime patches the code after the shell's hash check
   (relocations, in memory it holds), so **the shell cannot tell that what it is asked to make executable came from the translator**.
   In effect this is **a JIT through the shell**: the runner chooses the bytes, the shell maps them. The shell can still check: the
   size and a budget of code pages per run, that the range lies inside the runner's own object and is page aligned, and that no
   mapping is ever both writable and executable (`MAP_INTO` refuses both bits today, `core/src/scheduler.rs` near 4963 **[R]**), with the
   copy made by the shell so the runner never holds a capability to it. It cannot check that the code is sound: it has no validator for
   Cranelift's output. The harm is bounded as in 3.4: native code lives in the runner's domain, with the run's rights, and the kernel still
   isolates the domain. What goes is the second wall Pulley gives, and the "no program writes what it runs" rule the design keeps now.
   **Another cost nobody is free to pay:** the shell is one thread that polls; a thread to serve the runner's mapping requests would be
   the last of the kernel's 64 **[R]** (section 6), so the service would have to be a poll inside the shell's wait loop, between its
   20 ms looks. **CPU features are fixed in the translator, never detected** (no `cranelift-native` probing): one baseline, one hash.
4. **Does it need the kernel?** For the shell-maps design: **no**. `MAP_INTO` read-execute exists, and the host test
   `one_object_is_code_in_two_domains_and_need_stay_writable_nowhere` (`core/src/tests/domains.rs`) shows one object executable in two domains and writable in
   neither **[R]**. Instruction-cache sync on AArch64 is done by the kernel at `MAP_INTO`; SSE is saved on switch **[R]**. **A real JIT** (the runner
   writing code itself and then executing it) **would** need a kernel permission "write, then execute"; it is not proposed and the design
   says no (D4 of `design-wasm-programs.md`).
5. **Costs:** traps without signals (`signals_based_traps(false)`), 10 to 30% slower than with signals **[G]**; no unwinding, so a trap
   returns an error code. Expected 1.5 to 3 times native Rust **[G]**, about 5 to 10 times faster than Pulley. About 800 lines plus a boot that runs the same
   components in both forms and compares output.

So W5 needs **no change to the store**, a second translator, and the shell's mapping service; it wants the owner's decision when a
real workload shows Pulley is too slow, not before.

## 12. Order of reading, and what I did not read

Read: `design-wasm-programs.md` (all), `plan-rust-std.md` (1 to 9 as needed), `rust-std/translate/src/main.rs`, the parts of
`user/src/bin/shell.rs` for `launch`, `read_io`, `write_output`, `read_runner`, `free_place`, `start/src/wasm.rs` (head),
`linker/src/list.rs` (head), `design-shared-libraries.md` 12.3, `design-policy-file.md` 5 and 12 on `origin/policy-allow`,
`limits.md` and `filesystem-service.md` (the parts named); `linker/src/policies.rs` and `shell/policy.rs` on `origin/policy-allow`
(section 9); `kernel/src/kmain.rs` (`mod programs`), `kernel/build.rs` (program checks), `scripts/make-image.py` (section 7).
**Not read:** `shell/remembered.rs` in full; whether the shell reads the stick the machine booted from; the size of today's `BOOTX64.EFI` and of the boot
partition; `wasi-01`, which is not on the remote yet. Each is named where it matters.

## 13. What it takes for jaq to run (the 8 MiB and the 4 MiB), on paper

**The case.** jaq 3.3.0, built for `wasm32-wasip1` and compiled, is 8,662,400 bytes (8.26 MiB) as its authors ship it and 6,790,344 (6.48 MiB) built for size
(`opt-level=s`); hexyl is 1.6 MB (runs 53149017596, 53154418521; `docs/third-party.md`). **[M]** = measured, **[R]** = read in the code, **[I]** = inferred, not measured.

**Where the two numbers come from.**
- **8 MiB** is `storage::PROGRAM_MOST` (`user/src/bin/shell/storage.rs:811`), the most of a program file the shell reads. The file is read *once*
  into one memory object, `held_with` (`storage.rs:872`), allocated from the shell's own budget (`user::allocate`) and mapped into a fixed address range
  of `PROGRAM_MOST + 4096` (`shell.rs:104` `IMAGE`, `:107` `RUNNER`, `:109` `TOOL`, `:137` `PART` for each of four libraries). Those ranges are
  address space, not pages; the pages are the object's.
- **4 MiB** is `COMPONENT_MOST` (`shell.rs:119`, checked at `:2764`), which is the runner's own range `AT` = 4 MiB + 4096 (`wasm/runner/src/run.rs:21`,
  mapped at `:33`, length cut at `:39`). The runner *maps the shell's object* (no second read); the range is a constant of the runner, and the
  shell's check repeats it, so that a longer file is refused with a sentence before the runner starts.
- A third, **4 MiB again**, is `INPUT_MOST`/`OUTPUT_MOST` (`shell.rs:123`, `start/src/lib.rs:47`): the translator's input and output objects. They
  do not matter for a `.cwasm` (no translation); for jaq's own 3.6 MB `.wasm` they do: the translator failed at 1.8 MiB **[M]** (section 5), so jaq could only ever be
  compiled elsewhere, as here.

**Is the compiled program held twice?** It was (before 13.1 was built) **[I]**: once as the shell's object (mapped in the runner at `AT`, shared, no copy), and once by the engine.
`Component::deserialize`/`Module::deserialize` (`wasm/engine/src/host.rs:134`, `wasi1_link.rs:215`) take a slice; the engine has no virtual memory
(`config.rs`: `memory_reservation(0)`, no `wasmtime_mmap_*` hooks in `lib.rs`, only the thread-local ones), so wasmtime's code memory is a heap
allocation that the bytes are copied into, and that heap is the run's `--mem`. That fits `COMPONENT_LEAST` (`shell.rs:117`): 8 MiB ran and 7 MiB did not, for a 0.75 MiB
component: the runner 1.4 MiB, a fiber stack 0.5 MiB and about 4.4 MiB of heap; "a larger program needs more". So a run costs about
**(before #347) 2 × F + 6.4 MiB + what the program itself grows to** (F = the file), of which F is the shell's and F + 6.4 + the growth is `--mem`.
The runner's own file (1.4 MiB) is also read out of the shell's budget during the start, and the shell uses some itself; both come on top.
**In place:** wasmtime's `deserialize_raw` takes the bytes without a copy, so F is paid once: section 13.1 (read in wasmtime 48.0.12). The 6.4 MiB are a floor measured with a 0.75 MiB
component; part of the heap grows with the program (metadata, function table, types), so for jaq every figure below is **[I]**.

*(Written when the shell had 16 or 64 MiB. Since then its budget grows with the computer: `filesystem-service.md`, "The shell's memory".)*

**What 16 MiB for both costs.** The shell's budget is `PAGES` = 16 MiB, or `PAGES_MORE` = 64 MiB when at least 512 MiB are free at the start
(`user/src/link.rs:253`, `root.rs` `choose_pages`: `free / 8 >= PAGES_MORE`).
- **256 MiB machine [R]:** the shell has 16 MiB. One 16 MiB object is the whole budget: nothing is left for the runner's 1.4 MiB read, so it is refused
  ("no room to read it") before it runs. Even 4 MiB is at the ceiling: 2 × 4 + 6.4 + 1.4 = 15.8 leaves about 0.2 MiB, less the shell's own use. Raising a constant **gains nothing here** and makes the
  refusal come from a different place. jaq (6.48 MiB) cannot run on such a machine as things are (2 × 6.5 + 6.4 + 1.4 = 20.8 > 16). In place it would be at the edge (6.5 + 6.4 + 1.4 = 14.3, or 15.9 with today's 8M floor, before the shell's own use and the program's growth): probably not usable, unmeasured.
- **The laptop [R/I]** (and any machine with 512 MiB or more free; the laptop has far more, exact RAM not read here): the shell has 64 MiB, `--mem` up to 56M. A 16 MiB
  program: object 16 + `--mem` of at least 16 + 6.4 + growth. Of the 48 MiB left for `--mem`, about **25 MiB is what the program itself may grow to**, and nothing is left for a second
  `--mem` program or for a translation (48M) while it runs. At 8 MiB: growth of about 40 MiB is left. **Address space is not free either:** `PROGRAM_MOST` sizes seven ranges (`IMAGE`, `RUNNER`, `TOOL` and `LIBRARY_1` to `LIBRARY_4`, `shell.rs:104-137`), so 16 MiB is 56 MiB more of address
  space, and the ranges would **overlap**: each would be 16 MiB + 4096 while the libraries are 16 MiB apart (0x4800_0000, 0x4900_0000, ...), so `LIBRARY_4` (0x4b00_0000) would run into `RUNNER` (0x4c00_0000),
  and `RUNNER` into `INPUT_AT` (0x4d00_0000). 16 MiB means the shell's address map is moved, too.
- **What a program from a stick may then use at most:** its own file F, as much as the shell's 64 MiB less the runner and the others; in any case **never more than the shell's
  budget, and not more than 56M of `--mem`**. The limit on one program's memory is set by the shell's budget and `--mem`, not by the file limit, and neither is changed by this page.

**Recommendation.** Do not go to 16 MiB. (1) Make the two numbers **one**: `COMPONENT_MOST` = `PROGRAM_MOST` = **8 MiB**, the runner's `AT` (`run.rs:21`, `:33`, `:39`: the number is written three times), the shell's check (`shell.rs:119`) and its message (which says "(4 MiB)" in words); host-tested; no kernel,
ABI or budget change. `INPUT_MOST` and `OUTPUT_MOST` stay at 4 MiB (their comments tie them to `COMPONENT_MOST`, `shell.rs:122`, `start/src/lib.rs:45`: the comments are corrected, the values are not). That admits jaq built for size (6.48 MiB) on a machine with a 64 MiB shell with `--mem` of about 24M **[I]**, and hexyl and the like at any level. (2) In-place `deserialize_raw` (13.1): if it holds, it takes F out of `--mem`, which is worth more than a higher limit; it does not by itself make a 16 MiB shell enough for jaq. (3) jaq as its authors ship it (8.66 MB) needs either the 16 MiB (8.26 MiB as the object and again in `--mem`: 16.5 MiB against 13 for the size build, and the shell's address map moved) or the size build; I would take the size build, since nothing of the tool is kept and the build flag is an environment variable, not a patch.

**What the owner decides.** (a) Whether the WebAssembly runner's limit may rise from 4 MiB to 8 MiB (recommended; a stated limit, not a right). (b) Whether a tool built
for size (`opt-level=s`) counts as "as its authors ship it" for a known tool, or whether only the crate's own profile does (then 16 MiB, and the shell's address map moves). (c) Whether machines with a 16 MiB shell are
allowed to say "not here" for such tools (recommended) or the shell's budget is to grow for them (a larger decision, not proposed).

### 13.1 Running the compiled bytes in place (`deserialize_raw`): what wasmtime 48.0.12 asks, on paper

Read in the source of wasmtime `v48.0.12` (paths under `crates/wasmtime/src/` unless said; `crates/cranelift/src/obj.rs`, `crates/environ/src/obj.rs`). Nothing was built or run.
- **The entry points exist.** `Module::deserialize_raw(engine, NonNull<[u8]>)` (`runtime/module.rs:427`) and `Component::deserialize_raw` (`runtime/component/component.rs:246`)
  "will not create a copy of the provided memory but will use it directly". They call `Engine::load_code_raw` (`engine.rs:916`), which wraps the slice in `MmapVec::from_raw`
  (`runtime/vm/mmap_vec.rs:128`, variant `ExternallyOwned`); `load_code` then runs the same `check_compatible` and `CodeMemory::new` + `publish` (`engine.rs:940-951`). The copy that
  we pay today is `load_code_bytes` (`engine.rs:887-899`) = `MmapVec::from_slice_with_alignment` (`mmap_vec.rs:142-150`), a heap allocation and `copy_from_slice`: what `deserialize` does (`module.rs:409`).
- **Alignment: none, on one condition.** `required_code_alignment` is 1 unless the engine has a custom code memory (`engine.rs:876-880`), and Nacre's has none (`custom_code_memory` is not set anywhere under `wasm/`).
  For Pulley the text section is aligned to 1 (`cranelift/src/obj.rs:30-37`: "text pages will not be made executable with pulley"). `CodeMemory::new` checks that each section's offset is a multiple of its own
  alignment *relative to the start of the slice* (`code_memory.rs:168-176`), so the 8-byte length header in front of the file today is harmless **[I]**: the slice given starts after it, 8-aligned. The ELF headers and tables are read through the `object` crate, whose integer types need alignment unless
  its feature `unaligned` is on; wasmtime turns it on (`crates/wasmtime/Cargo.toml:50`): that is the condition, and it holds for the wasmtime we build.
- **Who makes it executable: nobody.** A Pulley `.text` carries `SH_WASMTIME_NOT_EXECUTED` (`cranelift/src/obj.rs:88-97`, `environ/src/obj.rs:32`), read at `code_memory.rs:205-207` as `needs_executable = false`, and `publish` (`code_memory.rs:415`)
  skips the protection change; without virtual memory it does not make the image read-only either (it says this is only "defense in depth"). **So the rule "no memory is writable and executable at once" is not in play at all**: the
  bytes are data for the interpreter. No relocations: `CodeMemory::new` refuses any section with relocations (`code_memory.rs:181-193`, except `.debug_*`), so the image is never patched; `MmapVec::as_mut_slice` on externally owned memory **panics**
  (`mmap_vec.rs:285-287`); wasmtime writes nothing into it.
- **Lifetime:** the memory must outlive the `Module` and never change (`module.rs:417-423`). The runner maps the object at `AT` for its whole life and already holds it as a `&'static [u8]` (`run.rs:31-41`): it is never unmapped. It would be `NonNull::from(bytes)`. `load_with` and `load_module` take `&[u8]` today: they must take `&'static [u8]`, or their `# Safety` text must demand it.
- **A plain `.wasm`** is handed to the runner as the translation (`translation_of`: a kept file, or the translator's own output object), not as the hashed file. In place, the translator must have ended and no writable capability or mapping of its
  output object may be left, and the bytes checked (the kept file's hash) are the bytes run: the same condition as below.
- **Could the runner satisfy the rule, with the seal on exactly the bytes that run?** The shell hashes the bytes it reads in its own mapping (`shell.rs`, `shell.hashed(image)`, before the classification at about `:2742`), and
  hands over *that same object*; the runner's mapping is read-only (the capability has no write right, `run.rs:35`). So the bytes that run are the bytes that were hashed, with one window to close: the shell itself holds the object
  *writable* at `IMAGE` until it deletes the capability (`held_with`, `storage.rs:878-880`), which is *after* the runner was started; the window exists today too, until the engine has copied. In place it lasts the whole run. So the **condition** is:
  **no writable capability or mapping of the object is left once the runner starts** (the shell unmaps its writable mapping and deletes the capability, or maps the object read-only, before it hands it over). Hashing again in the runner (7 MiB is about 0.1 s under TCG **[I]**) is then only a belt.
- **What it saves:** the second copy, for every WebAssembly program: F goes out of `--mem`, so the cost of a run falls from about 2F + 6.4 MiB to F + 6.4 (+ growth), and `COMPONENT_LEAST` (8 MiB for a small program) could be lowered after a measurement. On a 16 MiB shell jaq (6.5 MiB built for size) would then be at the edge: 6.5 (object) + 6.4 (`--mem`: runner, stacks, heap) + 1.4 (the runner's file, read out of the shell's budget) = 14.3, or 15.9 with today's 8M floor, before the shell's own use and the program's growth: probably not usable, and unmeasured **[I]**. On a 64 MiB shell it runs with `--mem` of about 12 to 16M **[I]**.

**What stays unproved** (each is one measurement or one read, before any code):
1. That nothing after `from_parts` copies or writes. Read by the reviewer: `Module::from_parts`, `from_parts_raw`, `Component::from_parts`, `CompiledModule::from_artifacts`, `StoreCode::new` (it makes a private copy only with the feature `debug` and guest debugging on, and for external memory that fails; we build without `debug`). **Unread: instance creation and the data segments.** Test: a host test that runs hexyl with `deserialize_raw` and reads the runner's heap use against `deserialize`.
2. That a `.cwasm` of this compiler passes `CodeMemory::new` at an 8-byte (not 16 or 4096) offset from the mapping's start. By the rules above it does (alignment is relative to the slice); the boot `x86-full-wasm` family would prove it.
3. Instruction-cache and W^X do not apply to Pulley; a change to a native backend (W5, section 11) would need a custom code memory (`engine.rs:876`, alignment and `publish_executable`) and the answer above would not hold: this is Pulley-only.
4. Whether any crate of the run path needs the copy's 'static lifetime or its alignment: none found; not all were read.

**Built (PR "the runner runs a compiled program where it lies")**: `run.rs` / `command.rs` / `wasi1_link.rs` / `host.rs` call `deserialize_raw` on the mapped slice (`&'static [u8]`). The shell's `seal_component` is the condition above: it derives a read-only capability, deletes the writing one (and with it the writing mapping), asks for a write right through the old slot and must be refused (`stats` counts: "compiled programs sealed / writes refused"), maps the object read-only, looks at the bytes again (the file's hash where a policy names one), and only then starts the runner. Boots: `x86-full-wasm4`, `-wasm-tools`, `-wasm-tools-large` (compiled files; an 8-byte offset passes `CodeMemory::new`, which settles open item 2). A plain `.wasm` (translation) run in place is booted too (`x86-full-translate-run`, `-module`, `-policy`). Memory: see the next paragraph.

**Measured (run 53197467225 and 53197475594, the shell's floor lowered to 1 MiB for the sweep, the file in place)**: hexyl (file 1.6 MiB) ran in `--mem 5M` and failed in 4M ("out of memory (failed to allocate 16384 bytes)"); jaq (6.5 MiB) ran in 9M and failed in 8M ("memory allocation of 12288 bytes failed"). Before (the runner copied the file): jaq 15M, hexyl 8M (the shell's floor, not its need). So for jaq the need fell by 6 MiB, about the size of its file: **the file is no longer in `--mem`**, and what is left is the runner, a fiber stack and the engine's heap, which grows with the program (hexyl about 5 MiB, jaq about 9). The shell now uses `least = max(8M, 4 MiB + 0.9 × file)` rounded up to whole MiB (a line chosen a little above those two points, 5.4 and 9.85 MiB, rounded up: jaq 10M, hexyl 8M, and 8M stays the floor of every small program, which was not re-measured below 8M), the default is the line + 2M, before the floor of 8M (jaq 12M, was 17M; hexyl 8M), and the refusal on a small shell counts `file + 2 MiB (the runner's own file and start) + least`, not 2 × file + 6.4 MiB. On the shell of 16 MiB a compiled file now fits up to 5.0 MiB (was about 4.8 MiB; whole MiB of `least`, 5 + 2 + 9 = 16); jaq (6.5 MiB) still needs the shell of 64 MiB. The saving is real for a large program (jaq: 5M of `--mem` by default; the small-shell refusal's sum for jaq falls only from 19.2 MiB to 18.5), and none for a small one (hexyl: the floor). The line rests on two programs only, and jaq was measured on `-n "1 + 2"`, which reads nothing: real input needs more heap.

### 13.2 What stays at 4 MiB after the runner takes 8 MiB (said plainly)

`COMPONENT_MOST` is 8 MiB now (one number with `PROGRAM_MOST`, runner and shell). `INPUT_MOST` and `OUTPUT_MOST` (the translator's input and output objects) stay at 4 MiB. So:

- **jaq runs on Nacre only as a `.cwasm` compiled on a runner** (`scripts/known-tools.py`, `nacre-wasm-compile`), 6.5 MiB. `run jaq.wasm` directly on Nacre would be translated to more than 4 MiB (and
  its 3.6 MB input is under `INPUT_MOST`, but the translator failed at 1.8 MiB in memory, section 5) and is refused: the shell's words for an input or a translation over 4 MiB now say that the
  runner takes a compiled program up to 8 MiB and that it is to be compiled elsewhere.
- **Measured (run 53176948669, a shell of 64 MiB, `x86-full-wasm-tools-large`):** jaq 3.3.0 built for size runs with `--mem 15M` and fails with `--mem 14M` (`memory allocation of 12288 bytes failed`,
  the engine's heap; 13M the same, 12M the same), that is at 1 MiB steps. A shell of 16 MiB (a machine with less than 512 MiB free at start) refuses it before anything starts, with the words "this computer has too little memory".
- **Since 2027-01-02 a translation may be 8 MiB** (section 5, "A translation may be 8 MiB"), so the first point above is the state before:
  on a computer whose shell has 512 MiB, `run jaq.wasm` translates it on Nacre. The input and an `--output` stay 4 MiB.
- **The default `--mem` (nothing said, no policy memory):** `max(8 MiB, 4 MiB + 0.9 × file + 2 MiB)` in whole MiB, not more than the shell's whole budget less the file and 2 MiB for the runner (programs already running are not counted), and never below the least (`max(8 MiB, 4 MiB + 0.9 × file)`, whole MiB, which is also what a typed `--mem` or a policy is refused under). hexyl (1.6 MiB) keeps 8M; jaq (6.5 MiB) gets 12M (before the runner ran the file in place: `max(8, 2 × file + 4)`, 17M, over the 15M it needed then). The
  "no room" words say so. `x86-full-wasm-tools-large` runs jaq once with nothing said.
