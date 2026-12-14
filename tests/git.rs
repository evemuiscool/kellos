//! Debian's git on kellos, installed as on a real machine: glibc on /disk (the ramdisk's
//! place), git on the data partition by tools/install-git.sh (tools/runner.sh git*):
//! /opt/git with its libraries found through /etc/ld.so.cache.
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
fn a_installed_on_the_data_partition() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("ls -l /usr/local/bin/git /opt/git/bin/git /opt/git/libexec/git-core/git-remote-https /etc/ld.so.cache /etc/ssl/certs/ca-certificates.crt /lib/x86_64-linux-gnu/libresolv.so.2\nexit $?\n");
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_version() {
    let (st, out) = sh("git --version\nexit $?\n");
    expect(&out, &["git version 2."]);
    assert_eq!(st, exited(0), "{}", out);
}

/// A repository: commits, a branch, a merge, log, status, diff: what Claude Code runs.
#[test_case]
fn c_local_repository() {
    let (st, out) = sh("set -e\n\
        export HOME=/root\n\
        rm -rf /root/repo; mkdir /root/repo; cd /root/repo\n\
        git init -q -b main\n\
        git config user.name Kellos; git config user.email kellos@example.invalid\n\
        echo one > a.txt; git add a.txt; git commit -q -m first\n\
        git checkout -q -b feature; echo two > b.txt; git add b.txt; git commit -q -m second\n\
        git checkout -q main; echo three >> a.txt; git commit -q -am third\n\
        git merge -q --no-edit feature\n\
        git log --oneline | wc -l | sed 's/^/commits=/'\n\
        ls; echo dirty >> a.txt\n\
        git status --porcelain\n\
        git --no-pager diff --stat\n\
        git var GIT_PAGER | sed 's/^/pager=/'\n\
        git --no-pager log -n 1 --format=%s HEAD~1\n\
        ls .git/hooks | head -1 | sed 's/^/hook=/'\n\
        echo GIT-LOCAL-OK\n\
        exit 0\n");
    expect(&out, &["commits=4", "b.txt", " M a.txt", "1 file changed", "pager=less", "third", "hook=", "GIT-LOCAL-OK"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// A clone over HTTPS: git-remote-https, libcurl-gnutls, the CA bundle, DNS.
#[test_case]
fn d_clone_over_https() {
    let (st, out) = sh("export HOME=/root; cd /root; rm -rf hw\n\
        timeout 180 git clone -q https://github.com/octocat/Hello-World.git hw; echo \"clone=$?\"\n\
        cat hw/README; git -C hw log --oneline | wc -l | sed 's/^/log=/'\n\
        exit 0\n");
    expect(&out, &["clone=0", "Hello World!"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Found by programs that don't run a login shell (Claude Code's Bash tool runs bash
/// with the environment it started with) and by a login shell.
#[test_case]
fn e_on_every_path() {
    let (st, out) = sh("env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=/root git --version </dev/null | sed 's/^/plain: /'\n\
        bash -lc 'command -v git; git --version' </dev/null | sed 's/^/login: /'\n\
        exit 0\n");
    expect(&out, &["plain: git version", "login: /usr/local/bin/git", "login: git version"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
}
