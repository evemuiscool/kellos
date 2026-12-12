//! Intel 82576 (QEMU `-device igb`) instead of the e1000: advanced descriptors, MSI-X,
//! DHCP over QEMU's user network, DNS from DHCP, and netconsole (to our own address).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::process::{self};
use rust_os::{entry_point, vfs, net, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

static mut DESC: Option<String> = None;

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    let d = net::init().expect("no network");
    serial_println!("[test] net: {}", d);
    unsafe { DESC = Some(d) };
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
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8(out).unwrap())
}

#[test_case]
fn igb_comes_up_with_msix_and_a_dhcp_lease() {
    #[allow(static_mut_refs)]
    let d = unsafe { DESC.clone().unwrap() };
    assert!(d.contains("igb (E82576, 8086:10c9)"), "{}", d);
    assert!(d.contains("MSI-X"), "{}", d);
    assert!(d.contains("(DHCP)"), "{}", d);
    // QEMU's slirp hands out 10.0.2.15 first; gateway and DNS come from options 3 and 6.
    assert_eq!(net::our_ip(), [10, 0, 2, 15]);
    assert_eq!(net::netmask(), [255, 255, 255, 0]);
    assert_eq!(net::gateway(), [10, 0, 2, 2]);
    assert_eq!(net::dns_server(), Some([10, 0, 2, 3]));
}

#[test_case]
fn ping_dns_config_and_interrupts() {
    let irqs = rust_os::drivers::net::igb::IRQS.load(Ordering::Relaxed);
    let (st, out) = sh("ping -c 2 10.0.2.2\ncat /etc/resolv.conf\nexit\n");
    assert_eq!(st, 0, "{}", out);
    assert!(out.contains("2 packets received") || out.contains("2 received"), "{}", out);
    assert!(out.contains("nameserver 10.0.2.3"), "{}", out);
    assert!(rust_os::drivers::net::igb::IRQS.load(Ordering::Relaxed) > irqs, "no igb MSI-X interrupts");
}

#[test_case]
fn dhcp_lease_renews() {
    // eth0 is interface 2 (after lo).
    fn dhcp<R>(f: impl FnOnce(&mut net::dhcp::Dhcp) -> R) -> R {
        net::with(|n| Ok(f(n.iface_mut(2).unwrap().dhcp.as_mut().expect("kernel DHCP client running")))).unwrap()
    }
    let acks = dhcp(|d| d.acks);
    dhcp(|d| d.force_renew());
    let end = rust_os::time::tsc_deadline_ms(10_000);
    while dhcp(|d| d.acks) == acks && !rust_os::time::tsc_passed(end) {
        net::poll();
        x86_64::instructions::hlt();
    }
    let st = dhcp(|d| (d.acks, d.state));
    assert_eq!(st, (acks + 1, net::dhcp::State::Bound), "renewal (unicast REQUEST to the server) got no ACK");
    assert_eq!(net::our_ip(), [10, 0, 2, 15]);
}

#[test_case]
fn netconsole_sends_log_lines_as_udp() {
    // Collector: a UDP socket on our own address (loopback), port 6666.
    use net::socket::{self as so, SockAddr};
    let id = so::socket(net::addr::AF_INET, net::SOCK_DGRAM, 0).unwrap();
    so::bind(id, SockAddr::Inet { addr: net::addr::ANY4, port: 6666, scope: 0, v6: false }).unwrap();
    net::set_netconsole(Some((net::our_ip(), 6666)));
    serial_println!("netconsole marker 4711");
    let end = rust_os::time::tsc_deadline_ms(5000);
    let mut seen = Vec::new();
    let mut boot_lines = 0;
    'outer: while !rust_os::time::tsc_passed(end) {
        net::poll();
        loop {
            let mut buf = [0u8; 1500];
            match so::recv(id, &mut buf, 0) {
                Ok(Some(r)) => {
                    let want = SockAddr::Inet { addr: net::addr::mapped(net::our_ip()), port: net::NETCONSOLE_SRC_PORT, scope: 0, v6: false };
                    assert!(r.from == want, "datagram from the wrong address");
                    let line = String::from_utf8_lossy(&buf[..r.n]).into_owned();
                    if line.contains("[dhcp] bound") { boot_lines += 1; }
                    if line.contains("netconsole marker 4711") { seen.push(line); break 'outer; }
                }
                _ => break,
            }
        }
        x86_64::instructions::hlt();
    }
    net::set_netconsole(None);
    so::close(id);
    assert_eq!(seen.len(), 1, "marker line never arrived");
    assert!(seen[0].starts_with('[') && seen[0].ends_with("netconsole marker 4711\n"), "{:?}", seen[0]);
    assert!(boot_lines >= 1, "the boot log (DHCP line) is sent too");
}
