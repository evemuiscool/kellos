//! Persistent storage, second boot (persist.rs): the KELLOS-DATA partition
//! persist1_fresh laid out and wrote to (target/test-persist.img). Its files are
//! there, the installed program runs from PATH, the login shell reads /etc/profile.d
//! and /opt/*/bin, the edited /etc/motd is kept, and a newer kernel's /etc defaults
//! replace only the files the user didn't edit. The runner then checks the partition
//! with e2fsck and debugfs.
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
use kellos::{entry_point, persist, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    serial_println!("[test] usb: {}", usb::init());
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
    (st, String::from_utf8_lossy(&out).into())
}

fn expect(out: &str, wants: &[&str]) {
    for w in wants { assert!(out.contains(w), "missing {:?} in:\n{}", w, out); }
}

#[test_case]
fn a_the_files_are_still_there() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    assert!(!desc.contains("moved") && !desc.contains("new layout"), "{}", desc);
    assert!(desc.contains("1 edited /etc files kept"), "{}", desc);
    let (st, out) = sh("cat /root/note.txt /root/legacy.txt /var/log/test.log\n\
        hello-persist\n\
        cat /etc/motd; ls /etc/motd.kellos-new 2>&1\n\
        sh -l -c 'demo-tool; echo \"var=$DEMO_VAR\"'\n\
        grep -c nobody /etc/passwd\nexit 0\n");
    expect(&out, &["kept in root", "legacy from an old stick", "logged", "hello from usr local", "edited motd",
                   "motd.kellos-new: No such file", "demo tool ran", "var=from-profile-d", "1\n"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_an_update_keeps_edited_etc_files() {
    // As if the next kernel shipped these defaults.
    let new: &[(&str, &[u8])] = &[("motd", b"new motd\n"), ("hostname", b"kellos-next\n"), ("newfile", b"brand new\n"),
                                  ("passwd", b"root:x:0:0:root:/root:/bin/sh\n")];
    // passwd was never edited, so it is updated too: put it back afterwards.
    let (installed, kept) = persist::sync_etc(persist::DATA, new).expect("sync_etc");
    assert_eq!((installed, kept), (3, 1));
    let (st, out) = sh("cat /etc/motd /etc/motd.kellos-new /etc/hostname /etc/newfile /etc/passwd\nexit 0\n");
    expect(&out, &["edited motd\nnew motd\nkellos-next\nbrand new\nroot:x:0:0:root:/root:/bin/sh\n"]);
    assert_eq!(st, exited(0), "{}", out);
    // Back to this kernel's defaults: the edited motd stays, the rest follow.
    let (installed, kept) = persist::sync_etc(persist::DATA, &vfs::rootfs::etc_defaults()).expect("sync_etc");
    assert_eq!((installed, kept), (2, 1), "hostname and passwd back to the defaults");
    let (_, out) = sh("cat /etc/hostname /etc/motd.kellos-new; grep -c nobody /etc/passwd\nexit 0\n");
    expect(&out, &["kellos\n", "Welcome to Kellos", "1\n"]);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
