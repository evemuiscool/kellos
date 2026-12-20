//! Simulated WiFi radios made from user space (MAC80211_HWSIM, nl80211, /dev/rfkill:
//! src/net/wifi/hwsim.rs), set up the way syzkaller's WiFi emulation does it:
//! user/c/wifisim.c.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::{entry_point, net, process, programs, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    // No network card in this machine (tools/runner.sh), and no WiFi radio.
    assert!(net::init().is_err());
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
    (st, String::from_utf8_lossy(&out).into_owned())
}

#[test_case]
fn syzkaller_wifi_emulation() {
    let (_, out) = sh("wifisim\nexit\n");
    assert!(out.contains("wifisim: ok"), "{}", out);
    assert_eq!(kellos::net::wifi::devs().len(), 2);
    let (_, out) = sh("ls /dev/wifi0 /dev/wifi1 /dev/rfkill\nexit\n");
    assert!(!out.contains("No such"), "{}", out);
}
