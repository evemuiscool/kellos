//! WiFi through the whole kernel, with a simulated radio and access point
//! (src/net/wifi/sim.rs): the radio's thread, wlan0 with DHCP, /dev/wifi0 and `wifi`.
//! The tests build on each other and run in the order of their names.
//! The protocol itself is tested on the host: tools/wifi-test/run.sh.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::net::wifi::{self, ap::Ap, frame::Channel, sim, station::State};
use kellos::{entry_point, net, process, programs, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

static AP: spin::Once<sim::SharedAp> = spin::Once::new();

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    // No other network card in this machine (tools/runner.sh).
    assert!(net::init().is_err());
    process::init();
    kellos::task::keyboard::init();
    AP.call_once(|| sim::add(Ap::new(b"My home", b"correct horse", Channel(6))));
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

fn eventually(ms: u64, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..ms / 10 { if f() { return true; } kellos::timer::msleep(10); }
    f()
}

#[test_case]
fn t1_scan_finds_the_network() {
    assert!(eventually(2000, || wifi::carrier(0).is_some()));
    let (st, out) = sh("wifi scan\nexit\n");
    assert_eq!(st, 0, "{}", out);
    assert!(out.contains("My home") && out.contains("WPA2") && out.contains("-42 dBm"), "{}", out);
}

#[test_case]
fn t2_the_wrong_password_is_reported() {
    let (_, out) = sh("wifi connect 'My home' wronghorse\nls /etc/wifi.conf\nexit\n");
    assert!(out.contains("wrong password?"), "{}", out);
    assert!(out.contains("No such file"), "{}", out);
}

#[test_case]
fn t3_connect_get_an_address_and_ping() {
    let (_, out) = sh("wifi connect 'My home' 'correct horse'\nexit\n");
    assert!(out.contains("connected to My home, channel 6"), "{}", out);
    assert!(eventually(10_000, || net::our_ip() == sim::LEASE_IP), "no DHCP lease: {:?}", net::our_ip());
    assert_eq!(net::gateway(), sim::HOST_IP);
    let (st, out) = sh("ping -c 2 10.9.0.1\nifconfig wlan0\nls -l /etc/wifi.conf\nexit\n");
    assert_eq!(st, 0, "{}", out);
    assert!(out.contains("2 received") || out.contains("2 packets received"), "{}", out);
    assert!(out.contains("10.9.0.50"), "{}", out);
    assert!(out.contains("-rw-------"), "{}", out);
    assert!(!AP.get().unwrap().lock().nonce_reuse);
}

#[test_case]
fn t4_comes_back_after_the_access_point_went_away() {
    let ap = AP.get().unwrap();
    ap.lock().tricks.silent = true;
    assert!(eventually(8000, || net::our_ip() == [0; 4]), "still has its address");
    ap.lock().tricks.silent = false;
    assert!(eventually(60_000, || net::our_ip() == sim::LEASE_IP), "did not reconnect: {:?}", wifi::carrier(0));
}

#[test_case]
fn t5_off_then_the_saved_network_at_boot() {
    let (_, out) = sh("wifi off\nsleep 1\nwifi\nexit\n");
    assert!(out.contains("not connected"), "{}", out);
    assert_eq!(wifi::carrier(0), Some((false, State::Idle)));
    let (st, out) = sh("wifi auto\nexit\n");
    assert_eq!(st, 0, "{}", out);
    assert!(eventually(10_000, || wifi::carrier(0) == Some((true, State::Connected))));
}
