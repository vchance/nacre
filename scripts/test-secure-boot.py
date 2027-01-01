#!/usr/bin/env python3
"""Boots signed, unsigned and altered kernels under a firmware with UEFI Secure
Boot on (docs/design-signed-boot.md section 6).

Usage: scripts/test-secure-boot.py [--no-build | --build-only] [--only TEXT]
                                   [--sbverify] [--timeout SECONDS]

It needs QEMU, a firmware that enforces Secure Boot (`secure_firmware`: it fails
if there is none, it never skips), one that does not (test-matrix.py's), openssl
and osslsigncode. With --sbverify the signatures are also checked by sbverify,
another implementation. Logs go to target/secure-boot/.

**Keys.** Made new for each run, in a temporary directory only the user can
read, outside the repository, and deleted as soon as the images are signed,
before the first boot. They are deleted on a failure and on SIGINT, SIGTERM and
SIGHUP too; nothing can do that on SIGKILL. They sign nothing but what this
script then boots in QEMU.

**Enrolling** is writing the certificates into the file QEMU gives the firmware
as its variable store, in edk2's own format.

**Refused** means all four of: the firmware says it did not load the image, for
want of access; nothing started; the same bytes do boot when no key is enrolled;
and the signed image does boot with the same keys. `--only` leaves the last two to
the reader.
"""
import argparse
import atexit
import hashlib
import importlib.util
import os
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
import uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target", "secure-boot")


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(ROOT, "scripts", file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


matrix = load("matrix", "test-matrix.py")
laptop = load("laptop_stick_test", "test-laptop-stick.py")

# The test device of the matrix, and options that name it and turn off the
# sharing of isolation groups, which is on without the word.
OPTIONS = f"trusted-dma={matrix.EDU_ADDRESS} shared-groups=off"
UNSHARED = "pci: shared groups are off (shared-groups=off)"
TRUSTED = f"pci {matrix.EDU_ADDRESS}: TRUSTED by the boot option"
# What the shell program says when it starts. The altered image has the first
# letter in the other case: one bit of a program inside the kernel image.
PROMPT = b"nacre shell; type help"
ALTERED = b"Nacre shell; type help"

SECURE_FIRMWARE = (
    "edk2-x86_64-secure-code.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.secboot.fd",
)


def secure_firmware():
    """A firmware with Secure Boot: NACRE_X86_SECURE_FIRMWARE names it; else
    QEMU's own copy; else Debian's and Ubuntu's."""
    named = os.environ.get("NACRE_X86_SECURE_FIRMWARE")
    if named:
        return named
    share = os.environ.get("QEMU_SHARE")
    if not share and sys.platform == "darwin":
        prefix = subprocess.run(["brew", "--prefix", "qemu"], capture_output=True, text=True, check=True)
        share = os.path.join(prefix.stdout.strip(), "share", "qemu")
    candidates = ([os.path.join(share, SECURE_FIRMWARE[0])] if share else []) + list(SECURE_FIRMWARE[1:])
    for path in candidates:
        if os.path.exists(path):
            return path
    sys.exit("no x86 UEFI firmware with Secure Boot found (tried " + ", ".join(candidates) + "); "
             "install it (Debian, Ubuntu: ovmf) or set NACRE_X86_SECURE_FIRMWARE")


# --- Kernels ---------------------------------------------------------------

def kernel_file(kind):
    return os.path.join(OUT, f"kernel-{kind}.efi")


def build():
    """The shell kernel, and the same with the options compiled in."""
    target = os.path.join(OUT, "build")
    for kind, options in (("plain", None), ("options", OPTIONS)):
        environment = {k: v for k, v in os.environ.items() if k != "NACRE_BOOT_OPTIONS"}
        # No public time server is asked by a test's build (docs/design-time.md 5).
        environment["NACRE_TIME_SERVERS"] = "none"
        if options:
            environment["NACRE_BOOT_OPTIONS"] = options
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--features", "shell", "--target", matrix.X86_TARGET,
                        "--target-dir", target], cwd=ROOT, env=environment, check=True)
        shutil.copyfile(os.path.join(target, matrix.X86_TARGET, "debug", "kernel.efi"), kernel_file(kind))


# --- Keys and signatures ---------------------------------------------------

def tool(*command):
    """Runs a signing tool; on failure, says which and what it said."""
    done = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True, text=True)
    if done.returncode:
        sys.exit(f"{command[0]} {command[1]} failed:\n{done.stdout}{done.stderr}")
    return done.stdout


def make_key(folder, name):
    """A throwaway RSA key and its self-signed certificate; the certificate, as DER."""
    key, certificate = (os.path.join(folder, f"{name}.{kind}") for kind in ("key", "pem"))
    tool("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256", "-days", "2",
         "-subj", f"/CN=Nacre throwaway test key ({name})", "-keyout", key, "-out", certificate)
    der = os.path.join(folder, f"{name}.der")
    tool("openssl", "x509", "-in", certificate, "-outform", "DER", "-out", der)
    with open(der, "rb") as f:
        return f.read()


def sign(folder, name, image, sbverify):
    """`image` (bytes) signed with the key `name`."""
    plain, signed = (os.path.join(folder, f"image.{kind}") for kind in ("efi", "signed"))
    with open(plain, "wb") as f:
        f.write(image)
    if os.path.exists(signed):
        os.remove(signed)
    certificate = os.path.join(folder, f"{name}.pem")
    tool("osslsigncode", "sign", "-h", "sha256", "-certs", certificate, "-key", os.path.join(folder, f"{name}.key"),
         "-in", plain, "-out", signed)
    if sbverify:
        tool("sbverify", "--cert", certificate, signed)
    with open(signed, "rb") as f:
        return f.read()


def signed_hash(image):
    """The SHA-256 a signature of this PE32+ image covers."""
    pe = struct.unpack_from("<I", image, 60)[0]
    checksum, entry = pe + 24 + 64, pe + 24 + 112 + 4 * 8
    at, size = struct.unpack_from("<II", image, entry)
    end = at if size else len(image)
    return hashlib.sha256(image[:checksum] + image[checksum + 4:entry] + image[entry + 8:end]).digest()


SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


def altered(image):
    """`image` with one bit of one byte changed, in the shell's first words."""
    if image.count(PROMPT) != 1:
        sys.exit(f"the shell's text is in the kernel {image.count(PROMPT)} times, not once")
    return image.replace(PROMPT, ALTERED)


def prepare(sbverify):
    """The certificates (DER) and the images, by name. The private keys are
    gone when this returns or raises."""
    images = {}
    for kind in ("plain", "options"):
        with open(kernel_file(kind), "rb") as f:
            images[kind] = f.read()
    mask = os.umask(0o077)
    folder = tempfile.mkdtemp(prefix="nacre-secure-boot-")
    # Again at the exit, if a signal cuts the deletion below short.
    atexit.register(shutil.rmtree, folder, ignore_errors=True)
    try:
        if os.path.realpath(folder).startswith(os.path.realpath(ROOT) + os.sep):
            sys.exit("the temporary directory is inside the repository: no key is made there (TMPDIR)")
        certificates = {name: make_key(folder, name) for name in ("platform", "exchange", "owner", "stranger")}
        images["signed"] = sign(folder, "owner", images["plain"], sbverify)
        images["signed-options"] = sign(folder, "owner", images["options"], sbverify)
        images["stranger"] = sign(folder, "stranger", images["plain"], sbverify)
        images["altered"] = altered(images["signed"])
    finally:
        # A signal waits until the keys are gone.
        signal.pthread_sigmask(signal.SIG_BLOCK, SIGNALS)
        shutil.rmtree(folder)
        os.umask(mask)
        signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGNALS)
    if os.path.exists(folder):
        sys.exit("the keys were not deleted")
    return certificates, images


# --- The firmware's variables ----------------------------------------------

GLOBAL = uuid.UUID("8be4df61-93ca-11d2-aa0d-00e098032b8c")
DATABASE = uuid.UUID("d719b2cb-3d3a-4596-a3bc-dad00e67656f")
ENABLE = uuid.UUID("f0a30bc7-af08-4556-99c4-001009c93a44")
X509 = uuid.UUID("a5c059a1-94e4-4aa7-87b5-ab155c2bf072")
SHA256 = uuid.UUID("c1c41626-504c-4092-aca9-41f936934328")
OWNER = uuid.uuid5(uuid.NAMESPACE_URL, "nacre-secure-boot-test")
# Non-volatile, boot services, runtime; and written with a time.
STORED, AUTHENTICATED = 0x07, 0x27


def signature_list(kind, data):
    """An EFI_SIGNATURE_LIST of one entry."""
    return kind.bytes_le + struct.pack("<III", 28 + 16 + len(data), 0, 16 + len(data)) + OWNER.bytes_le + data


def store(*variables):
    """A variable store that holds `variables`: (name, vendor, attributes, data)."""
    flash = bytearray(laptop.empty_variables())
    at = 0x48 + 28
    written = struct.pack("<HBBBBBBIhBB", 2026, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0)
    for name, vendor, attributes, data in variables:
        wide = (name + "\0").encode("utf-16-le")
        record = struct.pack("<HBBIQ16sIII16s", 0x55AA, 0x3F, 0, attributes, 0,
                             written if attributes == AUTHENTICATED else bytes(16), 0, len(wide), len(data),
                             vendor.bytes_le) + wide + data
        flash[at:at + len(record)] = record
        at += -(-len(record) // 4) * 4
    return bytes(flash)


def enrolled(certificates, forbidden=None):
    """The store of a machine whose owner enrolled their keys."""
    variables = [
        ("PK", GLOBAL, AUTHENTICATED, signature_list(X509, certificates["platform"])),
        ("KEK", GLOBAL, AUTHENTICATED, signature_list(X509, certificates["exchange"])),
        ("db", DATABASE, AUTHENTICATED, signature_list(X509, certificates["owner"])),
        ("SecureBootEnable", ENABLE, 0x03, b"\1"),
    ]
    if forbidden:
        variables.append(("dbx", DATABASE, AUTHENTICATED, signature_list(SHA256, forbidden)))
    return store(*variables)


# --- Boots -----------------------------------------------------------------

def text_of(log):
    with open(log, "rb") as f:
        return re.sub(rb"\x1b\[[0-9;=?]*[A-Za-z]", b"", f.read()).replace(b"\r", b"").decode("utf-8", "replace")


def part_options(stick):
    """Moves NACRE.CFG on the stick `make_stick` made from the cluster after the
    kernel to the volume's last, so that no read of the kernel, however far
    ahead the firmware reads, brings it in. The disk sector it is in."""
    with open(stick, "r+b") as f:
        disk = bytearray(f.read())
        volume = matrix.FIRST_LBA * matrix.SECTOR
        reserved, fats, sectors, size = (struct.unpack_from(kind, disk, volume + at)[0]
                                         for kind, at in (("<H", 14), ("<B", 16), ("<I", 32), ("<I", 36)))
        first = reserved + fats * size

        def at(cluster):
            return volume + (first + cluster - 2) * matrix.SECTOR

        entry = disk.index(b"NACRE   CFG", volume)
        old = struct.unpack_from("<H", disk, entry + 20)[0] << 16 | struct.unpack_from("<H", disk, entry + 26)[0]
        new = sectors - first + 1
        for fat in range(fats):
            table = volume + (reserved + fat * size) * matrix.SECTOR
            struct.pack_into("<I", disk, table + 4 * old, 0)
            struct.pack_into("<I", disk, table + 4 * new, 0x0FFFFFFF)
        disk[at(new):at(new) + matrix.SECTOR] = disk[at(old):at(old) + matrix.SECTOR]
        disk[at(old):at(old) + matrix.SECTOR] = bytes(matrix.SECTOR)
        struct.pack_into("<H", disk, entry + 20, new >> 16)
        struct.pack_into("<H", disk, entry + 26, new & 0xFFFF)
        f.seek(0)
        f.write(disk)
    return at(new) // matrix.SECTOR


def boot(name, image, variables, options=None, secure=True, timeout=150):
    """Boots `image` from a USB stick; what the serial line said, and with
    `options` a last line if QEMU saw their sector read."""
    kernel, stick, flash, log, trace = (os.path.join(OUT, f"{name}.{kind}")
                                        for kind in ("efi", "img", "vars", "log", "trace"))
    with open(kernel, "wb") as f:
        f.write(image)
    matrix.make_stick(kernel, stick, options and options.encode())
    sector = part_options(stick) if options else None
    with open(flash, "wb") as f:
        f.write(variables)
    command = ["qemu-system-x86_64", "-machine", "q35,smm=on" if secure else "q35", "-smp", "2", "-m", "256M",
               "-nographic", "-net", "none", "-no-reboot"]
    if secure:
        command += ["-global", "driver=cfi.pflash01,property=secure,value=on", "-global", "ICH9-LPC.disable_s3=1"]
    command += [
        "-drive", f"if=pflash,format=raw,readonly=on,file={secure_firmware() if secure else matrix.firmware()}",
        "-drive", f"if=pflash,format=raw,file={flash}",
        "-device", "qemu-xhci",
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,drive=stick,removable=on",
        "-device", matrix.EDU,
        "-trace", "scsi_disk_dma_command_READ", "-D", trace,
    ]
    start = time.monotonic()
    with open(log, "wb") as out:
        # The input stays open and silent: the firmware's menu waits on it.
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            while process.poll() is None and time.monotonic() - start < timeout:
                time.sleep(0.5)
                text = text_of(log)
                if "acre shell; type help" in text or "No bootable option" in text:
                    break
        finally:
            process.kill()
            process.wait()
            for made in (kernel, stick, flash):
                os.remove(made)
    text = text_of(log)
    if sector is not None:
        with open(trace) as f:
            reads = re.findall(r"scsi_disk_dma_command_READ .*sector (\d+), count (\d+)", f.read())
        if any(int(start) <= sector < int(start) + int(count) for start, count in reads):
            text += "\n" + READ
    return text, time.monotonic() - start


def check_refused(text):
    """What is wrong if the firmware should have refused the stick's image."""
    problems = []
    if not re.search(r'^BdsDxe: failed to load Boot[0-9A-F]{4} "UEFI QEMU QEMU USB HARDDRIVE.*: Access Denied', text, re.M):
        problems.append("the firmware does not say it was denied")
    if "BdsDxe: starting" in text:
        problems.append("the firmware started it")
    if "hello from nacre" in text or "shell; type help" in text:
        problems.append("the kernel ran")
    return problems


def check_booted(text, *wanted, without=(), prompt=PROMPT):
    lines = text.split("\n")
    problems = [] if any(line.startswith(prompt.decode()) for line in lines) else [f"no '{prompt.decode()}'"]
    problems += [f"missing '{line}'" for line in wanted if not any(l.startswith(line) for l in lines)]
    return problems + [f"there is '{line}'" for line in without if any(l.startswith(line) for l in lines)]


ON = "secure boot: on"
OFF = "secure boot: off (setup mode: no platform key)"
# Not the kernel's: `boot` adds it.
READ = "test: the sector of NACRE.CFG was read"
NONE = "secure boot: off (this firmware has none)"
IGNORED = "options: NACRE.CFG ignored, not opened: Secure Boot "
FROM_FILE = "options: {} bytes from NACRE.CFG"
FROM_IMAGE = f"options: {len(OPTIONS)} bytes from the image"


def cases(certificates, images):
    """(name, boot arguments, check of the text)."""
    keys = enrolled(certificates)
    no_keys = store()
    file = OPTIONS + "\n"
    comment = "# no options\n"
    other = signed_hash(images["signed-options"])
    if other == signed_hash(images["signed"]):
        sys.exit("the two kernels are the same image")
    from_file = FROM_FILE.format(len(file))

    def booted(*wanted, **how):
        return lambda text: check_booted(text, *wanted, **how)

    def not_enforced(text):
        """The test of the test: the check above must object to a firmware
        that starts an unsigned image though keys are enrolled."""
        problems = check_booted(text, NONE)
        if len(check_refused(text)) != 3:
            problems.append("the check for a refusal does not notice that this firmware refuses nothing")
        return problems

    return [
        ("signed", (images["signed"], keys), booted(ON, IGNORED + "is on")),
        ("unsigned", (images["plain"], keys), check_refused),
        ("altered", (images["altered"], keys), check_refused),
        ("stranger", (images["stranger"], keys), check_refused),
        ("forbidden", (images["signed"], enrolled(certificates, signed_hash(images["signed"]))), check_refused),
        # The same kind of store, with another image's hash: it is the hash that
        # refuses, not a `dbx` the firmware cannot read. Not `stranger`'s: that
        # is the same kernel, and the hash leaves the signature out.
        ("other-forbidden", (images["signed"], enrolled(certificates, other)), booted(ON)),
        # The refused images' own bytes, where nothing is checked.
        ("no-keys-unsigned", (images["plain"], no_keys), booted(OFF, without=("options:",))),
        ("no-keys-altered", (images["altered"], no_keys), booted(OFF, prompt=ALTERED)),
        ("no-keys-stranger", (images["stranger"], no_keys), booted(OFF)),
        ("no-keys-signed", (images["signed"], no_keys), booted(OFF)),
        # The options.
        ("file", (images["signed"], keys, file),
         booted(ON, IGNORED + "is on", without=(TRUSTED, UNSHARED, from_file, FROM_IMAGE, READ))),
        ("image", (images["signed-options"], keys, comment),
         booted(ON, IGNORED + "is on", FROM_IMAGE, TRUSTED, UNSHARED, without=(READ,))),
        ("no-keys-file", (images["plain"], no_keys, file),
         booted(OFF, from_file, TRUSTED, UNSHARED, READ, without=(IGNORED,))),
        ("no-keys-file-over-image", (images["options"], no_keys, comment),
         booted(OFF, FROM_FILE.format(len(comment)), UNSHARED, without=(TRUSTED, FROM_IMAGE))),
        # The firmware the matrix boots, which has no Secure Boot.
        ("not-enforced", (images["plain"], keys, None, False), not_enforced),
        ("no-support-file", (images["plain"], no_keys, file, False), booted(NONE, from_file, TRUSTED)),
        # Variables somebody stored where the firmware has none of its own: they
        # do not have the attributes of real ones, and count as on.
        ("planted-off", (images["plain"], store(("SecureBoot", GLOBAL, STORED, b"\0")), file, False),
         booted("secure boot: unreadable, taken as on (SecureBoot is malformed)", IGNORED + "cannot be read",
                without=(TRUSTED, from_file, READ))),
        ("planted-setup", (images["plain"], store(("SetupMode", GLOBAL, STORED, b"\1")), file, False),
         booted("secure boot: unreadable, taken as on (SecureBoot is missing", IGNORED + "cannot be read",
                without=(TRUSTED, from_file, READ))),
    ]


def main():
    parser = argparse.ArgumentParser(description="Boots under UEFI Secure Boot (docs/design-signed-boot.md).")
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--only", help="only the cases whose name contains this text")
    parser.add_argument("--sbverify", action="store_true", help="check the signatures with sbverify too")
    parser.add_argument("--timeout", type=int, default=150, help="seconds for each boot")
    args = parser.parse_args()
    if not args.build_only:
        matrix.refuse_mac_boots()
    # A signal unwinds as an exception does, past every `finally`.
    for number in SIGNALS:
        signal.signal(number, lambda number, _: sys.exit(128 + number))
    matrix.check_tools(["qemu-system-x86_64", "openssl", "osslsigncode"] + ["sbverify"] * args.sbverify)
    print(f"firmware with Secure Boot: {secure_firmware()}\nfirmware without: {matrix.firmware()}", flush=True)
    os.makedirs(OUT, exist_ok=True)
    if not args.no_build:
        build()
    if args.build_only:
        return
    certificates, images = prepare(args.sbverify)
    failed = ran = 0
    for name, how, check in cases(certificates, images):
        if args.only and args.only not in name:
            continue
        text, seconds = boot(name, *how, timeout=args.timeout)
        problems = check(text)
        ran += 1
        failed += bool(problems)
        print(f"{'FAIL' if problems else 'ok  '} {name:24} {seconds:4.0f} s  {'; '.join(problems)}", flush=True)
    print(f"{ran - failed} of {ran} passed")
    if failed or not ran:
        sys.exit(1)


if __name__ == "__main__":
    main()
