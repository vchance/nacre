# Measuring real-time response

`docs/realtime.md` section 3 asks for "bounded interrupt latency, measured on
hardware". This is the measurement: a report build that runs on a PC, reads
nothing of its drives, and saves a short text file to a USB stick. **No run on
hardware has been made yet.** A boot in QEMU checks that the report is made
whole (matrix line `x86-rt-report`); emulated cores are host threads, so its
figures say nothing and gate nothing.

## Running it

    python3 scripts/laptop-stick.py --rt-report <revision>

Copy the `EFI` folder to an ordinary FAT32 stick, make an empty file
`NACRE.RPT` at its top, and start the PC from it, on mains power. The measurement
takes a few minutes; then the look at the sticks and the save of
`docs/design-usb.md` 10.7 run, with all of its rules, and the file is
`RTREPORT.TXT` (then `RTREPORT1.TXT`, ...). The last line begins `rtsave:`. The
report's pages repeat on the screen until the power button.

The build is x86-64 only. The kernel (`rt-report`) is `usb-save` with the program `rtlat` before the look.
There is no driver for a drive in it: no NVMe, no virtio-blk, no storage manager.
`usbdisk`, which serves USB sticks, is started only after the measurement, as in
10.7; if the PC has an internal reader behind USB it is looked at like any other
stick, and only the marked one is written. No serial number, label or file name
is in the report. The ABI is unchanged.

## What is measured

Each figure line has the number of samples, and the least, median, 99th and
99.9th percentile and largest, in microseconds. The least and largest are exact;
a percentile is read from a histogram and is high by at most a sixteenth.
Up to 16 cores are measured (capability slots and threads limit it); the report
says if there are more. Cores are given by the kernel's numbers.

Both measurements run twice: **idle**, with nothing else to do, so that a core
is mostly asleep when its wake-up comes; and under **load**, with one best-effort
thread a core that repeats: allocate, map and delete 2 MiB (at most four threads
at once); derive and revoke copies of a capability; every 16th round, destroy a
budget with a domain, capabilities and mapped memory in it; eight calls to a
server; and every 64th round a line of console output. Copying and teardown are
done by one thread at a time.

1. **Timer wake latency.** On each core at once, a thread at band level
   16, with 5 ms in 20 ms, sleeps until a time 200 to 500 us ahead and reads the clock when
   it runs. The figure is that reading less the time asked for. 20 000 samples a
   core and condition.
2. **Wake on another core.** One wake-up at a time goes round the cores: a
   thread sleeps 100 us, reads the clock, and signals the notification the
   measured thread of the next core waits on; that one reads the clock when it
   runs. 10 000 samples a core and condition. It needs two cores.
3. **The longest time a core could not switch threads**, recorded by the kernel.
   The kernel takes interrupts only in a program, while a core sleeps, and
   between the steps of a long call (`docs/realtime.md` section 7). A **hold** is
   the time from leaving one of those to entering the next. The report gives the
   spread of all holds, how many were over the L of section 8 (100 us), the
   eight worst **paths** by name with their longest hold and how often they were
   entered, and the longest of each core. A path is what began the hold: a system
   call ("`REVOKE`"), a later step of one ("`REVOKE (a later step)`"), the
   timer's, another core's or a device's interrupt, a fault, or waking from
   idle. A hold includes whatever the core did before it took interrupts again:
   after a call that blocks, choosing and starting the next thread.

A part that takes over 60 s is cut short, and its `n` says so.

The kernel records only between the lines `rtr: phase idle` or `load` and
`rtr: quiet` that the program writes, so booting and the printing of the report
are left out. Nothing of the recording is in a build without the `rt-report`
feature.

## What it cannot show

- **A largest value is what was seen, not a bound.** A few minutes of one load
  does not reach the longest path the tables allow (`docs/realtime.md`
  section 7: a `DESTROY` of what pays for the caller, `settle`, the relinking of
  a `DELETE`, a reseed of the entropy pool are not provoked here).
- **SMIs, and whatever else the firmware or the CPU does unseen** (a change of
  frequency, the exit from a deep sleep state, a slow MSR or TLB flush): their
  time is in the figures, and nothing says that it was them. A large figure on
  a path that does little is a sign of one, no more.
- **The first and last instructions.** A hold is timed from the kernel's first
  code after the entry to the last before the return: the assembly that saves and
  restores registers is outside it, and so is the delivery of the interrupt by
  the CPU. Figures 1 and 2 hold all of them, and one or two clock calls; the
  report gives the least cost of one.
- **Device interrupts.** No driver runs during the measurement, so nothing is
  said of the time from a device's interrupt to its driver, nor of a machine
  whose devices are busy.
- **Reservations.** The measured threads are band threads (`docs/realtime.md`
  7c) with a budget they are not meant to run out of; the report counts the
  times one did. Nothing is said of reservations or of admission. Figures from
  before ABI 5.0 were of threads with a priority and no budget: the same place
  above everything else, without the kernel's budget timer.
- **Other cores' clocks.** Figure 2 compares two cores' timestamp counters. A
  difference between them is in the figure; a wake-up read as earlier than its
  signal is counted and reported.
- **The recording's own cost** is in the figures: two clock readings and a few
  counters at each entry and exit of the kernel.
- The console: on a PC a line of output is drawn by the kernel with interrupts
  masked, and a serial port, if there is one, is waited for. The load writes
  lines, so `WRITE` may well be the worst path. That is real, and it is the hold
  section 7 marks "remains".
