//! CPython 3.13 (static musl build, installed on the disk at /disk) running on rust-os.
//! Skipped when Python hasn't been built (tools/build-python.sh).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{ext2, vfs, net, programs, serial_println, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    net::init().expect("no network");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn have_python() -> bool {
    let ok = ext2::with(|fs| fs.walk(&[String::from("bin"), String::from("python3")]).map(|_| ())).is_ok();
    if !ok { serial_println!("(skipped: Python not installed; run tools/build-python.sh)"); }
    ok
}

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

#[test_case]
fn python_hello() {
    if !have_python() { return; }
    let (st, out) = sh("python3 -c 'import sys; print(\"hello from\", sys.platform, sys.version_info[:2])'\nexit $?\n");
    expect(&out, &["hello from linux (3, 13)"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_threading() {
    if !have_python() { return; }
    let (st, out) = sh("python3 -c 'import threading, concurrent.futures as cf; r = []; l = threading.Lock(); \
ts = [threading.Thread(target=lambda i=i: (l.acquire(), r.append(i), l.release())) for i in range(8)]; \
[t.start() for t in ts]; [t.join() for t in ts]; print(\"threads\", sorted(r) == list(range(8)), threading.active_count()); \
print(\"pool\", sum(cf.ThreadPoolExecutor(4).map(lambda x: x * x, range(100))))'\nexit $?\n");
    expect(&out, &["threads True 1", "pool 328350"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// AF_UNIX through CPython (musl libc): socketpair, a threaded server on a path, fd passing
/// (socket.send_fds/recv_fds), and a datagram pair.
#[test_case]
fn python_unix_sockets() {
    if !have_python() { return; }
    let (st, out) = sh(r#"cat > /tmp/u.py <<'PY'
import socket, os, threading
a, b = socket.socketpair()
got = bytearray()
def reader():
    while len(got) < 300000: got.extend(b.recv(65536))
t = threading.Thread(target=reader); t.start()
a.sendall(b"x" * 300000)  # more than the socket buffer: blocks until the reader drains it
t.join()
print("pair", len(got))
path = "/tmp/py.sock"
if os.path.exists(path): os.unlink(path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(path); srv.listen(1)
def serve():
    c, _ = srv.accept()
    c.sendall(c.recv(100).upper()); c.close()
th = threading.Thread(target=serve); th.start()
cl = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); cl.connect(path)
cl.sendall(b"hello"); print("server", cl.recv(100), cl.recv(100)); th.join()
r, w = os.pipe()
socket.send_fds(a, [b"fd"], [w]); os.close(w)
msg, fds, flags, addr = socket.recv_fds(b, 10, 4)
os.write(fds[0], b"through"); os.close(fds[0])
print("fds", msg, os.read(r, 20))
d1, d2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
d1.send(b"one"); d1.send(b"two")
print("dgram", d2.recv(10), d2.recv(10))
print("peercred", cl.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)[:4] == os.getpid().to_bytes(4, "little"))
PY
python3 /tmp/u.py
exit $?
"#);
    expect(&out, &["pair 300000", "server b'HELLO' b''", "fds b'fd' b'through'", "dgram b'one' b'two'", "peercred True"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_stdlib_and_files() {
    if !have_python() { return; }
    let (st, out) = sh(r#"cat > /tmp/t.py <<'PY'
import json, re, math, random, hashlib, zlib, datetime, collections, itertools, decimal, fractions, os, time, struct, base64, textwrap, dataclasses, functools, statistics
@dataclasses.dataclass
class P:
    x: int
    y: int
print("json", json.dumps({"a": [1, 2, {"b": None}]}, sort_keys=True))
print("re", re.findall(r"\d+", "a1b22c333"))
print("math", math.factorial(20), round(math.pi, 5))
print("hash", hashlib.sha256(b"rust-os").hexdigest()[:16])
print("zlib", len(zlib.compress(b"a" * 10000)))
print("dec", decimal.Decimal(1) / decimal.Decimal(7))
print("frac", fractions.Fraction(3, 4) + fractions.Fraction(1, 4))
print("dc", P(1, 2))
print("stats", statistics.mean([1, 2, 3, 4]))
print("counter", collections.Counter("mississippi").most_common(2))
print("big", 2 ** 200 % 1000007)
os.makedirs("/disk/pytest/sub", exist_ok=True)
with open("/disk/pytest/sub/f.txt", "w") as f:
    f.write("line1\nline2\n")
print("read", open("/disk/pytest/sub/f.txt").read().split())
print("listdir", sorted(os.listdir("/disk/pytest")))
print("walk", [(d, sorted(fs)) for d, _, fs in os.walk("/disk/pytest")])
print("stat", os.stat("/disk/pytest/sub/f.txt").st_size)
t0 = time.monotonic(); time.sleep(0.2); dt = time.monotonic() - t0
print("sleep ok", 0.15 < dt < 1.0)
print("year ok", datetime.datetime.now().year >= 2024)
print("cwd", os.getcwd(), "pid ok", os.getpid() > 0)
PY
python3 /tmp/t.py
exit $?
"#);
    expect(&out, &["json {\"a\": [1, 2, {\"b\": null}]}", "re ['1', '22', '333']", "math 2432902008176640000 3.14159",
                   "dec 0.1428571428571428571428571429", "frac 1", "dc P(x=1, y=2)", "stats 2.5",
                   "counter [('i', 4), ('s', 4)]", "read ['line1', 'line2']", "listdir ['sub']",
                   "stat 12", "sleep ok True", "year ok True", "cwd / pid ok True"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_scripts_processes_and_errors() {
    if !have_python() { return; }
    let (st, out) = sh(r#"cat > /tmp/s.py <<'PY'
#!/disk/bin/python3
import sys, subprocess, os
print("argv", sys.argv[1:])
r = subprocess.run(["echo", "from", "child"], capture_output=True, text=True)
print("sub", r.returncode, r.stdout.strip())
r = subprocess.run("echo piped | tr a-z A-Z", shell=True, capture_output=True, text=True)
print("shell", r.stdout.strip())
print("env", os.environ.get("OS"))
r, w = os.pipe()
pid = os.fork()
if pid == 0:
    os.write(w, b"forked hi"); os._exit(3)
os.close(w)
print("fork", os.read(r, 100).decode(), os.waitpid(pid, 0)[1] >> 8)
line = sys.stdin.readline().strip()
print("stdin", line)
raise SystemExit(5)
PY
chmod +x /tmp/s.py
echo typed-input | /tmp/s.py a b
echo "exit=$?"
NO_COLOR=1 python3 -c 'import nosuchmodule'
echo "exit=$?"
NO_COLOR=1 python3 -c '1/0'
exit 0
"#);
    expect(&out, &["argv ['a', 'b']", "sub 0 from child", "shell PIPED", "env rust-os", "fork forked hi 3",
                   "stdin typed-input", "exit=5", "ModuleNotFoundError: No module named 'nosuchmodule'", "exit=1",
                   "ZeroDivisionError: division by zero"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_sockets_over_loopback() {
    if !have_python() { return; }
    let (st, out) = sh(r#"cat > /tmp/n.py <<'PY'
import socket, os
srv = socket.socket(); srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 8123)); srv.listen()
if os.fork() == 0:
    c = socket.create_connection(("127.0.0.1", 8123)); c.sendall(b"ping"); print("client got", c.recv(10)); os._exit(0)
conn, addr = srv.accept()
conn.sendall(conn.recv(10).upper()); conn.close(); os.wait()
import urllib.parse; print("urllib ok", urllib.parse.urlparse("http://x/y?z=1").query)
PY
python3 /tmp/n.py
exit $?
"#);
    expect(&out, &["client got b'PING'", "urllib ok z=1"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_asyncio_on_epoll() {
    if !have_python() { return; }
    let (st, out) = sh(r#"cat > /tmp/a.py <<'PY'
import asyncio, selectors, select
print("selector", type(selectors.DefaultSelector()).__name__)
async def handle(r, w):
    while data := await r.readline():
        w.write(data.upper()); await w.drain()
    w.close()
async def client(i):
    r, w = await asyncio.open_connection("127.0.0.1", 8124)
    got = []
    for j in range(20):
        w.write(f"c{i} m{j}\n".encode()); await w.drain()
        got.append(await r.readline())
    w.close(); await w.wait_closed()
    return got[-1].decode().strip()
async def main():
    srv = await asyncio.start_server(handle, "127.0.0.1", 8124)
    res = await asyncio.gather(*(client(i) for i in range(8)))
    await asyncio.wait_for(asyncio.sleep(0.05), 1)
    p = await asyncio.create_subprocess_exec("echo", "child", stdout=asyncio.subprocess.PIPE)
    print("sub", (await p.communicate())[0].decode().strip(), p.returncode)
    srv.close(); await srv.wait_closed()
    print("echoed", res[0], res[7], len(res))
asyncio.run(main())
PY
python3 /tmp/a.py
exit $?
"#);
    expect(&out, &["selector EpollSelector", "sub child 0", "echoed C0 M19 C7 M19 8"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_interactive_repl() {
    if !have_python() { return; }
    // `; exit 0` on the same line: the new REPL reads the tty in raw mode and would swallow
    // a separate line meant for the shell.
    let (st, out) = sh("python3 -i -q; exit 0\nx = 6 * 7\nprint('answer', x)\ndef sq(n):\n    return n * n\n\nsq(12)\nexit()\n");
    expect(&out, &["answer 42", "144"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn python_sqlite_and_curses() {
    if !have_python() { return; }
    let (st, out) = sh(r#"python3 -c '
import sqlite3, curses
db = sqlite3.connect("/disk/test.db")
db.execute("create table if not exists t(name text, n int)")
db.executemany("insert into t values (?, ?)", [("a", 1), ("b", 2), ("c", 3)])
db.commit()
print("sqlite", sqlite3.connect("/disk/test.db").execute("select count(*), sum(n) from t").fetchone())
curses.setupterm(); print("terminfo", curses.tigetnum("cols") > 0)
'
exit $?
"#);
    expect(&out, &["sqlite (3, 6)", "terminfo True"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Performance canary (not asserted): warm `python3 -c pass` start-up time.
#[test_case]
fn python_startup_time() {
    if !have_python() { return; }
    sh("python3 -c pass\nexit 0\n"); // warm the exec cache and disk blocks
    let mut best = u64::MAX;
    let irqs = || { use core::sync::atomic::Ordering::Relaxed;
        rust_os::interrupts::COUNTS[rust_os::lapic::TIMER_VECTOR as usize].load(Relaxed) };
    let (n0, h0) = (rust_os::process::IDLE_NS.load(core::sync::atomic::Ordering::Relaxed), rust_os::process::IDLE_HLTS.load(core::sync::atomic::Ordering::Relaxed));
    let (i0, f0, k0) = (irqs(), rust_os::timer::FIRED.load(core::sync::atomic::Ordering::Relaxed), rust_os::task::timer::ticks());
    for _ in 0..3 {
        let t0 = rust_os::time::monotonic_ns();
        let (st, out) = sh("python3 -c pass\nexit $?\n");
        assert_eq!(st, exited(0), "{}", out);
        best = best.min((rust_os::time::monotonic_ns() - t0) / 1_000_000);
    }
    serial_println!("[perf] python3 -c pass (incl. sh): best of 3 = {} ms ({} timer irqs, {} timers fired, {} ticks, idle {} ms in {} halts, for all 3)", best,
        irqs() - i0, rust_os::timer::FIRED.load(core::sync::atomic::Ordering::Relaxed) - f0, rust_os::task::timer::ticks() - k0,
        (rust_os::process::IDLE_NS.load(core::sync::atomic::Ordering::Relaxed) - n0) / 1_000_000, rust_os::process::IDLE_HLTS.load(core::sync::atomic::Ordering::Relaxed) - h0);
}
