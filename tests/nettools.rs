//! Network configuration and diagnostic tools (BusyBox ifconfig, ip, route, netstat, arp,
//! ping6, traceroute, arping, udhcpc, nc, wget) against the stack, on QEMU's user-mode
//! network. The runner gives these tests a second e1000 (eth1, 10.0.3.0/24) and an HTTPS
//! server on the host at 10.0.2.100:443.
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
use kellos::{ext2, vfs, net, programs, serial_println, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    net::init().expect("no network");
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn have_busybox() -> bool {
    let ok = programs::find("busybox").is_some();
    if !ok { serial_println!("(skipped: BusyBox not built; run tools/build-busybox.sh)"); }
    ok
}

/// Run a script with BusyBox ash, stdin from the test script queue.
fn ash(script: &str) -> (i32, String) {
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


/// Wait (up to 10 s) for eth0's SLAAC address to finish duplicate address detection.
fn wait_ipv6() {
    for _ in 0..100 {
        let ok = net::with(|n| Ok(n.iface(2).is_some_and(|i| i.v6.iter().any(|a| a.ip[0] == 0xfe && a.ip[1] == 0xc0 && a.usable())))).unwrap_or(false);
        if ok { return; }
        let end = kellos::time::tsc_deadline_ms(100);
        while !kellos::time::tsc_passed(end) { net::poll(); x86_64::instructions::hlt(); }
    }
    panic!("no IPv6 address from router advertisements");
}

/// Wait for eth1's DHCP lease.
fn wait_eth1() {
    for _ in 0..100 {
        if net::with(|n| Ok(n.iface(3).is_some_and(|i| !i.v4.is_empty()))).unwrap_or(false) { return; }
        let end = kellos::time::tsc_deadline_ms(100);
        while !kellos::time::tsc_passed(end) { net::poll(); x86_64::instructions::hlt(); }
    }
    panic!("eth1 got no DHCP lease");
}

#[test_case]
fn interfaces_addresses_and_routes() {
    if !have_busybox() { return; }
    wait_eth1();
    let (st, out) = ash("ifconfig -a\nip addr\nip link\nip route\nroute -n\nnetstat -rn
cat /proc/net/dev
exit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &[
        // ifconfig
        "eth0      Link encap:Ethernet  HWaddr 52:54:00:12:34:56", "inet addr:10.0.2.15  Bcast:10.0.2.255  Mask:255.255.255.0",
        "eth1      Link encap:Ethernet", "inet addr:10.0.3.15  Bcast:10.0.3.255  Mask:255.255.255.0",
        "lo        Link encap:Local Loopback", "inet addr:127.0.0.1  Mask:255.0.0.0", "UP BROADCAST RUNNING MULTICAST  MTU:1500",
        // ip (rtnetlink)
        "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536", "2: eth0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500", "3: eth1:",
        "inet 10.0.2.15/24 brd 10.0.2.255 scope global dynamic eth0", "inet 10.0.3.15/24", "inet6 ::1/128 scope host",
        "link/ether 52:54:00:12:34:56 brd ff:ff:ff:ff:ff:ff",
        "10.0.2.0/24 dev eth0 scope link  src 10.0.2.15", "default via 10.0.2.2 dev eth0  src 10.0.2.15  metric 100",
        "default via 10.0.3.2 dev eth1  src 10.0.3.15  metric 101",
        // route / netstat (/proc/net/route, /proc/net/dev)
        "0.0.0.0         10.0.2.2        0.0.0.0         UG    100    0        0 eth0",
        "10.0.3.0        0.0.0.0         255.255.255.0   U     0      0        0 eth1",
        "Kernel IP routing table", "  eth1:", "    lo:",
    ]);
}

#[test_case]
fn neighbours_arp_and_arping() {
    if !have_busybox() { return; }
    let (st, out) = ash("ping -c 1 10.0.2.2 >/dev/null\narp -n\nip neigh\ncat /proc/net/arp\n\
        arping -c 2 -I eth0 10.0.2.2 </dev/null; echo arping=$?\n\
        arp -s 10.0.2.77 02:00:00:00:00:77; arp -n | grep 77\narp -d 10.0.2.77; arp -n | grep -c 10.0.2.77\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &[
        "? (10.0.2.2) at 52:55:0a:00:02:02 [ether]  on eth0", "10.0.2.2 dev eth0 lladdr 52:55:0a:00:02:02",
        "10.0.2.2         0x1         0x2         52:55:0a:00:02:02     *        eth0",
        // arping: a packet socket (AF_PACKET, SOCK_DGRAM, ETH_P_ARP)
        "ARPING 10.0.2.2 from 10.0.2.15 eth0", "Unicast reply from 10.0.2.2 [52:55:0a:00:02:02]", "Received 2 response(s)", "arping=0",
        // static entries (SIOCSARP / SIOCDARP)
        "? (10.0.2.77) at 02:00:00:00:00:77 [ether] PERM on eth0", "\n0\n",
    ]);
}

#[test_case]
fn ipv6_autoconfiguration_and_ping6() {
    if !have_busybox() { return; }
    wait_ipv6();
    let (st, out) = ash("ip -6 addr show dev eth0\nip -6 route\nping6 -c 2 fec0::2; echo p1=$?\nping6 -c 1 ::1; echo p2=$?\n\
        ping6 -c 1 fe80::2%eth0; echo p3=$?\ncat /proc/net/if_inet6\ncat /etc/resolv.conf\nip -6 neigh\nip -6 addr show dev eth1\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &[
        "inet6 fe80::5054:ff:fe12:3456/64 scope link", "inet6 fec0::5054:ff:fe12:3456/64 scope global dynamic",
        "default via fe80::2 dev eth0  metric 1024", "fec0::/64 dev eth0",
        "64 bytes from fec0::2: seq=0 ttl=", "2 packets transmitted, 2 packets received, 0% packet loss", "p1=0",
        "64 bytes from ::1", "p2=0", "64 bytes from fe80::2", "p3=0",
        "fec0000000000000505400fffe123456 02 40 00", "nameserver 10.0.2.3", "nameserver fec0::3",
        "fe80::2 dev eth0 lladdr 52:56:00:00:00:02 router", "inet6 fec1::5054:ff:fe12:3457/64",
    ]);
    assert!(!out.contains("ttl=-1"), "no hop limit control message:\n{}", out);
}

#[test_case]
fn fragmentation_and_reassembly() {
    if !have_busybox() { return; }
    wait_ipv6();
    // 4000-byte pings to QEMU: we fragment the request, QEMU fragments the reply, we
    // reassemble. (QEMU's user-mode IPv6 drops fragments, so IPv6 goes over loopback with
    // a 1500-byte MTU: both ends are ours.)
    let (st, out) = ash("busybox ping -c 2 -s 4000 10.0.2.2; echo p4=$?\nip link set lo mtu 1500\n\
        busybox ping -c 1 -s 30000 127.0.0.1; echo lo=$?\nping6 -c 2 -s 5000 ::1; echo p6=$?\nip link set lo mtu 65536\n\
        grep -A1 '^Ip:' /proc/net/snmp\ngrep -A1 '^Ip6:' /proc/net/snmp\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["4008 bytes from 10.0.2.2", "p4=0", "5008 bytes from ::1", "p6=0", "30008 bytes from 127.0.0.1", "lo=0"]);
    let ip6 = out.lines().filter(|l| l.starts_with("Ip6: ")).nth(1).expect("no Ip6: counters");
    let v6: Vec<u64> = ip6.split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
    assert!(v6[5] >= 4 && v6[6] >= 16, "IPv6 ReasmOKs {} FragCreates {}: {}", v6[5], v6[6], ip6);
    // ReasmOKs and FragCreates are counted.
    let ip = out.lines().filter(|l| l.starts_with("Ip: ")).nth(1).expect("no Ip: counters");
    let v: Vec<u64> = ip.split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
    assert!(v[14] >= 4 && v[18] >= 30, "ReasmOKs {} FragCreates {}: {}", v[14], v[18], ip);
}

#[test_case]
fn tcp_and_udp_over_ipv6_and_netstat() {
    if !have_busybox() { return; }
    let (st, out) = ash("nc -l -p 7777 </dev/null >/tmp/got & sleep 1\nnetstat -tlnp\nnetstat -tln6 2>/dev/null; cat /proc/net/tcp6\n\
        echo hello6 | nc ::1 7777; wait; cat /tmp/got\n\
        nc -u -l -p 7778 </dev/null >/tmp/gotu & sleep 1\nnetstat -uln\necho udp6 | nc -u -w 1 ::1 7778\nsleep 1; kill %1 2>/dev/null; wait; cat /tmp/gotu\n\
        nc -l -p 7779 </dev/null >/tmp/got4 & sleep 1\necho mapped | nc 127.0.0.1 7779; wait; cat /tmp/got4\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &[
        "tcp        0      0 :::7777                 :::*                    LISTEN", "/nc",
        " 0A 00000000:00000000", "hello6", "udp        0      0 :::7778", "udp6",
        // An IPv6 socket bound to :: takes IPv4 connections as ::ffff:a.b.c.d.
        "mapped",
    ]);
}

#[test_case]
fn traceroute_raw_sockets() {
    if !have_busybox() { return; }
    wait_ipv6();
    // (QEMU answers the IPv6 probes from its link-local address.)
    let (st, out) = ash("traceroute -n -m 2 -q 1 -w 1 10.0.2.2; echo t4=$?\ntraceroute -n -I -m 2 -q 1 -w 1 10.0.2.2; echo t4i=$?\n\
        traceroute6 -n -m 2 -q 1 -w 1 fec0::2; echo t6=$?\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["traceroute to 10.0.2.2", " 1  10.0.2.2", "t4=0", "t4i=0", "traceroute to fec0::2", " 1  fe80::2%2", "t6=0"]);
}

#[test_case]
fn second_interface_and_policy_by_route() {
    if !have_busybox() { return; }
    wait_eth1();
    let (st, out) = ash("ip route get 10.0.3.2\nip route get 10.0.2.2\nping -c 1 10.0.3.2; echo p=$?\nbusybox ping -c 1 -I eth1 10.0.3.2; echo pi=$?\n\
        ip route add 192.0.2.0/24 via 10.0.3.2 dev eth1 metric 5; ip route get 192.0.2.1\nip route del 192.0.2.0/24 via 10.0.3.2 dev eth1; ip route get 192.0.2.1\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["10.0.3.2 dev eth1  src 10.0.3.15", "10.0.2.2 dev eth0  src 10.0.2.15", "p=0", "pi=0",
        "192.0.2.1 via 10.0.3.2 dev eth1  src 10.0.3.15", "192.0.2.1 via 10.0.2.2 dev eth0  src 10.0.2.15"]);
}

#[test_case]
fn https_with_busybox_wget() {
    if !have_busybox() { return; }
    // BusyBox's own TLS client to `openssl s_server -www` on the host (self-signed: wget
    // doesn't check certificates).
    let (st, out) = ash("wget -q --no-check-certificate -O - https://10.0.2.100/ | head -5; echo rc=$?\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["s_server", "rc=0"]);
}

/// Last (tests run in name order): changes eth0's configuration.
#[test_case]
fn zz_static_configuration_and_udhcpc() {
    if !have_busybox() { return; }
    let (st, out) = ash("ifconfig eth0 10.0.2.50 netmask 255.255.255.0 up; echo rc=$?\nroute add default gw 10.0.2.2 eth0; echo rc=$?\nroute -n\nifconfig eth0\nping -c 1 10.0.2.2; echo p1=$?\n\
        ip addr add 10.0.2.51/24 dev eth0; echo rc=$?\nip addr show dev eth0\nip addr del 10.0.2.51/24 dev eth0; ip -4 addr show dev eth0\n\
        ip -6 addr add fec0::1234/64 dev eth0; sleep 2; ip -6 addr show dev eth0 | grep 1234\nping6 -c 1 -I fec0::1234 fec0::2; echo p6=$?\n\
        ip link set eth0 mtu 1400; ip link show eth0; ip link set eth0 mtu 1500\n\
        ip link set eth0 down; ip link show eth0; ping -c 1 -W 1 10.0.2.2; echo down=$?\nip link set eth0 up; ip link show eth0\n\
        ip route add default via 10.0.2.2; ping -c 1 10.0.2.2; echo p2=$?\n\
        ifconfig eth0 0.0.0.0; udhcpc -i eth0 -n -q -s /bin/true; echo udhcpc=$?\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &[
        "inet addr:10.0.2.50  Bcast:10.0.2.255  Mask:255.255.255.0", "0.0.0.0         10.0.2.2        0.0.0.0         UG    0", "p1=0",
        "inet 10.0.2.51/24", "fec0::1234/64", "p6=0", "mtu 1400", "<BROADCAST,MULTICAST> mtu 1500", "down=1", "p2=0",
        "udhcpc: lease of 10.0.2.15 obtained from 10.0.2.2", "udhcpc=0",
    ]);
}

/// Network namespaces (user/c/netnstest.c, which passes on Linux too), and that the
/// initial one comes out of it as it was.
#[test_case]
fn network_namespaces() {
    let names = || net::with(|n| Ok(n.ifaces.iter().map(|i| i.name.clone()).collect::<Vec<_>>())).unwrap();
    let before = names();
    for _ in 0..3 {
        x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
        let pid = process::spawn_foreground("/usr/bin/netnstest", &["netnstest"]).expect("spawn netnstest");
        let st = process::wait_blocking(pid);
        let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
        let out = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(st, exited(0), "netnstest: {}", out);
        assert!(out.contains("netnstest: ok"), "{}", out);
        assert_eq!(names(), before);
    }
}

/// A network card moved to a namespace works there, and comes back when it ends.
#[test_case]
fn a_card_in_a_namespace() {
    if !have_busybox() { return; }
    wait_eth1();
    let (st, out) = ash("unshare -n sh -c 'echo $$ >/tmp/pid; sleep 2; ip addr add 10.0.3.15/24 dev eth1; ip link set eth1 up; ip link; \
        ping -c 1 10.0.3.2; echo ping=$?' & sleep 1\nip link set eth1 netns $(cat /tmp/pid); echo move=$?\nip link show eth1; echo gone=$?\nwait\n\
        ip link show eth1; ping -c 1 10.0.2.2 >/dev/null; echo eth0=$?\n\
        ip link add a0 type veth; ip link | grep a0; ip link del a0; ip link | grep -c veth\n\
        touch /tmp/ns; unshare -n sh -c 'ip link set lo up; mount --bind /proc/self/ns/net /tmp/ns'; echo kept=$?\n\
        nsenter --net=/tmp/ns ip link; nsenter --net=/tmp/ns ping -c 1 127.0.0.1 >/dev/null; echo in=$?\n\
        umount /tmp/ns; nsenter --net=/tmp/ns true; echo out=$?\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    expect(&out, &["move=0", "gone=2", "eth1: <BROADCAST,MULTICAST,UP", "ping=0", "eth1: <BROADCAST,MULTICAST> mtu 1500", "eth0=0", "a0@veth0", "\n0\n", "kept=0", "1: lo: <LOOPBACK,UP,LOWER_UP>", "in=0", "out=1"]);
    // As it was, for the other tests.
    let (st, out) = ash("ip link set eth1 up; ip addr add 10.0.3.15/24 dev eth1; ip route add default via 10.0.3.2 dev eth1 src 10.0.3.15 metric 101; exit 0\n");
    assert_eq!(st, exited(0), "{}", out);
}
