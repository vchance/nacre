# A screen for Nacre: the space, its panes, and the window system under them

Status: **stages 0 and 1 are approved and built (section 9a). On 2027-01-01 the owner approved stages 2 and 3, in the
emulator**, and since then stages 5 and 6 (9d, 9e); stage 7 is not approved. Written 2027-01-01 against
`c6ebbcf2` (`master`). Claims about the code cite file and line at that commit. No code was compiled or run for this
text. Marks: **[R]** read in a file named here; **[M]** measured, in a document named here; **[G]** a guess or an
estimate, with what it rests on; **(not checked)** where I did not look. A reviewer read the first version against
the code; its corrections are taken in, and where a fact is the reviewer's reading and not mine it says so.

The owner's words: "I would like something really cool and unique either by looks or usability like 3d or something",
then "more uniqueness and real utility", and for the third mockup: yes.

## Summary, on one page

**What the person gets.** One screen with two faces. **Work** shows programs' windows, flat. **The space** shows the
person's folders as slabs, each run of a program as a pane of glass lying on the folder it changed, and each thing a
program holds as a thread. One key, the Nacre key, goes from Work to the space; no program can see that key or draw in
the space. Lifting a pane shows the folder as it was before that run. Peeling a pane undoes the run. Dropping a folder
on a program is the permission; cutting the thread takes it back.

**What it is built from.** Almost all of it exists in the text shell today: `run --read/--write`, `access`,
`changes`, `undo`, `versions`, `restore`, `keep`, `policy allow` (`console/src/shell.rs:33-76`). The space is a
picture of those commands, not a second system. The shell stays the one program that gives rights.

**Who does what.** The `console` keeps the screen and the keyboard, as today, and **is the only program that ever
writes to the screen**. A new program, `desk`, puts the windows together into a picture in its own memory; the
console copies the changed parts of that picture to the screen, below **one line at the top that is the console's
own**. **Keys and pointer never pass through `desk`**: the console sends them straight to the shell while the space
is shown, and straight to the program with the focus otherwise. So `desk` can give no right and press no key; the
worst it can do is draw something false. What the console's line says, `desk` and programs cannot change: which
program gets the keys, and the words of every hand-over and every question before the person confirms it.

**The text console is always one key away.** The text key is acted on by the console alone, asking nobody: it stops
copying `desk`'s picture and shows its text, and the shell's prompt follows within a bounded time, whatever `desk`,
a program or a long command is doing (1.3). The console also goes to text by itself when `desk` stops.

**Pixels.** The firmware's picture, drawn by the processor. No graphics driver is needed for anything that carries
meaning. The laptop will show the mockup's **flat mode**: panes as offset sheets with real transparency, movement of
one pane at a time, no tilted scene, no blur. The tilted 3D view of the mockup is **not feasible on the laptop** in
any stage planned here: its graphics chips have no driver, and one of them cannot be handed to a program at all
(`docs/design-shared-groups.md:527`). We have **no measurement** of how fast our screen can be written
(`docs/realtime.md:263`); stage 0 takes it.

**What fits today.** The kernel has 16 domains and 64 threads (`core/src/scheduler.rs:100`, `:109`). A desktop
kernel **without USB and network holds eight programs with no kernel change** and no change to the shell's limit of
eight; the root task's list of shares needs a case for it (D13). With a USB keyboard and mouse the shell's limit is two today; five would fit the tables after a change of
constants in our own programs. Everything at once (eight programs, USB, sticks, network) needs about 25 domains and
about 100 threads and does not fit. Raising the tables is the owner's decision (6.3, D1 and D2); nothing here assumes
it.

**Not in the mockup's way, honestly.** Handing something to a program that already runs, a pane that fills while the
program works, and putting back one file of a run are **not built** and are left out of `undo` on purpose
(`docs/design-run-undo.md:193-198`, `docs/filesystem-service.md:758`). The first stages give: hand-over at the start,
a pane when the run has ended, and undo of the whole run.

**Changes asked of the owner.** No kernel ABI change and no disk-format change is needed for stages 0 to 7. One
small kernel change is needed for the laptop's own pointer (one more interrupt line in a list, D12). Every change of
a limit, a format or a rule is listed once in section 6.3, with an alternative that does without it.

**Later: sessions and a lock.** The screen, the focus and the windows belong to a **session**; today there is one.
The interfaces carry a session's number from stage 1, at the cost of one word, so that a lock screen (a late stage,
drawn by the console, never by `desk`) and a second person need nothing redone. No user accounts are built or
designed in detail here (section 8a).

**Order.** Ten small stages (section 9). Stage 0 is two numbers read from the laptop. Stage 1 is one static picture,
the console's line and the text key: small, and it proves the one rule everything else rests on. The first stage a
person would use daily is stage 3, text programs side by side in windows.

**Five questions** are at the end (section 10).

## 1. What the person gets

### 1.1 The rules

These are the third mockup's behaviour, written as rules. "Needs" names the mechanism; sections 2 and 3 describe each.

| # | Rule | Needs | Exists? |
|---|---|---|---|
| R1 | **Two faces.** Work: programs' windows. The space: folders, panes, threads, and programs as small live pictures | `desk`; the shell's window | New |
| R2 | **The Nacre key** goes to the space from Work. No program receives it. In the space nothing a program drew is shown except its small picture, greyed and labelled | The console takes the key before anything else sees it | The key exists for text: Ctrl-] (`docs/terminal.md:217-229`, `user/src/bin/console.rs:46-48`) **[R]** |
| R3 | **Nacre's words are in the console's line.** Every question ("start it?", "undo this?") and every hand-over is written there before the person confirms. Words anywhere else on the screen are not Nacre's | The console's line (2.2) | The questions exist as text (`docs/design-policy-file.md:38-44`, `docs/design-run-undo.md:119`) **[R]**; the line is new |
| R4 | **A slab** is a folder the person has handed to something at least once since the start, as it is now | `files` listing | Exists |
| R5 | **A pane** is one run that was handed something to change. It lies on the folder, clear except over the names it changed | The shell's run records | Exists for the last eight runs, after the run ended (`docs/design-run-undo.md:64-68`) **[R]** |
| R6 | **Lift** a pane: it and every later pane rise; under it the folder is shown as it was before that run | Opening a folder at an earlier commit (`fs/src/ops.rs:1078`); the run's commit `b` | Exists **[R]** |
| R7 | **Peel** a pane: the run is undone, after Nacre has said what it will do and the person said yes | `undo` | Exists (`console/src/shell.rs:44`) **[R]** |
| R8 | **Undo is not a trial.** The pane says so where it is peeled. What a program sent or copied elsewhere stays | Words | Exists in `help` (`docs/design-run-undo.md:171-175`) **[R]** |
| R9 | **A thread** joins a program to what it holds: thin for read, thick for change | `access` (`console/src/shell.rs:47`) | Exists **[R]** |
| R10 | **Hand-over**: drop a folder or file on a program, on "read" or "change", and confirm the words in the console's line with one key | What `run --read/--write` does (`shell.rs:65-66`) | Exists **at a program's start** **[R]** |
| R11 | **Cut a thread**: the program loses the thing at once, and the run's record is closed at that moment | `SYNC`, then `UNDERIVE` (`files/src/service.rs:1556`) | In the service; the shell does both only when a program ended (`docs/design-run-undo.md:64-65`). A command to do it sooner is small |
| R12 | **A kept hand-over** is a chip; pressing it runs that program with those things, and is refused if the program file changed | `policy allow` (`shell.rs:76`) | Exists **[R]** |
| R13 | **Flat mode** shows the same stack as offset sheets, with no movement that is not needed | Section 3 | It is the only mode on the firmware's picture |
| R14 | **Everything works from the keyboard alone** | Section 4.4 | Nacre has no pointer driver at all today |
| R15 | **The text console is one key away**, and comes by itself when the screen program fails | Section 1.3 | The console exists; showing another program's picture is new |
| R16 | **Versions** of one file are the shell's `versions` and `restore`, shown in the space on the file's row | `console/src/shell.rs:33-34` | Exists **[R]** |
| R17 | **The hour is said only when known.** Panes are ordered by checkpoint number; a doubtful hour is shown as such | `docs/design-time.md` section 2 | The states exist; whether `versions` marks them **(not checked)** |

### 1.2 What of the mockup is not feasible, or only later

| In the mockup | On the hardware at hand | When |
|---|---|---|
| The scene tilted in perspective, panes rising towards the eye | Not on the firmware's picture at the screen's full size (section 3.3). Flat mode instead | Only with a graphics driver, and none is planned for the laptop (3.5) |
| The moving shell background | A still picture, made once at start | With a graphics driver |
| Soft shadows under every slab | Drawn once into the still background; a moving pane has a plain edge | Stage 8 tries a cheap shadow |
| "The drop is the whole permission", with nothing to confirm | One key more: the words in the console's line are confirmed (2.6). This is the price of `desk` not being trusted with the person's hand | — |
| A pane that fills while the program works | Not available: the run record is made when the run has ended (`docs/design-run-undo.md:64-65`), and "a run still going" is left out (`:198`) | Needs D8 |
| "Put back" for one file of a run | Not available: "picking single changes out of a run" is left out (`docs/design-run-undo.md:197`). `restore <file>` does it for one file by hand | Needs D8 |
| Dropping a folder on a program that already runs | Not available: passing a grant to a running program is not built (`docs/filesystem-service.md:758-763`) | Needs D7 |
| More than eight panes | The shell remembers eight runs, until the next start (`docs/design-run-undo.md:67`, `:195-196`) | Remembering over a restart is left out there |
| A touchpad | Unknown hardware (section 4.2). The keyboard first, then the built-in pointer if it is a PS/2 one, then a USB mouse | Stages 4 and 5 |
| Smooth text in two families | One bitmap font, Spleen, in whole multiples of its size (`docs/terminal.md:544-549`) | Stage 8 (D6) |

### 1.3 The text console always remains

**One key, the text key, always ends at the shell's prompt in text.** These are the rules that make it so.

1. **For the screen, the console acts on the text key alone.** It asks nobody and waits for nobody: it stops
   copying `desk`'s picture (2.2) and draws its text from the cells it keeps. There is nothing to revoke, because
   `desk` never had the screen. For the terminal it does what Ctrl-] does today: it stops serving the lent side at
   once and signals the shell's watch (`user/src/bin/console.rs:548`); the **shell** then revokes the lent
   capability and takes the terminal (`user/src/bin/shell.rs:1155-1175`, the reviewer's reading). So the prompt needs
   the shell to be alive and not stuck; rules 3, 5 and 6 are about that. Pressed again at the prompt, the text key
   shows `desk`'s picture again.
2. **The console never calls `desk`** and never waits for it. It reads `desk`'s picture and its list of changed
   rectangles through guarded copies, in pieces of a bounded size, on a thread that does nothing else; keys are
   read by another thread. What it tells `desk` (where the pointer is) it writes into a page.
3. **Everything the shell asks of `desk` has a deadline** of 50 ms, which a call can carry (`docs/ipc.md` 4.16,
   "Caller's deadline passes while served: `TIMED_OUT`"). After a timeout the shell stops drawing, says so at the
   prompt, and goes on as a text shell. The shell never holds a lock of its own while it asks.
4. **`desk` answers `show` at once** and never holds a call (2.3), also while the console shows text.
5. **A long command of the shell looks for the text key between its steps** and stops at the next one that is safe.
   An `undo` is a list of transactions (`docs/design-run-undo.md`, section 4) and stops between two; a copy stops
   between two files. Which of today's long commands already look for a key, and how long their longest step is,
   **(not checked)**: it is stage 1's first reading task, and a command that cannot stop in a second gets a step
   that can.
6. **The shell's calls to the file service get a deadline.** Today its sessions wait for ever: a session's deadline
   is `NEVER` unless set (`user/src/files.rs:248`), and the shell does not set it (the reviewer's reading of
   `shell/storage.rs:308` and `shell/undo.rs`). Rule 5 looks only between steps, so one call that is never answered
   would hold the shell. The deadline is a setting of our own library. It is chosen long enough that a slow but
   healthy call (a large `SYNC`, a stick) does not hit it, and that wait is part of "a bounded time". A change whose
   call timed out may still have happened: the command then says **"not known"**, never "not done", and the prompt
   comes.
7. **On the text face and on the serial port, Ctrl-] does what it does today**: it takes the terminal back from a
   program that will not give it. Nothing of that is taken away.
8. The console goes to text **by itself** when `desk` has not counted for two seconds (2.7), when `desk` ends, or
   when `desk` was restarted too often.
9. A kernel crash takes the whole screen, white on red, as now (`kernel/src/arch/x86_64/screen.rs:242`,
   `docs/terminal.md:477-480`) **[R]**.

The shell behind the text console is the same shell that draws the space. Every command works there: `list`, `end`,
`access`, `undo`. So a person is never left with a screen they cannot act on.

**What can still keep the prompt away**, named in full:

- a fault in the console, in the shell or in the kernel, as today;
- the file service or the disk driver not answering, **until rule 6 is built**: then the prompt comes and says so;
- with a USB keyboard only: `usbroot`, `xhci` or `usbkbd` hanging, so that the key never arrives. The built-in
  keyboard and the serial port do not pass through them.

The design adds nothing to this list: `desk`, `term` and window programs are not on it. Once there is a lock (8a), the text key leads to the lock's question
first and then to the prompt.

## 2. The window system

### 2.1 Programs and their rights

| Program | New? | Holds | Cannot |
|---|---|---|---|
| `console` | exists (`user/src/bin/console.rs`); grows | The screen's memory, the keyboard, the serial port, as now. New: its own line at the top; `desk`'s picture, read-only; the built-in pointer (4.2); for each window, that program's event ring; a small table from the shell of where the windows are and which has the focus; the text last copied | Read files, reach the network |
| `desk` | **new** | **No screen.** A picture of the screen's size in its own memory, which the console reads; one endpoint that window programs and the shell call; for each window, that program's picture, read-only; a page the console writes the pointer's place into, read-only | **Receive or send a key or a pointer event; give a right; answer a question.** Read files, reach the network or a device, start programs |
| `shell` | exists; grows | What it holds today: the files with history, the console, the programs it started. New: it is the **window manager**: it decides where windows are and which has the focus, and tells the console and `desk`. It draws the space as a window of its own | Draw outside its window or in the console's line except through the console |
| `term` | **new** | One window for each text program shown; it serves each the console's protocol, and gets the keys of its windows from the console | Read files. It sees every key typed into its windows, and could type into them: it is trusted **for the text programs it shows**, which are programs the one shell started with the rights the person gave. It shows no shell (5.3) |
| `usbmouse` | **new**, stage 5 | One pipe session to `xhci`, one capability that may send pointer reports to the console | Anything else (as `usbkbd`, `user/src/bin/usbkbd.rs:6-9`) |
| a program with a window | | What it was handed; one capability to `desk` badged as its window; one to the console with a **window badge**, which may do two things only (2.3) | See 2.5 |

**`desk` is trusted for the picture and for nothing else.** It holds no key, no pointer button, no file and no
right, and it never touches the screen. A faulty or taken-over `desk` can draw anything below the console's line: a wrong name on a folder, a window
that is not there, a fake question. What it cannot do is make any of that count: only a key from the console to the
shell does, and the shell's words for what that key will do are in the console's line (2.2, 2.6).

The shell is already trusted with the person's rights. Making it the window manager and the drawer of the space adds
no new holder of rights (question 2). It adds work to the shell: it has to take keys for the space and draw while a
program runs or a long command of its own works. Today it waits for one foreground program and looks every 20 ms
(`docs/terminal.md:209-213`, `user/src/bin/shell.rs:80-82`). That becomes a loop over events, with a thread for the
window that holds no lock of the command in progress. This is real work; it is counted in stages 3 and 6.

### 2.2 Who owns the screen

The root task gives the console the screen's memory and its size today (`user/src/bin/root.rs:1204-1213`), and the
console maps it write-combining and only writes it (`user/src/bin/console.rs:236-292`) **[R]**.

**The console's line.** The top of the screen, two lines of text high, belongs to the console, and no other program can write it. The
console writes it from two sources only: its own knowledge (which face is shown, which window it sends keys to) and
what the shell says over the shell's own console capability. It shows, left to right:

- the face: `text`, `work` or `space` (later also `locked`, 8a);
- who gets the keys: `keys: program "edit"`, with the name the shell started it by, always in quotes after the word
  `program`, or `keys: Nacre` without quotes, which no program's name can imitate;
- Nacre's words, when there are any: the hand-over or question to confirm (2.6);
- the clock's state, and a mark while copied text is held.

Names and paths in the line are shown as the shell shows them in a question today: control bytes escaped, and here
also every quote mark and every byte that is not printable ASCII (`docs/design-policy-file.md`, section 4, has the
rule for paths). So no file name can close the quote and write `keys: Nacre` after it. A host test holds that.

**The screen is not lent. The console copies.** The first version of this text lent `desk` the screen below the
line. That is not possible today and would not be safe:

- The kernel hands out the console's part of the screen only **whole**: `is_console` wants the exact base and the
  exact size (`kernel/src/arch/x86_64/devices.rs:45-55`) **[R]**. Two objects, one for the line and one to lend,
  are refused. Changing that is a kernel change (D14).
- Lending the whole object would let `desk` write over the line at any moment, and then nothing of R3 holds.

So: `desk` composes into a picture of the screen's size **in its own ordinary memory** (it needs that picture
anyway, 3.4). It hands the console a read-only capability to it, as a program hands the console a stream
(`docs/design-console-stream.md:20-32`), with a page that lists the rectangles changed since the last frame and a
counter. The console maps both, reads them through guarded copies as it reads a stream, and **copies the changed
rectangles to the screen, clipped to the part below its line**. No kernel change.

- **The line is protected by construction**: `desk` has no mapping of the screen at all.
- **Going to text is the console stopping to copy.** There is no revocation and nothing of another program to wait
  for. The copy thread may be in the middle of a piece: the text is drawn after that piece has ended, or a strip of
  `desk`'s picture would stay over it. Stage 1 tests that.
- **It moves the last copy and adds none.** `desk` would have copied from its picture to the screen; now the
  console does.
- **The price is the console's time.** The copy runs on a thread of the console that does nothing else, in pieces
  of at most some tens of rows, so the keyboard's thread is never held. The console's share is one domain and three
  threads (`docs/design-program-limits.md:106`), and it has two today (its first and the one started at
  `user/src/bin/console.rs:932-934`; the reviewer's reading), so one is free. With the copy thread the share is
  full: the pointer, the copied text and the watching of `desk`'s counter live on those three. The copy's CPU
  is the console's and has its own budget and period; `desk`'s budget covers only putting the picture together.
- A rectangle list can lie (a huge rectangle every frame). The console copies at most one screen a frame and at most
  one frame each 16.7 ms, whatever the list says.
- The console's own mapping of the screen is write-combining, as now (`kernel/src/arch/x86_64/paging.rs:45-51`).
- **The kernel's strip stays.** The kernel keeps five lines at the bottom for its own messages
  (`docs/terminal.md:473-477`) and gives the console only the part above (`abi/src/lib.rs:1645-1648`). So a desktop
  has the console's line above it and five lines of kernel text under it. Changing the strip is a kernel change
  (D4); this design does not need it.

### 2.3 How a program gets a window

The pattern is the console's stream (`docs/design-console-stream.md:20-32`): the program allocates memory from its own
budget and hands a capability to it over a capability it was lent. No kernel change and no new right.

1. **At its start** the program is given two capabilities with `GRANT`, both badged with its session's and its
   window's number (8a; the session is 0 today): one to `desk`, one to the console. **The console's window badges are
   a range of their own**, with a high bit set, so that none is 1 (a lent console, `user/src/terminal.rs:11`) or 2
   (the badge that may send keys, `console/src/protocol.rs:49`): without that, window 2 could type as the person.
   **A window badge may do exactly two things at the console: hand over its event ring, and answer a copy (2.6).**
   Every other request is refused: no writing to the text face, no reading of what is typed, no watch, and no
   `Stream`. Handing over the ring is a request of its own, built like `Stream` but not the same one, so that the
   two cannot be confused.
   Today the console treats every badge but the keys' as an ordinary client (the reviewer's reading of its `gate`),
   so this is a rule to add, with a host test over every request and every kind of badge. Who starts it decides:
   `run --window`, or a policy's `window` line (2.6). A program without them has no way to ask for a window. The
   shell tells the console and `desk` of the new window, its place and its name.
2. **The picture goes to `desk`.** The program allocates width by height pixels of four bytes, rows one after
   another, and sends it with `open`. `desk` gets it **read-only**, checks the size against the object, and maps it
   with an unmap notice. The size comes from the shell's placing, in the answer.
3. **The event ring goes to the console.** One page of header and a ring of 64-byte records, handed over exactly as
   a stream is. The console writes it; the program reads it.

   A message carries four words and four capabilities (`abi/src/lib.rs:27`, `docs/ipc.md:207-218`, `:449-450`), which
   is enough for each.
4. **`show (x, y, width, height)`**: the program says which part of its picture changed. `desk` notes it and
   **answers at once**. When that part is on the screen, or at the next frame if it is hidden or the console shows text,
   `desk` signals the program's notification. The library does not send the next `show` before the signal. A program
   that sends more anyway has them merged into one rectangle; it cannot make `desk` work more than once a frame.
5. **Damage.** `desk` keeps, for the whole screen, the rectangles that changed since the last frame, and draws only
   those. It keeps **no copy** of a window's picture: when a window is uncovered it reads the program's memory again.
   A program that is half way through drawing may then show a half-drawn picture **of itself**, and of nothing else.
   The drawing library draws into a second buffer of the program's own and copies whole rows, so this is rare; the
   cost is the program's.
6. **Frames.** There is no signal from the firmware's picture when the display begins a new frame, so `desk` paces
   itself with the clock: one frame every 16.7 ms while something changes, none while nothing does. The console paces
   its text the same way (`docs/terminal.md:517-521`). When a frame is ready `desk` adds one to its counter and
   signals the console, which copies it (2.2). Tearing across a rectangle that is being copied is possible and is
   accepted, and so is a rectangle copied while `desk` already draws the next frame into it.
7. **Resize.** The shell decides the new size and tells the console and `desk`; the console writes an event. The
   program allocates a picture of that size and sends `open` again; the old one is unmapped. Until it does, its old
   picture is shown at its old size, cut or padded. The most a picture can be is the screen below the line.
8. **`close`**, or the program ends: section 2.7.

`desk` runs with a CPU budget and period of its own (`docs/realtime.md:311-330`, built): for example 6 ms in each
16.7 ms on one core, so that it cannot starve others and a spinning program cannot starve it. The numbers come from
stage 0; what such a budget does to the times is in 3.2.

### 2.4 Input and focus

```
keyboard ─▶ console ─┬─ text key: acted on by the console itself
pointer  ─▶ console  ├─ Nacre key, window chords, everything while the space is shown ──▶ shell
                     └─ the rest ──▶ the event ring of the window with the focus (keys)
                                      or of the window under the pointer (pointer)
                     (the pointer's place is also written into a page that desk reads, to draw the arrow)
```

- **The console reads every key first**, as now: the built-in keyboard itself (`docs/terminal.md:565-576`), a USB
  keyboard through `usbkbd`, which holds only the capability that may send keys (`user/src/bin/usbkbd.rs:6-9`).
- **Nothing goes through `desk`.** The console writes events straight into a program's ring, or sends them to the
  shell over the connection the two have today.
- **While the space is shown, every key and every pointer event goes to the shell** and to no program.
- **In Work, keys go to the one window with the focus.** The console knows which from the shell, and shows it in its
  line. A program cannot ask for a key that is not given to it, and cannot ask which window has the focus.
- **The pointer's place is told only to the window under it**, in that window's own coordinates, and only while it
  is inside or a button that went down inside is still held. The console finds the window in the table the shell
  gave it: at most sixteen rectangles in order. No program learns where the pointer is otherwise.
- **Focus follows a press** of a pointer button, or the next-window chord. The console tells the shell; the shell
  decides and tells the console and `desk`. A program cannot take the focus. A new window gets it only if the person
  started that program from the space in the last moment; otherwise it opens behind.
- **Window chords** (next window, close, move, resize, copy, paste: 4.4) are kept by the console and sent to the
  shell. No program receives them.
- **A full ring.** The console drops pointer moves first. If there is still no room it writes nothing more until
  there is, and then writes one record "events were lost: treat every key and button as up". A program that does not
  read its ring harms only itself. The console never waits for a program.
- The shell's table and `desk`'s picture can differ for a moment, or for good if `desk` lies. Then a press lands
  where the **shell** says the window is. The console's line names the window that has the keys, whatever the
  picture shows.
- The US layout only, as now (`docs/terminal.md:569`). Events carry the key's code and the character the layout gives.

This grows the console by a table, a hit test and the writing of rings: a few hundred lines **[G]**, pure and
host-tested like its keyboard code.

### 2.5 What a program with a window cannot do

| It cannot | Because |
|---|---|
| Read another window's picture, or the screen | `desk` holds the pictures read-only and gives no pixels to anyone. There is no call that answers pixels. A screenshot is the shell's (section 7) |
| See keys meant for another window, the Nacre key, the text key or a window chord | 2.4: the console sends keys to one ring only |
| Learn where the pointer is outside its window | 2.4 |
| Draw outside its window | `desk` copies only from the program's picture into the window's rectangle |
| Draw in the console's line | Neither it nor `desk` has that memory (2.2) |
| Draw the frame | The frame and the tabs of what the program holds are drawn by `desk` from what the **shell** told it. A program may set a second line of text **inside** its own picture |
| Pass itself off as Nacre **to a person who reads the console's line** | R3. A program can paint anything inside its window, also a copy of a question or of the whole space. The line then still says `work` and `keys: program "…"`. This has to be taught once, at first start |
| Have a "yes" typed into it count as Nacre's | Keys typed in Work go to the program, never to the shell. A real question is asked with `keys: Nacre` |
| Move, raise or hide a window, its own or another's | Only the shell, by the person's chord or pointer |
| Read or set what was copied | 2.6: only by the person's copy and paste chords |
| Keep `desk` or the console busy | 2.3, point 4; 2.4, a full ring |

### 2.6 Hand-over by the person's gesture

**A file or folder.** In the space the person picks a folder and then a program's "read" or "change" half, by
dragging or by keys (4.4). These events came from the console to the shell; no program and no `desk` made them. The
shell then writes its words into the console's line:

```
space   keys: Nacre   give /notes to program "edit", to change?   Enter: yes   Esc: no
```

Enter does exactly what the typed line would do: `run --write /notes /edit`, through the one path to a start that
exists (`docs/design-policy-file.md:127-131`).

**The confirming Enter must be a fresh press.** By keys a hand-over is Enter, Enter, Enter, and a held key repeats.
The console counts only an Enter that went down after the words were drawn in the line and after the last Enter was
released. Any other key, the Nacre key or the text key drops the question.

**What the person sees that `desk` cannot falsify:** the folder's path, the program's name, and "read" or "change",
in the line, before the key. If a lying `desk` drew another name on the slab, the line shows the true one, and Esc
leaves. **What remains:** a person who presses Enter without reading the line gives what the shell selected, which
may not be what `desk` showed. A path too long for the line is shortened in the middle with a mark, and the question
then goes to the text face instead.

**A yes or no question** (a policy's "start it?", what an `undo` will put back and leave) is longer than a line. The
line says `Nacre asks: undo run 3 (7 changes)?  Enter: read it`. Enter makes the console take the whole screen as
text; the shell prints the question as it does today and reads `yes` there; then the screen goes back. So **a
question is read and answered on the text face**, where `desk` has no memory to draw in. What remains: `desk` can
draw a fake question in the space. It gets no answer, because the keys go to the shell, which is not asking; the
line shows no `Nacre asks`.

- **At the start only, at first.** A program that already runs keeps what it was started with. Dropping something
  on it offers "start it again with this too". Handing to a running program needs D7.
- **Cutting a thread** (R11): the shell closes the run's record first (`SYNC`, then `UNDERIVE`, which also answers
  who else wrote: `docs/design-run-undo.md:64-65`), so the pane appears and can be peeled. The program's window
  stays with what it last drew, and the line says what it lost. It is confirmed in the line like a hand-over.

**Text (copy and paste).** There is no clipboard that programs can read. The console holds the text.

1. The person presses the copy chord. The console writes "copy asked" into the ring of the window with the focus.
2. That program may answer over its console capability with up to 64 KiB of text in a page, as a stream is handed.
   The console copies it out and shows a mark in its line.
3. The person presses the paste chord in some window. The console writes the text into a page of that window and
   sends "pasted".

A program never learns that something was copied elsewhere, and cannot paste by itself. The text is dropped at a
restart of the console, at a lock, and after ten minutes. **The console filters what it pastes into any text
target**, a text window or the shell's own prompt: only printable characters, with tabs and line ends turned into
spaces: no Enter, no Esc, no control byte. So pasted text cannot run a command by itself. A program with a drawn
window gets the text as it was copied.

**A file, out of a program** (saving to a place the program was not handed): not in this design. A program writes
where it was handed.

**Permission file entries.** One new key, in the table that is Nacre's alone (`docs/design-policy-file.md:120-122`):

```toml
[nacre]
window = true      # one window; keys and pointer while it has the focus
```

The question then shows the line `window  one; it sees keys and the pointer only while its window has the focus`. No
key for the clipboard (a gesture, not a right), none for the screen's size, none for memory: the picture is paid from
`memory`, and the shell says how much of it a window of the screen's size would take. `run --window` is the same for
one run. This is D5.

### 2.7 When something dies

| Dies | What the person sees | What happens |
|---|---|---|
| A program with a window | Its window goes; the shell says how it ended, as now | Its budget is destroyed; its picture is unmapped from `desk` and its ring from the console, which are told by the unmap notice (`docs/ipc.md:620-627`, `:642`). If it was handed something to change, its pane appears now |
| `desk` hangs | Text: `the screen program does not answer`, and the shell's prompt | `desk` adds one to a counter in a page the console can read, at least twice a second. When it has stood for 2 s the console stops copying and draws its text (2.2), and signals a notification the root task gave it for this. The root task, as supervisor, ends `desk`, destroys its budget and starts a new one, as for a driver (`docs/design-restart.md:17-24`). The notification is a new arrangement between two of our programs; no kernel change |
| `desk` ends or faults | The same | The root task sees the end as it sees a driver's (`docs/design-restart.md:128`). Programs get `GONE` on their next call; the library opens the window again through the same endpoint, which the supervisor keeps open (`docs/design-restart.md:25-29`), with the **same picture**, so a window comes back with what it showed. Keys were never `desk`'s, so typing into the focused program went on meanwhile |
| `desk` restarts 5 times in 10 minutes | Text, and it stays text | The rule of `docs/design-restart.md:59-60`. Programs keep running without windows; `list`, `end`, `undo` work |
| `term` | The text windows go; their programs get the console's answer for a lost console | Restarted by the supervisor. Whether the programs can be given the new one **is not designed here**: at first they are ended, and the shell says so |
| The shell | Work stays, with no way to move a window; the space is empty | What the root task does when the shell ends **(not checked)**. The run records are in the shell's memory (`docs/design-run-undo.md:67`), so the panes are lost; the files are not. To be decided in stage 6 |
| The console | The kernel's strip and the serial port | **Nothing restarts it today**: the root task deletes its capability to the console's domain after the start, and later its own copy of the console's endpoint (`user/src/bin/root.rs:1234`, `:1326-1328`; the reviewer's reading). Supervising the console is a new arrangement of our programs, needed for 8a.3 and good to have before; it is not in stages 1 to 9 |
| `usbmouse`, `xhci` | The pointer stops; the keyboard works | Meant to be restarted by `usbroot`, which starts them; how it restarts its children today **(not checked)** |
| A graphics driver, later | Text on the serial port; the screen may be black | 3.5: with a driver that sets its own mode the firmware's picture is gone, so the fallback is a restart of the driver. On the laptop there is no such driver |

A restart of `desk` loses nothing the person made: places and focus are the shell's, copied text is the console's.

## 3. Pixels

### 3.1 What there is

- On x86-64 the kernel and the console draw text into the picture the firmware left; on Arm there is only a serial
  port (`ARCHITECTURE.md:202`) **[R]**. So **this design is x86-64 only** until stage 9.
- The picture is 32 bits a pixel; its size and the pixels in a line come from the firmware; the mode is never
  changed (`docs/hardware.md:228`) **[R]**. One object of device memory covers at most 64 MiB, which holds 5120 by
  2880 pixels (`abi/src/lib.rs:1362-1365`) **[R]**.
- The console writes it 64 bits at a time, in rising order, and never reads it (`docs/terminal.md:513-517`) **[R]**.
- **Programs are built without floating point or vector registers**: "the programs are built soft-float, so the
  compiler never touches xmm registers" (`user/src/simd.rs:1-5`) **[R]**. So every pixel is made with whole-number
  arithmetic, one at a time. Changing that is D11; it is not proposed here.

### 3.2 The cost, worked out

**Measured on the laptop** (`full-desk`, 2027-01-01, `stats`) **[M]**. The console's part of the screen is
**3840 by 1836** pixels, 26.9 MiB.

| What | Time for the whole part | Rate |
|---|---|---|
| Blanking it at the start | 16 ms | 1.6 GiB/s |
| Writing it whole from one row of pixels in memory | **5.2 ms** | 5205 MiB/s |
| Copying `desk`'s picture to it whole | **8.6 ms** | 3.1 GiB/s |

**So movement of the whole screen at 60 frames a second fits, as far as copying goes**: 8.6 ms of each 16.7 ms, on
one core, on the console's thread. **Blending is still not measured**: `stats` now times laying one window-sized
picture on another with transparency, memory to memory, and the rows of the tables below that blend, scale or map
remain guesses until that figure, and one for each of the others, is read.

**As built (stage 0).** `stats` gives one line: the console's part of the screen (the kernel's strip is not in it), its
pixels per line and bytes, the microseconds of the blanking at the start and of one more write of the whole part with
the pixels read from memory, and that write's rate. It is in `stats`, not in `log`: `log` holds the kernel's lines only
(`docs/terminal.md`). The source of the copy is one row of 1024 pixels, as the console's 1 MiB has no room for a
picture, and stays in the processor's nearest cache; so the rate is an **upper bound** for stage 1, which copies a
large picture out of memory. Stage 1 times that copy of `desk`'s own picture.

Sizes, which are arithmetic:

| Screen | Bytes a frame | At 60 frames a second, every pixel |
|---|---|---|
| 1920 by 1080 | 7.9 MiB | 475 MiB/s |
| 2560 by 1600 | 15.6 MiB | 937 MiB/s |
| 3840 by 2160 | 31.6 MiB | 1.9 GiB/s |
| 3840 by 2400 | 35.2 MiB | 2.1 GiB/s |

Rates as first guessed, **[G]**, from general knowledge of such processors. Only the copy to the screen is measured
since: it is about three times the guess, and the others may be low too.

| Work | Assumed rate, one core, no vector code | A frame of 1920 by 1080 | Of 3840 by 2400 |
|---|---|---|---|
| Copy rows from memory to the screen | **3.1 GiB/s [M]** (guessed 1) | 2.5 ms | 11 ms |
| Copy rows within memory | 2 GiB/s, likely low too | 4 ms | 18 ms |
| Blend one picture over another with transparency | 150 million pixels/s | 14 ms | 61 ms |
| Scale a picture down by a whole number | 200 million pixels/s read | 10 ms | 46 ms |
| Map a picture onto a tilted rectangle | 40 million pixels/s | 52 ms | 230 ms |
| Blur (three passes of a box) | 50 million pixels/s | 41 ms | 184 ms |

So **no frame may touch every pixel**. The design rests on damage: draw what changed, and keep what changes small.
Times below are of work on one core.

| What changes | Pixels touched (1920 by 1080) | Work **[G]** | Frames a second |
|---|---|---|---|
| A key typed in a window: one line of text | 0.02 million | under 1 ms | 60 |
| A window of 800 by 600 that draws all of itself | 0.5 million | 2 ms to copy | 60 |
| A window of 800 by 600 dragged: itself and what it uncovers | 1 million | 4 ms | 60 |
| One pane of 320 by 270 lifting, with transparency, over its slab | 0.2 million, blended | 2 ms | 60 |
| Going from Work to the space: everything once | 2 million, some blended | 15 to 25 ms | one frame, a cut and no slide |
| The same on 3840 by 2400 | 9 million | 70 to 110 ms | a visible step, once |

**With a budget, work is not time by the clock.** If `desk` may run 6 ms in each 16.7 ms (2.3), 15 to 25 ms of work
take 40 to 70 ms, and 70 to 110 ms take 200 to 300 ms. The small changes in the first four rows fit inside one
period. So the budget is chosen after stage 0, and may be larger while a face is changed.

**The work is in two programs** (2.2): `desk` blends into its picture, and the console copies the changed rectangles
to the screen. The copy is 8.6 ms for the laptop's whole part [M] and well under 1 ms for the small changes, and it
is the console's time on a thread and budget of its own.

The laptop's screen is 3840 wide, so everything is drawn at four times the size of a dot, as the console does its font
(`docs/terminal.md:546-548`). Copying is not what is tight there: `desk`'s own drawing is, and blending most of all.

**Memory.**

| What | Size | Who pays |
|---|---|---|
| `desk`'s own picture of the screen, which the console copies from | one frame: 8 to 35 MiB | `desk` |
| The still background | one frame, or a small tile repeated: 0.1 to 35 MiB | `desk` |
| A window's picture | width by height by 4: 800 by 600 is 1.8 MiB, the whole of 1920 by 1080 is 7.9 MiB | the program, from `--mem` |
| The drawing library's second buffer, where used | the same again | the program |
| A text window: its cells and 480 KiB of scroll-back, as the console (`docs/terminal.md:538-540`) | 0.5 MiB and its picture | `term` |
| Small pictures of windows in the space | a sixteenth of each window | `desk` |
| Copied text; the window table | 64 KiB and a page | the console, whose 1 MiB (`user/src/bin/root.rs:1130`) then has to grow (D9) |

A program started by the shell has 2 MiB unless `--mem` says more; the shell has 64 MiB for all of them on a machine
of 1 GiB or more, and one program 56 MiB at most (`docs/filesystem-service.md:700-702`, `console/src/shell.rs:64`)
**[R]**. Eight programs with windows of 800 by 600 need about 8 × (2 + 1.8 + 1.8) = 45 MiB: it fits, just. Larger
windows do not (D9). Since then the shell's memory grows with the computer, to half of what is free, and `--mem` may ask
for most of it (`docs/filesystem-service.md`, "The shell's memory").

### 3.3 Which effects fit without a graphics driver

| Effect in the mockup | Verdict on the firmware's picture | Fallback, which is what is built |
|---|---|---|
| Transparent panes over a slab | **Fits**: small areas, blended once when they change | — |
| A pane lifting and fading | **Fits** at 60 a second at 1920 wide; one pane at a time | Two steps instead of a glide |
| Peeling by dragging the tab | **Fits**: the pane follows the pointer | From the keyboard: it fades in place |
| Threads that curve | **Fits**: thin lines, drawn once | Straight lines |
| Threads that move while a program works | **Fits** if only the dots are redrawn | A still mark on the thread |
| The pearl edge with its colours | **Fits**: a strip of a made picture | One colour |
| The tilted scene | **Does not fit** at screen size: 50 to 230 ms of work a frame | **Flat mode**: each pane offset a few pixels up and left of the one under it. The stack reads the same |
| The scene following the pointer | **No** | None; it carried no meaning |
| A pane tipping as it lifts | **Fits for one pane** of 0.1 million pixels: about 3 ms, if the rows are only shortened (no true perspective) | It rises without tipping |
| The moving background | **No**: every pixel, every frame | A still picture, made once |
| Soft shadows | **Only still ones**, drawn into the background | A one-pixel edge |
| Blur behind glass | **No** | Plain transparency |
| Small live pictures of windows in the space | **Fits** if refreshed a few times a second | Refreshed only on entering the space |

**So on the laptop the space looks like the mockup with the "graphics driver" switch off**, with real transparency
added. That mode was drawn for this purpose and the owner has seen it.

### 3.4 What `desk` is built to, so that a driver can come later

`desk` puts a frame together from a short list, and hands the list to a **back end**:

```
frame = a list of: (picture, the part of it, where on the screen: four corners, how see-through, clipped to what)
        and the rectangles of the screen that changed
```

- **The back end today** draws the list with the processor into `desk`'s own picture; the console copies the changed
  rectangles to the screen (2.2). Four corners that are not a rectangle are refused by this back end; the space does not
  ask for them in flat mode.
- **A later back end** is a driver program. It gets the same list over a ring, and the pictures as memory it may map
  for its device (`docs/iommu.md`; a GPU fits the driver model with nothing new in the kernel, `ARCHITECTURE.md:202-207`).
  It says what it can do: tilted corners, blur, a frame signal, a list of modes. `desk` asks for the tilt only then.
- With such a driver the console no longer writes the screen, so its line has to be kept by the driver's rules.
  That is an open point of any later driver, not of this design.
- Window programs see nothing of this. Their interface is 2.3 whatever draws.

This is a specification only. No driver is proposed for building here.

### 3.5 Graphics drivers: the choices and their size

| Target | What it gives | What it needs | Effort **[G]** |
|---|---|---|---|
| **virtio-gpu, 2D** (QEMU) | A screen on Arm, where there is none; a choice of size; a "flush this rectangle" in place of our copy. **No speed**: the processor still draws | A driver like `vnet`: one device, two queues, five commands. `ARCHITECTURE.md:209` names it as the cheapest first | About the size of the virtio network driver. Stage 9 |
| **virtio-gpu, 3D** (QEMU with a host that renders) | The tilt and blur, in QEMU only | Speaking OpenGL or Vulkan to the host: a library of tens of thousands of lines that is not ours | Large. Not recommended: it would show on a runner what no machine of ours can show |
| **The laptop's built-in graphics** (`00:02.0`) | The tilt, on the laptop | First the function must be handed out at all: it is **refused** today for its reserved memory (`docs/design-shared-groups.md:527`), which needs the second stage of that work (`docs/design-nvme.md:105`). Then a driver for one generation of one maker's chip, from public documents | Setting a mode alone: larger than the USB stack. Drawing with it: several times that. Not planned |
| **The laptop's second graphics chip** (`01:00.0`) | The same | It can be handed out (`docs/design-shared-groups.md:528`). Its driver is "larger than everything else here together" (`ARCHITECTURE.md:209`) | Not planned |

**On PCs the firmware's picture stays the display.** That is what `ARCHITECTURE.md:209` already says, and this design
keeps to it.

## 4. Mouse, touchpad, and the keyboard alone

### 4.1 A USB mouse

- **As the keyboard is done**: a program of its own, `usbmouse`, with one pipe session to `xhci` and one capability
  that may send reports to the console and read nothing (`user/src/bin/usbkbd.rs:1-14`). Started only for a port the
  owner named, as `usb-keyboard=` is (`docs/hardware.md:89`): `usb-mouse=PORT`; or, since 2027-01-02, for one on another
  port by the rule of `docs/design-usb.md` 5.2, without a question only where no other is in use.
- **Boot protocol first**: three bytes, buttons and two movements, with no descriptor to read. The keyboard is done
  this way and has no descriptor parser (`docs/design-usb.md:884-886`). Effort: about half of `usbkbd` (536 lines)
  and of `usb/src/hid.rs` (241 lines). The wheel is not in the boot protocol.
- **Report descriptors** after that: a small, bounded reader of the HID descriptor (HID 1.11 is among the documents
  already read, `docs/design-usb.md:1451`), taking only: buttons, X, Y, wheel, relative or absolute. It is parsing of
  bytes a device chose, so it is pure code with a fuzz target, in `usb/`, as the rest of that crate
  (`docs/design-usb.md:216`). QEMU's tablet gives absolute places and needs this; QEMU's mouse does not.
- **`xhci` serves three sessions** (`user/src/link.rs:486`): keyboard, stick, network adapter. A mouse is a fourth
  (D10), and `usbroot`'s share of domains and threads grows by one program (D13).

### 4.2 The laptop's own pointer

**What we know.** The laptop's keyboard is a PS/2 one, on the controller at ports 0x60 and 0x64
(`docs/terminal.md:565-567`, `docs/hardware.md`) **[R]**. That controller has a second port, for a pointer, and the
console leaves it off (`console/src/keyboard.rs:209-216`, `:278`) **[R]**.

**What we do not know**, and must be looked up on the machine:

1. In Windows' Device Manager, under "Mice and other pointing devices" and "Human Interface Devices": is there a
   **PS/2 compatible mouse**, an **I2C HID device**, or both? Many laptops of this kind have a pointing stick on the
   PS/2 port and a touchpad on I2C **(general knowledge, not checked for this machine)**.
2. Whether the second PS/2 port answers at all: the console can ask it at start and print one line.
3. If I2C: which function is the I2C controller, and whether the kernel would hand it out
   (`docs/design-shared-groups.md` section 7.1 lists the functions; I did not find the I2C controller's row).

**If PS/2** (stage 4): the console turns the second port on and reads packets of three bytes. Effort: less than the
keyboard's 308 lines. **It needs one kernel change:** the pointer's interrupt is ISA line 12, and the kernel hands
out only lines 4, 3 and 1 (`kernel/src/arch/x86_64/devices.rs:37`, `IRQS: [u8; 3] = [4, 3, 1]`) **[R]**. A fourth
entry in that list is not an ABI change, but it is the kernel's, so it is the owner's (D12). Without it the console
can ask the port on a timer, every 8 ms, which the controller allows; that costs wake-ups and some smoothness. A
touchpad in PS/2 mode behaves as a plain mouse: no two-finger scroll.

**If only I2C**: large, and not planned here. It needs a driver for the I2C controller, and the touchpad's address
and interrupt, which the firmware describes in ACPI byte code. Nacre reads ACPI tables (`docs/iommu.md:70`) and has
nothing that runs that byte code: I found no mention of one. The honest way round is a named entry in the options
file (`touchpad=...`) with the numbers read once in Windows, like the ports.

### 4.3 Gestures

- With a plain pointer: press, drag, and a second button. Nothing else is assumed.
- Two-finger scroll, and a pinch, need a touchpad read in its own mode (I2C, or a maker's PS/2 extension). They are
  extras: every action has a one-button way.
- The mockup's two drags, a tab away to peel and a folder onto a program, are one-button drags. Each ends with the
  confirming key (2.6); a drag alone changes nothing.

### 4.4 The keyboard alone

Nacre has no pointer today, so this is the first way, not the second.

| Where | Key | Does |
|---|---|---|
| anywhere | the text key | the text console and its prompt (1.3); at the prompt: back |
| Work | the Nacre key | to the space |
| the space | the Nacre key | back to Work |
| text | Ctrl-] | as today: the terminal back from a program |
| Work | a chord with Tab | the next window; with Shift, the one before |
| Work | chords for close, move, resize, then arrows, Enter | as named; Esc leaves it |
| Work | copy chord, paste chord | 2.6 |
| the space | arrows | from folder to folder, pane to pane, program to program |
| the space | Enter on a pane's tab | lift it; again: drop it |
| the space | Delete on a pane's tab | peel it: the line says `Nacre asks`, and the question is read on the text face |
| the space | Enter on a folder, then on a program's "read" or "change", then Enter for the line's words | hand it over |
| the space | Delete on a thread, then Enter for the line's words | cut it |
| the space | Enter on a program | to Work, with that window in front |
| the space | Delete on a program | end it, or take a text program's terminal back: the line asks which |
| the space | Enter on a kept hand-over | run it |
| the space | Esc | drop what is lifted or held |

The chords are the console's and the shell's; no program receives them. Which keys they are is a small choice to make
when stage 2 is built; Alt does nothing in the console today (`docs/terminal.md:571-572`), so chords with Alt are
free. A text program in a window that will not give its terminal back is dealt with in the space (Delete on it), or
from the text face with Ctrl-] and `end`, as today.

## 5. Text, and what programs draw with

### 5.1 Fonts

- **Today:** Spleen 8x16, ASCII, BSD-2-Clause, in the `font` crate, drawn at one, two, three or four times its size
  by the screen's width (`docs/terminal.md:544-549`, `font/LICENSE-spleen`) **[R]**. The screen shows ASCII only
  (`README.md:191`).
- **Stages 1 to 7 use Spleen only.** Headings are the same font at twice the size. It is plain, it is ours to ship,
  and it needs nothing new. The console's line is always Spleen.
- **Stage 8: one more family, as made pictures.** At build time, on a runner, a tool draws the letters of one font at
  four sizes and two scales into a table of grey values, with each letter's width and the spacing of pairs. Nacre
  then needs no code that reads font files, which is a well-known source of faults. The cost is fixed sizes. The font
  has to be one whose licence lets it be shipped changed in form; the SIL Open Font Licence does, with its notice
  **(not checked against a chosen font)**. That is a file from outside in the tree, so it is D6.
- **Reading font files on Nacre itself** (any size, any font): a library from outside, or about 1,500 lines of ours
  **[G]**. Not proposed.
- **Shaping.** Left to right, one letter after another, with pair spacing. No joining scripts, no right-to-left, no
  combining marks. Those need a shaping library of the size of a small compiler; not planned, and said here so that
  nobody expects it.
- **Sizes.** Text is never smaller than the console's today. Section 8.

### 5.2 The drawing library

`nacre-draw`, a crate with no `unsafe` and no allocation in its inner loops, built for the host too, as `console` and
`font` are: filled and outlined rectangles, rounded corners, copying and blending pictures, text in a line, clipping,
a nine-part frame. `desk`, `term`, the shell and programs all link the same one. **The tests' reference pictures are
made by this same code on the host**, so a screen dump can be compared exactly (section 9).

`nacre-window`, on top: `open`, `show` and its signal, the event ring, the second buffer, reopening after a restart
of `desk`.

`nacre-ui`, later: a button, a list, a line of text to type in, focus order, and the rules of section 8 built in.
Programs may do without it.

### 5.3 How each kind of program draws

| Kind | How | When |
|---|---|---|
| **A Rust program of ours** (`user`) | Links `nacre-window` and `nacre-draw` | Stage 2 |
| **A Rust std program** (`rust-std/`) | The same crates; they need only the memory and IPC calls std's port already has **(not checked)** | Stage 2 or after |
| **A C program** (`posix/`; Lua runs, `docs/design-posix.md`) | A C header over the same library, linked in as one static library; later as a shared library shipped with the system, which are "for all" (`docs/design-shared-libraries.md:28`) | After stage 3 |
| **A WebAssembly program** | WASI has no window interface. At first it is a text program in a text window. Later a host interface of ours in the runner, with the picture copied out of the component's memory at each `show`. It would be a Nacre-only interface | Not in these stages |
| **An existing text program** | Unchanged. `term` gives it a console: the same protocol (`console::protocol`), the same terminal code (`console/src/terminal.rs`, 543 lines, host-tested), drawn into a window. The shell lends it as it lends the real console | Stage 3 |

**There is one shell, and no shell in a text window.** A second shell would be a second holder of the person's
rights, with its own undo records. The one shell's prompt is a text pane in the shell's own window, at the foot of
the space, served by the shell itself with the same terminal code; what is typed there reaches the shell from the
console, not through `term`. Programs it starts from there get text windows. Several text programs visible at once is
the first thing that is useful every day.

## 6. Limits

### 6.1 The tables

Read from the code and from `docs/design-program-limits.md:95-113`, whose thread numbers are themselves estimates.

| Table | Size | Used by `full` before any program | A desktop adds |
|---|---|---|---|
| Domains | 16 (`core/src/scheduler.rs:100`) | 13: root, console, shell, disk driver, files, 3 for the network, 5 for USB | `desk`, `term`: 2. `usbmouse`: 1. Each program: 1. `fetch https://`: 1 while it runs |
| Threads | 64, of which 59 are given out (`core/src/scheduler.rs:109`, `design-program-limits.md:112`) | about 43, with 4 kept for the shell itself | `desk` 3, `term` 2, `usbmouse` 4 **[G]**; each program's share is 4 |
| Places in a program's table | 64 (`abi/src/lib.rs:31`) | the shell's fewest free: 33 (`docs/design-one-kernel.md:680`) | `desk`: 2 a window (picture, the program's signal). The console: 2 a window (ring, signal). Sixteen windows are 32 places in each; the console's free places today **(not checked)** |
| DMA spaces | 8 (`abi/src/lib.rs:1020`) | 3 | none; a graphics driver later: 1 |
| Boot images | 24 (`abi/src/lib.rs:1655`) | near 19 (`docs/design-wasm-direct.md:309`, itself a guess) | `desk`, `term`, `usbmouse`: 22 |
| A message | 4 words and 4 capabilities (`abi/src/lib.rs:27`) | | enough (2.3) |
| `xhci` sessions | 3 (`user/src/link.rs:486`) | 3 | a mouse is a fourth |
| Programs the shell runs at once | 8, or 2 in a kernel with USB (`user/src/bin/shell.rs:76`, `:79`) | | see 6.2 |
| Shares of domains and threads | a list in the root task, added up when it is built (`user/src/bin/root.rs:232`, `:260`, `:344-348`) | the shell with USB: 4 domains, 16 threads | entries for `desk` and `term`; more for the shell or `usbroot` |

### 6.2 Eight programs, counted

The table of 16 domains is one wall. The shell's own limit and the root task's shares are the second, and they are
lower in a kernel with USB.

| Kernel | Domains before programs | Free in the table | Programs **as the constants stand** | With changed constants of our programs (D13) |
|---|---|---|---|---|
| **A.** Built-in keyboard and pointer, disk, files, `desk`, `term`. No USB, no network | root, console, shell, driver, files, `desk`, `term`: **7** | 9 | **8** (the shell's limit) | 8; a ninth place stays free for a helper |
| **B.** A with USB keyboard and mouse (`usbroot`, `xhci`, `usbkbd`, `usbmouse`) | **11** | 5 | **2** (the shell's limit with USB) | 5 |
| **C.** B with a stick (`usbdisk`, `usbread`) | **13** | 3 | 2 | 3 |
| **D.** C with the network | **16** | 0 | does not fit | does not fit |
| Eight programs with everything | 16 + 8 + the TLS helper = **25** | | | about 100 threads |

Threads **[G]**, by the shares of `docs/design-program-limits.md:104-111`:

- **A:** root 3, console 3, disk driver 3, files 4, `desk` 3, `term` 2, the shell without USB 36
  (`user/src/bin/root.rs:263`: four of its own and eight programs of 4), and the root task's reserve of 4 for one
  restart: **58 of 64**. Fits.
- **B with five programs:** the same 18, `usbroot` with four programs 16, the shell 4 + 20, the reserve 4:
  **62 of 64**. Fits by two.

The wall is 64 with the reserve counted; 59 in 6.1 is what today's shares add up to, not a ceiling (the reviewer's
correction).

**What this means for the first desktop.** Kernel A is the brief's "desktop with eight programs", and needs **no
kernel change and no change of the shell's limit**. It does need a change in the root task (D13), and not only two
new lines: the root task's build-time sum always counts the network's three programs
(`user/src/bin/root.rs:277`, `TOP`), so with `desk` and `term` added it comes to 18 domains and 68 threads and the
build stops at its own assertion. The sum has to learn **a desktop case without the network**; then it is 15 domains
and 58 threads. Kernel B needs the same case. It has no USB, so on the laptop it is used with the built-in keyboard
and, after stage 4, the built-in pointer; and it has no network. Kernel B is what a USB mouse needs, and as the
constants stand it runs two programs. That is the honest reason stage 4 comes before stage 5.

**With stage 6** the shell takes two threads more: 60 of 64 in A as built, and 63 of 64 in B, which then has one left until the kernel's limit
goes up (`docs/plan-more-programs.md`; 9e).

The default share of a program is 4 threads, set in kernels with the shell; the `LIMITS` call sets another
(`docs/design-program-limits.md:91-92`). A share of 2 for a window program with no threads of its own would ease B.
Whether the shell can give that with the call as it is **(not checked)**.

### 6.3 Every change, each one the owner's to decide

None is assumed anywhere above. "Without it" is what the design does if the answer is no.

| # | Change | Kind | Why | Without it |
|---|---|---|---|---|
| D1 | More than 16 domains | Kernel limit. `docs/limits.md:947` plans it as stage L6 ("Domains stay at 16 until then"); raising the constant as a stopgap was declined (`docs/design-limits-next.md`, O3) | Eight programs beside network and USB | Kernels A to C of 6.2: fewer programs, or no network |
| D2 | More than 64 threads | Kernel limit; `assert!(MAX_THREADS <= 64)` (`docs/design-limits-next.md:29`) | The same | A share of two threads for window programs, if the shell can set it (6.2); else fewer programs |
| D3 | The Nacre key and the text key: which keys | A rule of the console, no ABI. **It has a cost:** Ctrl-\\ is a byte that programs receive today (`docs/terminal.md:568`); as the text key no program gets it any more | R2, R15 | Ctrl-] alone: once for the space, and pressed twice for text. Nothing is taken from programs; it is easier to press wrongly |
| D4 | The kernel's strip of five lines given up to the desktop | Kernel: what the boot information says of the screen | A whole screen for the desktop | The strip stays under the desktop. Recommended at first |
| D5 | `[nacre] window = true` in a policy, and `run --window` | The policy's format, in Nacre's own table; no effect on watoots, which refuses the table anyway (`docs/design-policy-file.md:120-122`) | A program asks for a window in the file the person confirms | Only `run --window`, typed each time |
| D6 | A font from outside in the tree, as made pictures | Outside material; `docs/third-party.md:7-21` allows outside code for three named purposes only | Text that reads well at small sizes | Spleen only, which stages 1 to 7 use anyway |
| D7 | Passing a grant to a program that runs | The file service's protocol (designed, left out: `docs/filesystem-service.md:758-763`), and a way for a running program to be told | Dropping a folder on a running program | Hand-over at the start only; "start it again with this too" |
| D8 | Run records for a run still going, single changes, and over a restart | The shell and the file service; all three are named as left out in `docs/design-run-undo.md:193-198` | A pane that fills as the program works; "put back" for one file; panes that outlive a restart | Panes appear when a run ends, are peeled whole, and are gone after a restart. Eight at most |
| D9 | A larger pool for programs than the shell's 64 MiB; budgets for `desk` and `term`; more than 1 MiB for the console | Constants in the root task and the shell, no ABI (`docs/filesystem-service.md:700-702`, `user/src/bin/root.rs:1130`) | Windows larger than about 800 by 600 for eight programs; copied text | Small windows, or fewer programs; no copy and paste |
| D10 | A fourth `xhci` session | A constant of a program (`user/src/link.rs:486`); the reason given for three was a table of 32 places (`docs/design-usb.md:302`), and there are 64 now | A USB mouse beside keyboard, stick and adapter | The mouse takes the stick's or the adapter's place |
| D11 | Programs built with vector registers | Build and kernel (saving them at each switch) | Two to four times faster blending **[G]** | Whole-number code, as assumed in 3.2 |
| D12 | **ISA interrupt line 12 handed out** | Kernel: one more entry in a list of three (`kernel/src/arch/x86_64/devices.rs:37`). No ABI change | The laptop's own pointer, if it is a PS/2 one (4.2) | The console asks the port on a timer; or no built-in pointer, and a USB mouse in kernel B |
| D13 | **Constants and the sum of shares in our own programs:** a desktop case in the root task's sum, without the network's programs; new shares for `desk`, `term`, `usbmouse`; for kernel B also the shell's limit with USB (2) and the shares of the shell and `usbroot` | `user/src/bin/root.rs:232-280`, `:344-348`; `user/src/bin/shell.rs:79`. No kernel change; the root task checks the sums when built | **Any desktop kernel at all** needs the desktop case and the two new shares. More than two programs with USB needs the rest | No desktop. (With the first part only: kernel A, eight programs, no USB) |
| D14 | **The screen handed out in two parts**, so that `desk` writes its part itself | **Kernel:** the rule that the console's part is handed out only whole (`kernel/src/arch/x86_64/devices.rs:45-55`) | The last copy would be `desk`'s time and budget and not the console's; the console would stay smaller | **What this design does:** the console copies (2.2). No kernel change. Not recommended to change |
| D15 | **For the lock stage only: where the secret is kept and who checks it** (8a) | Our programs; perhaps a file in the pool | A lock that a person can open and another cannot | No lock |
| D16 | **For the lock stage only: kernel output while locked** (8a) | Kernel: its five lines on the screen, and the serial port, show kernel messages and programs' `println` | Nothing a program prints is readable at a locked machine | Both stay readable while locked, and the lock screen says so |
| D17 | **For a second person only: the person recorded in the file history** | **Perhaps a disk-format change**: no commit says who made a change today (`docs/design-run-undo.md:23`). Not assumed, not designed | "Who changed this" across people | History says which run, as now, and the session keeps its own list of runs |

**Not needed by anything here:** a kernel ABI change, a new system call, a disk-format change, a change to how
capabilities or budgets work. **Kernel changes asked for: one, D12** (a list entry), and only for the built-in
pointer. D14, D4, D1, D2, D11 and D16 are kernel changes this design does without. Changes to our own programs'
rules that are easy to miss: D13 (the sum of shares), the window badge's rule at the console (2.3), a deadline on
the shell's file calls (1.3), supervision of the console (2.7, for the lock).

## 7. Security, looked at as an attacker would

| Attack | What stops it | What remains |
|---|---|---|
| **Faking Nacre.** A program paints a frame, a "start it?" question, or the whole space inside its window | R3 and 2.5: the console's line says `work` and `keys: program "…"`; keys typed there go to the program and never to the shell; Nacre's own words appear only in the line | **A person who does not read the line can be fooled into typing something into a program** (a passphrase, say). The program gains what was typed, and no right. This is the weakest point and is not solved by drawing |
| **A lying `desk`** draws a wrong name on a folder, hides a pane, or draws a fake question | It has no keys and no rights (2.1). A hand-over's true words are in the line before the confirming key; a real question is read on the text face, where `desk` has no memory (2.6) | It can misinform: show a run's changes wrongly, or hide that a program holds something. `access` and `changes` on the text face say the truth. A person who confirms without reading the line gives what the shell selected |
| `desk` presses keys, drops a folder, answers yes | Not possible: events go console → shell and console → program. `desk` has no capability that carries one | — |
| Faking the text console | The text key is acted on by the console, which stops copying `desk`'s picture first. A window badge cannot write to the text face (2.3) | A program or `desk` can paint something that looks like text while the line says `work` or `space`. On the text face the line says `text` |
| **Reading keys** meant for others | 2.4: keys go to one ring; `usbkbd` can send keys and read nothing | A program **with the focus** gets every key typed into it, as it must. `term` sees the keys of its text windows |
| A keyboard that is not one (a stick that types) | On a port the owner did not name, one is used unasked only where no other is in use, and after a typed `yes` otherwise (`docs/design-usb.md` 5.2, "what this gives up") | The named port itself, and a computer with no other keyboard |
| Injecting keys or pointer moves into another program | No program can write another's ring: it is written by the console alone | `term`, for the text programs it shows (2.1) |
| **Clipboard**: reading what was copied, or planting text | 2.6: copy and paste happen only at the person's chords; the console holds the text | A program can answer a copy with other text than was selected. `term` passes no control byte and no Enter, so pasted text runs nothing by itself; the person still sees it before pressing Enter |
| **Screenshots**: reading other windows | There is no call that answers pixels (2.5). A screenshot is a command of the shell, asked of `desk` by the shell's own capability with a deadline, saved where the person says | `desk` can read every picture. It holds no way to send one anywhere: no files, no network (2.1). A lying `desk` can hand the shell a false screenshot |
| Reading through a covered window | `desk` copies only what is visible of a picture; a program learns nothing of what covers it | A program can tell from its `show` signals roughly when frames happen. It learns no more |
| **Greed**: a program draws without end | `show` is merged to once a frame (2.3); `desk` has its own CPU budget and period (`docs/realtime.md:311-330`) | — |
| Greed: many or huge windows | One window a program; a picture is paid by the program; at most sixteen windows (6.1) | Sixteen windows is the wall, whoever opens them |
| Greed: a program does not read its ring | The console drops that program's events and never waits (2.4) | — |
| A program changes its picture's memory while `desk` reads | `desk` reads and never decides anything from pixels; sizes were fixed at `open` | Garbage in its own window |
| A program unmaps or destroys its picture or ring while it is used | Guarded copies and the unmap notice (`docs/ipc.md:620-627`), in `desk` and in the console | — |
| A program that never answers a resize, or a close | `desk` shows the old picture cut; "close" is the shell's `end`, which needs no answer (`README.md:106`) | — |
| A program named `nacre` or `shell` | The line writes a program's name in quotes after the word `program`; Nacre's own is without (2.2) | A person who does not know the rule |
| **DMA**: a device writes into the screen or a window | `desk` has no device. The firmware's picture is device memory mapped by programs, not a DMA window. A later graphics driver gets only the pictures it is lent, behind the IOMMU (`docs/iommu.md`) | Where there is no driven IOMMU (AMD, Arm: `README.md:83`) a graphics driver would have to be trusted like the kernel. None is proposed |
| The graphics chip itself, left as the firmware set it | Nothing of ours drives it | It is firmware's, as today; not made worse |
| A faulty `desk` holds the screen | It never has it; the console stops copying (1.3, 2.7) | A faulty **console** is as today, and it has grown (2.2, 2.4) |
| A window program uses its console capability as a client: writes a false question on the text face, reads the prompt, or types as the person | Window badges are a range of their own and may only hand over a ring and answer a copy (2.3) | Nothing, once that rule and its test exist. **As the console stands today this attack works** |
| A file or program name that closes the quote in the line and adds `keys: Nacre` | Quotes, control bytes and non-ASCII are escaped in the line (2.2) | — |
| A held Enter confirms a hand-over the person did not read | Only a fresh press counts (2.6) | — |
| The space shows a wrong thread or pane | It is drawn from the shell's own records, by the shell | `desk` may draw it wrongly (above). The limits of the records: "may have" written (`docs/design-run-undo.md:47-49`), and a cut thread does not take back what was copied |

## 8. Accessibility

- **Keyboard only** is the first way in, and complete (4.4). Every pointer action has a key, and the focus is always
  drawn: a frame of three pixels at scale one, in a colour used for nothing else. The line names the focus in words.
- **Reduced motion is the default, not a setting.** Flat mode is what the laptop draws. Where a pane moves, a setting
  makes it a cut. Nothing blinks; a running program is marked by a still sign and a word.
- **Contrast.** Text on its ground is at least 7 to 1 for body text and 4.5 to 1 for large text, checked by a host
  test. In the space the words are on the glass itself (9e): its tint is dark enough that no stack of panes is too
  light, and the test measures the drawn pixels, with up to eight panes.
  A second colour table, black and white with one accent, is a setting. The console's line is the console's colours.
- **Colour is never the only sign.** Read and change differ in the thread's width and in a word; a peeled pane is
  dashed and says so; "refused" is a word.
- **Text size.** The smallest text is the console's letter today: 16 pixels high at scale one, doubled from 1920
  wide (`docs/terminal.md:546-548`). A setting raises the scale by one step for everything `desk`, the shell and the
  console's line draw, and is told to programs in the `open` answer. Sizes are whole multiples until stage 8.
- **Names, not pictures alone.** Every thing on the screen has a name the shell can print. The text console is the
  same system with the same words, so a person who cannot use the drawn space loses no function.
- **A screen reader is not designed here.** What it would need is there: the shell knows every folder, pane and
  thread by name, and the line already says in words what is about to happen. It has no speech to drive. Said so
  that it is not thought done.

## 8a. Later: sessions and a lock screen

The owner approved this as a **later stage**. No user accounts are built, and none are designed in detail here. This
section says what a session is, what has to be in the interfaces from the start, and how a lock would work.

### 8a.1 A session

**The screen, the input focus and the windows belong to a session.** A session holds the capabilities its programs
are started from: folders, volumes, the network, settings. **Today there is exactly one**, and it is the shell: the
shell holds those capabilities and starts every program. Nothing of that changes in stages 1 to 9.

**What must carry the session from the start, so that nothing is redone.** One number, which is 0 today:

| Interface | What it carries | Cost |
|---|---|---|
| The badge of a window's two capabilities (2.3) | session and window, not window alone | A few bits of a badge |
| The shell's table of windows, told to the console and to `desk` (2.4) | the session each window belongs to; the console sends events only to windows of the session in front, and `desk` draws only those | One field |
| The console's line (2.2) | a place for the session's name, empty today; the face `locked` | A few characters |
| The console's copied text (2.6) | which session it belongs to; dropped when another comes in front or the screen locks | One field |
| `desk`'s calls from the shell | "draw nothing of session s" | One call, used only by a lock |
| The console's own state | "locked", which it is told to keep by the root task at its start (8a.3) | One flag and one word of a start message |

Nothing else needs it: run records, kept hand-overs and settings already live with the shell that made them. So the
cost in stages 1 to 7 is **one word in three messages and one flag**, and none of it does anything until there is a
lock.

### 8a.2 Locking

- **The console draws the lock screen and takes the keys.** Not `desk`, which by the rule of 2.4 never has keys; and
  not a window, which `desk` could cover or imitate. To lock, the console stops copying `desk`'s picture, exactly as
  for the text key, and draws a text face of its own that says `locked` and shows the clock's state. Its line says
  `locked`.
- **Keys while locked go to the check and to nothing else**: not to the shell's prompt, not to any ring. The pointer
  is ignored. The **serial port is locked too**: it is a second keyboard and a second screen of the same console
  (`docs/terminal.md`, "one console, two transports"). The console stops passing its input on, shows the same
  question there, and **holds back the shell's and programs' output there** as on the screen. Kernel messages and
  `println` go to the serial port from the kernel and are not held back (D16).
- **At the lock the console drops** a question that was waiting, a half-typed line and every key typed ahead, so
  that nothing typed before or during the lock reaches the prompt after it.
- **Not locked out.** Without a secret set there is no lock: the lock command is refused, and a console that starts
  never locks. Wrong tries are slowed, never ended. If there is a checker and it does not answer, its supervisor
  restarts it; the console keeps asking.
- **Who checks the secret, and where it is kept, is left open** (D15). The console should not come to hold it just
  because it draws the question; a small checker that is handed what was typed and answers yes or no is one choice,
  the shell is another. It is an owner decision for that stage.
- **What goes on running:** every program, with what it holds. A lock takes nothing away; it is not an `end`.
  Network transfers and long runs continue.
- **What a program can still show:** nothing on the screen. The console copies nothing of `desk`'s, so no pixel of a window is
  visible; `show` is still answered and signalled as for a hidden window (2.3), so programs do not stall. No event
  reaches any ring. **One leak is named:** the kernel's strip of five lines at the bottom shows kernel messages and
  programs' `println` (`docs/terminal.md:473-474`), also while locked. Hiding it is a kernel change (D16).
- **What a program can still sound:** nothing, because Nacre has no sound that I found. When it has, what may be
  heard while locked is to be decided with it.
- **The text key while locked** shows the lock's question and nothing else. It is **not a way round the lock**: the
  lock face *is* the console's text face with the prompt held back. And **the person still gets in when `desk`
  hangs**, because nothing of the lock is `desk`'s: after the right answer the console shows `desk`'s picture again if
  `desk` counts, and shows the text prompt if it does not.
- **Ctrl-]** while locked does nothing.

### 8a.3 Restarts while locked

**Locked stays locked.**

| Restarts | Rule |
|---|---|
| `desk` | Its picture is not copied while the console is locked. Nothing else changes |
| The console | **Nothing restarts the console today** (2.7), so this needs supervision of the console first: a new arrangement of our programs, part of this stage. Then: the root task tells a new console whether a session exists and a secret is set. **A console that starts while both are so starts locked**, whatever the old one's state was. So a crash of the console cannot open the screen; at worst it locks one that was open |
| The shell | A new shell gets no keys while the console is locked. But the session's capabilities and its programs were the shell's. What a new shell may hold without the person present is the same question as what a start of the machine gives, below |
| The checker, if there is one | The console keeps asking; no answer is "no" |
| The machine | See the limits |

### 8a.4 Honest limits

- **A lock protects only against someone at the running machine**, who does not restart it and has no tools.
- **The disk is not encrypted**, so whoever takes the drive out reads it. **The boot can be changed**: the machine
  starts what is on the stick or disk, and a changed kernel obeys no lock.
- **A restart gives a shell today** to whoever sits there, with every folder. A lock is worth little until a start
  asks the same question. That belongs to the same stage, and to D15.
- Where the secret would be kept (a slow, salted hash in a file of the pool; something the machine's own chip
  guards, which Nacre does not drive) and who checks it are **not chosen here**.
- The lock does not hide that the machine is on, its clock state, or the kernel's strip (D16).

### 8a.5 A second person, later

Not designed; only the shape, so that today's interfaces do not stand in its way.

- **A login service gives a session its capabilities.** It holds what the shell holds today and hands each session
  its part: this person's folders, these volumes, the network or not.
- **Roles are templates** for such a set, written like a policy file. They are not checked by anything at run time.
- **Programs still get only what they are handed**, by the session that started them. There is no ambient "user".
- **The kernel knows no users.** It sees budgets, domains and capabilities, as now.
- **Recording the person in the file history may need a disk-format change** (D17): today no commit says who made a
  change. It is named here and not assumed; without it the history says which run, and each session keeps its own
  runs.
- Two sessions at once mean two shells and their programs in the tables of 6.1, which do not hold that today.

## 9. Order of building

Each stage is useful by itself, is tested in QEMU on a GitHub runner, and leaves the text shell as it was. Effort is
**[G]**, in units of things already built here.

**How a stage is tested.** The matrix already types at a PC through QEMU's monitor and reads a screen back from a
dump (`scripts/test-matrix.py:18-20`) **[R]**. New: the dump is compared, pixel for pixel, with a picture the same
drawing code made on the host; the pointer is moved with the monitor's own commands. Emulated screens are exact, so
no tolerance is needed. Logic (damage, the window table and hit test, events, the stack of panes) has host tests and
fuzz targets of its own, as `console` has; only what cannot be tested otherwise boots.

**Time of checks.** Each stage adds **at most one boot to the checks of a pull request**, of one to two minutes, and
the rest to the daily run. How long the pull-request checks take today I did not measure; the boots added by all
stages together are meant to stay under six minutes, and a stage that cannot keep to that moves its boot to the daily
run.

| # | Stage | The person can | Tested by | Effort | Needs from the owner |
|---|---|---|---|---|---|
| 0 | **Measure.** Nothing is built but one line: `stats` says the screen's size and how long a blanking and a copy of it took at the start | Know whether 60 frames a second is real | The line exists in a boot | An hour | **One start of the laptop**, `stats`, and the numbers typed back (two starts if they look odd). The pointer's entries in Device Manager (4.2) |
| 1 | **Show a picture.** The console's line; `desk` makes one still picture and the console copies it below the line; the text key returns to the prompt and back; the console goes to text when `desk` is stopped or made to hang by the test. The window badge's rule at the console, before any program has one. A deadline on the shell's file calls. The session's number is in the messages (8a.1). Reading first: which long commands stop at a key (1.3) | See that Nacre can draw, and that text is always there | One dump compared; `desk` ended and hung by the test, the prompt typed at each time; a long command interrupted; a host test of every request under every badge | As the console stream plus a supervised driver: about 1,500 lines with `nacre-draw`'s beginnings | Questions 1 and 2. **D13** (the desktop case in the sum of shares) |
| 2 | **Windows.** `open`, `show`, damage, frames; the shell's table of windows; keys from the console into rings; focus by chord; one test program with a window, twice | See two programs side by side | Dumps after key chords; a program ended, its window gone; a flood of `show`; a ring left unread | About the size of the console program and crate | D5 |
| 3 | **Text windows.** `term`; any text program in a window; the shell's prompt in the shell's window, so the shell takes keys while programs run | **Use it daily**: several programs visible at once | Typing into two windows; output of one while the other has the focus; a paste with control bytes | About stage 2 again: the terminal code exists, the shell's loop changes | D9 if more than a few |
| 4 | **The built-in pointer**, if it is a PS/2 one: an arrow, focus by press, moving and resizing windows | Use the laptop's own pointer | The monitor's pointer commands; dumps | Less than the PS/2 keyboard | Stage 0's answer. **D12.** One more start of the laptop |
| 5 | **A USB mouse**, boot protocol, on a named port | Use any mouse | QEMU's USB mouse, as the USB keyboard's boots | Half of `usbkbd` | D10, D13 |
| 6 | **The space, to look at.** The Nacre key; slabs, panes from `changes`, threads from `access`; lift. The shell draws and takes keys while a command of its own works | See what every run changed, and the folder as it was | A test program changes files; dumps of the space, lifted and not; the text key during a long `undo` | The largest: about the shell's undo work again, mostly drawing and host-tested layout, and the shell's second thread | Question 3 |
| 7 | **The space, to act in.** Hand-over at a start with the line's words, cut, peel with its question on the text face, kept hand-overs as chips, copy and paste | Do everything of R1 to R16 | The undo boot, driven by keys in the space instead of typed; a test `desk` that draws a wrong name, and the line read from the dump | Half of stage 6: the commands exist | — |
| 8 | **Looks.** The second font, scale steps, the second colour table, a pane that tips, still shadows | Read it comfortably | Dumps; the contrast test | Small, apart from the font tool | D6 |
| 9 | **virtio-gpu, 2D.** The back end of 3.4 behind a driver | Use it on Arm under QEMU; choose a size | The same dumps on Arm | About the virtio network driver | — |
| 10 | **A lock** (8a.2 to 8a.4): the console's lock face, on the screen and the serial port; locked over restarts of `desk`, the console and the shell; the same question at a start | Leave the running machine | Keys typed while locked reach nothing; `desk` and the console ended by the test while locked; a dump shows no window | Small in the console; the check and the start are the stage's real work and are not sized here | **D15 first**, D16. A design of its own before it is built |

Later, each its own decision: D7, D8, D1 and D2, report descriptors and the wheel, a WebAssembly window, an I2C
touchpad, a second person (8a.5, D17).

**The first stage is as small as it can be and still prove something:** one program, one picture the console copies, one line
that is the console's, one key. If the console cannot copy another program's picture fast enough beside its own
work, everything after it changes, and it is better to learn that from 1,500 lines than from ten thousand.

## 9a. Stage 1 as built, and what changed from this text

The kernel is `full-desk` (6.2, kernel A without `term`): console, shell, `desk`, disk, files, and the built-in
keyboard. `full` is as it was, but for stage 0. No kernel ABI, kernel limit or disk format changed, and no rule was
loosened. The code: `console/src/{bar,draw,picture}.rs` (pure, host-tested), `user/src/bin/console/desktop.rs`,
`user/src/bin/desk.rs`.

**Changed from the design, and why:**

| What the text said | What is built | Why |
|---|---|---|
| The text key pressed again at the prompt shows the picture (1.3 rule 1, 4.4) | **Ctrl-\\ always ends at the text**, also pressed twice. Ctrl-] at the prompt goes to the picture | The key a person reaches for when lost must not lead away on a second press. The owner's answer |
| While the space is shown every key goes to the shell (2.4) | In stage 1 every key typed on the screen's keyboard but Ctrl-\\ is **dropped** in the picture | The shell does not yet draw the space: a line would be typed and run unseen. Stage 6 gives the keys to the shell |
| Ctrl-] at the prompt | It goes to the picture **and** signals the shell as before, only when the shell's own read waits and the key comes from the screen's keyboard | "Ctrl-] does what it does today" on the text face: a waiting question is still answered "no", and a program's terminal is still taken back. The serial port never changes the screen's face |
| `desk` is ended and restarted by the root task, signalled by the console (2.7, 1.3 rule 8) | The console goes to the text and says `the screen program does not answer`; **`desk` is not restarted** until the next start | Restarting belongs in the root task's supervision beside the disk's; stage 2 needs it anyway for windows. A hang is noticed only while the picture is shown, 2 s after its beat stops |
| The line shows the clock's state, Nacre's words and a held copy (2.2) | The face, who gets the keys, and the one message above | The rest has nothing to show before stages 3 and 7 |
| The shell's requests of `desk` have a 50 ms deadline (1.3 rule 3) | The shell asks `desk` nothing yet; `desk` has no endpoint | Nothing to ask before windows (stage 2) |
| `desk` has three threads | One | It draws once. The share in the root task is three, so that the sum is the design's |
| A crate `nacre-draw` (5.2) | `console::draw`: filled rectangles and text | Enough for one picture; it moves out when a second program draws |
| The deadline on the shell's file calls (1.3 rule 6) | In the **desktop kernel only**, and **once a command**: a call is given up after 150 s (above the 135 s the root task allows a `SYNC`), and the rest of that command asks the service nothing more. Until something is answered again the next command's first request, an `OPEN`, waits 5 s only | `full` stays as it is. A disk driver's restart can take longer than 150 s, and the command then says that it is not known |

**The reading task of rule 5** (which long commands stop at a key): the existing checks are for the notification that
Ctrl-C, Ctrl-] and now Ctrl-\\ all set, so no command needed a change. They stop between pieces in `files`, `show`,
`versions`, `restore`, `info`, `copy` (between pieces and between files), `changes` and `undo` (between transactions),
in loading a program, and in the waits of `off` and of putting a stick away. `write`, `remove`, `folder`, `rename` and
`keep` are one transaction. The longest step is then one call to the file service, which the deadline bounds.

**What a key cannot shorten.** Ctrl-\\ shows the text at once, and Ctrl-C and Ctrl-\\ stop a command at its next step.
A call that has been sent cannot be cut short by a key: the kernel's call waits for an answer or a deadline, not for a
notification too, and a call that is given up early loses its answer. So under a file service that hangs the prompt
comes when the call's deadline does, at most 150 s after the key. Shortening that needs the kernel's help or a thread
of the shell for its file calls; neither is built.

A write that was sent and not answered is never called done or not saved: "may or may not be on the disk". The same
is said of a change the command did not get as far as sending after that, which is the cautious side. `undo` says
whether the last step was done is not known.

**The session's number** is in the `picture` request and in `holder` (the name of the program with the terminal), 0
today; any other is refused.

**Window badges** are every badge with the top bit set (`console::protocol::WINDOW_BADGE`). Their two requests do not
exist yet, so every request is refused; `console/tests/server.rs` tries each under each badge.

## 9b. Stage 2 as built: windows

The code: `console/src/{window,scene,panes}.rs` (pure, host-tested; the `console` fuzz target drives the events ring
and the gates), `user/src/gui.rs` (the messages, and what a program with a window is written against),
`user/src/bin/console/{desktop,windows}.rs`, `user/src/bin/desk.rs`, `user/src/bin/shell/desktop.rs`,
`user/src/bin/panes.rs` (a program with a window). No kernel ABI, kernel limit or disk format changed, and no rule
was loosened. The boot is `x86-full-desk-windows`, in the daily run.

**What the person does and sees.** `run --window panes left`, and again with `right`; the shell says `started 1` and
its prompt is there at once. **Ctrl-]** at the prompt shows the windows, side by side in tiles (one, two, then 2x2,
3x2, 3x3); the line says `work   keys: program "panes" 2`, the number being the window's and the program's in
`list`; the window with the keys has a bright frame. **Alt-Tab** and Alt-Shift-Tab change it. **Ctrl-\\** is the
text and the prompt. A program that ends, or is ended with `end`, takes its window with it. Asked about a policy
with `[nacre] window = true`, the person reads:

```
  window           one; it sees keys only while its window has the focus
  console          none: it runs beside the shell
```

and `access` says `window  one; it sees keys only while its window has the focus`.

**Changed from the design, and why:**

| What the text said | What is built | Why |
|---|---|---|
| Focus: the console tells the shell, the shell decides and tells the console and `desk` (2.4) | **The console decides**, from the list the shell gave it. The shell only says which windows there are, and `desk` is not told of the focus: the console draws its frame over the picture | The shell waits in a read at its prompt and hears nothing. So the chord works whatever the shell and `desk` are doing, and `desk` cannot mark another window as the one with the keys |
| A window program has the console too (2.6's policy words) | **A window program has no console** and is not waited for: it runs beside the shell. `--output` is refused with `--window` | Two programs cannot both be in the foreground, and a lent console is one at a time. Text programs get windows of their own in stage 3 |
| The shell places the windows; a resize comes from it (2.3 point 7) | One pure function of the number of windows and their order (`console::window::outer`), which the console and `desk` each work out; the console writes the resize into the ring | Nothing to keep in step but the list |
| Request `open`, with the size from the shell's placing (2.3) | `size` asks it, `picture` hands the pixels over, `bare` lets the old ones go before new ones are made, so that a program needs one picture's memory and no more | |
| The library draws into a second buffer (2.3 point 5) | Not built: a program draws in the picture `desk` reads | A half-drawn frame of its own may be seen for one frame |
| `desk` has a deadline of 50 ms from the shell (1.3 rule 3) | 500 ms | An emulated machine composes a screen more slowly than that |
| A new window opens behind unless started from the space (2.4) | It takes the keys **only while the screen shows the text**. While the windows are shown, one started then (from the serial port, which is also the prompt) opens behind | Whoever is typing into a window keeps the keys |
| (not said) | **When the window with the keys goes, nobody has them** until the person presses Alt-Tab; the line says `keys: Nacre` and what is typed is dropped | A program can end in the middle of a password: the rest of it, and its Enter, must not land in a window nobody chose |
| `close` (2.3 point 8) | **A program cannot close its window**: only the shell changes the list, and a window goes when its program ends. A program may let its picture go, and its empty tile stays | The console and `desk` each keep the list and work the places out from it. A window that could leave one of them alone would have another's picture shown where its own keys still go |
| Window chords (4.4) | Alt-Tab and Alt-Shift-Tab, in a desktop kernel only: elsewhere Alt-Tab is Tab as before | |
| A window's second line and tabs of what the program holds (2.5) | The frame has the number and the name | Nothing says what a program holds in the picture yet: `access` does |
| `desk` restarted by the root task (2.7) | **Not built.** When `desk` ends or hangs the console goes to the text and says so; windows are gone until the next start, and their programs run on without being seen until ended | Restarting needs the root task's supervision and the shell to give the list again |
| Record of 64 bytes with a key's code (2.3 point 3) | A key is the bytes it gives a terminal (`a`, `ESC [ A`), not a code; there are no key-up events | The console's decoder gives bytes. A program that needs key up and down needs more of it |

**Limits.** A window program is a program of the shell's like any other: its domain and four threads come out of the
shell's share, and eight run at once. Its memory is 2 MiB and, unless `--mem` says, the size of the screen's picture
more (its window is at most that), which comes out of the shell's 16 or 64 MiB: on a large screen few fit, and one
that cannot have its whole picture takes fewer lines of it.

## 9c. Stage 3 as built: text windows

The code: `user/src/bin/term.rs`; `console/src/clipboard.rs` (pure, host-tested); the shell's pane and the chords in
`user/src/bin/console{,/desktop,/windows}.rs`; the shell's side in `user/src/bin/shell/desktop.rs`. No kernel ABI,
kernel limit or disk format changed, and no rule was loosened. The boot is `x86-full-desk-text`, in the daily run.

**What the person does and sees.** `run --term lua` (any program that uses the console) opens it in a window; the
shell's prompt is there at once. As soon as there is a window, the windows' face has **the shell's pane** at its foot,
a third of the screen, with the shell's text and prompt. **A program typed there runs in a window of its own**, without
`--term`, and gets the keys. Alt-Tab goes round the windows and the pane; the strip over the pane is bright while it
has the keys, and the line says `keys: Nacre`. Colours are the terminal's. Shift-PgUp and PgDn scroll a window or the
pane back. A window that changes size lays its text out again. When a text program ends, its window stays with
`[ended: press Enter to close]`. **Alt-C** copies, **Alt-V** pastes.

**Changed from the design, and why:**

| What the text said | What is built | Why |
|---|---|---|
| The one shell's prompt is a text pane in the shell's own window, served by the shell itself (5.3) | **The console draws the pane from the text it already keeps** for the text face: the same cells, the last lines of them. The shell is not changed for it | Nothing new holds the person's rights or draws them; the prompt is in the pane also when `desk` or `term` is not well |
| "A new window opens behind unless started from the space" | A window asked for in the pane takes the keys, if nothing has been typed since its Enter | The person who typed it wants to type into it |
| `term` restarted by the supervisor (2.7) | Not built: as for `desk` | |
| Copy: the program answers with up to 64 KiB (2.6) | A text window answers with **the line above its cursor**, the text face and the pane likewise; a drawn window what it will. At most 256 bytes are held | Selecting text needs a pointer. A paste into a window goes through its ring of events |
| A program with a drawn window gets the text as it was copied (2.6) | **Every paste is filtered**: printable characters on one line | One rule, and a drawn window's paste goes the same way as its keys |
| A size signal at a resize | Given. The text is laid out anew from the last 32 KiB of output, so lines older than that are gone from the scroll-back after a resize | A terminal of cells cannot be re-wrapped |
| `term` hands streams of text (a ring) | Refused: a program writes by messages, which its library does by itself | Less code; faster writing can be added |

**Eight programs, counted** (6.2, kernel A with `term`):

| What | Used with eight programs | Of | Fits |
|---|---|---|---|
| Domains | root, console, shell, disk driver, files, `desk`, `term` and 8 programs: 15 | 16 | Yes, one free: no ninth helper beside a program that starts one |
| Threads (the shares) | root 3, console 3, driver 3, files 4, `desk` 3, `term` 2, shell 36, and 4 kept for a restart: 58 | 64 | Yes |
| `term`'s capability places | about 15 of its own and 5 a window: 55, and a few while a window opens | 62 | **Yes, closely.** A ninth window, or one more capability a window, would not |
| The shell's memory: text programs | 2 MiB each: 16 MiB | **16 MiB**, which all programs started without `--mem` share, whatever the shell has | **No: seven fit.** The eighth starts with `run --mem 2M`, on a machine with 512 MiB free at the start or more; the boot shows both |
| The shell's memory: drawn windows | 2 MiB and a picture of the screen each: 6 MiB at 1280x800, 10 at 1920x1080, 18 at 2560x1600, 37 at 3840x2400 | Half of the free memory (`filesystem-service.md`, "The shell's memory"), less what else it holds | Eight at 3840x2400 take about 300 MiB: all eight fit from about 750 MiB free (a machine of 1 GiB). At 512 MiB free (64 MiB): 1280x800 eight, 1920x1080 six, 2560x1600 three, 3840x2400 one |
| `term`'s memory | its windows' pictures, together at most a screen's, and 4 MiB | root's | Yes |

**When something is not well.** With `desk` hung, `term` waits up to two seconds for each window it draws, and all
text windows wait with it; the text console and the shell are not held. With `term` gone its windows stay, empty, and
keep their places until the next start: the shell cannot tell a `term` that ended from one that is slow. The word
`copied` in the line goes only at the next chord after the text's ten minutes are over.

What does not fit is the eighth program without `--mem`, and, near 512 MiB free, drawn windows on a large screen: the shell sets aside a whole screen for each, though each is
shown in a tile. Giving it the tile's size, and more when the tile grows, is the cure; it is not built.

## 9d. Stage 5 as built: a USB mouse

The kernel is `full-desk-usb` (6.2, kernel B): `full-desk` with `xhci`, `usbkbd`, `usbmouse` and their supervisor. The mouse is on the port the options
name (`usb-mouse=PORT`), the keyboard likewise (`usb-keyboard=`); the built-in PS/2 keyboard works beside them. The code: `user/src/bin/usbmouse.rs`;
`console/src/pointer.rs` (pure, host-tested and fuzzed: where the pointer is, who hears of it, the arrow); the console's drawing and its `POINTER`
request, which the mouse's badge alone may send. No kernel ABI, kernel limit or disk format changed, and no rule was loosened. The boot is
`x86-full-desk-mouse`, in the daily run.

**What the person does and sees.** An arrow appears when the mouse first moves, on the windows' face and in the space (9e). A **press** on a window or on the shell's
pane gives it the keys. **Dragging a window's title onto another window** swaps the two. **Dragging in a text window or in the pane** marks text,
which Alt-C copies. A drawn window's program is told of the pointer, in its own pixels, only while it is over its content or held from there. Alt-Tab
and the keyboard do all they did.

**Count** (6.2, kernel B with `term`): domains root, console, shell, disk driver, files, `desk`, `term`, `usbroot`, `xhci`, `usbkbd`, `usbmouse` and
five programs: **16 of 16**. Threads (the shares): root 3, console 3, driver 3, files 4, `desk` 3, `term` 2, shell 24, `usbroot` 15, and 4 kept for a
restart: 61 of 64. So **five programs**, and none of them may start a program of its own. DMA spaces 3 of 8. No fourth `xhci` session (D10) was
needed: this kernel has no stick and no network adapter, and uses two of the three.

**Changed from the design, and what is left out:**

| What the text said | What is built | Why |
|---|---|---|
| `desk` draws the arrow from a page (2.4) | **The console draws it**, over every write of its own, and puts back what it covered from the picture, its own line and the pane's cells | The arrow says where a press goes: the program that decides that is the one that should draw it |
| The console tells the shell of focus, moves go through it (2.4) | The console decides, as for Alt-Tab (9b) | The shell waits in a read at its prompt |
| Moving and resizing (stage 4's words) | Moving is swapping two tiles; **there is no resizing** | Windows are tiles, and their sizes follow from their number alone |
| The order of windows comes from the shell (2.3) | After a swap the console sends `desk` the order, without waiting: a send whose deadline has passed, tried again if `desk` was busy | The console never waits for `desk`, and the shell hears nothing of a drag |
| The wheel | **None** | The boot protocol has three bytes. Report descriptors are later (9) |
| A pointer on the text face | None; no marking there | The text face is the way out, and stays the keyboard's |
| Close by pointer | None | A window goes with its program (9b); ending one stays a typed command |
| Double press, right button menus | None; the right and middle buttons reach a drawn window's program and do nothing else | |
| The hand-over and question rules (2.6) | Not built | Stages 6 and 7 |

**Limits.** One mouse. A receiver that carries both a wireless keyboard and mouse is served as both, with both options naming its port (a host
test of the bus, `a_keyboard_and_a_mouse_in_one_receiver_are_both_served`; no boot, as QEMU has no such device); if one of its two drivers ends, it
cannot be started again while the other is open, until the receiver is pulled and put back. A program that ends as the person presses can leave the press to land on whatever is tiled there then; the line at the top says who
has the keys. A hang of `desk` does not stop the pointer, and a press then still chooses what the console's own layout says.

## 9e. Stage 6: the space, to look at

Approved by the owner in the emulator. It shows and changes nothing; acting in it is stage 7, which is not approved. It is built in four
parts. **Built so far: the first three.** `console/src/space.rs` (pure, host-tested) is what is known of folders, runs and programs, where each
lies, how the arrows go, and the drawing; `user/src/bin/shell/space.rs` is the shell's two threads; `user/src/bin/console/desktop.rs` shows
their picture. `console/examples/space-picture.rs` draws it on the host, with made-up folders or with those a file tells of: the boot
`x86-full-desk-space`, in the daily run, compares the screen with that, pixel for pixel.

| Part | What |
|---|---|
| 1 | The model, the layout, the arrows, the names, the drawing. Host tests only |
| 2 | The looks (`console/src/space/look.rs`) and the contrast test |
| 3 | On the screen, in the desktop kernels: the console takes the shell's picture and gives it the keys; Ctrl-]; the line's words; the shell's two threads; drawing only what changed, if the measured time asks for it. The first boot, in the daily run |
| 4 | Lift; the mouse in the space; the boots with a hung file service and with a long `undo` |

**Changed from the design, and why** (decided before the building):

| What the text said | What is decided | Why |
|---|---|---|
| The space is a window of the shell's, which `desk` puts together (2.1) | **The shell hands its picture straight to the console**, as `desk` hands in its own, and gets its keys through a ring of events as a window does. Only the shell's own capability at the console (badge 0) may do either | `desk` has no part in the space and can falsify nothing there; the space works while `desk` hangs. If the shell's drawing stands still for 2 s the console goes to the text and says so |
| Programs as small live pictures (R1, 3.3) | A block with the program's number, its name and what it holds | Nothing that a program drew is ever in the space |
| The picture has the screen's size | The console enlarges it by a whole number: half of the font's scale where that is whole, else 1 (`console::space::enlarged`, one constant). On the laptop it is 1920 pixels wide, about 7 MiB, and enlarged twice; up to 3839 pixels wide it is the screen's own size, which just below that is about 32 MiB | A quarter of the pixels to blend, which is the cost that is not yet measured. Lines are half a dot of the font wide there, so panes and threads stay fine |
| Ctrl-] goes to the space (4.4) | **From the text to the windows if there are any, else to the space; from the windows to the space; from the space back to the windows, or to the text if there are none.** Ctrl-\\ ends at the text, as ever. Where a program has the terminal Ctrl-] first takes it back, as today | One key goes round, and the line always says where it leads |
| Ctrl-] stops a command of the shell's, as Ctrl-C does | While such a command works, Ctrl-] on the screen's keyboard only changes what is seen; Ctrl-C and Ctrl-\\ stop it, and the line says so. A waiting question is still answered "no". Desktop kernels only; the serial port is as it was | Else nobody could look at the space during a long `undo` |
| A slab is a folder that was handed over since the start (R4) | Those first, then the pool's top folders: **12 at most**, and how many more there are | The space would be empty at first |
| The shell gets a second thread (section 9) | Two: one draws and takes keys and never asks the file service; one reads files, with a deadline of 5 s of its own | A file service that hangs must not hang the space |

**Looks.** Dark slabs; panes of blue glass, the lower ones dimmer, each with a soft shadow and an edge of mother of pearl, whose colour depends
on the place alone and never moves. A slab is as high as its names need, and where not all fit the full ones share the rest. The threads of what
the person is at are bright and the others faint; a thick one may change, a thin one only reads. The yellow frame, three dots thick, is used for
nothing else. A whole redraw of the laptop's 1920x854 blends about 0.63 million pixels in the example; the time is not measured yet.

**Names.** What is between quotes is a name, and what is not is Nacre's. A quote, a backslash and every byte that is not printable ASCII is
escaped, as in the console's line; where a name is cut, the dots that say so are outside the quotes.

**Limits.** 12 slabs, 8 panes, 8 programs, 32 names of a folder and 32 changes of a run, 8 things a program holds: whatever the volume is. The
rest is counted and said, for a run's changes folder by folder, and where the counting stopped early it says "at least". A run has a pane on every
slab it is known to have changed, and the pane shows what it did in that folder alone. A run that changed only folders that are not shown has no
pane; the command `changes` lists it. What a run changed is kept from the look the shell already
takes when it ends, so panes cost no request.

**When the last window goes** while the windows are shown, the space comes in its place, and not the text, where what is still being typed would
be a command. Where there is no memory for the space then, the screen program's still picture stays, and the line says why. That happens on a
machine with 256 MiB when two programs with windows have just ended: each has 2 MiB and its picture, and keeps them until the shell's next
command. If the screen program stops answering, the key leads to the space all the same, also where it ended or hung while the text was shown:
its beat is the time it was written, so that the console sees at the key that it is old. The picture is kept then, and looked at again at the next
key and while the space is shown: a program that was only held up has its windows back.

**Lift.** Enter on a pane lifts it, and those above it with it: the slab shows what the folder held before that run, under "before run N:", and
only the panes' edges stay where they lay. Enter again, an arrow, or leaving the space puts them back. Nothing is changed by it. The old names are
read by the reading thread with the calls that `versions` and `undo` use (`OPEN_AT` of the commit before the run), only if the file service is at
the generation that the run was remembered in, since the number could mean another commit at any other. Where the state is not kept any more it
says "no longer kept", and where there was no such folder "was not there". The names have no marks. It is the folder at that *path* then: one that
was renamed since is not followed.

**The mouse in the space** (`full-desk-usb`). The arrow is there as over the windows. A press with the left button goes to what is under it: a pane
by its tab or by its sheet where no newer one lies on it, the folder by its words, a program by its block. The sheet of a lifted pane counts as far
as its edge goes round, though there is no glass: a press there puts it back. A press on the pane the person is at already is as Enter. The console tells the shell of that press alone, and not where the arrow goes. All of it can be done by keys.

**What is read, and when.** While the space is shown its folders are read when it comes and every 3 s after that, with at most 4 requests (up to
2048 names) for a folder and 5 s for the whole look. A folder whose names did not come says so. A command that gave up on the file service does
not keep these looks from asking it, nor the other way round. While it is not shown nothing is read and nothing
is drawn. Runs and programs are told by the shell's first thread, so a run's pane appears when the shell has taken its look at the end of the
run, which is at its next prompt. A program that ended is no longer shown from the next redraw on.

**The line's right end** names the keys of the face that is shown. Where the line is too long, a program's name and then the words are cut, and
not the keys. After a second of a command's own work it says "working: Ctrl-C stops it".

**Memory.** The picture is there only while the space is shown. It comes out of the shell's budget, which also pays for the programs it starts
(`filesystem-service.md`, "The shell's memory"). On a machine with 256 MiB that budget is 16 MiB, and the picture of a 1280x800 screen takes
3.7 MiB of it: about two programs of 2 MiB fewer. Where the picture would take more than half of the budget, it is to be made with one pixel a
dot of the font: 2 MiB for 1920x1080, 3.9 MiB for 2560x1600. Where that is still more than half (a screen just under 1920 wide, whose font has
one pixel a dot already), there is no space, and the line says that the memory does not suffice.

**Capability places.** The shell has 64, and eight text programs in windows need nearly all that are free: with seven more places taken the
seventh did not start. The space keeps three while it is not shown: one notification, which the lock and both threads wait on by bits of their
own; a capability that signals it; and the memory of both stacks, which are one object. The ring of its keys and its picture are made when it is
shown. A text window's start no longer holds a console of the shell's that nobody was lent. 36 places are free before the first program.

**Time, measured** in the emulator on a hosted runner, not on the laptop: at 1280x716 drawing the space of the boot takes 16 ms (0.16 million
pixels blended) and copying it whole 46 ms. So it is drawn whole each time, and not only what changed.
After each drawing the shell tells the console, which copies it at once.

**Threads.** The shell's two come out of the kernel's 64: the shares, with what is kept for a restart, go from 58 to 60 in `full-desk` and from
61 to 63 in `full-desk-usb`. **The USB desktop then has one thread left**, until the kernel's limit goes up
(`docs/plan-more-programs.md`).

## 9f. Stage 7: the space, to act in

Approved by the owner in the emulator on 2027-01-02, with a condition: **every act that changes something asks first, on the text face, with the
real names, and only a typed `yes` does it.** Acting in the space gives no program a right that the same typed command would not, and goes
around none of the shell's checks. This replaces the confirming Enter in the line (2.6).

**One way for all acts.** An act is a command of the shell's, chosen with keys in the space instead of typed:

1. A key in the space names an act on what the person is at. The shell's drawing thread writes it down, as the command's parts and not as text,
   and tells the console (a request between our two programs, which only the shell's own capability, badge 0, may make).
2. The console shows the text face and ends the shell's waiting read with an empty line. It does so only if the shell is reading, nothing is typed
   on the line, no program has the terminal and no question about a device is there. Otherwise nothing happens, and the line says "busy".
3. The shell's first thread, at its prompt, takes what was written down, writes the command as it would be typed, and runs the same function that
   the typed one runs. An empty line answers every question with "no", so one that comes at a wrong moment does nothing. **What was written down
   is for that one prompt**: if the console says "busy", or the prompt gets anything else first, it is thrown away at once, so that an Enter
   pressed later never brings up a question nobody expects any more.
4. The command says what it will do and asks, through the one function that asks (`ask`): it forgets all that was typed before the question, so
   neither a held key nor the key of the space answers it.
5. The person stays on the text face with the answer. Ctrl-] leads back.

The space itself never changes anything, and has no question in it.

**Parts, in this order.** Each is a PR of its own with a boot in the daily run.

| Part | In the space | The command | What it changes | What is new |
|---|---|---|---|---|
| A. Peel (R7, R8) | `u` on a pane | `undo N` | Puts back what run N changed, as a run of its own, which can be undone. The words "undo, not a trial" stand before the question | The way above |
| B. Names | Right on a slab goes into its names, Up and Down along them | none | Nothing | The place in a slab; needed by C and D |
| C. Versions (R16) | `v` on a file: its versions on the text face; `r`: bring one back | `versions F`; `restore F N` | `restore` makes the old content the newest version; the one before it stays a version | `restore` asks when it comes from the space; typed it does not, as today |
| D. Hand-over at a start (R10) | `g` on a folder or file takes it up, then a program of the list, then "read" or "change" | `run --read F P` or `run --write F P` | Starts P with that one thing; its run can be undone | The list of programs; the question "start it?" with the true path, the program's path and "read" or "change". A program that already runs is given nothing (D7) |
| E. Cut (R11) | `x` on a program | `cut N`, which can be typed too | The program loses **all** files and folders of the pool that it holds, at once; its run is closed and its pane appears. What it has read or copied stays with it | The command: `SYNC`, then `UNDERIVE`, as at a program's end |
| F. Kept hand-overs (R12) | Chips below the slabs; Enter on one | `run P`, the plain start a kept policy is for | Starts P with what was allowed it; refused as today if the file is another one | The chips, read from the kept list; the question before the start |
| G. Copy and paste | Alt-C copies the path the person is at | none | Only the copied text. Alt-C and Alt-V exist for the text face and the windows since stage 3 | The path, as it would be typed |

**Different from the rules in 1.1, and why.** R11 cuts one thread. A program's things are one grant at the file service, which can be taken away
only as a whole, so E cuts all of them and the question lists each. Cutting one alone would change the file service, and is not proposed here.
R10's dropping on a running program stays out.

**Cut, in detail.** `cut N` asks when it is typed too. The list of the program's things is read when the command runs, shown with the question, and
read again after the `yes`: if it grew in between, the new list is shown and asked about, and nothing unseen is cut. A program cannot hold up its
own cut: the requests are the shell's own and have a deadline. If the `SYNC` before the `UNDERIVE` fails or does not come back in time, the answer
says what was cut and what was not, and whether the run has a pane.

**Names.** A command line has no way to write some names (one with both a blank and a quote in it, say). Since the parts of an act are not read
from text, they would reach the right file all the same; but the person could not check the written line by typing it. Such a name is refused in the
space, with the reason. In what is written, a name is escaped as everywhere.

**What can have changed between the key and the yes.** The act names a run by its number, a program by its number, and a file by its path. Runs'
and programs' numbers are not used again until the next start, so a wrong one is refused. A path is looked up anew by the command, before the
question, as if typed: if another file lies there by then, the question is about that one.

**Needs no** change of the kernel's ABI, of a kernel limit or of the disk's format. The boots drive each act with keys alone, answer once with `no`
and once with `yes`, and look at the files after each; they hold the act's key down through the question, and press it while a command works.

## 10. Questions for the owner

**Answered: the owner accepted the recommended answer to all five on 2027-01-01**, and approved building stages 0 and
1 in the emulator. Later the same day the owner approved stages 2 and 3, in the emulator; no later stage is
approved. With them: Ctrl-] for the space, Ctrl-\\ for the text console; the
shell runs the space; undo as today; the first desktop is kernel A without USB and network; flat look.

1. **The two keys.** The Nacre key goes to the space; the text key always ends at the text prompt. (a) Ctrl-] for the
   space, with its meaning of today kept on the text face and the serial port, and Ctrl-\\ for text: programs then no
   longer receive Ctrl-\\. (b) Ctrl-] alone: once for the space, twice quickly for text; programs lose nothing.
   (c) Keys of their own, such as the menu key and one function key, which do nothing today. **Recommended: (a).**
   Two keys with two meanings are harder to press by mistake than one pressed twice, and the text key must be the
   one a person finds when everything else looks wrong. (c) is better once there is a real keyboard map.

2. **Who draws the space and places the windows.** (a) The shell: it already holds the rights and the records, and
   no new program comes to hold them; it grows a loop over events and a second thread. (b) A new program that asks
   the shell for everything: the shell stays simpler, and one more program learns the names of the person's files
   and stands between the person's keys and their rights. **Recommended: (a)**, with the drawing and the window
   table in modules of their own, tested on the host.

3. **How much undo the space shows at first.** (a) What `undo` does today: whole runs, after they end, the last
   eight, until the next start. (b) Wait with the space until a pane can fill while a program works and single files
   can be put back (D8). **Recommended: (a).** It is the honest picture of what exists, and the mockup's other
   movements can be added to it without changing it.

4. **The first desktop kernel.** (a) Kernel A: no USB, no network, eight programs, no kernel change; the laptop's own
   keyboard, and its pointer after D12; `full` stays as it is. (b) Kernel B first: a USB mouse at once, and two
   programs until the constants of D13 are changed, then five. (c) Raise the kernel's tables now (D1, D2), against
   the earlier decision. **Recommended: (a).** It shows what the desktop is with the least change, and the tables are
   the limits plan's to lift.

5. **The laptop will show flat mode, for good as far as this design sees.** Is that acceptable as the look of Nacre
   on its own machine, with the tilted view kept as a thing only a later graphics driver could give? (a) Yes: build
   the flat space and make it as good as it can be. (b) No: first find out what a graphics driver for the laptop
   would cost, before anything is drawn. **Recommended: (a).** Every rule in section 1 holds in flat mode, stage 0
   costs an hour and tells us how smooth it can be, and (b) is a project several times the size of this one.

## 11. What I did not check

- What the root task does when the shell ends (2.7, 8a.3).
- The facts marked "the reviewer's reading" I took from the review and did not all read myself: the console's
  `gate`, the shell's revocation after Ctrl-], the shell's file sessions, that nothing restarts the console.
- Which long commands of the shell stop at a key, and their longest step (1.3).
- Whether the console has a notification to the root task, and how many places of its table are free (2.7, 6.1).
- Whether the shell can set a smaller share for one program with `LIMITS` as it is (6.2).
- How `usbroot` restarts its children (2.7).
- Every rate in 3.2. None is measured. Stage 0 exists for that.
- The laptop's screen size, and what its pointer is (3.2, 4.2).
- Whether `rust-std`'s port has what `nacre-window` needs (5.3).
- The licence terms of any particular font (5.1).
- How long the pull-request checks take today (section 9).
- That Nacre has no sound, and that its disk is not encrypted: I found neither in what I read, and did not search
  for them (8a).
- The thread counts of 6.1 and 6.2 rest on `docs/design-program-limits.md`, which calls its own numbers estimates.
- `docs/domains.md`, `docs/iommu.md`, `docs/design-volumes.md` and `docs/design-wasm-programs.md` were read in part,
  for the points cited.

## 12. Read

The third mockup and its notes (not in the repository). `README.md`, `ARCHITECTURE.md` section 11,
`docs/terminal.md`, `docs/design-console-stream.md`, `docs/ipc.md` (4.3, 4.8 to 4.10, 4.15, 4.16), `docs/devices.md`,
`docs/design-run-undo.md`, `docs/design-policy-file.md`, `docs/design-program-limits.md`, `docs/limits.md` (5, 6, 8),
`docs/design-limits-next.md`, `docs/design-one-kernel.md` (1, 10.4), `docs/design-usb.md` (parts),
`docs/design-restart.md` (1), `docs/design-shared-groups.md` (7.1), `docs/design-shared-libraries.md` (1),
`docs/realtime.md` (7, 7a), `docs/hardware.md`, `docs/filesystem-service.md` (3, 9, 11), `docs/third-party.md`. Code:
`user/src/bin/console.rs`, `console/src/keyboard.rs`, `console/src/shell.rs`, `user/src/bin/usbkbd.rs`,
`user/src/bin/root.rs` (the console's start, the shares), `user/src/bin/shell.rs` (its limits),
`kernel/src/arch/x86_64/screen.rs`, `kernel/src/arch/x86_64/devices.rs` (the interrupt list),
`kernel/src/arch/x86_64/paging.rs` (the screen's mapping), `user/src/files.rs` (a session's deadline),
`console/src/protocol.rs` and `user/src/terminal.rs` (the badges),
`abi/src/lib.rs`, `core/src/scheduler.rs` (the two constants), `files/src/proto.rs`, `user/src/simd.rs`.
