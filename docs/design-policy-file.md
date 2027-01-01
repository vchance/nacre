# A permission file for programs, shared with watoots

Status: **stage 1 approved by the owner on 2026-12-31, with a reader of our own and a question before each start
(section 10, 1 and 2); stages 2 and 3 are not decided.** Read for it: Nacre with ABI 6.0 (601c6db6) and watoots 0.7.1 (855a432), whose files were only read. No code was compiled or
run. Line counts are estimates. `docs/design-wasi.md`, a draft in pull request #215 and not in this repository yet, plans in its section 7 the same file for WebAssembly components; where
the two differ, section 9 says so.

## 1. Summary

Today the person who starts a program types what it may reach, each time:

```
run --mem 8M --read /src --write /out --space 128M /bin/tool a.txt
```

With this, the same is written down once, in the format watoots already has (its `docs/MANIFEST.md`):

```toml
[permissions]
fs.read  = ["/src"]
fs.write = ["/out"]

[limits]
memory  = "8MiB"

[determinism]
enabled = false          # a native program runs on the real clock

[signature]
required = false         # nobody has signed it
```

```
> run --policy /etc/tool.toml /bin/tool a.txt
/bin/tool may
  read             /src
  read and change  /out
  store            64 MiB at most, in what it may change
  memory           8 MiB
  console          this one, to print and to read what is typed
  clock            time since the start (every program can read it)
  random numbers   real ones, read only (every program has them)
  not              date and time, network
start it? y/n
```

- **The file gives nothing that the command line could not.** Each line becomes a capability or a limit that exists
  or is built for it. No kernel or ABI change is needed as far as this reading shows.
- **A line that Nacre cannot keep stops the start.** It is never skipped.
- **A file is a request until the person has said yes.** A yes can be remembered, for exactly that file and exactly
  that program (section 5).
- **No code is taken from watoots, and nothing changes there.** What is shared is the format, its meaning, and a set of
  test files that both must read alike (section 6).

## 2. Who grants

`docs/design-posix.md` 4.3 decided that the person who runs a program names what it reaches, and left room for a file
"as a *request* that the shell shows and the person accepts". This is that file.

The command line has a property a file lacks: what is typed is what is granted. A file can be changed between two
starts, by an editor, by a copy from a stick, or **by a program that was given the folder it is in**. Such a program
could write itself more rights for its next start. Hence three rules:

1. The shell shows what the file gives and asks, every time, unless that very content was accepted for that very
   program.
2. A file is refused if it gives `fs.write` over itself, over the program it is for, or over a library of that program.
3. What was accepted is kept in `.nacre`, which no program is ever handed (`docs/design-shared-libraries.md` 3.3).

What the shell shows is made from what it **will hand over**, not from the text of the file. Control characters in
paths are shown escaped, so that a file cannot paint over the question.

## 3. What each line means

**The rule for both systems: less than the file says may be given, if it is said. More, never.**

### 3.1 Permissions

| Key | For a program on Nacre | Kept by | Today |
|---|---|---|---|
| `fs.read` | As `--read`: a folder and all in it. Nacre also takes a single file | The file service | Exists, 4 paths together with `fs.write` |
| `fs.write` | As `--write`. Never the top folder, `.nacre` or a stick | The file service | Exists |
| `net = "deny"` or absent | No network | Nothing is handed over | Exists |
| `net = "linked"` | In watoots: the interfaces are there and reach nobody. Here the same as `deny`, and shown as such | Nothing is handed over | Exists |
| `env` | The named variables, nothing of the shell's. They are data and grant nothing | The start block | The C library has the variable list; the shell fills none. Stage 2 |
| `clocks = "wall"` | The date and time, to read only | The kernel, by a capability | The shell holds it where `fetch https://` works, and lends it to the TLS helper alone. Stage 2 |
| `clocks = "monotonic"` or absent | Time since the start | **Cannot be denied**, see below | Exists |
| (no key) | The system's generator, read only | The kernel, by a capability | **Every program has it** (the owner's decision of 2027-01-01, `design-posix.md` 4.2): a policy neither gives nor takes it, so there is no `random` key, and a file that names one is refused like any unknown key. The screen says so |
| `logging` | Refused for a program: it has its console | | |

**One difference that has to be said.** In watoots a missing `clocks` denies every clock. On Nacre each program can read
the time since the start; the kernel has no permission for it. That is more than the file says, against the rule
above. So the shell shows the line `clock  time since the start (every program can read it)` at every start. A permission
for it would be a kernel change and is not proposed here.

**Paths with `*` are refused.** watoots opens each path as one folder, without patterns. Its guide shows
`"${workspace}/**/*.md"` as its first example; by its code (`plugin.rs:1578`) that looks for a folder of that literal
name and fails at the load. That is safe, but the example misleads. Worth a correction there.

**Variables.** `${plugin_dir}` is the folder the program is in, on both systems. Others come from `--var name=value`. An
unknown one is an error, as in watoots. They are what makes one file usable on both, because the paths differ.
`photos:album`, a path on a named volume, works on Nacre only.

### 3.2 Limits

| Key | For a program on Nacre | Today |
|---|---|---|
| `memory` | The program's whole budget, its code included; in watoots, the component's own memory. The kernel keeps it | As `--mem`: 64 KiB to **16 MiB** |
| `memory` absent | watoots gives 64 MiB. Here the usual 2 MiB, and the shell says it: less, so allowed | Exists |
| `timeout` | In watoots for each call. A program is one call, so: it is ended after that time | The shell can end a program, but has no timer for it. Stage 2 |
| `fuel`, `log_bytes`, `log_messages`, `transfer` | Refused if the file has them: nothing here counts them for a native program | |

A program also keeps the limits of ABI 6.0: one domain, 4 threads, no DMA. The file cannot raise them.

### 3.3 The other tables

- **`[determinism]`.** watoots turns it on unless the file turns it off: a fixed clock, and random numbers that repeat.
  A native program cannot be run that way. The file must therefore say `enabled = false`; without it the start is
  refused, with that line in the message. Otherwise a file that means "repeatable" would run as something else.
- **`[signature]`.** As in watoots, a file must say `required = false` or name keys. With keys, the start is refused
  until Nacre can check them; they are never ignored.
- **`[nacre]`**, new, for what only Nacre has: `space = "128MiB"` (`--space`) and `libs = ["/lib/libz.so.1"]`
  (`--lib`). watoots refuses a file with an unknown table, which is right: such a file is for Nacre only. A key that both
  could keep belongs into the common format, by a change in watoots first.
- **`[http]`** of `docs/design-wasi.md` (draft, #215) stays with the gate described there. Refused until that exists.

## 4. What the shell does

1. Reads the policy file, 64 KiB at most, and then the program's file, once each. What is checked, shown and used is
   that one copy.
2. Turns the policy into the `Launch` that the command line gives today (`console/src/shell.rs`), and applies the same
   checks to it. There is one path to a start, not two.
3. Refuses `--policy` together with `--read`, `--write`, `--mem`, `--space` or `--lib`. Adding to a file on the line
   would make it unclear what was accepted.
4. Shows, asks, starts. `access` then lists what the program was given, as for any other.

`inspect --policy FILE /bin/tool` does all of this but the question and the start. It reads the program and its
libraries, makes every check, and has the grants made that it shows; they are taken back at once.

A native program does not declare what it wants, as a component does. So Nacre cannot say "it also wants the network". A
program that lacks something sees `ENOENT` or `EACCES`, as today.

## 5. Remembering a yes

```
> policy allow /etc/tool.toml /bin/tool     shows it, asks once, remembers it
> run /bin/tool a.txt
tool runs with its policy: read /src, change /out
> policy list
> policy remove /bin/tool
```

What is kept is **a copy of the policy's bytes**, not a pointer to the file, in `.nacre` of the pool and never on a stick.
A list `.nacre/policies` binds the SHA-256 of the program to the SHA-256 of the copy, as `library allow` binds libraries,
and is written, checked and set aside when damaged by the same code (`nacre_linker::list::seal` and `unseal`). If the
program is rebuilt, it is not the one that was allowed: the shell says so and does not start it with the old rights.
Changing `/etc/tool.toml` changes nothing until it is allowed again, and the original file plays no part after the yes
(so the question's "no write over the policy file" rule is for the program, its libraries and the runner). A damaged list
is not used: programs start with the console alone, and each start says so.

`run --bare /bin/tool` starts it without its policy. Options on the line do the same, and the shell says it.
`policy allow` with `--output` or `--input` is refused, as `run --policy` is: allow the policy, and give the file to the
start as `--read`/`--write` in the policy, or run with `--bare` and the options on the line.

## 6. What is shared with watoots, and how

| Option | For | Against |
|---|---|---|
| A. watoots' own code, split into a crate without `std` | One reader | Brings `toml`, `serde` and what they need into the shell, which holds more rights than any other program. Until now only TLS may use outside code |
| B. The same, in a program that holds nothing and answers in a fixed form | One reader, kept apart | The outside code stays, and one more program is started for a small file |
| **C. A small reader of our own for a part of TOML, and shared test files** | No outside code. A few hundred lines | Two readers could understand one file differently |

**Recommended: C.** `toml` can be built without `std`, by its `Cargo.toml` (1.2.3), so A is possible. It is
not worth its price for a file of twenty lines.

**Two readers must not disagree**, since a difference would be a hole: a file looks harmless in one place and grants more
in the other. Three things guard against it:

- **Our reader takes less than TOML and refuses the rest.** It takes comments, tables, dotted keys, plain and literal
  strings, whole numbers with `_`, `true` and `false`, lists, and the one-line table for `env`. It refuses a key given
  twice, multi-line strings, dates, fractions, and every key it does not know. The keys of `[signature]` are usually
  multi-line; they are refused at that point, as section 3.3 wants.
- **A fuzz target compares it with `toml`**: whatever ours accepts, `toml` must accept too, with the same values. The
  outside code is then in `fuzz/` only and in no kernel image.
- **A folder of test files**, good and bad, each with what it has to mean. Nacre's copy starts from the 13 policies in
  watoots' `examples/policies`. If the owner wants it, watoots runs the same folder in its tests.

If the WASI trial succeeds, the runner needs watoots' table from imports to permissions (`imports.rs`). That is a
separate step, and section 8 of `docs/design-wasi.md` (draft, #215) stands for it.

## 7. What can go wrong

| Attack or mistake | Answer |
|---|---|
| A program rewrites its own policy | Refused if the policy is in what it may change; otherwise shown and asked, or the accepted copy is used |
| A program from a stick brings a generous policy | It is shown and asked. The person can still say yes to too much: this file makes that quicker than typing it |
| A policy names a folder by a link or by `..` | Resolved as `--read` does today, and shown as resolved. There are no links |
| A very large or deeply nested file | 64 KiB, two levels, lists of 16. Checked before memory is asked for |
| A misspelt key, such as `fs.raed` | The start is refused and the line is named |
| Asked so often that people always say yes | `policy allow`. The question stays for what is new or changed |
| The pool is changed from another system | As for the list of libraries: such a person can change the programs too |

**What it does not give.** It does not make a program honest, and it does not say what a program needs. Each start still
gets at most what one command line could have given it.

## 8. Stages

| | Stage | Lines, code + tests |
|---|---|---|
| 1 | The reader, its test files and the comparison with `toml`. `run --policy` and `inspect` for `fs`, `memory`, `space` and `libs`, with the question at every start. All other keys refused | 700 + 700, one boot |
| 2 | `env`; date and time; `timeout`. The shell lends the clock, to read only, where a policy says so; kernels without a network give it to the shell first. The C library gains the calls | 400 + 350, one boot |
| 3 | `policy allow`, `list`, `remove` | 350 + 300, one boot |

Stage 1 is useful by itself. Stage 2 changes a rule written down in `user/src/link.rs`: the clock the shell may set is lent
to nobody but the TLS helper. A program would get a copy that only reads. In a kernel without the network, the shell
gains both rights.

## 9. Differences from `docs/design-wasi.md` (draft, #215)

- Its table in section 8 expects the types and checks of `manifest.rs` as a shared crate. For the shell this note
  recommends shared test files instead. The runner may still use the crate, since it holds nothing beyond its policy.
- It lets the policy be shown before the start. Here it is also **asked**, because the file may have changed.
- `timeout`, `memory` and the rule "never more than the file says" are the same in both.

## 10. Questions for the owner

| | Question | Recommended |
|---|---|---|
| 1 | A reader of our own, or watoots' code with its outside packages? | **Our own**, compared with `toml` by the fuzzer |
| 2 | Ask before each start until the file was allowed? `--lib` is taken without a question | **Ask.** A typed path to a library names one thing; a policy file can hold anything |
| 3 | After `policy allow`, does plain `run` use the policy? | **Yes**, and it says so in one line |
| 4 | Build stage 1 now, or after the file system and 6.0 are settled? | **After.** It changes the shell, as several open branches do |

## 11. Stage 1 as built

`console/src/toml.rs` reads, `console/src/policy.rs` says what it means and how it is shown, both without a heap;
`user/src/bin/shell/policy.rs` is the shell's part. The test files are in `console/tests/policies`, the comparison with
`toml` is the fuzz target `policy`, and the boot is `x86-full-lib-policy`. Where the text above left something open, the
stricter reading was taken:

- **The program is a file.** A program of the image has no file and no folder, so `--policy` refuses it.
- **A path begins with `/` or with a volume's name.** `src` would be below the working folder in watoots and below the top
  folder here. A path with `\` is refused too, since on a stick `\u{2e}` is another way to write a dot.
- **Sizes are whole numbers of bytes, or have `KiB`, `MiB` or `GiB`.** watoots also takes `MB` and `M`, which are not
  what `--mem 8M` means. `memory` is rounded down to whole pages; `--mem` rounds up.
- **`[permissions.fs]` is refused**, and `"text"` with a `\` in it: a file for both systems writes `fs.read =` and `'text'`.
- **More limits of the reader:** 32 keys, 8 tables, names of 64 letters, and 4 `--var`.
- **The question** is asked when nothing has come from the keyboard for 0.2 s. What came before is thrown away, also a
  line that was begun. Ctrl-C at any time since the command began is no.
- **The list cannot be imitated by a path.** Blanks at either end of a path or beside each other are printed as `\x20`, and
  a row that goes on begins with 17 blanks and `|`, which no path can print. A list longer than the screen is shown
  a screenful at a time, and the question comes after the last. The screen counts as 24 rows of 80 at most, since a
  terminal at the serial port does not say its size.
- **Where a library is read from is shown**, as for the folders. One of the owner's library list is shown by its name.
- **A `--var` that the policy does not use** is refused.
- **On a stick, a path may hold the short name of a file** (`MYNOTE~1.TXT`). It is shown as the policy has it, not as the
  long name.
- **`env = {}` and `clocks = "monotonic"`** would give nothing more, but are refused with the other keys of stage 2. So
  each of watoots' 13 policies is refused as it is.

The shell grew by 52 KiB in memory, from 692 to 744 KiB (x86-64, release).

**Not checked:** whether `timeout` needs a thread of the shell; and how watoots' C and C++ users write their policies.

## 12. Stage 3 as built

`nacre_linker::policies` (host tests in `linker/tests/policies.rs`, fuzz target `policies`, nightly only) holds the list;
`user/src/bin/shell/remembered.rs` is the shell's part, on the path of `run --policy` (`policy.rs`), which it shares:
`policy allow FILE /path/tool` is `inspect` with a different question, and a yes writes the copy and the list instead of
starting.

- **The list** `.nacre/policies`: `policy PROGRAM-SHA256 COPY-SHA256 PATH`, then the `volume NAME IDENTITY` lines of the
  entry, a `reach SHA-256` line, the `lib SHA-256 PLACE PATH` lines of the libraries the policy names by path, a `runner SHA-256` line for a component,
  then its `var NAME VALUE` lines (4 at most, fixed at the yes). At most 32 entries, a path of 256 ASCII bytes, 4 libraries and a runner, a
  list of 128 KiB, a policy of 64 KiB. The head, the `end` digest and the rule "what is read must be what `write` makes"
  are the library list's; a file that is not that gives no list at all. Copies are `.nacre/pol-<hex>`.
- **Everything that runs with the rights is pinned**: the program, the policy, each library the policy names by path and, for a
  compiled component, the runner `/bin/wasm-run`. The hash is of the bytes that are mapped and started. A start where any is
  another file is refused, and the line names which (`/lib/x.so is not the file that was allowed with it`), and says to
  `policy allow` again or `run --bare`. A new build of Nacre has another runner, so **a remembered component needs a new yes
  after an update**: nothing is loosened. Libraries of the owner's list are checked by their hash, as always.
- **What each path means is pinned.** At the yes the program and every path handed over is kept as read or changed, the identity of
  its volume (or `pool`) and the path there, as one hash, `reach`; the libraries are kept by the same place and path. At a start the
  paths are resolved as they are today and compared: another `default`, or an alias turned to another volume, is not started, and
  the line says where each path is now. It is refused, never answered with the kept path.
- **The key is the path**, resolved (`..` gone) and with its volume: `/bin/tool`, `NAME:tool`, and a program with no volume's name
  while a stick is the `default` is that stick's (the volume's name without regard to case),
  **and the hash**. A path on the list whose file is another is refused (`it has changed since`); the same file at
  another path starts with the console alone and one line says where it is allowed. One policy for a path: allowing again
  replaces it after the same question.
- **Volumes.** A stick is told by its identity, not by what it is called: an alias made or dropped later changes nothing for the sticks, the libraries and the paths (they are kept by identity); the key of a program on a stick has the name it was typed with, so another alias is another key (safe: the console alone). A stick
  with no identity (serial 0, no GUID) cannot be remembered. The identity of every stick the policy or the program names is kept as an alias keeps it
  (`console::alias::write_identity`), and the question shows each with its label. At each start the sticks that are handed
  over must be the ones that were, and are not started with less: a volume that is not plugged in, or is another stick of
  the name, refuses the start in words. A full copy of a stick (same label and identity) cannot be told apart
  (`docs/design-volumes.md` 5.3): an alias is a convenience, not a proof.
- **The question** is the list, paged, with the volumes, what a yes means and, directly above the question, how many things are read
  and changed and each that may be changed by name. All of it is rows of the list, so that nothing of it scrolls by unread. The question is `allow it, with any arguments? y/n`, and the rows above it say that it holds until a file of it changes or
  `policy remove`.
- **The start.** A plain `run /path` of a file program reads the list once. With an entry, the copy is read and its hash
  checked, the program is read once and hashed, and what is shown is checked by the same `wanted` as at the yes (no write
  over the program, its libraries or the runner), then one line names the rights (`tool runs with its policy: read /src,
  change /out`; control characters as in the question) and the program starts. `access` says `from a remembered policy`.
  A compiled component is the same, keyed by the component's path and hash; the runner is hashed at each start as before.
- **`run --bare` and every option** (`--mem`, `--read`, `--lib`, ...) start with the console alone and say that an allowed
  policy was not used. `--output` and `--input` are options: with a policy they stay refused (see section 5).
- **Failures.** A list that cannot be read: each start says it and goes on with the console alone; `policy allow` and
  `policy remove` refuse until `policy remove all` sets it aside as `policies.damaged`. The copy is written before the
  list, and the list is replaced whole or not at all, so a power cut leaves at most a copy that nothing names, which
  the next `policy allow` (which has read the list whole) or `policy remove all` sweeps. A full or read-only pool refuses the allow, and writes nothing that matters. A list that cannot be read for any reason (no room,
  a read error, Ctrl-C) is said in a line, and the start is with the console alone.
- **Tests.** The list: a round trip, damage at every byte, bit and cut, the rules of the lines, the limits, and a fixed
  library list that `seal` and `unseal` still write and read byte for byte. The boot `x86-full-policy-allow` allows,
  restarts, starts plain, is refused with a changed program or a changed library, and removes; with a damaged list. The boot
  `x86-full-wasm-policy` allows a compiled component: the runner is pinned, a `--var` is fixed at the yes, and a missing copy is said.
  The boot `x86-full-policy-stick` allows policies that name a stick (by alias, by made name, and a program on the stick): it starts with
  that stick, is refused without it and with another stick of the same label (nothing of the program runs), and starts again
  with the first put back. **Not tried in a boot:** a `default` stick, and a damaged copy.
  `Entry::differs` (libraries, runner, reach, sticks by identity) is a pure function with host tests, also for the default that was the
  stick at the yes and is the pool now. No boot sets a `default`.
