#!/usr/bin/env python3
"""Read the rust-os kernel log off the boot USB stick (see src/logdisk.rs).

  sudo tools/usblog.py               newest boot, from the stick's RUSTOS-LOG partition
  sudo tools/usblog.py --list        which boots are on it
  sudo tools/usblog.py --boot 12     one boot
  sudo tools/usblog.py --all         every boot kept, oldest first
  tools/usblog.py target/usb/rust-os-usb.img   a disk image (or /dev/sdX, or the
                                               partition itself, e.g. /dev/sdX2)

With no path it uses /dev/disk/by-partlabel/RUSTOS-LOG, the link udev makes for the
partition when the stick is plugged in. Reading a device needs root.
"""
import argparse
import datetime
import os
import struct
import sys

SECTOR = 512
SB_MAGIC = b"RSLOGSB1"
SLOT_MAGIC = b"RSLOGBT1"
LOG_NAME = "RUSTOS-LOG"
LOG_TYPE = "20f8b975-f1c5-438a-8c6f-f1ed4fc691a0"
FLAGS = {1: "panicked", 2: "slot full, text cut", 4: "some text lost"}


def guid_str(b):
    a, b2, c = struct.unpack_from("<IHH", b)
    return "%08x-%04x-%04x-%s-%s" % (a, b2, c, b[8:10].hex(), b[10:16].hex())


def find_partition(f):
    """Byte offset of the log partition: 0 if `f` is the partition, else from the GPT."""
    f.seek(0)
    if f.read(8) == SB_MAGIC:
        return 0
    f.seek(SECTOR)
    hdr = f.read(SECTOR)
    if hdr[:8] != b"EFI PART":
        sys.exit("usblog: no GPT and no log superblock (is this the rust-os stick?)")
    array_lba, count, esize = struct.unpack_from("<QII", hdr, 72)
    f.seek(array_lba * SECTOR)
    arr = f.read(count * esize)
    for i in range(count):
        e = arr[i * esize:(i + 1) * esize]
        name = e[56:128].decode("utf-16-le").split("\0")[0]
        if name == LOG_NAME and guid_str(e[0:16]) == LOG_TYPE:
            return struct.unpack_from("<Q", e, 32)[0] * SECTOR
    sys.exit("usblog: the disk has no RUSTOS-LOG partition (made by an older tools/mkusb.sh?)")


def read_boots(f, base):
    f.seek(base)
    sb = f.read(SECTOR)
    if sb[:8] != SB_MAGIC:
        sys.exit("usblog: the log partition is empty (rust-os has not booted from this stick yet)")
    _version, slots, per, boots = struct.unpack_from("<IIQQ", sb, 8)
    found = []
    for k in range(slots):
        f.seek(base + (1 + k * per) * SECTOR)
        h = f.read(SECTOR)
        if h[:8] != SLOT_MAGIC:
            continue
        boot, nbytes, when, flags = struct.unpack_from("<QQQI", h, 8)
        nbytes = min(nbytes, (per - 1) * SECTOR)
        found.append((boot, nbytes, when, flags, base + (2 + k * per) * SECTOR))
    found.sort()
    return boots, found


def describe(boot, nbytes, when, flags):
    t = datetime.datetime.fromtimestamp(when, datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC") if when else "no clock"
    fl = ", ".join(v for k, v in FLAGS.items() if flags & k)
    return "boot #%d, %s, %d bytes%s" % (boot, t, nbytes, (", " + fl) if fl else "")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("path", nargs="?", default="/dev/disk/by-partlabel/" + LOG_NAME)
    g = ap.add_mutually_exclusive_group()
    g.add_argument("--list", action="store_true", help="list the boots kept")
    g.add_argument("--all", action="store_true", help="print every boot, oldest first")
    g.add_argument("--boot", type=int, help="print this boot")
    a = ap.parse_args()
    if not os.path.exists(a.path):
        sys.exit("usblog: %s not found (stick not plugged in? give the device, e.g. /dev/sdX)" % a.path)
    try:
        f = open(a.path, "rb")
    except PermissionError:
        sys.exit("usblog: can't read %s: run with sudo" % a.path)
    with f:
        base = find_partition(f)
        total, boots = read_boots(f, base)
        if not boots:
            sys.exit("usblog: no boots logged yet")
        if a.list:
            print("%d boots so far, %d kept:" % (total, len(boots)))
            for b in boots:
                print("  " + describe(*b[:4]))
            return
        if a.all:
            chosen = boots
        elif a.boot is not None:
            chosen = [b for b in boots if b[0] == a.boot]
            if not chosen:
                sys.exit("usblog: boot #%d is not on the stick (kept: %s)" % (a.boot, ", ".join(str(b[0]) for b in boots)))
        else:
            chosen = boots[-1:]
        out = sys.stdout.buffer
        for boot, nbytes, when, flags, off in chosen:
            out.write(("===== %s =====\n" % describe(boot, nbytes, when, flags)).encode())
            f.seek(off)
            text = f.read(nbytes)
            out.write(text)
            if text and not text.endswith(b"\n"):
                out.write(b"\n")


if __name__ == "__main__":
    main()
