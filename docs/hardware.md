# Trying Nacre on real hardware

Nacre has booted on one real machine: a Lenovo 21A9 laptop (i9-11950H, 32 GB),
2026-12-14, with its own screen and keyboard. The owner reported that
everything tried worked. The Raspberry Pi steps have **never been run** on
hardware. Expect something to fail elsewhere; note what the screen or serial
line shows.

## What you need

An **x86-64 UEFI PC or laptop** can be used with its own screen and built-in
keyboard, if that keyboard is a PS/2 one (most laptops'). There is a USB
keyboard driver only in the kernel feature `full`, for a port named with
`usb-keyboard=`, US layout, tried only in QEMU; the ordinary kernel has none.
A Raspberry Pi needs a serial cable.

## Raspberry Pi 4

You need a Pi 4B, an SD card, a power supply and a **3.3 V** USB-to-serial
cable (not 5 V, not RS-232).

1. Write Raspberry Pi OS Lite to the card with Raspberry Pi Imager. This gives
   the card the firmware and device tree Nacre needs.
2. Build the image, from the repository:

        cargo build --release -p kernel --features shell --target aarch64-unknown-none-softfloat
        python3 scripts/make-image.py target/aarch64-unknown-none-softfloat/release/kernel nacre.img

3. Copy `nacre.img` to the card's boot partition (`bootfs`).
4. Add to the end of `config.txt` on that partition:

        [all]
        arm_64bit=1
        enable_uart=1
        dtoverlay=disable-bt
        auto_initramfs=0
        kernel=nacre.img

   `disable-bt` gives the header pins to the PL011, the only UART Nacre
   drives. To get Raspberry Pi OS back, delete these lines.
5. Wire the cable with the Pi off: cable ground to pin 6, cable RX to pin 8
   (the Pi's TX), cable TX to pin 10 (the Pi's RX). Leave the power wire
   unconnected.
6. On the Mac, find the cable and open it:

        ls /dev/tty.usbserial* /dev/tty.usbmodem*
        screen /dev/tty.usbserial-XXXX 115200

7. Power the Pi. You should see `hello from nacre`, then `nacre shell; type
   help` and a `>` prompt. Quit `screen` with Ctrl-A then K.

**If nothing appears:** swap the RX and TX wires first. Then check the card
boots Raspberry Pi OS with the added lines removed. A firmware message but
nothing from Nacre is worth reporting as it is.

## Try the shell on a PC

The `full` kernel: the shell, sticks, a USB keyboard or network adapter on a named
port, and the PC's NVMe drive, which it can only read. It writes no disk and no
stick, and no firmware variable. Nothing is written, but switching the PC off
without a shutdown may add one to the drive's count of unsafe shutdowns. Read
"Check first" below before you start.

**`full` has run on one PC**, the owner's laptop, twice. On 2026-12-27, revision
`cbade45` built with `--nvme-off`: the owner reports that everything worked: the
built-in keyboard, the line `nvme=off is set`, `log`, and `stick` before and after
the stick was pulled and put back; and Wi-Fi, Bluetooth and USB in Windows
afterwards. On 2026-12-28, revision `6ffa9ac` with the NVMe drive on, which this
kernel can only read: the owner reports that everything worked. Nothing was
measured or saved, nor written down which files were listed. Not tried on a PC: a
USB keyboard and a USB network adapter. For those, "You should see",
below, is what QEMU and the code say.

1. Build:

        python3 scripts/laptop-stick.py --full HEAD

   It checks the image and leaves the folder `target/laptop/full-<rev>/EFI`.
   With `--full --nvme-off` the folder is `full-nvmeoff-<rev>` and that kernel
   never claims the NVMe drive, whatever is on the stick.
2. Copy the `EFI` folder to a FAT32 stick.
3. **Save the BitLocker recovery key first** if the disk is encrypted:
   changing Secure Boot can make Windows ask for it. Then, in the firmware
   setup, turn **Secure Boot off**.
4. Start from the stick in the boot menu.
5. When you are done, turn Secure Boot back on.

The only file of options is `EFI/BOOT/NACRE.CFG` on that stick, one word each:
`nvme=off`, `usb=off`, `usb-keyboard=PORT`, `usb-net=PORT`. Any word with `nvme`
in it, in any case, turns the drive off, except `nvme=on`, which is the usual
state. With Secure Boot on the file is not read.

**If the shell does not say `nvme=off is set`, the drive is not off.** Check the
file's name: Windows may have saved it as `NACRE.CFG.txt`, which counts as
missing.

**Try in this order.** Nothing needs a photograph: type back what the shell says.

| Do | You should see |
|---|---|
| Wait for the prompt | `nacre shell; type help`, then `files: none` (a PC with no Nacre partition). A `note:` line under it means `NACRE.CFG` was not taken as meant. `help` says these lines again |
| Type on the built-in keyboard | the letters appear |
| `help` | the commands, `volumes` and `log` among them |
| `log` | the kernel's lines from `hello from nacre`; Enter for the next screen, `q` to stop |
| `volumes` | a line for the stick you started from: its name, such as `VOLUME-4F2A`, and `FAT32, USB port N` |
| `files` and that name with a `:`, as `files VOLUME-4F2A:` | the files of the stick: an `EFI` folder |
| Pull that stick (Nacre is in memory), `volumes` | no line for it |
| Put in a second FAT32 stick, wait a few seconds, `volumes`, then `files NAME:` | another name, and its files. `show NAME:<file>` prints one. `write` is for the disk, so it fails while there is no file system |
| Pull it, `files NAME:`; put it back, `files NAME:` | `there is no volume NAME`, then its files again |
| Plug in a USB keyboard | it types nothing, and a kernel line under the rule names its port: `port N: a keyboard or adapter on a port that is not named ... (usb-keyboard=N ...)` |
| Put `usb-keyboard=N` in `NACRE.CFG`, start again, keyboard in the same port | `root: usb: port N: the keyboard types`, and it types |
| `network` | `there is no network` (see below) |
| `off` | `safe to power off`. With `files: none`, `there are no files to finish` before it; with files, `nothing was written to the drive; it is not told`. Files are off until the next start |
| Hold the power button | off: Nacre does not switch the PC off. Nothing was written, so nothing is lost |

**The drive.** Where it has no Nacre partition, as with Windows on it, the kernel
resets and identifies the drive and reads its partition table, and no file of
yours: `files: none`, and `files` says there is
no file system. Where it has a Nacre pool, the shell says `files: on the NVMe
drive, read-only`: `files` and `show` work and `write` is refused. To leave the
drive untouched, use `nvme=off` or `--nvme-off`; the shell then says `files:
none; nvme=off is set, so no NVMe drive is used`.

**The stick that writes the drive.** Another kernel, `full-nvme-write`, writes
files on the drive's Nacre partition: `write`, `copy NAME:<file>` from a stick, `remove`, `folder` and `rename`.
It is made with `scripts/laptop-stick.py --full-write` from a report of this PC's
drive (`docs/laptop-write-setup.md` 8), for that drive and that partition only,
and the owner approved it for the laptop (`docs/design-laptop-write.md`, which
says what keeps the rest of the disk safe). **It has run on the
laptop** (2026-12-29, revision 7ef1508: two starts; files written, copied, read
again after a restart and removed, as the owner reports; the drive outside the
partition was not compared afterwards). On 2026-12-30, revision `c79aaf16`:
`copy STARTCHK check`, `run /check exit 7`, `run /check reach`, `folder`,
`rename` and `off` worked, as the owner reports. Lua, `run --read` and a program
that takes what it can have not run there. Its shell
says `files: on the NVMe drive; files on it can be written`, or `read-only` where
the file service was not given the right to write. A line `nvme: WRITE GATE
WITHDRAWN` can come at any start of the drive's driver, a restart among them:
**from then on** nothing is written, and what was written before it stays written.
The shell's line is the one of its start and does not change. The kernel formats
nothing: a partition that holds no pool gives `files: none`. An idle machine is
not one that writes nothing: once the clock is confirmed, the file service may
drop old history every 60 seconds and write that, with no command typed.
`nvme=off` in `NACRE.CFG` turns the drive off in this kernel too, where the file
is read.

**The kernel's lines.** `log` shows what the kernel itself printed, a screenful
at a time: Enter for more, `q` and Enter to stop. It holds the last 16 KiB and
says when older lines were lost. It does not hold the lines of programs
(`root:`, `files:`, the drivers'): note those as they appear under the grey
rule.

**Scrolling back.** Shift with Page Up and Page Down scrolls what the shell and
its programs wrote through the console, `log`'s screens among it.

**On the owner's laptop**, going mostly by runs of other Nacre kernels
there (`docs/design-laptop-network.md`, `docs/design-usb.md` 10.6):

- The USB controller at `00:14.0` works, and to get it two other functions of its
  device are switched off: `00:14.2` (shared memory) and `00:14.3`, **the Wi-Fi**.
  That is meant for that boot only. If USB, Bluetooth or Wi-Fi is missing
  afterwards: shut down, unplug the charger, and hold the power button for some
  seconds.
- The other USB controller, `00:0d.0` (the Thunderbolt ports), is refused: use
  another port.
- **The wired network port (`00:1f.6`) is refused**, its group not being shared,
  and the Wi-Fi has no driver. So there is no network unless a USB adapter of the
  CDC Ethernet (ECM or NCM) kind is plugged in and named with `usb-net=PORT`.
- The card reader and Thunderbolt have no driver either. No battery, fan, lid or
  power-button handling: watch heat and charge.

## x86-64 laptop or PC

No serial port is needed: the shell is on the screen, typed at with the built-in
keyboard.

**Check first, in Windows:**

1. Device Manager, Keyboards: there should be a **Standard PS/2 Keyboard**. If
   there are only "HID Keyboard Device" entries, the built-in keyboard is on USB
   or I2C and the ordinary kernel cannot use it, nor an external USB keyboard:
   it has no USB keyboard driver (only the `full` feature has one, as
   above).
2. The processor. Intel CPUs that are open to Meltdown and do not say otherwise
   (much of 8th generation and older) are refused at boot with `meltdown: this
   Intel CPU ... is affected`. AMD and newer Intel are fine.
3. **Save the BitLocker recovery key** (Settings, or
   account.microsoft.com/devices/recoverykey) if the disk is encrypted: changing
   Secure Boot can make Windows ask for it.

**Then:**

1. Build:

        cargo build --release -p kernel --features shell --target x86_64-unknown-uefi

2. On a FAT32 USB stick, copy `target/x86_64-unknown-uefi/release/kernel.efi`
   to `EFI/BOOT/BOOTX64.EFI`.
3. In the firmware setup turn **Secure Boot off** (the kernel is not signed).
4. Pick the stick from the boot menu. Nacre writes nothing to any disk.
5. White text on black appears, then `nacre shell; type help` and a `>` prompt.
   The five lines under the grey rule are the kernel's. Type `help`, `run demo`.
   Ctrl-] takes the screen and keyboard back from a program.
6. Hold the power button to shut down. Turn Secure Boot back on afterwards.

A built-in COM1 port with a null-modem cable, where a PC has one, gives the same
console on a serial line as well (115200 baud). A USB serial adapter in the PC
does not work.

**If it goes wrong:**

- Nothing at all after picking the stick: Secure Boot is probably still on.
- A panic or `fault:` report fills the screen: photograph it.
- The boot messages stay and there is no prompt: photograph the last lines.
- A prompt but no typing: the line above the rule may say `console: no
  keyboard`; report what it says, and what Device Manager shows.

**Tried on only one laptop, so likely places to fail elsewhere:** the keyboard
controller and its interrupt, timer calibration on machines that switch off the
old interval timer, and the screen's speed.

**Known limits there.** Eight cores are used; more stay off. All the RAM is used:
the frame allocator's bitmap is sized at boot for what the memory map lists
(about 1 MiB for 32 GiB, after a 256 MiB kernel pool). That has been tried with
32 GiB under QEMU, not on a laptop. ACPI tables above 4 GiB are not read, and then the shell does not
start: there is no interrupt controller to route a device's line with.
No battery, fan, lid or power-button handling: it runs as the firmware left it,
so watch heat and charge. The screen is only the mode the firmware set.

To measure the kernel on such a machine, see `docs/laptop-measurements.md`.

## The desktop

The kernel `full-desk` is the first desktop (`docs/design-ui.md` 9a to 9c): the shell, windows for text programs, and the files of the drive's Nacre
partition, **read only**. It writes nothing: no drive, no stick, no firmware variable. Booted in QEMU only (`x86-full-desk-laptop*`, on an emulated
copy of the laptop's drive layout, at 1280x800, 1920x1080 and 2560x1600), and **started on the laptop** on 2027-01-01, where it worked as the owner reports (`docs/design-ui.md` 3.2 has its times). The emulated firmware did
not offer 3840x2400, so that size has no boot. A window opened from the text is not on the screen until Ctrl-]; the shell says so when it opens one.

A second kernel, `full-desk-usb`, adds a USB keyboard and mouse: see "The desktop with a USB mouse" below.

**What does not work** in `full-desk`: no USB keyboard (the built-in PS/2 one only), no mouse or touchpad, no network, no USB sticks once it has started, and no
change to any file. A program starts from the drive only if its file was put there earlier, by a stick that writes the drive: `files` lists what is
there. A `.wasm` does not start; a compiled `.cwasm` only if `/bin/wasm-run` is on the drive too. "It writes nothing" is meant of a PC: the image
also holds the virtio disk driver, for a virtual machine's disk. Switching off by the power button may add one to the drive's count of unsafe
shutdowns.

**The stick.** The workflow `pearl-stick.yml`, run by hand, makes the file (artifact `desk-stick-kernel`), or
`scripts/laptop-stick.py --full-desk REVISION` does. Copy `BOOTX64.EFI` to `EFI/BOOT/BOOTX64.EFI` on a FAT32 stick. A file of that name already
there is replaced: keep it under another name, or use another stick. There must be no `EFI/BOOT/NACRE.CFG` on the stick (one left with `nvme=off`
would hide the drive).

**Before you start:** save the BitLocker recovery key, then turn **Secure Boot off**. Turn it back on afterwards.

**What to type**, and what to look for:

1. Start from the stick. White text, `nacre shell; type help`, `built from revision ...`, a line saying the files are on the NVMe drive, read-only,
   and a `>` prompt. The line at the top says `text`. If it says `files: none` instead, the drive's Nacre pool was not found or not opened: note it
   and go on, steps 2 to 7 need no drive.
2. `stats`. Photograph or note the lines beginning `console:`.
3. `run --term panes talk`, then the same again. Each says `started`.
4. **Ctrl-]**. Two windows side by side with coloured words and numbered lines, and the shell's text below them. Is anything cut off, too small, or slow
   to appear?
5. Type `hi` and Enter: the window with the bright frame answers `heard [hi]`.
6. **Alt-C**, then **Alt-Tab** twice (the other window gets the bright frame), then **Alt-V** and Enter: `heard [heard [hi]]` there.
7. **Ctrl-\\**: back to the text. `stats` again, and photograph or note the `console:` lines.
8. `files`, which lists the top folder, and `files /bin`. If a program of yours is listed, `run --term /NAME` (or `run --term /bin/NAME`) opens it
   in a window (Ctrl-] to see it).
9. `end 1`, `end 2` (and `end 3` if step 8 started one), then `off`. At `safe to power off`, hold the power button.

**Send back** (nothing is saved on the laptop, so photographs are easiest): the `console:` lines of both `stats` (the screen's size, the times and
the MiB/s; only the second has the time to copy the picture), whether every key above did what is said, and anything that looked wrong. If it does
not start or freezes, the last lines on the screen.

## The desktop with a USB mouse

The kernel `full-desk-usb` (`docs/design-ui.md` 9d) is the desktop above with a USB mouse and a USB keyboard. As that one, it **writes nothing**.
Booted in QEMU only (`x86-full-desk-usb-laptop*`, on an emulated copy of the laptop's drive layout), never yet on a real machine or with a real
mouse. It differs from the desktop above in this: the Wi-Fi and the USB controller's neighbour are switched off until the laptop is next powered
on (see "On the owner's laptop"), and five programs run at once, not eight.

**The file.** The workflow `pearl-stick.yml` makes it (artifact `desk-usb-stick-kernel`), or `scripts/laptop-stick.py --full-desk-usb REVISION`.
Copy `BOOTX64.EFI` to `EFI/BOOT/BOOTX64.EFI` on the stick. Keep an old file of that name, and an old `EFI/BOOT/NACRE.CFG`, under other names.

**A USB mouse or keyboard does nothing until its port is named**, so the stick needs one short file, and getting the number takes one start:

1. Start from the stick (Secure Boot off, the BitLocker recovery key saved first). The built-in keyboard works. Wait for the `>` prompt.
2. **Now** plug the mouse in, and read the lines at the very bottom of the screen, under the grey line:
   `root: usb: port N is not named: a mouse there needs usb-mouse=N, ...`. Note N, and which socket you used. Only these bottom lines show it, not
   `log`. Pull it out and put it in again if it scrolled past. If the line about it says `not served, listed only` instead, Nacre cannot use this
   mouse or receiver in any socket: take another. Only if no line comes at all after ten seconds, try another socket (the Thunderbolt sockets do not
   work).
3. `off`, and switch off by the power button.
4. On the Mac, make `EFI/BOOT/NACRE.CFG` on the stick, a plain text file with one line, for the number you read: `usb-mouse=N`. A USB keyboard
   the same way: `usb-keyboard=M`, on the same line after a space. Use **the same sockets** from now on.

**A wireless receiver that serves both a keyboard and a mouse** is one device on one port: plug it in, read N, and write
`usb-mouse=N usb-keyboard=N` (it may say the line about the port twice, with the same N: that is normal). Both are served (tried on an emulated controller in a host test only, never with a real receiver). If one of the two
stops while the other works, pull the receiver out and put it back. Some receivers do not speak the simple "boot" form of a keyboard or mouse,
which is all Nacre reads: its line then says `not served, listed only`, and another one is needed.

**Then, with the file on the stick:**

1. Start, with Secure Boot still off: with it on, the file is not read and the mouse does nothing. Before the prompt, or a moment after, the bottom lines say `the mouse moves the pointer` (and `the keyboard types`).
2. `run --term panes talk`, twice. **Ctrl-]** shows the two windows.
3. Move the mouse: an arrow appears. **Is it smooth, or does it jump or lag?** Does it leave marks behind?
4. Press on one window, then on the other: the bright frame follows, and what you type goes there. Drag the first window's title onto the second:
   they change places.
5. Drag across some text in a window, then **Alt-C**, press on the other window, **Alt-V**.
6. **Ctrl-\\**, then `stats`: photograph the `console:` lines. Then `end 1`, `end 2`, `off`, and the power button.

**Send back:** the `console:` lines of `stats`, above all the **blending** line (on a screen 3840 wide it says how long laying one window over
another takes) and the screen's line; whether the arrow is smooth; and anything that did not do what is said here.

## What to report

The last lines on screen or serial, the machine's model, and how much RAM it
has. A photograph is fine, and so is typing them.
