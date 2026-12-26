# Trying Nacre on real hardware

Nacre has booted on one real machine: a Lenovo 21A9 laptop (i9-11950H, 32 GB),
2026-12-14, with its own screen and keyboard. The owner reported that
everything tried worked. The Raspberry Pi steps have **never been run** on
hardware. Expect something to fail elsewhere; note what the screen or serial
line shows.

## What you need

An **x86-64 UEFI PC or laptop** can be used with its own screen and built-in
keyboard, if that keyboard is a PS/2 one (most laptops'). There is a USB
keyboard driver only in the kernel feature `shell-usb`, for a port named with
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

## x86-64 laptop or PC

No serial port is needed: the shell is on the screen, typed at with the built-in
keyboard.

**Check first, in Windows:**

1. Device Manager, Keyboards: there should be a **Standard PS/2 Keyboard**. If
   there are only "HID Keyboard Device" entries, the built-in keyboard is on USB
   or I2C and the ordinary kernel cannot use it, nor an external USB keyboard:
   it has no USB keyboard driver (only the `shell-usb` feature has one, as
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

## What to report

The last lines on screen or serial, the machine's model, and how much RAM it
has. A photograph is fine.
