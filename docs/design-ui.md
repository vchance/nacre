# A screen for Nacre: the space, its panes, and the window system under them

Status: **a design, for the owner to read. Nothing is built and nothing here is approved.** Written 2027-01-01 against
`c6ebbcf2` (`master`). Claims about the code cite file and line at that commit. No code was compiled or run for this
text. Marks: **[R]** read in a file named here; **[M]** measured, in a document named here; **[G]** a guess or an
estimate, with what it rests on; **(not checked)** where I did not look.

The owner's words: "I would like something really cool and unique either by looks or usability like 3d or something",
then "more uniqueness and real utility", and for the third mockup: yes.

## Summary, on one page

**What the person gets.** One screen with two faces. **Work** shows programs' windows, flat. **The space** shows the
person's folders as slabs, each run of a program as a pane of glass lying on the folder it changed, and each thing a
program holds as a thread. One key, the Nacre key, goes from Work to the space; no program can see that key, draw in
the space, or draw over it. Lifting a pane shows the folder as it was before that run. Peeling a pane undoes the run.
Dropping a folder on a program is the permission; cutting the thread takes it back.

**What it is built from.** Almost all of it exists in the text shell today: `run --read/--write`, `access`,
`changes`, `undo`, `versions`, `restore`, `keep`, `policy allow` (`console/src/shell.rs:33-76`). The space is a
picture of those commands, not a second system. The shell stays the one program that gives rights.

**Three programs carry it.** The `console` keeps the screen and the keyboard, as today, and **lends** both to a new
program, `desk`, which puts windows together. The shell draws the space as its own window. The console can take the
screen back at any moment, and does so by itself when `desk` stops answering, so **the text console is always one key
away**, with the same shell behind it.

**Pixels.** The firmware's picture, drawn by the processor. No graphics driver is needed for anything that carries
meaning. The laptop will show the mockup's **flat mode**: panes as offset sheets with real transparency, movement of
one pane at a time, no tilted scene, no blur. The tilted 3D view of the mockup is **not feasible on the laptop** in
any stage planned here: its graphics chips have no driver, and one of them cannot be handed to a program at all
(`docs/design-shared-groups.md:527`). We have **no measurement** of how fast our screen can be written
(`docs/realtime.md:263`); stage 0 takes it.

**What does not fit today.** The kernel has 16 domains and 64 threads (`core/src/scheduler.rs:100`, `:109`). The
all-in-one kernel uses 13 domains before any program (`docs/design-program-limits.md:95-113`). A desktop with eight
programs, network and USB needs about 26 domains and about 90 thread places. **A desktop kernel without network and
USB storage fits five to nine programs with no kernel change.** Whether to raise the tables is the owner's decision
(section 6.3, D1 and D2); nothing here assumes it.

**Not in the mockup's way, honestly.** Handing something to a program that already runs, a pane that fills while the
program works, and putting back one file of a run are **not built** and are left out of `undo` on purpose
(`docs/design-run-undo.md:193-198`, `docs/filesystem-service.md:758`). The first stages give: hand-over at the start,
a pane when the run has ended, and undo of the whole run.

**Changes asked of the owner.** No kernel ABI change and no disk-format change is needed for stages 0 to 7. Every
change of a limit, a format or a rule is listed once in section 6.3, with an alternative that does without it.

**Order.** Nine small stages (section 9). Stage 0 is two numbers read from the laptop. Stage 1 is one static picture
and the key that takes the screen back: small, and it proves the one rule everything else rests on. The first stage a
person would use daily is stage 3, text programs side by side in windows.

**Five questions** are at the end (section 10).

## 1. What the person gets

### 1.1 The rules

These are the third mockup's behaviour, written as rules. "Needs" names the mechanism; section 2 and 3 describe each.

| # | Rule | Needs | Exists? |
|---|---|---|---|
| R1 | **Two faces.** Work: programs' windows. The space: folders, panes, threads, and programs as small live pictures | `desk`; the shell's window | New |
| R2 | **The Nacre key** goes to the space from anywhere. No program receives it. In the space nothing a program drew is shown except its small picture, greyed and labelled | The console takes the key before anything else sees it | The key exists for text: Ctrl-] (`docs/terminal.md:217-229`) **[R]** |
| R3 | **Nacre asks only in the space.** "Start it?", "undo this?" are never shown in Work. A question seen in Work is a program's | R2 | The questions exist as text (`docs/design-policy-file.md:38-44`, `docs/design-run-undo.md:119`) **[R]** |
| R4 | **A slab** is a folder the person has handed to something at least once since the start, as it is now | `files` listing | Exists |
| R5 | **A pane** is one run that was handed something to change. It lies on the folder, clear except over the names it changed | The shell's run records | Exists for the last eight runs, after the run ended (`docs/design-run-undo.md:64-68`) **[R]** |
| R6 | **Lift** a pane: it and every later pane rise; under it the folder is shown as it was before that run | Opening a folder at an earlier commit (`fs/src/ops.rs:1078`); the run's commit `b` | Exists **[R]** |
| R7 | **Peel** a pane: the run is undone, after Nacre has shown what it will do and the person said yes | `undo` | Exists (`console/src/shell.rs:44`) **[R]** |
| R8 | **Undo is not a trial.** The pane says so where it is peeled. What a program sent or copied elsewhere stays | Words | Exists in `help` (`docs/design-run-undo.md:171-175`) **[R]** |
| R9 | **A thread** joins a program to what it holds: thin for read, thick for change | `access` (`console/src/shell.rs:47`) | Exists **[R]** |
| R10 | **Hand-over**: drop a folder or file on a program, on "read" or "change". That is the whole permission | What `run --read/--write` does (`shell.rs:65-66`) | Exists **at a program's start** **[R]** |
| R11 | **Cut a thread**: the program loses the thing at once | `UNDERIVE` (`files/src/service.rs:1556`) | In the service; the shell calls it only when a program ended (`docs/design-run-undo.md:64-65`). A command to do it sooner is small |
| R12 | **A kept hand-over** is a chip; pressing it runs that program with those things, and is refused if the program file changed | `policy allow` (`shell.rs:76`) | Exists **[R]** |
| R13 | **Flat mode** shows the same stack as offset sheets, with no movement that is not needed | Section 3 | It is the only mode on the firmware's picture |
| R14 | **Everything works from the keyboard alone** | Section 4.4 | Nacre has no pointer driver at all today |
| R15 | **The text console is one key away**, and comes by itself when the screen program fails | Section 2.7 | The console exists; lending the screen is new |
| R16 | **Versions** of one file are the shell's `versions` and `restore`, shown in the space on the file's row | `console/src/shell.rs:33-34` | Exists **[R]** |
| R17 | **The hour is said only when known.** Panes are ordered by checkpoint number; a doubtful hour is shown as such | `docs/design-time.md` section 2 | The states exist; whether `versions` marks them **(not checked)** |

### 1.2 What of the mockup is not feasible, or only later

| In the mockup | On the hardware at hand | When |
|---|---|---|
| The scene tilted in perspective, panes rising towards the eye | Not on the firmware's picture at the screen's full size (section 3.3). Flat mode instead | Only with a graphics driver, and none is planned for the laptop (3.5) |
| The moving shell background | A still picture, made once at start | With a graphics driver |
| Soft shadows under every slab | Drawn once into the still background; a moving pane has a plain edge | Stage 8 tries a cheap shadow |
| A pane that fills while the program works | Not available: the run record is made when the run has ended (`docs/design-run-undo.md:64-65`), and "a run still going" is left out (`:198`) | Needs D8 |
| "Put back" for one file of a run | Not available: "picking single changes out of a run" is left out (`docs/design-run-undo.md:197`). `restore <file>` does it for one file by hand | Needs D8 |
| Dropping a folder on a program that already runs | Not available: passing a grant to a running program is not built (`docs/filesystem-service.md:758-763`) | Needs D7 |
| More than eight panes | The shell remembers eight runs, until the next start (`docs/design-run-undo.md:67`, `:195-196`) | Remembering over a restart is left out there |
| A touchpad | Unknown hardware (section 4.2). The keyboard first, then the built-in pointer if it is a PS/2 one, then a USB mouse | Stages 4 and 5 |
| Smooth text in two families | One bitmap font, Spleen, in whole multiples of its size (`docs/terminal.md:544-549`) | Stage 8 (D6) |

### 1.3 The text console always remains

- The console program is not replaced. It keeps the keyboard, the serial port and the screen's memory, and lends the
  screen (section 2.2).
- **One key** returns the whole screen to text, from any state. It is taken by the console before `desk` sees it
  (proposed: Ctrl-\\, question 1).
- The console takes the screen back **by itself** when `desk` has not said it is alive for two seconds, when `desk`
  ends, or when `desk` was restarted too often (2.7).
- The serial port carries the text console throughout, as now, whatever the screen shows.
- A kernel crash takes the whole screen, white on red, as now (`kernel/src/arch/x86_64/screen.rs:242`,
  `docs/terminal.md:477-480`) **[R]**.
- The shell behind the text console is the same shell that draws the space. Every command works there: `list`, `end`,
  `access`, `undo`. So a person is never left with a screen they cannot act on.

## 2. The window system

### 2.1 Programs and their rights

| Program | New? | Holds | Cannot |
|---|---|---|---|
| `console` | exists (`user/src/bin/console.rs`) | The screen's memory, the keyboard, the serial port, as now; new: the built-in pointer (4.2) | Read files, reach the network |
| `desk` | **new** | The screen **lent** by the console; an input stream from the console; one endpoint that window programs call; for each window, that program's picture, read-only | Read files, reach the network or a device, start programs, give rights. It never holds a capability to the file service |
| `shell` | exists; grows a window | What it holds today: the files with history, the console, the programs it started. New: a window from `desk` marked as Nacre's own | Draw outside its window |
| `term` | **new** | One window for each text program shown; it serves each the console's protocol | Read files; see keys unless one of its windows has the focus |
| `usbmouse` | **new**, stage 5 | One pipe session to `xhci`, one capability that may send pointer reports to the console | Anything else (as `usbkbd`, `user/src/bin/usbkbd.rs:6-9`) |
| a program with a window | | What it was handed, and one capability to `desk` badged as its window | See below, 2.5 |

`desk` is trusted **for what is shown and for which window gets the keys**, and for nothing else. A fault in it can
show a wrong picture or send a key to the wrong window. It cannot read a file, and it cannot give a right: every
hand-over is done by the shell, which shows it in its own window.

The shell is already trusted with the person's rights. Making the space its window adds no new holder of rights.
That is why the space is not a program of its own (question 2).

### 2.2 Who owns the screen

The root task gives the console the screen's memory and its size today (`user/src/bin/root.rs:1204-1213`), and the
console maps it write-combining and only writes it (`user/src/bin/console.rs:236-292`) **[R]**.

**New: lending.** The console derives a capability to that memory and gives it to `desk`, as the shell lends the
console to a program (`docs/terminal.md:209-213`). To take the screen back it revokes the derived capability.
Revoking device memory unmaps it everywhere, with the other cores told (`docs/devices.md:20-23`) **[R]**. Then it
draws its text again from the cells it keeps.

- `desk` must expect its mapping to vanish. It draws through a guarded copy, as a service reads a client's ring
  (`docs/ipc.md:620-627`), and asks the console for the screen again when told it may.
- Whether a second program's mapping of that memory is write-combining too **(not checked)**: the kernel sets it for
  "the screen's whole pages" (`docs/terminal.md:483-485`). If it is not, drawing is many times slower, and the kernel's
  mapping rule is what would change (D4b).
- **The kernel's strip stays.** The kernel keeps five lines at the bottom for its own messages
  (`docs/terminal.md:473-477`) and gives the console only the part above (`abi/src/lib.rs:1645-1648`). `desk` gets the
  same part. So a desktop has five lines of kernel text under it. Changing that is a kernel change (D4a); this design
  does not need it.

### 2.3 How a program gets a window

The pattern is the console's stream (`docs/design-console-stream.md:20-32`): the program allocates memory from its own
budget and hands a capability to it over a capability it was lent. No kernel change and no new right.

1. **At its start** the program is given one capability to `desk`'s endpoint, with `GRANT`, badged with its window's
   number. Who starts it decides: `run --window`, or a policy's `window` line (2.6). A program without it has no way to
   ask for a window.
2. **`open`**: the program allocates two memory objects and sends both.
   - *The picture*: width by height pixels of four bytes, rows one after another. `desk` gets it **read-only**.
   - *The events*: one page of header and a ring of 64-byte records. `desk` writes it; the program reads it.

   `desk` checks the sizes against the objects, maps both with an unmap notice, and answers with the place and size it
   gave the window. A message carries four words and four capabilities (`abi/src/lib.rs:27`, `docs/ipc.md:207-218`,
   `:449-450`), which is enough: sizes go in the words, everything longer in the events page.
3. **`show (x, y, width, height)`**: the program says which part of its picture changed. **`desk` answers when that
   part is on the screen**, or at the next frame if it is hidden. So a program can show at most one change a frame, and
   a program that draws without end waits instead of making `desk` work.
4. **Damage.** `desk` keeps, for the whole screen, the rectangles that changed since the last frame, and draws only
   those. It keeps **no copy** of a window's picture: when a window is uncovered it reads the program's memory again. A
   program that is half way through drawing may then show a half-drawn picture **of itself**, and of nothing else. The
   drawing library draws into a second buffer of the program's own and copies whole rows, so this is rare; the cost is
   the program's.
5. **Frames.** There is no signal from the firmware's picture when the display begins a new frame, so `desk` paces
   itself with the clock: one frame every 16.7 ms while something changes, none while nothing does. The console paces
   its text the same way (`docs/terminal.md:517-521`). Tearing across a rectangle that is being copied is possible and
   is accepted.
6. **Resize.** `desk` writes an event with the new size. The program allocates a picture of that size and sends
   `open` again; the old one is unmapped. Until it does, its old picture is shown at its old size, cut or padded. The
   most a picture can be is the screen.
7. **`close`**, or the program ends: section 2.7.

`desk` runs with a CPU budget and period of its own (`docs/realtime.md:311-330`, built): for example 6 ms in each
16.7 ms on one core. A program that spins cannot then keep the screen from being drawn. The numbers come from stage 0.

### 2.4 Input and focus

```
keyboard ─▶ console ──(Nacre key, text key, scroll-back: kept)──▶ desk ──▶ the window with the focus
pointer  ─▶ console ─────────────────────────────────────────────▶ desk ──▶ the window under the pointer
```

- **The console reads every key first**, as now: the built-in keyboard itself (`docs/terminal.md:565-576`), a USB
  keyboard through `usbkbd`, which holds only the capability that may send keys (`user/src/bin/usbkbd.rs:6-9`).
  It keeps the Nacre key and the text key and passes the rest to `desk` as press and release codes.
- **One window has the focus.** Keys go to it and to no other. `desk` itself keeps a few chords: next window, close,
  move, resize, copy, paste (4.4). A program cannot ask for a key that is not given to it, and cannot ask which window
  has the focus.
- **The pointer's place is told only to the window under it**, in that window's own coordinates, and only while it is
  inside or a button that went down inside is still held. No program learns where the pointer is otherwise.
- **Focus follows a press** of a pointer button, or the next-window chord. A program cannot take the focus. A new
  window gets it only if the person started that program from the space in the last moment; otherwise it opens behind.
- Events are written into the window's events ring and its program is signalled. A full ring drops pointer moves
  first, never a key release.
- The US layout only, as now (`docs/terminal.md:569`). Events carry the key's code and the character the layout gives.

### 2.5 What a program with a window cannot do

| It cannot | Because |
|---|---|
| Read another window's picture, or the screen | `desk` holds the pictures read-only and gives no pixels to anyone. There is no call that answers pixels. A screenshot is the shell's (7.4) |
| See keys meant for another window, or the Nacre key | 2.4. The console takes the Nacre key before `desk` (`docs/terminal.md:217-229` is the rule for text today) |
| Learn where the pointer is outside its window | 2.4 |
| Draw outside its window | `desk` copies only from the program's picture into the window's rectangle |
| Draw the frame | The frame, the name on it and the tabs of what the program holds are drawn by `desk` from what the **shell** told it. The name is the one the shell lists the program by. A program may set a second line of text **inside** its own picture |
| Cover the whole screen | A window never covers the top line, which `desk` draws: the name of the program with the focus, and the clock's state. "Full size" is the screen less that line and the kernel's strip |
| Show a question that looks like Nacre's **and pass the check** | R3: Nacre asks only in the space. In Work a program can paint anything inside its window, also a copy of a frame. The person's check is the Nacre key: in the space no program's drawing is shown except as a small grey picture. This has to be taught once, at first start |
| Move, raise or hide a window, its own or another's | Only `desk`, by the person's chord or pointer |
| Read or set what was copied | 2.6: only by the person's copy and paste chords |
| Keep `desk` busy | 2.3, point 3: one `show` a frame; and `desk`'s own CPU budget |

### 2.6 Hand-over by the person's gesture

**A file or folder.** In the space the person drops a folder on a program, on "read" or "change"; from the keyboard:
Enter on the folder, then on the program's half (4.4). The shell then does exactly what the typed line would do:
`run --read PATH /program` or `run --write PATH /program`, through the one path to a start that exists
(`docs/design-policy-file.md:127-131`). The gesture is inside the shell's own window, so no other program can make
it or see it. Nothing is asked: the drop is the answer. A policy file is different: it was written by somebody else,
so its question stays (R3).

- **At the start only, at first.** A program that already runs keeps what it was started with. Dropping something
  on it offers "start it again with this too". Handing to a running program needs D7.
- **Cutting a thread** ends the grant (R11). For a program that was handed one thing this is close to `end`; the
  difference is that its window stays with what it last drew, and the shell says what it lost.

**Text (copy and paste).** There is no clipboard that programs can read.

1. The person presses the copy chord. `desk` writes a "copy asked" event to the window with the focus.
2. That program may answer with up to 64 KiB of text in a page it shares with `desk`. `desk` copies it out.
3. The person presses the paste chord in some window. `desk` writes the text into a page of that window and sends
   "pasted".

A program never learns that something was copied elsewhere, and cannot paste by itself. What was copied is in
`desk`'s memory and is shown, shortened, in the top line while it is held; it is dropped at the text key, at a
restart of `desk`, and after ten minutes.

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
| A program with a window | Its window goes; the shell says how it ended, as now | Its budget is destroyed; its picture is unmapped from `desk`, which is told by the unmap notice (`docs/ipc.md:620-627`, `:642`) and removes the window. If it was handed something to change, its pane appears now |
| `desk` hangs (no word for 2 s) | Text: `the screen program does not answer`, and the shell's prompt | The console revokes the screen and draws its text (2.2). The supervisor ends `desk`, destroys its budget and starts a new one, as for a driver (`docs/design-restart.md:17-24`). After the restart the console says so and the text key goes back |
| `desk` ends or faults | The same | The same. Programs get `GONE` on their next call; the library opens the window again through the same endpoint, which the supervisor keeps open (`docs/design-restart.md:25-29`), with the **same picture**, so a window comes back with what it showed |
| `desk` restarts 5 times in 10 minutes | Text, and it stays text | The rule of `docs/design-restart.md:59-60`. Programs keep running without windows; `list`, `end`, `undo` work |
| `term` | The text windows go; their programs get the console's answer for a lost console | Restarted by the supervisor. Whether the programs can be given the new one **is not designed here**: at first they are ended, and the shell says so |
| The shell | Work stays; the space is empty | What the root task does when the shell ends **(not checked)**. The run records are in the shell's memory (`docs/design-run-undo.md:67`), so the panes are lost; the files are not. To be decided in stage 6 |
| The console | The kernel's strip and the serial port | What the root task does when the console ends **(not checked)**. It should be restarted like a driver, since the root task can make its capabilities again; that is stage 1's question to answer by reading, not by guessing |
| `usbmouse`, `xhci` | The pointer stops; the keyboard works | Meant to be restarted by `usbroot`, which starts them; how it restarts its children today **(not checked)** |
| A graphics driver, later | Text on the serial port; the screen may be black | 3.5: with a driver that sets its own mode the firmware's picture is gone, so the fallback is a restart of the driver. On the laptop there is no such driver |

A restart of `desk` loses: the order and places of windows (unless the shell told `desk` and tells it again; it
does, for the windows it started), and what was copied.

## 3. Pixels

### 3.1 What there is

- On x86-64 the kernel and the console draw text into the picture the firmware left; on Arm there is only a serial
  port (`ARCHITECTURE.md:202`) **[R]**. So **this design is x86-64 only** until stage 9.
- The picture is 32 bits a pixel; its size and the pixels in a line come from the firmware; the mode is never
  changed (`docs/hardware.md`, "The screen is only the mode the firmware set") **[R]**. One object of device memory
  covers at most 64 MiB, which holds 5120 by 2880 pixels (`abi/src/lib.rs:1362-1365`) **[R]**.
- The console writes it 64 bits at a time, in rising order, and never reads it (`docs/terminal.md:513-517`) **[R]**.
- **Programs are built without floating point or vector registers**: "the programs are built soft-float, so the
  compiler never touches xmm registers" (`user/src/simd.rs:1-5`) **[R]**. So every pixel is made with whole-number
  arithmetic, one at a time. Changing that is a build decision with a cost at every switch between programs; it is
  not proposed here.

### 3.2 The cost, worked out

**What is measured: nothing on a real screen.** The one figure in the repository is 13 to 27 ms for a picture of the
kernel's five lines, on a runner, emulated, "which does not show a real screen's cost; not yet measured on a machine"
(`docs/realtime.md:263`) **[M]**. The console already times its pictures of half a screen or more
(`user/src/bin/console.rs:296-303`) and `stats` prints them (`docs/terminal.md:528-530`). **Stage 0 is to read those
numbers on the laptop.** The laptop's resolution is not written down anywhere in the repository either.

Sizes, which are arithmetic:

| Screen | Bytes a frame | At 60 frames a second, every pixel |
|---|---|---|
| 1920 by 1080 | 7.9 MiB | 475 MiB/s |
| 2560 by 1600 | 15.6 MiB | 937 MiB/s |
| 3840 by 2160 | 31.6 MiB | 1.9 GiB/s |
| 3840 by 2400 | 35.2 MiB | 2.1 GiB/s |

Rates, all **[G]**, from general knowledge of such processors and not from any run of ours:

| Work | Assumed rate, one core, no vector code | A frame of 1920 by 1080 | Of 3840 by 2400 |
|---|---|---|---|
| Copy rows from memory to the screen | 1 GiB/s (0.5 to 3) | 8 ms | 35 ms |
| Copy rows within memory | 2 GiB/s | 4 ms | 18 ms |
| Blend one picture over another with transparency | 150 million pixels/s | 14 ms | 61 ms |
| Scale a picture down by a whole number | 200 million pixels/s read | 10 ms | 46 ms |
| Map a picture onto a tilted rectangle | 40 million pixels/s | 52 ms | 230 ms |
| Blur (three passes of a box) | 50 million pixels/s | 41 ms | 184 ms |

So **no frame may touch every pixel**. The design rests on damage: draw what changed, and keep what changes small.

| What changes | Pixels touched (1920 by 1080) | Time **[G]** | Frames a second |
|---|---|---|---|
| A key typed in a window: one line of text | 0.02 million | under 1 ms | 60 |
| A window of 800 by 600 that draws all of itself | 0.5 million | 2 ms to copy | 60 |
| A window of 800 by 600 dragged: itself and what it uncovers | 1 million | 4 ms | 60 |
| One pane of 320 by 270 lifting, with transparency, over its slab | 0.2 million, blended | 2 ms | 60 |
| Going from Work to the space: everything once | 2 million, some blended | 15 to 25 ms | one frame, a cut and no slide |
| The same on 3840 by 2400 | 9 million | 70 to 110 ms | a visible step, once |

On a 3840-wide screen everything is drawn at twice the size, as the console does its font
(`docs/terminal.md:546-548`), so a window has four times the pixels. That is where the budget is tightest, and stage 0
decides whether such a screen gets 60 or 30 frames a second for moving things.

**Memory.**

| What | Size | Who pays |
|---|---|---|
| `desk`'s own picture of the screen, which it copies from | one frame: 8 to 35 MiB | `desk` |
| The still background | one frame, or a small tile repeated: 0.1 to 35 MiB | `desk` |
| A window's picture | width by height by 4: 800 by 600 is 1.8 MiB, the whole of 1920 by 1080 is 7.9 MiB | the program, from `--mem` |
| The drawing library's second buffer, where used | the same again | the program |
| A text window: its cells and 480 KiB of scroll-back, as the console (`docs/terminal.md:538-540`) | 0.5 MiB and its picture | `term` |
| Small pictures of windows in the space | a sixteenth of each window | `desk` |

A program started by the shell has 2 MiB unless `--mem` says more, and the shell has 64 MiB for all of them on a
machine of 1 GiB or more, 56 MiB at most for one (`docs/filesystem-service.md:700-702`) **[R]**. Eight programs with
windows of 800 by 600 need about 8 × (2 + 1.8 + 1.8) = 45 MiB: it fits, just. Larger windows do not (D9).

### 3.3 Which effects fit without a graphics driver

| Effect in the mockup | Verdict on the firmware's picture | Fallback, which is what is built |
|---|---|---|
| Transparent panes over a slab | **Fits**: small areas, blended once when they change | — |
| A pane lifting and fading | **Fits** at 60 a second at 1920 wide; one pane at a time | Two steps instead of a glide |
| Peeling by dragging the tab | **Fits**: the pane follows the pointer | From the keyboard: it fades in place |
| Threads that curve | **Fits**: thin lines, drawn once | Straight lines |
| Threads that move while a program works | **Fits** if only the dots are redrawn | A still mark on the thread |
| The pearl edge with its colours | **Fits**: a strip of a made picture | One colour |
| The tilted scene | **Does not fit** at screen size: 50 to 230 ms a frame | **Flat mode**: each pane offset a few pixels up and left of the one under it. The stack reads the same |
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

- **The back end today** draws the list with the processor into `desk`'s own picture and copies the changed
  rectangles to the screen. Four corners that are not a rectangle are refused by this back end; the space does not
  ask for them in flat mode.
- **A later back end** is a driver program. It gets the same list over a ring, and the pictures as memory it may map
  for its device (`docs/iommu.md`; a GPU fits the driver model with nothing new in the kernel, `ARCHITECTURE.md:202-207`).
  It says what it can do: tilted corners, blur, a frame signal, a list of modes. `desk` asks for the tilt only then.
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
  owner named, as `usb-keyboard=` is (`docs/hardware.md`, the options file): `usb-mouse=PORT`. A mouse has the power of
  the person's hand, so it is not taken from any port.
- **Boot protocol first**: three bytes, buttons and two movements, with no descriptor to read. The keyboard is done
  this way and has no descriptor parser (`docs/design-usb.md:884-886`). Effort: about half of `usbkbd` (536 lines)
  and of `usb/src/hid.rs` (241 lines). The wheel is not in the boot protocol.
- **Report descriptors** after that: a small, bounded reader of the HID descriptor (HID 1.11 is among the documents
  already read, `docs/design-usb.md:1451`), taking only: buttons, X, Y, wheel, relative or absolute. It is parsing of
  bytes a device chose, so it is pure code with a fuzz target, in `usb/`, as the rest of that crate
  (`docs/design-usb.md:216`). QEMU's tablet gives absolute places and needs this; QEMU's mouse does not.
- **`xhci` serves three sessions** (`user/src/link.rs:486`): keyboard, stick, network adapter. A mouse is a fourth
  (D10).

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

**If PS/2** (stage 4): small. The console turns the second port on, takes its interrupt (one more line from the
root task), and reads packets of three bytes. Effort: less than the keyboard's 308 lines. A touchpad in this mode
behaves as a plain mouse: no two-finger scroll.

**If only I2C**: large, and not planned here. It needs a driver for the I2C controller, and the touchpad's address
and interrupt, which the firmware describes in ACPI byte code. Nacre reads ACPI tables (`docs/iommu.md:70`) and has
nothing that runs that byte code: I found no mention of one. The honest way round is a named entry in the options
file (`touchpad=...`) with the numbers read once in Windows, like the ports.

### 4.3 Gestures

- With a plain pointer: press, drag, and a second button. Nothing else is assumed.
- Two-finger scroll, and a pinch, need a touchpad read in its own mode (I2C, or a maker's PS/2 extension). They are
  extras: every action has a one-button way.
- The mockup's two drags, a tab away to peel and a folder onto a program, are one-button drags.

### 4.4 The keyboard alone

Nacre has no pointer today, so this is the first way, not the second.

| Where | Key | Does |
|---|---|---|
| anywhere | the Nacre key | to the space; again: back to Work |
| anywhere | the text key | the text console; again: back |
| Work | a chord with Tab | the next window; with Shift, the one before |
| Work | chords for close, move, resize, then arrows, Enter | as named; Esc leaves it |
| Work | copy chord, paste chord | 2.6 |
| the space | arrows | from folder to folder, pane to pane, program to program |
| the space | Enter on a pane's tab | lift it; again: drop it |
| the space | Delete on a pane's tab | peel it: Nacre shows what it will undo and asks |
| the space | Enter on a folder, then on a program's "read" or "change" | hand it over |
| the space | Delete on a thread | cut it |
| the space | Enter on a program | to Work, with that window in front |
| the space | Enter on a kept hand-over | run it |
| the space | Esc | drop what is lifted or held |

The chords are `desk`'s and no program receives them. Which keys they are is a small choice to make when stage 2 is
built; Alt does nothing in the console today (`docs/terminal.md:571-572`), so chords with Alt are free.

## 5. Text, and what programs draw with

### 5.1 Fonts

- **Today:** Spleen 8x16, ASCII, BSD-2-Clause, in the `font` crate, drawn at one, two, three or four times its size
  by the screen's width (`docs/terminal.md:544-549`, `font/LICENSE-spleen`) **[R]**. The screen shows ASCII only
  (`README.md`, limits of `full`).
- **Stages 1 to 7 use Spleen only.** Headings are the same font at twice the size. It is plain, it is ours to ship,
  and it needs nothing new.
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

`nacre-window`, on top: `open`, `show`, the events, the second buffer, reopening after a restart of `desk`.

`nacre-ui`, later: a button, a list, a line of text to type in, focus order, and the rules of section 8 built in.
Programs may do without it.

### 5.3 How each kind of program draws

| Kind | How | When |
|---|---|---|
| **A Rust program of ours** (`user`) | Links `nacre-window` and `nacre-draw` | Stage 2 |
| **A Rust std program** (`rust-std/`) | The same crates; they need only the memory and IPC calls std's port already has **(not checked in detail)** | Stage 2 or after |
| **A C program** (`posix/`; Lua runs, `docs/design-posix.md`) | A C header over the same library, linked in as one static library; later as a shared library "for all" (`docs/design-shared-libraries.md:28`) | After stage 3 |
| **A WebAssembly program** | WASI has no window interface. At first it is a text program in a text window. Later a host interface of ours in the runner, with the picture copied out of the component's memory at each `show`. It would be a Nacre-only interface | Not in these stages |
| **An existing text program** | Unchanged. `term` gives it a console: the same protocol (`console::protocol`), the same terminal code (`console/src/terminal.rs`, 543 lines, host-tested), drawn into a window. The shell lends it as it lends the real console | Stage 3 |

The shell itself can run in a text window this way, beside its drawn space. Several text windows at once is the
first thing that is useful every day.

## 6. Limits

### 6.1 The tables

Read from the code and from `docs/design-program-limits.md:95-113`, whose thread numbers are themselves estimates.

| Table | Size | Used by `full` before any program | A desktop adds |
|---|---|---|---|
| Domains | 16 (`core/src/scheduler.rs:100`) | 13: root, console, shell, disk driver, files, 3 for the network, 5 for USB | `desk`, `term`: 2. `usbmouse`: 1. Each program: 1. `fetch https://`: 1 while it runs |
| Threads | 64, of which 59 are given out (`core/src/scheduler.rs:109`, `design-program-limits.md:112`) | about 43, with 4 kept for the shell itself | `desk` 3, `term` 2, `usbmouse` 4; each program's share is 4 |
| Places in a program's table | 64 (`abi/src/lib.rs:31`) | the shell's fewest free: 33 (`docs/design-one-kernel.md`, 10.4) | `desk`: 3 a window (picture, events, the program's signal). Sixteen windows fit |
| DMA spaces | 8 (`abi/src/lib.rs:1020`) | 3 | none; a graphics driver later: 1 |
| Boot images | 24 (`abi/src/lib.rs:1655`) | 18 | `desk`, `term`, `usbmouse`: 21 |
| A message | 4 words and 4 capabilities (`abi/src/lib.rs:27`) | | enough (2.3) |
| `xhci` sessions | 3 (`user/src/link.rs:486`) | 3 | a mouse is a fourth |

### 6.2 Eight programs, counted

| Kernel | Domains before programs | Programs that fit in 16 | Threads with that many programs (shares of 4) |
|---|---|---|---|
| **A.** Built-in keyboard and pointer, disk, files, `desk`, `term`. No USB, no network | root, console, shell, driver, files, `desk`, `term`: **7** | **9** | 22 + 36 = 58 of 59: **fits, with one to spare** |
| **B.** A with USB keyboard and mouse (`usbroot`, `xhci`, `usbkbd`, `usbmouse`) | **11** | **5** | 38 + 20 = 58: fits |
| **C.** B with a stick (`usbdisk`, `usbread`) | **13** | **3** | fits |
| **D.** C with the network | **16** | **0** | does not fit |
| Eight programs with everything | 16 + 8 + the TLS helper = **25** | | about 16 + 43 + 9 + 32 = **100** |

So **kernel A or B is a real desktop for five to nine programs with no kernel change**, and everything at once is
not. The thread count in A is tight because each program is given a share of four whether it uses them or not; a
share of two for a program with a window and no threads of its own would ease it. The default share is set in kernels
with the shell, and the `LIMITS` call sets another (`docs/design-program-limits.md:91-92`); whether the shell can give
one program a smaller share with that call as it is **(not checked)**. If it cannot, that is one more small decision,
noted under D2.

### 6.3 Every change, each one the owner's to decide

None is assumed anywhere above. "Without it" is what the design does if the answer is no.

| # | Change | Kind | Why | Without it |
|---|---|---|---|---|
| D1 | More than 16 domains | Kernel limit. `docs/limits.md` plans it as stage L6 and says "domains stay at 16 until then"; raising the constant as a stopgap was declined (`docs/design-limits-next.md`, O3) | Eight programs beside network and USB | Kernels A to C of 6.2: fewer programs, or no network |
| D2 | More than 64 threads | Kernel limit; the tables are bit masks of 64 (`docs/design-limits-next.md:29`) | The same | A share of two threads for window programs, if the shell can set it (6.2); else fewer programs |
| D3 | The Nacre key and the text key: which keys | A rule of the console, no ABI | R2, R15 | Ctrl-] and Ctrl-\\, both free to the console today (`docs/terminal.md:568`) |
| D4a | The kernel's strip of five lines given up to `desk` | Kernel: what the boot information says of the screen | A whole screen for the desktop | The strip stays under the desktop. Recommended at first |
| D4b | A lent mapping of the screen is write-combining | Kernel rule, **only if stage 1 finds it is not so already** | Speed (2.2) | `desk` is given the screen by the root task and the console is lent it instead: the same two programs, the other way round; worse, because the trusted one is then the borrower |
| D5 | `[nacre] window = true` in a policy, and `run --window` | The policy's format, in Nacre's own table; no effect on watoots, which refuses the table anyway (`docs/design-policy-file.md:120-122`) | A program asks for a window in the file the person confirms | Only `run --window`, typed each time |
| D6 | A font from outside in the tree, as made pictures | Outside material; `docs/third-party.md:7-21` allows outside code for three named purposes only | Text that reads well at small sizes | Spleen only, which stages 1 to 7 use anyway |
| D7 | Passing a grant to a program that runs | The file service's protocol (designed, left out: `docs/filesystem-service.md:758-763`), and a way for a running program to be told | Dropping a folder on a running program | Hand-over at the start only; "start it again with this too" |
| D8 | Run records for a run still going, single changes, and over a restart | The shell and the file service; all three are named as left out in `docs/design-run-undo.md:193-198` | A pane that fills as the program works; "put back" for one file; panes that outlive a restart | Panes appear when a run ends, are peeled whole, and are gone after a restart. Eight at most |
| D9 | A larger pool for programs than the shell's 64 MiB, and budgets for `desk` and `term` | Constants in the root task and the shell, no ABI (`docs/filesystem-service.md:700-702`) | Windows larger than about 800 by 600 for eight programs | Small windows, or fewer programs |
| D10 | A fourth `xhci` session | A constant of a program, and its capability places (`docs/design-usb.md:302`; a table has had 64 places since ABI 4.5) | A USB mouse beside keyboard, stick and adapter | The mouse takes the stick's or the adapter's place |
| D11 | Programs built with vector registers | Build and kernel (saving them at each switch) | Two to four times faster blending **[G]** | Whole-number code, as assumed in 3.2 |

**Not needed by anything here:** a kernel ABI change, a new system call, a disk-format change, a change to how
capabilities or budgets work.

## 7. Security, looked at as an attacker would

| Attack | What stops it | What remains |
|---|---|---|
| **Faking Nacre.** A program paints a frame, a "start it?" question, or the whole space inside its window | R3 and 2.5: Nacre asks only in the space; the Nacre key shows the space, and no program can draw there or receive the key | **A person who does not press the key can be fooled in Work.** The top line, which no window covers, helps only those who look at it. This is the weakest point of the design and is not solved by drawing. It is the same weakness every desktop has; what is new is that the check exists and is one key |
| Faking the text console | The text key is the console's; `desk` never sees it | `desk` itself, if faulty, could paint a fake. It is trusted for what is shown (2.1) |
| **Reading keys** meant for others | 2.4: keys go to one window; the console gives them only to `desk`; `usbkbd` can send keys and read nothing | A program **with the focus** gets every key typed into it, as it must. A program that looks like another's password field gets what is typed into it: see the first row |
| A keyboard that is not one (a stick that types) | Only a port the owner named is a keyboard (`docs/design-usb.md:405`); the same for a mouse | The named port itself |
| Injecting keys or pointer moves into another program | No program can send events; only the console can, to `desk` | — |
| **Clipboard**: reading what was copied, or planting text | 2.6: copy and paste happen only at the person's chords | A program can answer a copy with other text than was selected; a person pasting into a shell should see what they paste before it runs. `term` shows pasted text as typed but does not press Enter, whatever it holds |
| **Screenshots**: reading other windows | There is no call that answers pixels (2.5). A screenshot is a command of the shell, asked of `desk` by the shell's own capability, saved where the person says | `desk` can read every picture. It holds no way to send one anywhere: no files, no network (2.1) |
| Reading through a covered window | `desk` copies only what is visible of a picture; a program learns nothing of what covers it | Timing: a program can tell whether its `show` was answered at once (hidden) or at a frame. It learns "I am hidden", no more |
| **Greed**: a program draws without end | One `show` a frame (2.3); `desk` has its own CPU budget and period (`docs/realtime.md:311-330`) | — |
| Greed: many or huge windows | One window a program; a picture is paid by the program; `desk`'s places bound the windows (6.1) | Sixteen windows is the wall, whoever opens them |
| Greed: a program fills the events ring by not reading | The ring is the program's memory; a full one drops its own pointer moves | — |
| A program changes its picture's memory while `desk` reads | `desk` reads and never decides anything from pixels; sizes were fixed at `open` | Garbage in its own window |
| A program unmaps or destroys its picture while `desk` copies | Guarded copies and the unmap notice (`docs/ipc.md:620-627`) | — |
| A program that never answers a resize, or a close | `desk` shows the old picture cut; "close" from the space is the shell's `end`, which needs no answer (`README.md`: `end <n>` destroys its budget) | — |
| **DMA**: a device writes into the screen or a window | `desk` has no device. The firmware's picture is device memory mapped by programs, not a DMA window. A later graphics driver gets only the pictures it is lent, behind the IOMMU (`docs/iommu.md`) | Where there is no driven IOMMU (AMD, Arm: `README.md`, known gaps) a graphics driver would have to be trusted like the kernel. None is proposed |
| The graphics chip itself, left as the firmware set it | Nothing of ours drives it | It is firmware's, as today; not made worse |
| A faulty `desk` holds the screen | The console takes it back (2.2, 2.7) | A faulty **console** is as today |
| The space shows a wrong thread or pane | It is drawn from the shell's own records, by the shell | The limits of those records: "may have" written (`docs/design-run-undo.md:47-49`), and a cut thread does not take back what was copied |

## 8. Accessibility

- **Keyboard only** is the first way in, and complete (4.4). Every pointer action has a key, and the focus is always
  drawn: a frame of three pixels at scale one, in a colour used for nothing else.
- **Reduced motion is the default, not a setting.** Flat mode is what the laptop draws. Where a pane moves, a setting
  makes it a cut. Nothing blinks; a running program is marked by a still sign and a word.
- **Contrast.** Text on its ground is at least 7 to 1 for body text and 4.5 to 1 for large text, checked by a host
  test over the drawing library's colour table. Glass panes carry text only on their opaque patches, never on glass.
  A second colour table, black and white with one accent, is a setting.
- **Colour is never the only sign.** Read and change differ in the thread's width and in a word; a peeled pane is
  dashed and says so; "refused" is a word.
- **Text size.** The smallest text is the console's letter today: 16 pixels high at scale one, doubled from 1920
  wide (`docs/terminal.md:546-548`). A setting raises the scale by one step for everything `desk` and the shell draw,
  and is told to programs in the `open` answer. Sizes are whole multiples until stage 8.
- **Names, not pictures alone.** Every thing on the screen has a name the shell can print. The text console is the
  same system with the same words, so a person who cannot use the drawn space loses no function.
- **A screen reader is not designed here.** What it would need is there: the shell knows every folder, pane and
  thread by name. It has no speech to drive. Said so that it is not thought done.

## 9. Order of building

Each stage is useful by itself, is tested in QEMU on a GitHub runner, and leaves the text shell as it was. Effort is
**[G]**, in units of things already built here.

**How a stage is tested.** The matrix already types at a PC through QEMU's monitor and reads a screen back from a
dump (`scripts/test-matrix.py:18-20`) **[R]**. New: the dump is compared, pixel for pixel, with a picture the same
drawing code made on the host; the pointer is moved with the monitor's own commands. Emulated screens are exact, so
no tolerance is needed. Logic (damage, focus, events, the stack of panes) has host tests and fuzz targets of its own,
as `console` has; only what cannot be tested otherwise boots.

**Time of checks.** Each stage adds **at most one boot to the checks of a pull request**, of one to two minutes, and
the rest to the daily run. How long the pull-request checks take today I did not measure; the boots added by all nine
stages together are meant to stay under six minutes, and a stage that cannot keep to that moves its boot to the daily
run.

| # | Stage | The person can | Tested by | Effort | Needs from the owner |
|---|---|---|---|---|---|
| 0 | **Measure.** Nothing is built but one line: the console prints the screen's size and how long its first blanking took | Know whether 60 frames a second is real | The line exists in a boot | An hour | **One start of the laptop**, `stats` after `log`, and the numbers typed back. The pointer's entries in Device Manager (4.2) |
| 1 | **Lend the screen.** `desk` shows one still picture; the text key returns to text and back; the console takes the screen when `desk` is stopped by the test | See that Nacre can draw, and that text is always there | One dump compared; `desk` ended by the test, text seen again | As the console stream plus a supervised driver: about 1,200 lines with `nacre-draw`'s beginnings | Questions 1 and 2. D4b if it arises |
| 2 | **Windows.** `open`, `show`, damage, frames, focus by chord, the frame and top line; one test program with a window, twice | See two programs side by side | Dumps after key chords; a program ended, its window gone; a flood of `show` | About the size of the console program and crate | D5 |
| 3 | **Text windows.** `term`; any text program, and a second shell, in a window | **Use it daily**: several programs visible at once | Typing into two windows; output of one while the other has the focus | Half of stage 2: the terminal code exists | D9 if more than a few |
| 4 | **The built-in pointer**, if it is a PS/2 one: a cursor, focus by press, moving and resizing windows | Use the laptop's own pointer | The monitor's pointer commands; dumps | Less than the PS/2 keyboard | Stage 0's answer. One more start of the laptop |
| 5 | **A USB mouse**, boot protocol, on a named port | Use any mouse | QEMU's USB mouse, as the USB keyboard's boots | Half of `usbkbd` | D10 |
| 6 | **The space, to look at.** The Nacre key; slabs, panes from `changes`, threads from `access`; lift | See what every run changed, and the folder as it was | A test program changes files; dumps of the space, lifted and not | The largest: about the shell's undo work again, mostly drawing and host-tested layout | Question 3 |
| 7 | **The space, to act in.** Hand-over at a start, cut, peel with its question, kept hand-overs as chips, copy and paste | Do everything of R1 to R16 | The undo boot, driven by keys in the space instead of typed | Half of stage 6: the commands exist | — |
| 8 | **Looks.** The second font, scale steps, the second colour table, a pane that tips, still shadows | Read it comfortably | Dumps; the contrast test | Small, apart from the font tool | D6 |
| 9 | **virtio-gpu, 2D.** The back end of 3.4 behind a driver | Use it on Arm under QEMU; choose a size | The same dumps on Arm | About the virtio network driver | — |

Later, each its own decision: D7, D8, D1 and D2, report descriptors and the wheel, a WebAssembly window, an I2C
touchpad.

**The first stage is as small as it can be and still prove something:** one program, one lent capability, one key.
If lending the screen does not work as 2.2 says, everything after it changes, and it is better to learn that from
1,200 lines than from ten thousand.

## 10. Questions for the owner

1. **The two keys.** The Nacre key goes to the space; the text key returns the whole screen to the text console.
   (a) Ctrl-] for the space, as it takes the terminal back today, and Ctrl-\\ for text. (b) One key for both: once
   for the space, twice for text. (c) A key of their own, such as the menu key. **Recommended: (a).** Two keys with
   two meanings are harder to press by mistake than one key pressed twice, and both are the console's to take today.
   A better key can replace them when there is a real keyboard map.

2. **Who draws the space.** (a) The shell, as its own window: it already holds the rights and the records, and no
   new program comes to hold them. (b) A new program that asks the shell for everything: the shell stays a text
   program, and one more program learns the names of the person's files. **Recommended: (a)**, with the drawing kept
   in a module of its own, tested on the host.

3. **How much undo the space shows at first.** (a) What `undo` does today: whole runs, after they end, the last
   eight, until the next start. (b) Wait with the space until a pane can fill while a program works and single files
   can be put back (D8). **Recommended: (a).** It is the honest picture of what exists, and the mockup's other
   movements can be added to it without changing it.

4. **The first desktop kernel.** With 16 domains, everything at once does not fit (6.2). (a) A kernel of its own,
   without network and sticks, for five to nine programs; `full` stays as it is. (b) Raise the tables now (D1, D2),
   against the earlier decision. (c) Put the desktop into `full` with room for no program but the shell.
   **Recommended: (a).** It changes nothing in the kernel and shows what the desktop is; the tables are the limits
   plan's to lift.

5. **The laptop will show flat mode, for good as far as this design sees.** Is that acceptable as the look of Nacre
   on its own machine, with the tilted view kept as a thing only a later graphics driver could give? (a) Yes: build
   the flat space and make it as good as it can be. (b) No: first find out what a graphics driver for the laptop
   would cost, before anything is drawn. **Recommended: (a).** Every rule in section 1 holds in flat mode, stage 0
   costs an hour and tells us how smooth it can be, and (b) is a project several times the size of this one.

## 11. What I did not check

- What the root task does when the console or the shell ends (2.7).
- Whether a derived capability to the screen's memory is mapped write-combining in a second program (2.2).
- Every rate in 3.2. None is measured. Stage 0 exists for that.
- The laptop's screen size, and what its pointer is (3.2, 4.2).
- Whether `rust-std`'s port has what `nacre-window` needs (5.3).
- The licence terms of any particular font (5.1).
- How long the pull-request checks take today (section 9).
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
`user/src/bin/root.rs` (the console's start), `kernel/src/arch/x86_64/screen.rs`, `abi/src/lib.rs`,
`core/src/scheduler.rs` (the two constants), `files/src/proto.rs`, `user/src/simd.rs`.
