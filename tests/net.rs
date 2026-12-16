//! Network tests against QEMU's user-mode network (no outside internet needed:
//! everything talks to the virtual gateway 10.0.2.2).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{vfs, net, programs, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    net::init().expect("no network");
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
    let pid = process::spawn_foreground("/usr/bin/sh", &["sh"]).unwrap();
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

/// The NIC's PCI INTx line is routed through the I/O APIC (level-triggered) and its
/// interrupts actually arrive: ping completing alone doesn't prove it, the stack polls.
#[test_case]
fn nic_interrupts_arrive_through_ioapic() {
    use kellos::interrupts::{self, IrqSource, COUNTS};
    use core::sync::atomic::Ordering;
    assert!(interrupts::apic_mode());
    let line = net::nic_irq_line();
    let v = interrupts::irq_vector(IrqSource::PciIntx(line)).expect("NIC line not routed");
    let (gsi, level, _) = kellos::ioapic::resolve(IrqSource::PciIntx(line));
    let entry = kellos::ioapic::entry(gsi).unwrap();
    assert_eq!(entry & 0xFF, v as u64);
    assert!(level && entry & (1 << 15) != 0, "PCI INTx must be level-triggered");
    assert_eq!(entry & (1 << 16), 0, "NIC line is masked");
    let before = COUNTS[v as usize].load(Ordering::Relaxed);
    let (_, out) = sh("ping -c 2 10.0.2.2\nexit\n");
    assert!(out.contains("2 received"), "{}", out);
    let after = COUNTS[v as usize].load(Ordering::Relaxed);
    assert!(after > before, "no NIC interrupts on vector {:#x}", v);
}

#[test_case]
fn arp_learned_the_gateway() {
    let (_, out) = sh("ping -c 1 10.0.2.2 > /tmp/p\ncat /proc/net/stack\nexit\n");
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

#[test_case]
fn tcp6_half_close_shutdown_keepalive_tcp_info() {
    let (st, out) = sh("tcp6test\nexit $?\n");
    assert!(out.contains("half-close ok"), "{}", out);
    assert!(out.contains("shut_rd ok"), "{}", out);
    assert!(out.contains("tcp6 ok"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

/// TAP devices: /dev/net/tun set up like syzkaller's syz_tun (TUNSETIFF, MAC and IFF_UP by
/// RTM_NEWLINK), ARP and ping answered through the file, the interface gone on close.
#[test_case]
fn tap_device_carries_frames() {
    let (st, out) = sh("tuntest\nexit\n");
    assert!(out.contains("tuntest: ok"), "{}", out);
    assert_eq!(st, exited(0));
}
