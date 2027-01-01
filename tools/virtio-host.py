#!/usr/bin/env python3
"""The host's side of the virtio tests (tests/virtio/common.rs, tools/runner.sh).

  virtio-host.py <qmp-socket> <prefix>

Sockets: <prefix>.ctl (the guest's debugcon port 0xE9: commands, one per line),
<prefix>.port (the virtio port org.kellos.test: answers go back there, and what the
guest writes to it is echoed in capitals) and <prefix>.hvc (/dev/hvc0). Commands:

  key QCODE | rel DX DY | btn 0|1 | abs X Y    input events
  balloon MIB              the memory the guest should have
  link on|off              the network cable
  hvc TEXT                 type a line on /dev/hvc0
  seen TEXT                answer "yes" once TEXT was printed on /dev/hvc0, or "no" (5 s)
  pixel X Y                answer with the screen's size and the pixel's colour
  http N                   serve N bytes over HTTP; answer with the port and their MD5
  sh COMMAND               run a shell command in the shared directory (<prefix>-share);
                           answer with its output, on one line
  vsock-echo               echo in capitals on a vsock port; answer with the port
  vsock-send PORT N        send N bytes to the guest's vsock port, answer "same" if they
                           come back unchanged
"""
import hashlib, http.server, json, os, random, re, socket, subprocess, sys, threading, time

qmp_path, prefix = sys.argv[1], sys.argv[2]
guest_cid = int(sys.argv[3]) if len(sys.argv) > 3 else 0

def connect(path):
    for _ in range(1200):  # QEMU creates the sockets at startup
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    sys.exit("virtio-host: no socket at " + path)

ctl = connect(prefix + ".ctl").makefile("r", encoding="latin-1")
port = connect(prefix + ".port")
hvc = connect(prefix + ".hvc")
f = connect(qmp_path).makefile("rw")
printed = bytearray()

def read_hvc():
    while True:
        try: b = hvc.recv(4096)
        except OSError: return
        if not b: return
        printed.extend(b)

def echo():
    while True:
        try: b = port.recv(65536)
        except OSError: return
        if not b: return
        port.sendall(b.upper())

def cmd(execute, **arguments):
    msg = {"execute": execute}
    if arguments: msg["arguments"] = arguments
    f.write(json.dumps(msg) + "\n")
    f.flush()
    while True:  # skip asynchronous events until our reply
        line = f.readline()
        if not line: raise EOFError
        r = json.loads(line)
        if "error" in r: print("virtio-host: %s: %s" % (execute, r["error"]), file=sys.stderr)
        if "return" in r or "error" in r: return r

def send(*events): cmd("input-send-event", events=list(events))
def axis(kind, x, y):
    return [{"type": kind, "data": {"axis": a, "value": int(v)}} for a, v in (("x", x), ("y", y))]
def answer(s): port.sendall((s + "\n").encode())

def serve(n):
    data = random.Random(n).randbytes(n)
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", str(n))
            self.end_headers()
            self.wfile.write(data)
        def log_message(self, *a): pass
    s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    return s.server_address[1], hashlib.md5(data).hexdigest()

def vsock_echo():
    s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    s.bind((socket.VMADDR_CID_ANY, socket.VMADDR_PORT_ANY))
    s.listen(4)
    def run():
        while True:
            c, who = s.accept()
            if who[0] != guest_cid: c.close(); continue
            def one(c=c):
                while True:
                    b = c.recv(65536)
                    if not b: break
                    c.sendall(b.upper())
                c.close()
            threading.Thread(target=one, daemon=True).start()
    threading.Thread(target=run, daemon=True).start()
    return s.getsockname()[1]

def vsock_send(port, n):
    data = random.Random(n).randbytes(n)
    c = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
    c.settimeout(20)
    c.connect((guest_cid, port))
    def write():
        c.sendall(data)
        c.shutdown(socket.SHUT_WR)
    threading.Thread(target=write, daemon=True).start()
    back = bytearray()
    while True:
        b = c.recv(65536)
        if not b: break
        back += b
    return "same" if back == data else "different: %d bytes" % len(back)

def pixel(x, y):
    path = prefix + ".ppm"
    cmd("screendump", filename=path)
    d = open(path, "rb").read()
    m = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255\s", d)
    w, h = int(m[1]), int(m[2])
    at = m.end() + 3 * (y * w + x)
    os.remove(path)
    return "%dx%d %s" % (w, h, d[at:at + 3].hex())

for t in (read_hvc, echo): threading.Thread(target=t, daemon=True).start()
try:
    f.readline()  # greeting
    cmd("qmp_capabilities")
    for line in ctl:
        w = line.split()
        if not w: continue
        rest = line.strip().partition(" ")[2]
        if w[0] == "key":
            for down in (True, False):
                send({"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": w[1]}}})
                time.sleep(0.05)
        elif w[0] == "rel": send(*axis("rel", w[1], w[2]))
        elif w[0] == "abs": send(*axis("abs", w[1], w[2]))
        elif w[0] == "btn": send({"type": "btn", "data": {"down": w[1] == "1", "button": "left"}})
        elif w[0] == "balloon": cmd("balloon", value=int(w[1]) << 20)
        elif w[0] == "link": cmd("set_link", name="nic0", up=w[1] == "on")
        elif w[0] == "hvc": hvc.sendall(rest.encode() + b"\r")
        elif w[0] == "seen":
            end = time.time() + 5
            while rest.encode() not in printed and time.time() < end: time.sleep(0.02)
            answer("yes" if rest.encode() in printed else "no")
        elif w[0] == "pixel": answer(pixel(int(w[1]), int(w[2])))
        elif w[0] == "http": answer("%d %s" % serve(int(w[1])))
        elif w[0] == "sh":
            r = subprocess.run(rest, shell=True, cwd=prefix + "-share", stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            answer(" ".join(r.stdout.split()) or "-")
        elif w[0] == "vsock-echo": answer(str(vsock_echo()))
        elif w[0] == "vsock-send":
            try: answer(vsock_send(int(w[1]), int(w[2])))
            except OSError as e: answer("error: %s" % e)
        else: print("virtio-host: unknown command %r" % line, file=sys.stderr)
except (EOFError, OSError): pass
