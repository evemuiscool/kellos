#!/usr/bin/env python3
"""Move QEMU's mice (and type on its PS/2 keyboard) when a mouse* test asks for it
(tools/runner.sh).

  qmp-mouse.py <qmp-socket> <control-socket>

The test kernel writes commands, one per line, to an isa-debugcon port (0xE9) whose
chardev is <control-socket>; QEMU waits for this script to connect to it before the
guest starts, so no command is lost. Commands:

  sel ps2|usb0|usb1      make that mouse the one input goes to (HMP mouse_set)
  move DX DY             relative motion (QEMU's directions: +y down)
  btn left|right|middle 0|1
  wheel N                N notches up (N < 0: down)
  key QCODE              press and release a key (the PS/2 keyboard: no other keyboard)
  unplug usb0            device_del the USB mouse on root port 1 (id mouse0)
  plug usb0              device_add it again on the same port

Mice are told apart by their index in "info mice": the PS/2 mouse by name, the USB
mice in creation order (usb0 = mouse0 on root port 1, usb1 = mouse1 behind the hub).
"""
import json, socket, sys, time

qmp_path, ctl_path = sys.argv[1], sys.argv[2]

def connect(path):
    for _ in range(1200):  # QEMU creates the sockets at startup
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    sys.exit("qmp-mouse: no socket at " + path)

ctl = connect(ctl_path).makefile("r", encoding="latin-1")
f = connect(qmp_path).makefile("rw")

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
            if "error" in r:
                print("qmp-mouse: %s: %s" % (execute, r["error"]), file=sys.stderr)
            return r

def hmp(line):
    return cmd("human-monitor-command", **{"command-line": line}).get("return", "")

def mice():
    """[(index, name)] from 'info mice' ("* Mouse #2: QEMU HID Mouse")."""
    out = []
    for l in hmp("info mice").splitlines():
        l = l.strip().lstrip("*").strip()
        if l.startswith("Mouse #"):
            num, name = l[len("Mouse #"):].split(":", 1)
            out.append((int(num), name.strip()))
    return out

def send(*events):
    cmd("input-send-event", events=list(events))

try:
    f.readline()  # greeting
    cmd("qmp_capabilities")
    found = mice()
    idx = {}
    for i, n in found:
        if "PS/2" in n:
            idx["ps2"] = i
    for k, i in zip(("usb0", "usb1"), sorted(i for i, n in found if "PS/2" not in n)):
        idx[k] = i
    print("qmp-mouse: mice %s -> %s" % (found, idx), file=sys.stderr)
    for line in ctl:
        w = line.split()
        if not w:
            continue
        if w[0] == "sel":
            hmp("mouse_set %d" % idx[w[1]])
        elif w[0] == "move":
            send({"type": "rel", "data": {"axis": "x", "value": int(w[1])}},
                 {"type": "rel", "data": {"axis": "y", "value": int(w[2])}})
        elif w[0] == "btn":
            send({"type": "btn", "data": {"down": w[2] == "1", "button": w[1]}})
        elif w[0] == "wheel":
            b = "wheel-up" if int(w[1]) > 0 else "wheel-down"
            for _ in range(abs(int(w[1]))):
                send({"type": "btn", "data": {"down": True, "button": b}})
                send({"type": "btn", "data": {"down": False, "button": b}})
        elif w[0] == "key":
            for down in (True, False):
                send({"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": w[1]}}})
                time.sleep(0.05)
        elif w[0] == "unplug" and w[1] == "usb0":
            cmd("device_del", id="mouse0")
            idx.pop("usb0", None)
        elif w[0] == "plug" and w[1] == "usb0":
            before = {i for i, _ in mice()}
            for _ in range(100):  # the old device may take a moment to go
                if "error" not in cmd("device_add", driver="usb-mouse", id="mouse0", bus="xhci.0", port="1"):
                    break
                time.sleep(0.05)
            new = [i for i, _ in mice() if i not in before]
            if new:
                idx["usb0"] = new[0]
            print("qmp-mouse: usb0 is mouse #%s" % idx.get("usb0"), file=sys.stderr)
        else:
            print("qmp-mouse: unknown command %r" % line, file=sys.stderr)
except (EOFError, OSError, ValueError, KeyError) as e:
    if not isinstance(e, (EOFError, OSError)):
        print("qmp-mouse: %r" % e, file=sys.stderr)
