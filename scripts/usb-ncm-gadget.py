#!/usr/bin/env python3
"""A USB network adapter of CDC NCM that is not our own code, on a Linux
machine, for the boot x86-full-usbnet-ncm-linux: Linux's NCM gadget on usbip's
virtual device controller, attached to this same machine, from where QEMU's
`usb-host` takes it. For a throwaway machine (a hosted CI runner), as root:

    sudo python3 -I scripts/usb-ncm-gadget.py

It loads modules, makes the gadget, attaches it, lets everyone open the new
device so that QEMU needs no root, gives the gadget's network interface the
address 192.168.77.1, and leaves a process behind that answers DHCP there as
the user who called sudo. The two sysfs files of usbip are given the two ends
of one TCP connection, so no `usbip` tool is needed.

What it is not: SuperSpeed (the virtual controller is high speed), a device with
a second configuration, or any real chip.
"""
import glob
import os
import socket
import subprocess
import sys
import time

GADGET = "/sys/kernel/config/usb_gadget/nacre"
VENDOR, PRODUCT = "1d6b", "0103"
HERE, THERE = "192.168.77.1", "192.168.77.2"
BOOT = "x86-full-usbnet-ncm-linux"


def fail(why):
    sys.exit(f"::error::{BOOT} cannot run: {why}")


def put(path, text):
    with open(path, "w") as f:
        f.write(text)


def gadget():
    for module in ("libcomposite", "usb_f_ncm", "usbip_vudc", "vhci_hcd"):
        if subprocess.run(["modprobe", module]).returncode != 0:
            fail(f"this runner's kernel ({os.uname().release}) has no module {module}")
    os.makedirs(GADGET + "/configs/c.1")
    os.makedirs(GADGET + "/strings/0x409")
    os.makedirs(GADGET + "/functions/ncm.n0")
    put(GADGET + "/idVendor", "0x" + VENDOR)
    put(GADGET + "/idProduct", "0x" + PRODUCT)
    put(GADGET + "/strings/0x409/serialnumber", "test")
    put(GADGET + "/functions/ncm.n0/host_addr", "02:aa:bb:cc:dd:ee")
    os.symlink(GADGET + "/functions/ncm.n0", GADGET + "/configs/c.1/ncm.n0")
    controllers = os.listdir("/sys/class/udc")
    if not controllers:
        fail("usbip_vudc gave no device controller")
    put(GADGET + "/UDC", controllers[0])


def attach():
    listener = socket.create_server(("127.0.0.1", 0))
    host = socket.create_connection(listener.getsockname())
    device, _ = listener.accept()
    put("/sys/devices/platform/usbip-vudc.0/usbip_sockfd", str(device.fileno()))
    # Port 0 of vhci_hcd's high-speed hub, any device id, speed 3: high.
    put("/sys/devices/platform/vhci_hcd.0/attach", f"0 {host.fileno()} {0x10002} 3")


def node():
    """The device's file in /dev/bus/usb, once the machine has enumerated it."""
    for _ in range(100):
        for path in glob.glob("/sys/bus/usb/devices/*"):
            try:
                with open(path + "/idVendor") as v, open(path + "/idProduct") as p:
                    if (v.read().strip(), p.read().strip()) != (VENDOR, PRODUCT):
                        continue
                with open(path + "/busnum") as b, open(path + "/devnum") as d:
                    return "/dev/bus/usb/%03d/%03d" % (int(b.read()), int(d.read()))
            except FileNotFoundError:
                continue
        time.sleep(0.1)
    fail("the gadget was attached and did not appear as a USB device")


def reply(request):
    """The answer to a DHCP discover or request, or None."""
    if len(request) < 240 or request[0] != 1 or request[236:240] != bytes((99, 130, 83, 99)):
        return None
    kind, at = None, 240
    while at + 1 < len(request) and request[at] != 255:
        if request[at] == 0:
            at += 1
            continue
        if request[at] == 53:
            kind = request[at + 2]
        at += 2 + request[at + 1]
    answer = {1: 2, 3: 5}.get(kind)
    if answer is None:
        return None
    server = socket.inet_aton(HERE)
    out = bytearray(240)
    out[0], out[1], out[2] = 2, 1, 6
    out[4:8] = request[4:8]
    out[10:12] = request[10:12]
    out[16:20] = socket.inet_aton(THERE)
    out[28:44] = request[28:44]
    out[236:240] = request[236:240]
    options = [(53, bytes((answer,))), (54, server), (51, (3600).to_bytes(4, "big")),
               (1, socket.inet_aton("255.255.255.0")), (3, server), (6, server)]
    for code, value in options:
        out += bytes((code, len(value))) + value
    out.append(255)
    return bytes(out).ljust(300, b"\0")


def main():
    if os.uname().sysname != "Linux" or os.geteuid() != 0:
        fail("it needs Linux, and root")
    user, group = int(os.environ["SUDO_UID"]), int(os.environ["SUDO_GID"])
    gadget()
    attach()
    os.chmod(node(), 0o666)
    with open(GADGET + "/functions/ncm.n0/ifname") as f:
        interface = f.read().strip()
    subprocess.run(["ip", "address", "add", HERE + "/24", "dev", interface], check=True)
    subprocess.run(["ip", "link", "set", interface, "up"], check=True)
    # Port 67 is opened as root and served as the caller.
    dhcp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    dhcp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    dhcp.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    dhcp.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, interface.encode())
    dhcp.bind(("", 67))
    if os.fork():
        print(f"the gadget is attached; its network interface is {interface}, {HERE}")
        return
    os.setgroups([])
    os.setgid(group)
    os.setuid(user)
    os.setsid()
    null = os.open(os.devnull, os.O_RDWR)
    for stream in (0, 1, 2):
        os.dup2(null, stream)
    while True:
        answer = reply(dhcp.recv(2048))
        if answer:
            try:
                dhcp.sendto(answer, ("255.255.255.255", 68))
            except OSError:
                # The link is down until the adapter is set up again.
                pass


if __name__ == "__main__":
    main()
