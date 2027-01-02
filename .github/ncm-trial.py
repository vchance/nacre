"""Throwaway, on a hosted runner, as root: Linux's NCM gadget on usbip's
virtual device controller, attached to this same machine by vhci_hcd. No
usbip tool: the two sysfs files are given the two ends of one TCP connection."""
import os
import socket
import subprocess
import time

G = "/sys/kernel/config/usb_gadget/g"


def put(path, text):
    with open(path, "w") as f:
        f.write(text)


for module in ("libcomposite", "usbip_vudc", "vhci_hcd"):
    subprocess.run(["modprobe", module], check=True)
os.makedirs(G + "/configs/c.1", exist_ok=True)
os.makedirs(G + "/strings/0x409", exist_ok=True)
put(G + "/idVendor", "0x1d6b")
put(G + "/idProduct", "0x0103")
put(G + "/strings/0x409/serialnumber", "test")
os.makedirs(G + "/functions/ncm.n0", exist_ok=True)
put(G + "/functions/ncm.n0/host_addr", "02:aa:bb:cc:dd:ee")
os.symlink(G + "/functions/ncm.n0", G + "/configs/c.1/ncm.n0")
put(G + "/UDC", os.listdir("/sys/class/udc")[0])

listener = socket.socket()
listener.bind(("127.0.0.1", 0))
listener.listen(1)
host = socket.socket()
host.connect(listener.getsockname())
device, _ = listener.accept()
put("/sys/devices/platform/usbip-vudc.0/usbip_sockfd", str(device.fileno()))
# Port 0 of the high-speed hub, device id 1, speed 3: high.
put("/sys/devices/platform/vhci_hcd.0/attach", "0 %d %d 3" % (host.fileno(), 0x10002))
time.sleep(3)
