#!/usr/bin/env python3
"""quiet.py 0000:04:00.0 GROUP: stop a WiFi card's DMA, through VFIO.

A guest that crashed or was killed leaves its card receiving. The next guest's firmware
lets the card use DMA again, and frames land in its memory. Resetting the PCI device isn't
enough for the RTL8192EE."""
import ctypes, fcntl, mmap, os, struct, sys, time

slot, group = sys.argv[1:]
if open(f"/sys/bus/pci/devices/{slot}/vendor").read().strip() != "0x10ec": sys.exit(0)
io = lambda n: ord(";") << 8 | 100 + n  # linux/vfio.h
container = os.open("/dev/vfio/vfio", os.O_RDWR)
g = os.open(f"/dev/vfio/{group}", os.O_RDWR)
fcntl.ioctl(g, io(4), struct.pack("i", container))  # VFIO_GROUP_SET_CONTAINER
fcntl.ioctl(container, io(2), 1)  # VFIO_SET_IOMMU, type 1
dev = fcntl.ioctl(g, io(6), ctypes.create_string_buffer(slot.encode()))  # VFIO_GROUP_GET_DEVICE_FD
info = bytearray(struct.pack("IIIIQQ", 32, 0, 2, 0, 0, 0))  # BAR 2
fcntl.ioctl(dev, io(8), info)  # VFIO_DEVICE_GET_REGION_INFO
size, offset = struct.unpack("IIIIQQ", info)[4:]
m = mmap.mmap(dev, size, offset=offset)
r8 = lambda r: ctypes.c_uint8.from_buffer(m, r).value
def w8(r, v): ctypes.c_uint8.from_buffer(m, r).value = v
before = r8(0x100)
for r in range(0xB0, 0xB4): w8(r, 0)  # interrupts
if before != 0xEA:  # powered: switch it off, as the driver does (RADIO_OFF, DISABLE)
    for r in range(0x608, 0x60C): w8(r, 0)  # accept no frames
    w8(0x301, 0xFF)  # DMA
    w8(0x522, 0xFF)  # transmitter
    time.sleep(0.05)  # for what is under way
    w8(0x002, r8(0x002) & ~3)  # baseband
    w8(0x100, 3)
    w8(0x101, r8(0x101) & ~2)
    w8(0x553, r8(0x553) | 0x20)
    w8(0x003, r8(0x003) & ~4)  # the firmware's processor
    w8(0x080, 0)
    w8(0x01F, 0)  # radio
    w8(0x04E, r8(0x04E) & ~0x80)
    w8(0x005, r8(0x005) | 2)  # MAC
    for _ in range(100):
        if not r8(0x005) & 2: break
        time.sleep(0.001)
    w8(0x005, r8(0x005) | 4)
print(f"quiet.py: {slot}: MAC control was {before:#04x}, now {r8(0x100):#04x}", file=sys.stderr)
