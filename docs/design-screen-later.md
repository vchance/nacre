# Drawing the screen after the locks are let go (a trial)

Status: **dropped**, 2026-12-31: built on the branch `screen-defer`, measured
against a target fixed beforehand, and the target was missed. No change of the
ABI. Nothing here describes master.

## The shape

`feed` puts each byte of the kernel's screen in a queue. A core that holds no
lock draws it at the top of its loop, about 1 ms at a time, and sets its timer
to come back while more waits. One core draws at a time. A full queue is drawn
by the writer. A panic draws at once, and the queue is emptied, undrawn but
kept in the strip's lines, before a program is given the screen. The serial port
is as before. The point was that a domain's end prints while it holds the world
lock and every capability table, so drawing has to wait until no lock is held.

## The target, fixed before the measuring

Four boots each of master (359bf643) and the trial, per machine. The figure is
`printwait`'s "longest call while programs ended in a row" (the test is from the
branch `log-ring`, added to both sides). On x86-usb-q35-4 the trial's worst of
four at most half of master's worst, and its median at most 60% of master's. On
arm-virt-4 its median no more than 20% above master's.

## Measured (QEMU TCG, GitHub's hosted runners; microseconds)

| Machine | master | trial |
|---|---|---|
| x86-usb-q35-4 | 30112, 47297, 50145, 55159 (run 53033395993) | 13018, 15318, 21555, 29321 (53033401723) |
| arm-virt-4 | 14920, 15329, 15761, 16352 (53033398904) | 10063, 21033, 26365, 27991 (53033404712) |

| | target | seen | |
|---|---|---|---|
| x86 worst | at most 27580 | 29321 (53% of master's) | missed |
| x86 median | at most 29232 | 18437 (38%) | met |
| arm median | at most 18654 | 23699 | missed |

arm-virt-4 has no screen, and the trial changes nothing that runs there in
effect, so its difference is the measure's own spread. Four boots do not tell
10 ms apart on it, and the x86 figures carry the same spread.

The longest drawing piece was 6.6 to 8.3 ms, well past the 1 ms it stops at,
and was not looked into. Master's longest was not measured, so whether the trial
kept within it is not known. No Loom model was written and no review asked for,
both being for a trial that met its target. No figure for real hardware.
