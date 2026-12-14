//! ABI personalities (src/abi.rs, docs/abi.md): unbranded programs run as Linux,
//! programs with the Kellos ABI note as Kellos; fork inherits the personality and
//! execve sets it from the new main executable (never from the dynamic linker).
//! /proc/<pid>/status shows it (`Abi:`). The test programs: user/c/abitest.c, built
//! as `abitest` and branded as `kabitest` (and `kabitest-v99`, an unknown ABI
//! version) by user/build.sh; user/dyn/dynabi.c as `dynabi` and `kdynabi` by
//! tools/build-dynamic.sh.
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

fn have(path: &str, how: &str) -> bool {
    let ok = programs::ROOT_FILES.iter().any(|(p, _, _)| *p == path)
        || programs::PROGRAMS.iter().any(|(n, _)| alloc::format!("/usr/bin/{}", n) == path);
    if !ok { serial_println!("(skipped: no {}; {})", path, how); }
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

#[test_case]
fn unbranded_static_is_linux() {
    // Our own static program, BusyBox (static musl) and the shell itself.
    let (st, out) = sh("abitest sys1024; echo \"exit=$?\"\n\
                        grep Abi /proc/self/status | sed 's/^/cat: /'\n\
                        echo \"shell $(grep Abi /proc/$$/status)\"\nexit 0\n");
    // Kellos-only system calls (1024..) don't exist for Linux processes: ENOSYS (38).
    expect(&out, &["abitest self abi=linux", "abitest sys1024=-38 sys1025=-38\n", "abitest syscalls ok", "exit=0",
                   "cat: Abi:\tlinux", "shell Abi:\tlinux"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn branded_static_is_kellos() {
    let (st, out) = sh("kabitest fork; echo \"exit=$?\"\nkabitest sys1024; echo \"exit=$?\"\nexit 0\n");
    // kellos_abi_info (1024) fills its 128 bytes; 1025 isn't a call (ENOSYS).
    expect(&out, &["kabitest self abi=kellos", "kabitest child abi=kellos", "kabitest parent abi=kellos",
                   "kabitest sys1024=128 sys1025=-38\n", "kabitest syscalls ok", "exit=0"]);
    assert!(!out.contains("abi=linux"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn branded_process_seen_from_outside() {
    // Another process's /proc/<pid>/status shows a Kellos process as such, and the
    // Linux shell that started it stays Linux.
    let (st, out) = sh("kabitest sleep >/dev/null &\n\
                        sleep 0.3\n\
                        echo \"bg $(grep Abi /proc/$!/status)\"\n\
                        echo \"sh $(grep Abi /proc/$$/status)\"\n\
                        wait $!; echo \"exit=$?\"\nexit 0\n");
    expect(&out, &["bg Abi:\tkellos", "sh Abi:\tlinux", "exit=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn exec_sets_personality_from_new_program() {
    // Kellos -> Linux and Linux -> Kellos, by execve in place.
    let (st, out) = sh("kabitest exec /usr/bin/abitest; echo \"k2l=$?\"\n\
                        abitest exec /usr/bin/kabitest; echo \"l2k=$?\"\n\
                        kabitest exec /bin/grep Abi /proc/self/status; echo \"k2bb=$?\"\n\
                        exit 0\n");
    expect(&out, &["kabitest self abi=kellos\nabitest self abi=linux\nabitest syscalls ok\nk2l=0",
                   "abitest self abi=linux\nkabitest self abi=kellos\nkabitest syscalls ok\nl2k=0",
                   "kabitest self abi=kellos\nAbi:\tlinux\nk2bb=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn fork_inherits_exec_changes() {
    // A forked child has its parent's personality until it execs; the parent keeps its own.
    let (st, out) = sh("kabitest forkexec /usr/bin/abitest; echo \"a=$?\"\n\
                        abitest forkexec /usr/bin/kabitest; echo \"b=$?\"\nexit 0\n");
    expect(&out, &["kabitest self abi=kellos\nabitest self abi=linux\nabitest syscalls ok\nkabitest parent abi=kellos\nkabitest syscalls ok\na=0",
                   "abitest self abi=linux\nkabitest self abi=kellos\nkabitest syscalls ok\nabitest parent abi=linux\nabitest syscalls ok\nb=0"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn unknown_abi_version_refused() {
    // A Kellos note with a version this kernel doesn't know: execve fails with ENOEXEC
    // (8) and the caller carries on as it was.
    let (st, out) = sh("abitest exec /usr/bin/kabitest-v99; echo \"rc=$?\"\n\
                        kabitest exec /usr/bin/kabitest-v99; echo \"rc=$?\"\nexit 0\n");
    expect(&out, &["abitest execve failed: 8\nrc=1", "kabitest execve failed: 8\nrc=1"]);
    assert!(!out.contains("syscalls ok"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn dynamic_branded_by_main_executable() {
    if !have("/usr/bin/kdynabi", "run tools/build-dynamic.sh") { return; }
    // musl's dynamic linker and libdemo.so are unbranded; the main executable decides.
    let (st, out) = sh("kdynabi; echo \"k=$?\"\ndynabi; echo \"l=$?\"\n\
                        abitest exec /usr/bin/kdynabi; echo \"lk=$?\"\n\
                        kabitest exec /usr/bin/dynabi; echo \"kl=$?\"\nexit 0\n");
    expect(&out, &["dyn self abi=kellos\nhello, dynabi, from libdemo.so\ndyn child abi=kellos\ndyn done\nlibdemo: destructor ran\nk=0",
                   "dyn self abi=linux\nhello, dynabi, from libdemo.so\ndyn child abi=linux\ndyn done\nlibdemo: destructor ran\nl=0",
                   "abitest self abi=linux\ndyn self abi=kellos", "lk=0",
                   "kabitest self abi=kellos\ndyn self abi=linux", "kl=0"]);
    // The dynamic linker run as a command is the main executable: Linux, like
    // FreeBSD brands by the binary execve was given.
    let (st2, out2) = sh("/lib/ld-musl-x86_64.so.1 /usr/bin/kdynabi; echo \"ld=$?\"\nexit 0\n");
    expect(&out2, &["dyn self abi=linux", "ld=0"]);
    assert_eq!(st, exited(0), "{}", out);
    assert_eq!(st2, exited(0), "{}", out2);
}

#[test_case]
fn kellos_only_syscall_is_enosys_for_linux() {
    if !have("/usr/bin/labiinfo", "run tools/build-dynamic.sh") { return; }
    // An ordinary dynamic musl program (Linux personality) calling 1024 itself, and the
    // same call from a Kellos process started by it, and back.
    let (st, out) = sh("labiinfo; echo \"l=$?\"\n\
                        abitest exec /usr/bin/labiinfo; echo \"ll=$?\"\n\
                        kabitest exec /usr/bin/labiinfo; echo \"kl=$?\"\nexit 0\n");
    expect(&out, &["labiinfo kellos_abi_info: -1 errno=38 (ENOSYS)\nl=2",
                   "abitest self abi=linux\nlabiinfo kellos_abi_info: -1 errno=38 (ENOSYS)\nll=2",
                   "kabitest self abi=kellos\nlabiinfo kellos_abi_info: -1 errno=38 (ENOSYS)\nkl=2"]);
    assert_eq!(st, exited(0), "{}", out);
}
