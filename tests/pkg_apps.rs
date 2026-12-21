//! Native GCC and Debian's Firefox as packages (kpkg's recipes/{gcc,firefox}.sh), from a
//! signed repository over HTTPS onto the data partition of a USB stick (tools/runner.sh
//! pkg_apps*): C and C++ programs built and run with that GCC, and a page rendered by
//! that Firefox (headless, to a screenshot).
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
fn a_install() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("kpkg install gcc firefox && kpkg list\nexit $?\n");
    expect(&out, &["installed gcc 14.", "installed firefox 1"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// C and C++ with the native GCC from a login shell (/etc/profile.d/gcc.sh); the C++
/// program finds libstdc++ through /etc/ld-kellos-x86_64.path.d/gcc.path.
#[test_case]
fn b_gcc() {
    let (st, out) = sh("set -e\n. /etc/profile\ncd /tmp\ngcc --version | head -1\n\
        printf '#include <stdio.h>\\nint main(void) { puts(\"c works\"); return 0; }\\n' > hi.c\n\
        gcc -O2 hi.c -o hi-c && ./hi-c\n\
        printf '#include <iostream>\\n#include <vector>\\nint main() { std::vector<int> v{1, 2, 3}; std::cout << \"c++ works \" << v.size() << std::endl; }\\n' > hi.cc\n\
        g++ -O2 hi.cc -o hi-cc && ./hi-cc\nexit 0\n");
    expect(&out, &["gcc (GCC) 14.", "c works", "c++ works 3"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// Firefox renders a page to a PNG, headless (no display needed).
#[test_case]
fn c_firefox_renders_a_page() {
    let (st, out) = sh("echo '<h1>kpkg</h1>' > /tmp/page.html\n\
        WAYLAND_DISPLAY=none MOZ_HEADLESS=1 timeout 900 firefox --screenshot /tmp/shot.png file:///tmp/page.html\n\
        echo ff-rc=$?\nls -l /tmp/shot.png && head -c 4 /tmp/shot.png | tail -c 3 && echo || { tail -40 /tmp/firefox.log; exit 1; }\nexit 0\n");
    expect(&out, &["ff-rc=0", "PNG"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn d_remove() {
    let (st, out) = sh("kpkg remove gcc firefox || exit 1\n\
        [ ! -e /opt/gcc ] && [ ! -e /opt/firefox ] && [ ! -e /etc/ld-kellos-x86_64.path.d/gcc.path ] && [ ! -e /usr/local/bin/firefox ] && echo apps-gone\nexit 0\n");
    expect(&out, &["removed gcc", "removed firefox", "apps-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
