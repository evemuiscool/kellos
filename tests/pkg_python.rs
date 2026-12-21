//! Python as a package (kpkg's recipes/python.sh): `kpkg install python` onto the data
//! partition of a USB stick, from a signed repository over HTTPS (tools/runner.sh
//! pkg_python*), then its extension modules, TLS, pip and venv.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::drivers::usb;
use kellos::process::{self, exited};
use kellos::vfs::{self, mount};
use kellos::{entry_point, ext2, net, persist, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    serial_println!("[test] usb: {}", usb::init());
    serial_println!("[test] net: {:?}", net::init());
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    serial_println!("{}", out.escape_ascii());
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

#[test_case]
fn a_install_python() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("kpkg install python && kpkg info python && ls -l /usr/local/bin/python3 /etc/ssl/cert.pem\nexit $?\n");
    expect(&out, &["installed ca-certificates", "installed python 3.13", "runtime:   kellos"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// The interpreter, and the extension modules it dlopen()s with the libraries linked
/// into them: OpenSSL (verifying the test server's certificate), libffi (calling the C
/// library), SQLite, zlib, bzip2, xz, readline, curses, decimal, expat.
#[test_case]
fn b_modules() {
    let (st, out) = sh("cat > /root/t.py <<'PY'\n\
import sys, ssl, socket, ctypes, sqlite3, zlib, bz2, lzma, readline, curses, decimal, hashlib, json, xml.etree.ElementTree as ET\n\
print('version', sys.version.split()[0], sys.platform)\n\
libc = ctypes.CDLL(None)\n\
print('strlen', libc.strlen(b'kellos'))\n\
db = sqlite3.connect(':memory:'); print('sqlite', db.execute('select 6*7').fetchone()[0])\n\
d = b'kellos' * 100\n\
print('compress', zlib.decompress(zlib.compress(d)) == d, bz2.decompress(bz2.compress(d)) == d, lzma.decompress(lzma.compress(d)) == d)\n\
print('decimal', decimal.Decimal('0.1') + decimal.Decimal('0.2'))\n\
print('sha256', hashlib.sha256(b'kellos').hexdigest()[:16])\n\
print('xml', ET.fromstring('<a><b>x</b></a>').find('b').text)\n\
print('cafile', ssl.get_default_verify_paths().cafile)\n\
print('default cas', ssl.create_default_context().cert_store_stats()['x509_ca'] > 100)\n\
ctx = ssl.create_default_context(cafile='/etc/kpkg/ca/test.pem')\n\
t = ctx.wrap_socket(socket.create_connection(('10.0.2.100', 443)), server_hostname='10.0.2.100')\n\
t.sendall(b'GET /p/index.json HTTP/1.0\\r\\nHost: 10.0.2.100\\r\\n\\r\\n')\n\
print('tls', t.version(), t.recv(64).split(b'\\r\\n')[0].decode()); t.close()\n\
print('openssl', ssl.OPENSSL_VERSION)\n\
PY\npython3 /root/t.py\nexit $?\n");
    expect(&out, &["version 3.13.", "strlen 6", "sqlite 42", "compress True True True", "decimal 0.3",
                   "sha256 ", "xml x", "cafile /etc/ssl/cert.pem", "default cas True", "tls TLSv1.3 HTTP/1.", " 200 ",
                   "openssl OpenSSL 3."]);
    assert_eq!(st, exited(0), "{}", out);
}

/// pip installs a wheel into /usr/local (not /opt/python, which is kpkg's) and removes
/// it again; a venv works.
#[test_case]
fn c_pip_and_venv() {
    let (st, out) = sh("set -e\ncd /root\npip --version\n\
python3 - <<'PY'\n\
import zipfile\n\
z = zipfile.ZipFile('kgreet-1.0-py3-none-any.whl', 'w')\n\
z.writestr('kgreet.py', 'def hi(): return \"hello from a wheel\"\\n')\n\
z.writestr('kgreet-1.0.dist-info/METADATA', 'Metadata-Version: 2.1\\nName: kgreet\\nVersion: 1.0\\n')\n\
z.writestr('kgreet-1.0.dist-info/WHEEL', 'Wheel-Version: 1.0\\nGenerator: test\\nRoot-Is-Purelib: true\\nTag: py3-none-any\\n')\n\
z.writestr('kgreet-1.0.dist-info/RECORD', '')\n\
z.close()\n\
PY\n\
pip install -q --no-index --disable-pip-version-check ./kgreet-1.0-py3-none-any.whl\n\
ls /usr/local/lib/python3.13/site-packages/kgreet.py\n\
cd /; python3 -c 'import kgreet; print(kgreet.hi())'\n\
pip uninstall -q -y kgreet\n\
[ ! -e /usr/local/lib/python3.13/site-packages/kgreet.py ] && echo wheel-gone\n\
python3 -m venv --without-pip /root/venv\n\
/root/venv/bin/python -c 'import sys; print(\"venv\", sys.prefix)'\nexit 0\n");
    expect(&out, &["pip 2", "from /opt/python/lib/python3.13/site-packages/pip", "hello from a wheel",
                   "wheel-gone", "venv /root/venv"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn d_remove() {
    let (st, out) = sh("kpkg remove python || exit 1\n[ ! -e /opt/python ] && [ ! -e /usr/local/bin/python3 ] && echo python-gone\nexit 0\n");
    expect(&out, &["removed python", "python-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
