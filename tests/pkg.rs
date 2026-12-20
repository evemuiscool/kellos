//! kpkg, Kellos's package manager (docs/packages.md), as on a real install: the data
//! partition on a USB stick, packages from signed repositories over HTTPS
//! (tools/runner.sh pkg*: 10.0.2.100 is the host's test server, /etc/kpkg on the stick
//! points at it and trusts its key and CA).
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

/// The data partition, and kpkg and its configuration in place.
#[test_case]
fn a_setup() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("ls -l /usr/bin/kpkg /sbin/ldconfig /etc/kpkg/keys/kellos.pub /etc/kpkg/keys/test.pub /etc/kpkg/ca/test.pem\n\
        cat /etc/kpkg/repos /etc/kpkg/repos.kellos-new\nkpkg --help\nexit $?\n");
    // The stick's own repos file is kept; the default is offered beside it.
    expect(&out, &["https://10.0.2.100/a/", "https://kellos.org/pkg/", "usage: kpkg"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_update_and_search() {
    let (st, out) = sh("kpkg update && kpkg search HELLO && kpkg list -a\nexit $?\n");
    expect(&out, &["https://10.0.2.100/a/: 4 packages", "hello ", "Says hello", "git "]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn c_install() {
    let (st, out) = sh("kpkg install hello && hello && kpkg list && ls /usr/local/bin/hello-old /opt/hello/share/old.txt\nexit $?\n");
    expect(&out, &["installed hello 1.0", "hi from hello 1.0"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// An upgrade replaces the package's files, takes away those it no longer has, and
/// keeps an edited conffile, with the new one beside it.
#[test_case]
fn d_upgrade_keeps_edited_conffile() {
    let (st, out) = sh("echo greeting=howdy > /etc/hello/hello.conf\n\
        echo https://10.0.2.100/b/ > /etc/kpkg/repos\n\
        kpkg update && kpkg upgrade && hello && cat /etc/hello/hello.conf.kellos-new || exit 1\n\
        [ ! -e /usr/local/bin/hello-old ] && [ ! -e /opt/hello/share ] && echo old-files-gone\n\
        kpkg upgrade\nexit $?\n");
    expect(&out, &["hello 1.0 -> 2.0", "installed hello 2.0", "kept your /etc/hello/hello.conf",
                   "howdy from hello 2.0", "greeting=hello", "old-files-gone", "everything is up to date"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Debian's git, with the package it needs, its libraries found through the
/// ld.so.cache kpkg's ldconfig made.
#[test_case]
fn e_git_and_its_dependency() {
    let (st, out) = sh("set -e\nkpkg install git\nkpkg list\n/sbin/ldconfig -p | grep -c /opt/git/lib/\n\
        git --version\nexport HOME=/root\nrm -rf /root/r; mkdir /root/r; cd /root/r\n\
        git init -q -b main; git config user.name Kellos; git config user.email kellos@example.invalid\n\
        echo one > a; git add a; git commit -q -m first-commit; git log --oneline\nexit 0\n");
    expect(&out, &["ca-certificates 2", "(new)", "installed ca-certificates", "installed git", "git version 2.", "first-commit"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// A native Kellos program (the Kellos C library) whose own library is found through
/// the path file its package put in /etc/ld-kellos-x86_64.path.d; refused while the
/// Kellos dynamic linker is missing. kpkg itself is native too, so it runs then.
#[test_case]
fn e2_native_package() {
    let (st, out) = sh("mv /lib/ld-kellos-x86_64.so.1 /lib/ld-kellos.away\n\
        kpkg install hello-native\necho rc=$?\nmv /lib/ld-kellos.away /lib/ld-kellos-x86_64.so.1\n\
        kpkg install hello-native || exit 1\nhello-native || exit 1\n\
        cat /etc/ld-kellos-x86_64.path.d/hello-native.path\n\
        kpkg remove hello-native || exit 1\n\
        [ ! -e /etc/ld-kellos-x86_64.path.d/hello-native.path ] && [ ! -e /opt/hello-native ] && echo native-gone\nexit 0\n");
    expect(&out, &["needs the Kellos C library", "rc=1", "installed hello-native 1.0",
                   "hello native Kellos, from libkgreet.so", "/opt/hello-native/lib", "native-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn f_list_with_a_bad_signature_is_refused() {
    let (st, out) = sh("echo https://10.0.2.100/c/ > /etc/kpkg/repos\nkpkg update\necho rc=$?\nkpkg search hello\nexit 0\n");
    expect(&out, &["signature matches none of the keys", "rc=1"]);
    assert!(!out.contains("Says HELLO"), "the tampered list was used:\n{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn g_changed_package_is_refused() {
    let (st, out) = sh("echo https://10.0.2.100/d/ > /etc/kpkg/repos\nkpkg update || exit 1\n\
        kpkg remove hello && kpkg clean || exit 1\nkpkg install hello\necho rc=$?\n\
        [ ! -e /opt/hello ] && [ ! -e /usr/local/bin/hello ] && ! ls -a /opt | grep kpkg && echo nothing-installed\nexit 0\n");
    expect(&out, &["removed hello 2.0", "SHA-256 mismatch", "rc=1", "nothing-installed"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn h_remove() {
    let (st, out) = sh("kpkg remove ca-certificates\necho rc=$?\n\
        kpkg remove git ca-certificates || exit 1\n\
        [ ! -e /opt/git ] && [ ! -e /usr/local/bin/git ] && [ ! -e /etc/ld.so.conf.d/opt-git.conf ] && echo gone\n\
        echo git-libs=$(/sbin/ldconfig -p | grep -c /opt/git/)\necho installed=$(kpkg list | wc -l)\nexit 0\n");
    expect(&out, &["git needs ca-certificates", "rc=1", "removed git", "removed ca-certificates", "gone\n",
                   "git-libs=0\n", "installed=0\n"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
