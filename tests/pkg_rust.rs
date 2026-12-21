//! The native Rust toolchain as a package (kpkg's recipes/rust.sh): `kpkg install rust`
//! onto the data partition of a USB stick, from a signed repository over HTTPS
//! (tools/runner.sh pkg_rust*), then a cargo project built and run with it.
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
fn a_install_rust() {
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    let (st, out) = sh("kpkg install rust && kpkg info rust && ls /etc/profile.d/rust.sh\nexit $?\n");
    expect(&out, &["installed rust 1.", "runtime:   kellos"]);
    assert_eq!(st, exited(0), "{}", out);
}

/// A login shell finds it (/etc/profile.d/rust.sh), and cargo builds and runs a project;
/// the standard library's source is there, and a no_std crate builds for
/// x86_64-unknown-none (what building Kellos on Kellos needs).
#[test_case]
fn b_cargo_run() {
    let (st, out) = sh("set -e\n. /etc/profile\nrustc --version\ncargo --version\n\
        rustc -vV | grep host\ncd /root; rm -rf hello; cargo new -q hello; cd hello\n\
        cargo run -q --release\n\
        ls $(rustc --print sysroot)/lib/rustlib/src/rust/library/core/src/lib.rs\n\
        cd /root; rm -rf bare; cargo new -q --lib bare; cd bare\n\
        printf '#![no_std]\\npub fn add(a: u32, b: u32) -> u32 { a + b }\\n' > src/lib.rs\n\
        cargo build -q --target x86_64-unknown-none\nls target/x86_64-unknown-none/debug/libbare.rlib\nexit 0\n");
    expect(&out, &["rustc 1.", "cargo 1.", "host: x86_64-unknown-kellos", "Hello, world!",
                   "library/core/src/lib.rs", "libbare.rlib"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn c_remove() {
    let (st, out) = sh("kpkg remove rust || exit 1\n[ ! -e /opt/rust ] && [ ! -e /etc/profile.d/rust.sh ] && echo rust-gone\nexit 0\n");
    expect(&out, &["removed rust", "rust-gone"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
