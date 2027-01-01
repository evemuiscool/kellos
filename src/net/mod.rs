//! The TCP/IP stack: Ethernet, ARP, IPv4 and IPv6 (with fragmentation and reassembly,
//! ICMP/ICMPv6, neighbour discovery, SLAAC, MLD), UDP, TCP (window scaling, SACK,
//! NewReno congestion control, keepalives), raw IP and packet sockets, rtnetlink, the
//! classic interface ioctls and the Linux /proc/net files, over any number of
//! interfaces: `lo`, one `ethN` per network card (e1000, igb) and one `wlanN` per WiFi
//! radio (wifi/).
//!
//! Addresses are 16 bytes for both families (IPv4 as ::ffff:a.b.c.d), so one socket
//! table, routing table and neighbour cache serve both.
//!
//! Each Ethernet interface is configured by the kernel's DHCP client (dhcp.rs) and IPv6
//! stateless autoconfiguration, until someone configures it by hand (ifconfig, ip,
//! route, a user-space DHCP client), which stops the kernel client on that interface.
//!
//! Netconsole: kernel log lines (klog.rs) go out as UDP datagrams to a collector set at
//! build time (`KELLOS_NETCONSOLE=ip:port cargo build`) or in `/disk/etc/netconsole.conf`.
//!
//! Packets are processed by whoever calls `poll()`: the NIC interrupt's tasklet, a
//! timer-driven work item, and any process inside a socket system call.
pub mod addr;
pub mod dhcp;
pub mod frag;
pub mod genetlink;
pub mod iface;
pub mod ioctl;
pub mod ipv4;
pub mod ipv6;
pub mod neigh;
pub mod netlink;
pub mod ns;
pub mod procnet;
pub mod raw;
pub mod route;
pub mod socket;
pub mod syscalls;
pub mod tcp;
pub mod udp;
pub mod unix;
pub mod veth;
pub mod vsock;
pub mod wifi;

use crate::drivers::net::{e1000, igb};
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};

pub use addr::{checksum, fmt_addr, fmt_ip, fmt_mac, Addr, Ip, Ip6};
pub use ns::SockRef;
pub use socket::{Socket, SOCK_DGRAM, SOCK_RAW, SOCK_STREAM};
pub use tcp::Tcb;

/// A network card driver.
pub trait NetDevice: Send {
    fn name(&self) -> String;
    fn mac(&self) -> [u8; 6];
    fn link_up(&self) -> bool;
    /// How it interrupts (for the log).
    fn irq_desc(&self) -> String;
    /// Queue one Ethernet frame; false if the ring is full.
    fn send(&mut self, frame: &[u8]) -> bool;
    /// Next received frame, if any.
    fn recv(&mut self) -> Option<Vec<u8>>;
    /// Called every poll: Some(new state) when the link went up or down.
    fn poll_link(&mut self) -> Option<bool> { None }
    /// Receive frames for every MAC address.
    fn set_promisc(&mut self, _on: bool) {}
    /// Take a new MAC address; false if the card can't.
    fn set_mac(&mut self, _mac: [u8; 6]) -> bool { false }
    /// May the interface come up? (A WiFi radio whose kill switch is on: ERFKILL.)
    fn can_up(&self) -> Result<(), i64> { Ok(()) }
    /// The interface was taken up or down.
    fn set_up(&mut self, _up: bool) {}
    /// A made-up interface's kind (IFLA_INFO_KIND); None for a card. It goes when its
    /// network namespace does; a card goes back to the initial one.
    fn kind(&self) -> Option<&'static str> { None }
    /// Can it be moved to another network namespace?
    fn movable(&self) -> bool { true }
    /// The interface should be deleted (the other end of the veth pair was).
    fn gone(&self) -> bool { false }
    /// The interface at the other end (a veth pair).
    fn peer_index(&self) -> Option<u32> { None }
}

/// Counters for /proc/net/snmp.
#[derive(Default)]
pub struct Stats {
    pub ip_in_receives: u64,
    pub ip_in_hdr_errors: u64,
    pub ip_in_addr_errors: u64,
    pub ip_in_delivers: u64,
    pub ip_out_requests: u64,
    pub ip_reasm_reqds: u64,
    pub ip_reasm_oks: u64,
    pub ip_frag_oks: u64,
    pub ip_frag_creates: u64,
    pub icmp_in: u64,
    pub icmp_in_errors: u64,
    pub icmp_out: u64,
    pub ip6_in_receives: u64,
    pub ip6_in_addr_errors: u64,
    pub ip6_in_delivers: u64,
    pub ip6_out_requests: u64,
    pub ip6_reasm_reqds: u64,
    pub ip6_reasm_oks: u64,
    pub ip6_frag_creates: u64,
    pub icmp6_in: u64,
    pub icmp6_in_errors: u64,
    pub icmp6_out: u64,
    pub tcp_active_opens: u64,
    pub tcp_passive_opens: u64,
    pub tcp_in_segs: u64,
    pub tcp_out_segs: u64,
    pub tcp_in_errs: u64,
    pub tcp_out_rsts: u64,
    pub tcp_retrans_closed: u64,
    pub listen_drops: u64,
    pub udp_in: u64,
    pub udp_out: u64,
    pub udp_no_ports: u64,
    pub udp_in_errors: u64,
    pub udp_rcvbuf_errors: u64,
}

pub struct Net {
    /// The initial namespace's (ns.rs), whose addresses `set_cfg` has.
    pub initial: bool,
    pub ifaces: Vec<iface::Iface>,
    pub routes: Vec<route::Route>,
    /// Neighbour cache (ARP and NDP), by (interface, address).
    pub neigh: BTreeMap<(u32, Addr), neigh::Neigh>,
    pub sockets: BTreeMap<u32, socket::Socket>,
    pub frags: frag::Reassembly,
    /// IP packets we sent to ourselves, delivered on the next poll.
    pub loopback: VecDeque<Vec<u8>>,
    pub next_sock: u32,
    pub next_port: u16,
    pub ip_id: u16,
    pub frag6_id: u32,
    /// DNS servers configured by hand (none yet: /etc/resolv.conf is generated from
    /// what DHCP and router advertisements gave).
    pub static_dns: Vec<Addr>,
    /// Netconsole collector, and how much of the kernel log has been sent.
    pub netconsole: Option<(Ip, u16)>,
    pub nc_cursor: u64,
    pub nc_sent: u64,
    pub stats: Stats,
}

pub(crate) static NET: SpinLockNoIrq<Option<Net>> = SpinLockNoIrq::new(None);

/// Run `f` on the initial namespace's stack (ENETUNREACH when there is none).
pub fn with<R>(f: impl FnOnce(&mut Net) -> Result<R, i64>) -> Result<R, i64> {
    let mut g = NET.lock();
    let net = g.as_mut().ok_or(ENETUNREACH)?;
    f(net)
}

pub fn up() -> bool { NET.lock().is_some() }

// ---------------- the primary interface's IPv4 configuration ----------------
// Atomics, readable without the stack lock (boot log, /etc/resolv.conf, tests).

static CFG_IP: AtomicU32 = AtomicU32::new(0);
static CFG_MASK: AtomicU32 = AtomicU32::new(0);
static CFG_GW: AtomicU32 = AtomicU32::new(0);
static CFG_DNS: AtomicU32 = AtomicU32::new(0);

fn load(a: &AtomicU32) -> Ip { a.load(Ordering::Relaxed).to_be_bytes() }

pub(crate) fn set_cfg(ip: Ip, mask: Ip, gw: Ip, dns: Ip) {
    CFG_MASK.store(u32::from_be_bytes(mask), Ordering::Relaxed);
    CFG_GW.store(u32::from_be_bytes(gw), Ordering::Relaxed);
    CFG_DNS.store(u32::from_be_bytes(dns), Ordering::Relaxed);
    CFG_IP.store(u32::from_be_bytes(ip), Ordering::Relaxed);
}

/// eth0's (first) IPv4 address, 0.0.0.0 while it has none.
pub fn our_ip() -> Ip { load(&CFG_IP) }
pub fn netmask() -> Ip { load(&CFG_MASK) }
/// The IPv4 default gateway.
pub fn gateway() -> Ip { load(&CFG_GW) }
pub fn configured() -> bool { our_ip() != [0; 4] }
/// The first IPv4 DNS server.
pub fn dns_server() -> Option<Ip> { Some(load(&CFG_DNS)).filter(|ip| *ip != [0; 4]) }
/// Every DNS server known (IPv4 first), for /etc/resolv.conf.
pub fn dns_servers() -> Vec<Addr> { with(|n| Ok(n.dns_servers())).unwrap_or_default() }
/// eth0's address, or 127.0.0.1 while it has none.
pub fn local_ip() -> Ip { if configured() { our_ip() } else { [127, 0, 0, 1] } }

// ---------------- waking and polling ----------------

/// Bumped whenever the stack does something a blocked process might care about.
pub static GEN: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 { GEN.load(Ordering::Relaxed) }
pub(crate) fn bump() { GEN.fetch_add(1, Ordering::Relaxed); NET_WQ.wake_all(); }

/// Tasks blocked in socket calls (and poll/select on sockets) sleep here. Woken whenever
/// the stack changes state (`bump`) and when a NIC interrupts with frames to process;
/// sleepers re-check their own socket, running the stack themselves (`poll`).
pub static NET_WQ: crate::sync::WaitQueue = crate::sync::WaitQueue::new();

/// From NIC interrupt handlers (after acking the device): process the frames in the
/// NET tasklet.
pub fn irq_wake() { NET_TASKLET.schedule(); }

/// Bottom half of the NIC interrupts: run the stack, which wakes the tasks waiting on
/// sockets. If the stack is busy in a task on another CPU, that task is polling anyway.
static NET_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("net-rx", || {
    let did = match NET.try_lock() { Some(mut g) => g.as_mut().map(|n| n.poll()).unwrap_or(false), None => false } | ns::poll_moved();
    if did { bump(); } else { NET_WQ.wake_all(); }
});

/// Run every namespace's stack once.
pub fn poll() { ns::poll_all(); }

impl Net {
    fn new(initial: bool) -> Net {
        let seed = crate::random::u64();
        Net {
            initial, ifaces: Vec::new(), routes: Vec::new(), neigh: BTreeMap::new(), sockets: BTreeMap::new(),
            frags: frag::Reassembly::default(), loopback: VecDeque::new(), next_sock: 1,
            next_port: socket::EPHEMERAL.start() + (seed % 10000) as u16, ip_id: (seed >> 48) as u16, frag6_id: (seed >> 16) as u32,
            static_dns: Vec::new(), netconsole: None, nc_cursor: 0, nc_sent: 0, stats: Stats::default(),
        }
    }

    /// Receive, run every timer, deliver loopback traffic. True if anything happened.
    pub fn poll(&mut self) -> bool {
        let mut did = false;
        let devs: Vec<u32> = self.ifaces.iter().filter(|i| i.dev.is_some()).map(|i| i.index).collect();
        for index in devs {
            if self.iface(index).is_some_and(|i| i.dev.as_ref().unwrap().gone()) { self.remove_iface(index); did = true; continue; }
            let link = self.iface_mut(index).and_then(|i| i.dev.as_mut().unwrap().poll_link());
            if let Some(up) = link { self.link_changed(index, up); did = true; }
            for _ in 0..128 {
                let Some(f) = self.iface_mut(index).and_then(|i| i.dev.as_mut().unwrap().recv()) else { break };
                self.rx_frame(index, &f);
                did = true;
            }
            dhcp::Dhcp::tick(self, index);
        }
        did |= self.ip6_timers();
        did |= self.neigh_timers();
        did |= self.frags.expire();
        self.expire_routes();
        did |= self.netconsole_flush();
        self.tcp_timers();
        // Packets to ourselves: keep going until the conversation settles (a SYN queues a
        // SYN-ACK which queues an ACK...), bounded so a misbehaving pair can't wedge us.
        for _ in 0..64 {
            if self.loopback.is_empty() { break; }
            did = true;
            let batch: Vec<Vec<u8>> = self.loopback.drain(..).collect();
            for p in batch { self.loopback_rx(p); }
            self.tcp_timers();
        }
        did
    }

    /// Is a timer running that wants polling every 10 ms?
    fn busy(&self) -> bool {
        !self.loopback.is_empty()
            || self.neigh.values().any(|e| e.mac.is_none())
            || self.ip6_busy()
            || self.sockets.values().any(|s| s.tcb().is_some_and(|t| t.timer_active()))
    }

    /// A UDP datagram from the kernel itself (netconsole), from the routed source.
    fn kernel_udp(&mut self, sport: u16, dst: Ip, dport: u16, data: &[u8]) -> Result<(), i64> {
        let dst = addr::mapped(dst);
        let d = self.route(&dst, None)?;
        let mut u = Vec::with_capacity(8 + data.len());
        u.extend_from_slice(&sport.to_be_bytes());
        u.extend_from_slice(&dport.to_be_bytes());
        u.extend_from_slice(&((8 + data.len()) as u16).to_be_bytes());
        u.extend_from_slice(&[0, 0]);
        u.extend_from_slice(data);
        let c = addr::l4_checksum(&d.src, &dst, addr::PROTO_UDP, &u);
        u[6..8].copy_from_slice(&(if c == 0 { 0xFFFF } else { c }).to_be_bytes());
        self.stats.udp_out += 1;
        let src = d.src;
        self.ip_send(&d, &src, &dst, addr::PROTO_UDP, &u, 64, 0, false)
    }
}

/// Is a protocol timer running that wants polling every 10 ms? (DHCP retries in
/// seconds: 250 ms is fine.)
pub fn busy() -> bool { ns::busy() }

// ---------------- bringing it up ----------------

static NIC_LINE: AtomicU8 = AtomicU8::new(0);

/// The first e1000's PCI interrupt line (its Interrupt Line register), 0 if none.
pub fn nic_irq_line() -> u8 { NIC_LINE.load(Ordering::Relaxed) }

/// Find the network cards (igb family, e1000, then virtio), start the stack with `lo` and an
/// `ethN` per card, and wait up to `dhcp_wait_ms` for DHCP to configure eth0 (it keeps
/// trying in the background after that). Returns a description for the boot log.
pub fn init() -> Result<String, &'static str> { init_with_timeout(6000) }

pub fn init_with_timeout(dhcp_wait_ms: u64) -> Result<String, &'static str> {
    if NET.lock().is_some() { return Ok(String::from("already up")); }
    let mut cards: Vec<Box<dyn NetDevice>> = Vec::new();
    for dev in igb::Igb::probe_all() {
        match igb::Igb::init(dev) {
            Ok(n) => cards.push(Box::new(n)),
            Err(e) => crate::serial_println!("[net] igb {:02x}:{:02x}.{}: {}", dev.bus, dev.dev, dev.func, e),
        }
    }
    for dev in crate::pci::scan().into_iter().filter(|d| d.vendor == 0x8086 && matches!(d.device, 0x100E | 0x100F | 0x1004 | 0x1015)) {
        match e1000::E1000::init(dev) {
            Ok(e) => {
                if NIC_LINE.load(Ordering::Relaxed) == 0 { NIC_LINE.store(e.irq, Ordering::Relaxed); }
                cards.push(Box::new(e));
            }
            Err(e) => crate::serial_println!("[net] e1000: {}", e),
        }
    }
    for n in crate::drivers::virtio::net::probe_all() { cards.push(Box::new(n)); }
    let seed = crate::random::u64();
    let mut net = Net::new(true);
    net.netconsole = netconsole_build_config();
    // Loopback.
    net.ifaces.push(iface::Iface::new(iface::LO, String::from("lo"), None));
    let _ = net.set_up(iface::LO, true);
    // Cards.
    let mut desc = Vec::new();
    let n_cards = cards.len();
    for (k, card) in cards.into_iter().enumerate() {
        let index = iface::next_index();
        let name = format!("eth{}", k);
        let d = format!("{}: {} {}, {}", name, card.name(), fmt_mac(card.mac()), card.irq_desc());
        crate::serial_println!("[net] {}", d);
        desc.push(d);
        let mut i = iface::Iface::new(index, name, Some(card));
        i.dhcp = Some(dhcp::Dhcp::new(seed.wrapping_add(k as u64 * 0x9e37_79b9)));
        net.ifaces.push(i);
        let _ = net.set_up(index, true);
    }
    *NET.lock() = Some(net);
    if n_cards == 0 {
        crate::hw::skipped("nic", "no igb-family, e1000 or virtio network card on the PCI bus");
        return Err("no supported network card");
    }
    let bound = wait_configured(dhcp_wait_ms);
    let link = with(|n| Ok(n.primary().is_some_and(|i| i.link))).unwrap_or(false);
    let desc = desc.join("; ");
    Ok(if bound {
        format!("{}, {}/{} gw {} dns {} (DHCP)", desc, fmt_ip(our_ip()), dhcp::prefix_len(netmask()), fmt_ip(gateway()),
            dns_server().map(fmt_ip).unwrap_or_else(|| "-".into()))
    } else {
        format!("{}, link {}, no DHCP lease yet (still trying)", desc, if link { "up" } else { "down" })
    })
}

/// Poll the stack until eth0 has an IPv4 address or `ms` have passed.
pub fn wait_configured(ms: u64) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    while !configured() && !crate::time::tsc_passed(end) {
        poll();
        if x86_64::instructions::interrupts::are_enabled() { x86_64::instructions::hlt(); }
    }
    configured()
}

/// Keep the stack moving (neighbour and DHCP retries, router solicitations, TCP
/// retransmissions, TIME_WAIT) even when no task is inside a socket call: delayed work
/// that re-queues itself, every 10 ms while a protocol timer is running, else every
/// 250 ms. Received frames don't wait for it: the NIC interrupt runs the stack.
pub fn start_background() {
    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    let w = WORK.call_once(|| crate::workqueue::DelayedWork::new("net-timers", || {
        poll();
        WORK.get().unwrap().queue(if busy() { 10 } else { 250 });
    }));
    w.queue(0);
}

/// The overview in /proc/net/stack.
pub fn describe() -> String { procnet::stack_overview() }

// ---------------- netconsole ----------------

/// Source port of netconsole datagrams (Linux's default).
pub const NETCONSOLE_SRC_PORT: u16 = 6665;

/// Parse "a.b.c.d:port" (or "a.b.c.d port"; port defaults to 6666).
pub fn parse_target(s: &str) -> Option<(Ip, u16)> {
    let s = s.trim();
    let (ip, port) = match s.split_once(|c| c == ':' || c == ' ') {
        Some((a, b)) => (a, b.trim().parse().ok()?),
        None => (s, 6666),
    };
    let mut out = [0u8; 4];
    let mut parts = ip.split('.');
    for o in out.iter_mut() { *o = parts.next()?.parse().ok()?; }
    if parts.next().is_some() || port == 0 { return None; }
    Some((out, port))
}

/// Collector from the build: `KELLOS_NETCONSOLE=10.0.2.2:6666 cargo build`.
fn netconsole_build_config() -> Option<(Ip, u16)> {
    let t = option_env!("KELLOS_NETCONSOLE").and_then(parse_target);
    if let Some((ip, port)) = t { crate::serial_println!("[netconsole] built in: {}:{}", fmt_ip(ip), port); }
    t
}

/// Point netconsole at a collector (None: off). Starts with the oldest log line still
/// buffered, so the boot log arrives too.
pub fn set_netconsole(target: Option<(Ip, u16)>) {
    let _ = with(|n| { n.netconsole = target; n.nc_cursor = 0; Ok(()) });
}

pub fn netconsole_target() -> Option<(Ip, u16)> { with(|n| Ok(n.netconsole)).ok().flatten() }

/// Read `/disk/etc/netconsole.conf` (first line that isn't a comment: "ip:port"), for a
/// RAM disk set up by tools/mkusb.sh. A build-time target wins.
pub fn netconsole_from_config() {
    if netconsole_target().is_some() { return; }
    let Ok(text) = crate::ext2::with(|fs| { let ino = fs.walk(&["etc".into(), "netconsole.conf".into()])?; fs.read_all(ino) }) else { return };
    let text = String::from_utf8_lossy(&text);
    match text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).and_then(parse_target) {
        Some(t) => {
            crate::serial_println!("[netconsole] from /disk/etc/netconsole.conf: {}:{}", fmt_ip(t.0), t.1);
            set_netconsole(Some(t));
        }
        None => crate::serial_println!("[netconsole] /disk/etc/netconsole.conf: no ip:port line"),
    }
}

impl Net {
    /// Send complete kernel-log lines not sent yet, one datagram each (at most 32 per
    /// poll). Waits for a route: a collector off-link needs the gateway.
    fn netconsole_flush(&mut self) -> bool {
        let Some((ip, port)) = self.netconsole else { return false };
        if self.route(&addr::mapped(ip), None).is_err() || !configured() { return false; }
        let (text, end) = crate::klog::read_from(self.nc_cursor, 32 * 1024);
        let start = end - text.len() as u64; // later than the cursor if text was overwritten
        let mut sent = 0;
        let mut pos = 0;
        while sent < 32 {
            let Some(nl) = text[pos..].iter().position(|&b| b == b'\n') else { break };
            let line = &text[pos..pos + nl + 1];
            if line.len() > 1 { let _ = self.kernel_udp(NETCONSOLE_SRC_PORT, ip, port, &line[..line.len().min(1400)]); }
            pos += nl + 1;
            sent += 1;
        }
        self.nc_cursor = start + pos as u64;
        self.nc_sent += sent as u64;
        sent > 0
    }
}
