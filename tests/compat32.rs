//! 32-bit programs (src/compat, docs/abi32.md): the native Kellos 32-bit ABI
//! (user/c32/kel32test.c), Linux's i386 ABI (user/c32/lin32test.c, which passes on a
//! Linux host too), `int 0x80` from 64-bit code (user/c/int80test.c), and unmodified
//! i386 glibc programs from the test disk (tools/install-glibc32.sh).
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
use kellos::{entry_point, ext2, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    let _ = ext2::init();
    process::init();
    kellos::net::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn have(name: &str) -> bool {
    let ok = programs::PROGRAMS.iter().any(|(n, _)| *n == name);
    if !ok { serial_println!("(skipped: no {}; the host's gcc lacks -m32)", name); }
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
fn linux_i386() {
    if !have("lin32test") { return; }
    let (st, out) = sh("lin32test; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["lin32test ok ", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn kellos_native_32() {
    if !have("kel32test") { return; }
    let (st, out) = sh("kel32test; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["kel32test ok ", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn unknown_abi_version_refused() {
    if !have("kel32test-v99") { return; }
    let (_, out) = sh("abitest exec /usr/bin/kel32test-v99; echo \"rc=$?\"\nexit 0\n");
    expect(&out, &["abitest execve failed: 8\nrc=1"]);
}

#[test_case]
fn int80_from_64_bit_code() {
    if !have("lin32test") { return; } // it runs it
    let (st, out) = sh("int80test; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["int80test ok", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Several at once on several CPUs, next to 64-bit programs: segments and TLS
/// descriptors are switched with the task.
#[test_case]
fn mixed_word_sizes_in_parallel() {
    if !have("lin32test") { return; }
    let (st, out) = sh("for i in 1 2 3 4; do mkdir -p /tmp/c$i; (cd /tmp/c$i; exec kel32test) & int80test & done; wait; echo all=$?\nexit 0\n");
    assert_eq!(out.matches("kel32test ok ").count(), 4, "{}", out);
    assert_eq!(out.matches("int80test ok").count(), 4, "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

/// Unmodified i386 glibc programs, on the test disk.
fn have_glibc() -> bool {
    let ok = ext2::with(|fs| fs.walk(&[String::from("bin"), String::from("g32test")]).map(|_| ())).is_ok();
    if !ok { serial_println!("(skipped: no i386 glibc on the test disk; run tools/install-glibc32.sh)"); }
    ok
}

#[test_case]
fn glibc_program() {
    if !have_glibc() { return; }
    let (st, out) = sh("ghello32 x y; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["glibc 2.", "hello, argc=3", "sqrt=1.4142", "dlopen cos(0)=1.0", "dlerror=set", "sorted=1359",
                   "tls=6", "libm_loaded=1", "at_base=1 execfn=/disk/bin/ghello32", "heap ok pid_ok=1", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn glibc_cxx() {
    if !have_glibc() { return; }
    let (_, out) = sh("gxx32; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["c++ static init", "map a1b2c3", "caught: boom from depth", "out_of_range ok", "exit=0"]);
}

#[test_case]
fn glibc_calls() {
    if !have_glibc() { return; }
    let (_, out) = sh("g32test; echo \"old=$?\"; g32test-lfs; echo \"lfs=$?\"\nexit 0\n");
    expect(&out, &["g32test off_t=4 time_t=4 ok", "old=0", "g32test off_t=8 time_t=8 ok", "lfs=0"]);
}

#[test_case]
fn glibc_threads() {
    if !have_glibc() { return; }
    let (_, out) = sh("gthreads32 all; echo \"exit=$?\"\nexit 0\n");
    assert!(!out.contains("FAIL"), "{}", out);
    expect(&out, &["threadtest: all ok", "exit=0"]);
}

#[test_case]
fn glibc_thread_endings() {
    if !have_glibc() { return; }
    let (_, out) = sh("P=gthreads32; $P exitgroup; echo \"exitgroup=$?\"; $P mainexit; echo \"mainexit=$?\"\n\
                       $P segv; echo \"segv=$?\"; $P exec; echo \"exec=$?\"\nexit 0\n");
    expect(&out, &["exitgroup=7", "main thread leaving", "last thread done", "mainexit=0", "segv=139", "ok exec", "exec=0"]);
}
