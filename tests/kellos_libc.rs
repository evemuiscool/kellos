//! The Kellos C library (tools/build-kellos-libc.sh: musl 1.2.5 + the Kellos patch).
//! Programs built against it are Kellos-native with nothing added (its start files
//! carry the Kellos ABI note) and dynamic ones use its dynamic linker,
//! /lib/ld-kellos-x86_64.so.1; musl's /lib/ld-musl-x86_64.so.1 and the programs using
//! it stay as they were, Linux. The programs (tools/build-dynamic.sh):
//! user/kellos/kclibtest.c as kclibtest (dynamic) and kclibtest-static, and
//! user/kellos/kplugin.c as /usr/lib/kplugin.so.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{entry_point, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn have(path: &str) -> bool {
    let ok = programs::ROOT_FILES.iter().any(|(p, _, _)| *p == path);
    if !ok { serial_println!("(skipped: no {}; run tools/build-dynamic.sh)", path); }
    ok
}

/// Run a shell script with /bin/sh (BusyBox ash, a static musl program: Linux).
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

const LDSO: &str = "/lib/ld-kellos-x86_64.so.1";

#[test_case]
fn dynamic_program_is_kellos() {
    if !have("/usr/bin/kclibtest") { return; }
    let (st, out) = sh("kclibtest; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["kclibtest self abi=kellos interp=/lib/ld-kellos-x86_64.so.1\n",
                   "kclibtest file io ok\n",
                   "kclibtest threads ok: 4 threads, counter 40000, 4 saw abi=kellos\n",
                   "kclibtest dlopen ok: kplugin_compute(6)=19,20, built for kellos libc\n",
                   "kclibtest child abi=kellos\n",
                   "kclibtest all ok\nexit=0"]);
    assert!(!out.contains("FAIL") && !out.contains("abi=linux"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn static_program_is_kellos() {
    if !have("/usr/bin/kclibtest-static") { return; }
    let (st, out) = sh("kclibtest-static; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["kclibtest-static self abi=kellos interp=none\n",
                   "kclibtest-static file io ok\n",
                   "kclibtest-static threads ok: 4 threads, counter 40000, 4 saw abi=kellos\n",
                   "kclibtest-static child abi=kellos\n",
                   "kclibtest-static all ok\nexit=0"]);
    assert!(!out.contains("FAIL") && !out.contains("abi=linux"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn dynamic_linker_run_as_command() {
    if !have(LDSO) || !have("/usr/bin/kclibtest") { return; }
    // libc.so is branded too: run as a command (the main executable), the Kellos
    // dynamic linker is a Kellos process, and so is the program it loads.
    let (st, out) = sh("/lib/ld-kellos-x86_64.so.1 /usr/bin/kclibtest; echo \"exit=$?\"\n\
                        /lib/ld-kellos-x86_64.so.1; echo \"usage=$?\"\nexit 0\n");
    expect(&out, &["kclibtest self abi=kellos", "kclibtest all ok\nexit=0",
                   "Kellos libc, based on musl (x86_64)\nVersion 1.2.5", "usage=1"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn linux_programs_stay_linux() {
    if !have(LDSO) || !have("/usr/bin/dynabi") || !have("/lib/ld-musl-x86_64.so.1") { return; }
    // musl's dynamic linker is still there and its programs are still Linux, also when
    // started from a Kellos libc program (and the other way round).
    let (st, out) = sh("dynabi; echo \"l=$?\"\n\
                        kclibtest exec /usr/bin/dynabi; echo \"kl=$?\"\n\
                        abitest exec /usr/bin/kclibtest-static; echo \"lk=$?\"\n\
                        kclibtest-static exec /bin/grep Abi /proc/self/status; echo \"kbb=$?\"\nexit 0\n");
    expect(&out, &["dyn self abi=linux\nhello, dynabi, from libdemo.so\ndyn child abi=linux\ndyn done\nlibdemo: destructor ran\nl=0",
                   "kclibtest self abi=kellos interp=/lib/ld-kellos-x86_64.so.1\ndyn self abi=linux", "kl=0",
                   "abitest self abi=linux\nkclibtest-static self abi=kellos interp=none\n", "lk=0",
                   "kclibtest-static self abi=kellos interp=none\nAbi:\tlinux\nkbb=0"]);
    assert_eq!(st, exited(0), "{}", out);
}
