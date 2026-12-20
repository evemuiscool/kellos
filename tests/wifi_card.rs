//! A real WiFi card, passed through to QEMU by tools/wifi-test/card.sh (without one, the
//! tests have nothing to do). Its firmware is on the ramdisk, and so is the network to
//! join, if the script was given one: /disk/wifi.conf, as /etc/wifi.conf.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};
use kellos::net::wifi::{self, station::State};
use kellos::{entry_point, net, process, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

static CARD: AtomicBool = AtomicBool::new(false);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    kellos::ext2::init().expect("no disk mounted");
    let _ = net::init();
    process::init();
    kellos::task::keyboard::init();
    CARD.store(kellos::drivers::net::wifi::init() > 0, Ordering::Relaxed);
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
    let out = String::from_utf8_lossy(&out).into_owned();
    serial_println!("{}", out);
    (st, out)
}

fn eventually(ms: u64, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..ms / 10 { if f() { return true; } kellos::timer::msleep(10); }
    f()
}

#[test_case]
fn t1_the_card_starts() {
    if !CARD.load(Ordering::Relaxed) { serial_println!("no WiFi card"); return; }
    assert!(eventually(20_000, || wifi::carrier(0).is_some()));
}

#[test_case]
fn t2_scan_finds_networks() {
    if !CARD.load(Ordering::Relaxed) { return; }
    let (_, out) = sh("wifi scan\nexit\n");
    assert!(out.contains(" dBm"), "no networks");
}

#[test_case]
fn t3_join_and_reach_the_internet() {
    if !CARD.load(Ordering::Relaxed) || !sh("echo conf=$(test -f /disk/wifi.conf && echo yes)\nexit\n").1.contains("conf=yes") { return; }
    sh("cp /disk/wifi.conf /etc/wifi.conf\nwifi auto\nexit\n");
    if !eventually(30_000, || wifi::carrier(0) == Some((true, State::Connected))) {
        // Why: the name looked for, the error, and what is in range.
        sh("wifi\nwifi scan\nexit\n");
        panic!("not connected: {:?}", wifi::carrier(0));
    }
    assert!(eventually(15_000, || net::our_ip() != [0; 4]), "no address");
    let g = net::gateway();
    let (st, _) = sh(&alloc::format!("wifi\nping -c 20 -i 0.2 {}.{}.{}.{}\nping -c 3 1.1.1.1\nexit\n", g[0], g[1], g[2], g[3]));
    assert_eq!(st, 0);
    // Throughput, and whether the link holds.
    // Big frames, then throughput, and whether the link holds.
    wifi::TRACE.store(true, Ordering::Relaxed);
    sh(&alloc::format!("ping -c 50 -i 0.05 -s 1400 {}.{}.{}.{} | tail -n 3\nexit\n", g[0], g[1], g[2], g[3]));
    let mut ok = true;
    for _ in 0..2 {
        let (_, out) = sh("time timeout 60 wget -q -O /dev/null http://cachefly.cachefly.net/10mb.test && echo down''loaded\nwifi\nexit\n");
        ok &= out.contains("downloaded");
    }
    wifi::TRACE.store(false, Ordering::Relaxed);
    assert!(ok, "10 MB took over a minute");
    assert_eq!(wifi::carrier(0), Some((true, State::Connected)));
}

// Last: QEMU exits without a shutdown, and the next guest wouldn't survive a card that
// still receives into this one's memory.
#[test_case]
fn t4_switches_off() { assert!(wifi::stop()); }
