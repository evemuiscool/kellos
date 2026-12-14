//! Persistent storage, first boot (persist.rs): a fresh KELLOS-DATA partition (ext3,
//! target/test-persist.img, made by the runner, with a file at its top level as an
//! older tools/flashusb.sh left /root) on a USB stick. It is mounted at /data and laid
//! out; files are written into /root, /usr/local/bin, /opt, /etc and /var. The next
//! test, persist2_reboot, boots again from the same image and finds them.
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
fn a_the_fresh_partition_is_laid_out() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    assert!(desc.contains("1 old entries moved into root/"), "{}", desc);
    let (st, out) = sh("cat /root/legacy.txt\n\
        for d in /root /home /usr/local /opt /var /etc; do grep -q \" $d \" /proc/mounts && echo \"bound $d\"; done\n\
        ls /data/README /data/.kellos-layout\n\
        stat -c 'vartmp %a' /var/tmp; stat -c 'root %a' /root\n\
        ls -d /usr/local/bin /usr/local/lib /var/log /etc/profile.d\n\
        grep -c root /etc/passwd; cat /etc/ld-kellos-x86_64.path\n\
        readlink /etc/resolv.conf; cat /etc/resolv.conf\n\
        ls /usr/bin/busybox /bin/sh\n\
        echo \"PATH=$PATH\"\nexit 0\n");
    expect(&out, &["legacy from an old stick", "bound /root", "bound /home", "bound /usr/local", "bound /opt",
                   "bound /var", "bound /etc", "/data/README", "/data/.kellos-layout", "vartmp 1777", "root 700",
                   "/usr/local/bin", "/usr/local/lib", "/var/log", "/etc/profile.d", "/usr/local/lib\n",
                   "/run/resolv.conf", "/usr/bin/busybox", "PATH=/usr/local/sbin:/usr/local/bin:"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_files_go_onto_the_partition() {
    let (st, out) = sh("echo kept in root > /root/note.txt\n\
        printf '#!/bin/sh\\necho hello from usr local\\n' > /usr/local/bin/hello-persist\n\
        chmod 755 /usr/local/bin/hello-persist\n\
        hello-persist\n\
        mkdir -p /opt/demo/bin\n\
        printf '#!/bin/sh\\necho demo tool ran\\n' > /opt/demo/bin/demo-tool\n\
        chmod 755 /opt/demo/bin/demo-tool\n\
        echo 'export DEMO_VAR=from-profile-d' > /etc/profile.d/demo.sh\n\
        echo 'edited motd' > /etc/motd\n\
        echo logged > /var/log/test.log\n\
        sh -l -c 'demo-tool; echo \"var=$DEMO_VAR\"'\n\
        ls /data/root/note.txt /data/usr/local/bin/hello-persist /data/etc/profile.d/demo.sh\n\
        sync\nexit 0\n");
    expect(&out, &["hello from usr local", "edited motd", "demo tool ran", "var=from-profile-d",
                   "/data/root/note.txt", "/data/usr/local/bin/hello-persist", "/data/etc/profile.d/demo.sh"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted");
}
