//! Network tests against QEMU's user-mode network (no outside internet needed:
//! everything talks to the virtual gateway 10.0.2.2).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{fs, net, programs, tty};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    rust_os::init();
    let phys = VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { rust_os::memory::init(phys) };
    let mut frames = unsafe { rust_os::memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };
    rust_os::allocator::init_heap(&mut mapper, &mut frames).expect("heap init failed");
    rust_os::memory::install(phys, frames);
    fs::init(programs::PROGRAMS);
    net::init().expect("no network");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn("/usr/bin/sh", &["sh"]).unwrap();
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8(out).unwrap())
}

#[test_case]
fn checksum_matches_rfc1071_example() {
    // RFC 1071 section 3 example: words 0001 f203 f4f5 f6f7 sum to ddf2, complement 220d.
    assert_eq!(net::checksum(&[&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]]), 0x220d);
    assert_eq!(net::checksum(&[&[0x00, 0x01, 0xf2], &[0x03, 0xf4, 0xf5, 0xf6, 0xf7]]), 0x220d);
}

#[test_case]
fn ping_the_gateway() {
    let (st, out) = sh("ping -c 2 10.0.2.2\nexit\n");
    assert!(out.contains("64 bytes from 10.0.2.2: icmp_seq=1"), "{}", out);
    assert!(out.contains("2 packets transmitted, 2 received, 0% packet loss"), "{}", out);
    assert!(!out.contains("[exit"), "ping should exit 0: {}", out);
    assert_eq!(st, exited(0));
}

#[test_case]
fn arp_learned_the_gateway() {
    let (_, out) = sh("ping -c 1 10.0.2.2 > /tmp/p\ncat /proc/net\nexit\n");
    assert!(out.contains("10.0.2.2        52:55:0a:00:02:02"), "{}", out);
    assert!(out.contains("link up"), "{}", out);
}

#[test_case]
fn unreachable_host_times_out() {
    // Nobody answers ARP for 10.0.2.99 on the virtual LAN.
    let (_, out) = sh("ping -c 1 10.0.2.99\nexit\n");
    assert!(out.contains("Request timeout for icmp_seq=1"), "{}", out);
    assert!(out.contains("1 packets transmitted, 0 received, 100% packet loss"), "{}", out);
}

#[test_case]
fn tcp_connection_refused() {
    // 10.0.2.2 is the host's loopback; port 1 is closed there, so slirp answers RST.
    let (_, out) = sh("fetch http://10.0.2.2:1/\nexit\n");
    assert!(out.contains("fetch: connect: Connection refused"), "{}", out);
}

#[test_case]
fn sockets_are_released_on_close_and_exit() {
    sh("ping -c 1 10.0.2.2\nexit\n");
    for _ in 0..300 { net::poll(); if net::with(|n| Ok(n.sockets.is_empty())).unwrap() { break; } x86_64::instructions::hlt(); }
    assert!(net::with(|n| Ok(n.sockets.is_empty())).unwrap(), "{}", net::describe());
}

#[test_case]
fn tcp_listen_accept_over_loopback() {
    let (st, out) = sh("tcptest\nexit $?\n");
    assert!(out.contains("round 1 ok"), "{}", out);
    assert!(out.contains("tcp server ok"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn ping_ourselves() {
    let (st, out) = sh("ping -c 1 127.0.0.1\nexit $?\n");
    assert!(out.contains("1 packets transmitted, 1 received"), "{}", out);
    assert_eq!(st, exited(0));
}
