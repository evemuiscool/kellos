#!/usr/bin/env python3
"""Type on QEMU's USB keyboards over QMP while an xhci* test runs (tools/runner.sh).

  qmp-keys.py <qmp-socket>

input-send-event with a "device" goes only to the keyboard bound to that display (the
runner binds kbd0 to vga0 and kbd1 to vga1), never to PS/2, so the test can tell them
apart: kbd0 (root port) types 'a', kbd1 (behind the hub) types 'b', and every few
rounds kbd0 holds 'c' for 800 ms to exercise the kernel's key repeat. Runs
until QEMU closes the socket.
"""
import json, socket, sys, time

path = sys.argv[1]
s = None
for _ in range(600):  # QEMU creates the socket at startup
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(path)
        break
    except OSError:
        s = None
        time.sleep(0.05)
if s is None:
    sys.exit("qmp-keys: no QMP socket at " + path)
f = s.makefile("rw")

def cmd(execute, **arguments):
    msg = {"execute": execute}
    if arguments:
        msg["arguments"] = arguments
    f.write(json.dumps(msg) + "\n")
    f.flush()
    while True:  # skip asynchronous events until our reply
        line = f.readline()
        if not line:
            raise EOFError
        r = json.loads(line)
        if "return" in r or "error" in r:
            return r

def key(dev, qcode, down):
    return cmd("input-send-event", device=dev,
               events=[{"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": qcode}}}])

try:
    f.readline()  # greeting
    cmd("qmp_capabilities")
    n = 0
    while True:
        for dev, k in (("vga0", "a"), ("vga1", "b")):
            key(dev, k, True)
            time.sleep(0.05)
            key(dev, k, False)
            time.sleep(0.05)
        if n % 4 == 3:
            key("vga0", "c", True)
            time.sleep(0.8)
            key("vga0", "c", False)
        n += 1
        time.sleep(0.2)
except (EOFError, OSError, ValueError):
    pass
