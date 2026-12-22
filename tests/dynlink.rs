//! Dynamic linking: PIE executables, PT_INTERP and the aux vector, with musl's dynamic
//! linker and libraries embedded in the kernel (tools/build-dynamic.sh) and glibc
//! installed on the test disk (tools/install-glibc.sh). Each part is skipped when its
//! files aren't there.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{ext2, vfs, programs, serial_println, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn have_musl() -> bool {
    let ok = programs::ROOT_FILES.iter().any(|(p, _, _)| *p == "/lib/ld-musl-x86_64.so.1");
    if !ok { serial_println!("(skipped: run tools/build-dynamic.sh)"); }
    ok
}

fn have_glibc() -> bool {
    let ok = ext2::with(|fs| fs.walk(&[String::from("lib64"), String::from("ld-linux-x86-64.so.2")]).map(|_| ())).is_ok();
    if !ok { serial_println!("(skipped: glibc not on the test disk; run tools/install-glibc.sh target/test-disk.img)"); }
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
fn musl_dynamic_program() {
    if !have_musl() { return; }
    let (st, out) = sh("dynhello one; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["hello, kellos, from libdemo.so", "ctor=1 counter=41", "tls=101,102", "apply=43",
                   "alloc=zzzzz", "phdr_libdemo=1", "pie=1 at_base=1 execfn=/usr/bin/dynhello",
                   "argc=2 argv0=dynhello", "libdemo: destructor ran", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn musl_dlopen() {
    if !have_musl() { return; }
    let (st, out) = sh("dltest; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["plugin_loaded=1", "compute=37,38", "missing=null", "nothere=null",
                   "plugin: destructor ran", "dltest done", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn musl_ldso_run_directly() {
    // The dynamic linker as a command (an ET_DYN without PT_INTERP): it loads the
    // program itself. Also `ldd` (musl's ldso does it when called as ldd).
    if !have_musl() { return; }
    let (st, out) = sh("/lib/ld-musl-x86_64.so.1 /usr/bin/dynhello two three; echo \"exit=$?\"\n\
                        ln -s /lib/ld-musl-x86_64.so.1 /tmp/ldd; /tmp/ldd /usr/bin/dynhello\nexit 0\n");
    expect(&out, &["hello, kellos, from libdemo.so", "argc=3", "exit=0", "libdemo.so => /usr/lib/libdemo.so"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn exec_errors() {
    // A missing interpreter is ENOENT (like Linux), a broken one ELIBBAD; the shell says so.
    if !have_musl() { return; }
    let (st, out) = sh("cp /usr/bin/dynhello /tmp/x\n\
                        sed -i 's|/lib/ld-musl-x86_64.so.1|/lib/ld-nowhere-x86.so.1|' /tmp/x\n\
                        /tmp/x; echo \"noent=$?\"\n\
                        exit 0\n");
    expect(&out, &["noent=127"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn glibc_program() {
    if !have_glibc() { return; }
    let (st, out) = sh("ghello x y; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["glibc 2.", "hello, argc=3", "sqrt=1.4142", "dlopen cos(0)=1.0", "dlerror=set", "sorted=1359",
                   "tls=6", "libm_loaded=1", "at_base=1 execfn=/disk/bin/ghello", "heap ok pid_ok=1", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn glibc_cxx() {
    if !have_glibc() { return; }
    let (st, out) = sh("gxx; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["c++ static init", "shapes square,rect total=19", "map a1b2c3", "caught: boom from depth",
                   "out_of_range ok", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn glibc_host_programs() {
    // Debian's own coreutils, if tools/install-glibc.sh was given them.
    if !have_glibc() { return; }
    let (st, out) = sh("cd /disk/bin; [ -x ls ] || { echo skip; exit 0; }\n\
                        ./ls -ld /lib64; echo \"ls=$?\"\n\
                        printf 'b\\nc\\na\\n' | ./sort; echo \"sort=$?\"\n\
                        ./stat -c '%s %F' /etc/hostname; echo \"stat=$?\"\nexit 0\n");
    if out.contains("\nskip") { return; }
    expect(&out, &[" /lib64\nls=0", "ls=0", "a\nb\nc", "sort=0", "7 regular file", "stat=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// glibc's directories are real ones here, not links into /disk, and the system gets an
/// id that stays the same.
#[test_case]
fn debian_paths_and_machine_id() {
    if !have_glibc() { return; }
    kellos::persist::machine_id().unwrap();
    let (st, out) = sh("cp /etc/machine-id /tmp/mid; wc -c < /etc/machine-id; grep -cE '^[0-9a-f]{32}$' /etc/machine-id\n\
        for d in /lib64 /lib/x86_64-linux-gnu; do echo \"$d=$(realpath $d)\"; done\n\
        realpath /lib64/ld-linux-x86-64.so.2; cat /etc/ld.so.conf.d/kellos.conf; ghello >/dev/null; echo \"ghello=$?\"\nexit 0\n");
    kellos::persist::machine_id().unwrap();
    let (_, same) = sh("cmp /etc/machine-id /tmp/mid; echo \"same=$?\"; rm /tmp/mid\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    for w in ["33\n1\n", "/lib64=/lib64\n", "/lib/x86_64-linux-gnu=/lib/x86_64-linux-gnu\n", "\n/lib64/ld-linux-x86-64.so.2\n",
              "/lib/i386-linux-gnu\n", "ghello=0"] {
        assert!(out.contains(w), "missing {:?} in:\n{}", w, out);
    }
    assert!(same.contains("same=0"), "{}", same);
}
