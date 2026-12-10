//! POSIX threads: user/threads/threadtest.c built with musl (embedded, clone) and glibc
//! (on the test disk, clone3), run through the shell. Each case prints "ok NAME". The
//! cases that end the process (exit_group from a thread, the main thread leaving
//! first, a fault in a thread, execve from a thread) run on their own. Runs with
//! several CPUs (tools/runner.sh: -smp 4), so threads really run in parallel.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::process::{self, exited};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{ext2, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

const CASES: &[&str] = &["basic", "tls", "condvar", "barrier", "many", "signal_thread", "signal_process", "fds",
                         "proc", "robust", "tlb", "fork", "stop", "spawn", "cancel"];

fn have_musl() -> bool {
    let ok = programs::ROOT_FILES.iter().any(|(p, _, _)| *p == "/usr/bin/threadtest");
    if !ok { serial_println!("(skipped: run tools/build-dynamic.sh)"); }
    ok
}

fn have_glibc() -> bool {
    let ok = ext2::with(|fs| fs.walk(&[String::from("bin"), String::from("gthreads")]).map(|_| ())).is_ok();
    if !ok { serial_println!("(skipped: gthreads not on the test disk; run tools/install-glibc.sh target/test-disk.img)"); }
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
    assert!(!out.contains("FAIL"), "a case failed:\n{}", out);
}

/// Every normal case, then nothing left behind: no tasks, no kernel stacks.
fn run_all(prog: &str) {
    let tasks = process::process_count();
    let kstacks = process::KSTACK_BYTES.load(Ordering::Relaxed);
    let (st, out) = sh(&format!("{} all; echo \"exit=$?\"\nexit 0\n", prog));
    let wants: Vec<String> = CASES.iter().map(|c| format!("ok {}", c)).collect();
    let wants: Vec<&str> = wants.iter().map(|s| s.as_str()).collect();
    expect(&out, &wants);
    expect(&out, &["threadtest: all ok", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
    process::reap_orphans(0);
    assert_eq!(process::process_count(), tasks, "tasks left over");
    assert_eq!(process::KSTACK_BYTES.load(Ordering::Relaxed), kstacks, "kernel stacks leaked");
}

/// The cases that end the process.
fn run_endings(prog: &str) {
    let (_, out) = sh(&format!("{p} exitgroup; echo \"exitgroup=$?\"\n{p} mainexit; echo \"mainexit=$?\"\n\
                               {p} segv; echo \"segv=$?\"\n{p} exec; echo \"exec=$?\"\nexit 0\n", p = prog));
    expect(&out, &["exitgroup=7", "main thread leaving", "last thread done", "mainexit=0", "segv=139", "ok exec", "exec=0"]);
}

#[test_case]
fn musl_threads() {
    if !have_musl() { return; }
    run_all("threadtest");
}

#[test_case]
fn musl_thread_endings() {
    if !have_musl() { return; }
    run_endings("threadtest");
}

#[test_case]
fn glibc_threads() {
    if !have_glibc() { return; }
    run_all("gthreads");
}

#[test_case]
fn glibc_thread_endings() {
    if !have_glibc() { return; }
    run_endings("gthreads");
}
