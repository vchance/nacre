# Trying Nacre on real hardware

**Nacre has never run on real hardware.** Expect something to fail. Use a
machine and card you can afford to have not boot, and note what the screen or
serial line shows.

## What you need

Typing needs a **real serial port**. There is no USB or PS/2 keyboard driver.

## Raspberry Pi 4 (the better choice)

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

## x86-64 PC

The PC needs UEFI and, to type, a **built-in COM1 serial port** (I/O address
0x3f8), with a null-modem cable to the Mac's serial adapter. A USB serial
adapter in the PC will not work. Without a serial port you see the kernel's
boot messages on screen but **no shell prompt**: the console writes to the
serial port only.

1. Build:

        cargo build --release -p kernel --features shell --target x86_64-unknown-uefi

2. On a FAT32 USB stick, copy `target/x86_64-unknown-uefi/release/kernel.efi`
   to `EFI/BOOT/BOOTX64.EFI`.
3. Save the BitLocker recovery key if the PC uses it, turn Secure Boot off,
   and pick the stick from the boot menu.
4. Open the serial line at 115200 as above. Hold the power button to shut
   down.

## What to report

The last lines on screen or serial, the machine's model, and how much RAM it
has. A photograph is fine.
