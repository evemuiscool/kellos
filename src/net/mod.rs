//! A small TCP/IP stack: Ethernet, ARP, IPv4, ICMP (echo + Linux-style ping sockets),
//! UDP and TCP, on top of any `NetDevice` (e1000, igb).
//!
//! The interface is configured by DHCP (dhcp.rs): address, netmask, gateway and DNS
//! server (exported as /etc/resolv.conf; name resolution happens in user space). Until
//! the first ACK the interface has no address. Loopback (127/8) is normalised to the
//! configured address (127.0.0.1 while there is none), so it uses the same checksums
//! and socket matching as everything else.
//!
//! Netconsole: kernel log lines (klog.rs) go out as UDP datagrams to a collector set at
//! build time (`RUSTOS_NETCONSOLE=ip:port cargo build`) or in `/disk/etc/netconsole.conf`.
//!
//! Packets are processed by whoever calls `poll()`: a kernel task every timer tick, and
//! any process inside a socket system call.
pub mod dhcp;
pub mod unix;
use crate::drivers::net::{e1000, igb};
mod tcp;

use crate::syscall::errno::*;
use crate::task::timer;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::sync::SpinLockNoIrq;
pub use tcp::Tcb;

pub type Ip = [u8; 4];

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
}

/// Address of a byte whose bit 0 is set once the NIC has filled the next receive
/// descriptor (its DD bit), so the scheduler can see incoming packets without a lock.
pub(crate) static RX_DD: AtomicU64 = AtomicU64::new(0);

/// Interface configuration from DHCP (0.0.0.0 = none yet). Atomics, so loopback
/// normalisation and checksums can read it without the stack lock.
static CFG_IP: AtomicU32 = AtomicU32::new(0);
static CFG_MASK: AtomicU32 = AtomicU32::new(0);
static CFG_GW: AtomicU32 = AtomicU32::new(0);
static CFG_DNS: AtomicU32 = AtomicU32::new(0);

fn load(a: &AtomicU32) -> Ip { a.load(Ordering::Relaxed).to_be_bytes() }

/// The configured address, 0.0.0.0 before DHCP has bound.
pub fn our_ip() -> Ip { load(&CFG_IP) }
pub fn netmask() -> Ip { load(&CFG_MASK) }
pub fn gateway() -> Ip { load(&CFG_GW) }
pub fn configured() -> bool { our_ip() != [0; 4] }
/// The DNS server DHCP gave us (option 6).
pub fn dns_server() -> Option<Ip> { Some(load(&CFG_DNS)).filter(|ip| *ip != [0; 4]) }
/// The address our own packets carry: the configured one, or 127.0.0.1 before that
/// (so loopback works without a network).
pub fn local_ip() -> Ip { if configured() { our_ip() } else { [127, 0, 0, 1] } }

pub(crate) fn set_config(l: Option<dhcp::Lease>) {
    let l = l.unwrap_or_default();
    CFG_MASK.store(u32::from_be_bytes(l.mask), Ordering::Relaxed);
    CFG_GW.store(u32::from_be_bytes(l.router), Ordering::Relaxed);
    CFG_DNS.store(u32::from_be_bytes(l.dns), Ordering::Relaxed);
    CFG_IP.store(u32::from_be_bytes(l.ip), Ordering::Relaxed);
    bump();
}

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

/// Bumped whenever the stack does something a blocked process might care about.
pub static GEN: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 { GEN.load(Ordering::Relaxed) }
fn bump() { GEN.fetch_add(1, Ordering::Relaxed); NET_WQ.wake_all(); }

/// Tasks blocked in socket calls (and poll/select on sockets) sleep here. Woken whenever
/// the stack changes state (`bump`) and when the NIC interrupts with frames to process;
/// sleepers re-check their own socket, running the stack themselves (`poll`).
pub static NET_WQ: crate::sync::WaitQueue = crate::sync::WaitQueue::new();

/// From NIC interrupt handlers (after acking the device): process the frames in the
/// NET tasklet.
pub fn irq_wake() { NET_TASKLET.schedule(); }

/// Bottom half of the NIC interrupt: run the stack (deliver frames, answer ARP/ping,
/// advance TCP), which wakes the tasks waiting on sockets. If the stack is busy in a
/// task on another CPU, that task is polling anyway.
static NET_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("net-rx", || {
    let did = match NET.try_lock() { Some(mut g) => g.as_mut().map(|n| n.poll()).unwrap_or(false), None => return };
    if did { bump(); } else { NET_WQ.wake_all(); }
});

/// Something a blocked process is waiting for might have happened.
pub fn maybe_ready(gen: u64) -> bool { generation() != gen || rx_pending() }

/// The NIC has a received frame waiting (lock-free; see `RX_DD`).
pub fn rx_pending() -> bool {
    let a = RX_DD.load(Ordering::Relaxed);
    a != 0 && unsafe { core::ptr::read_volatile(a as *const u8) } & 1 != 0
}

pub enum Proto { Icmp, Udp, Tcp(Tcb) }

pub struct Socket {
    pub proto: Proto,
    pub local_port: u16,
    pub remote: Option<(Ip, u16)>,
    /// Datagram queue (ICMP / UDP): payload, source address, source port.
    pub dgrams: VecDeque<(Vec<u8>, Ip, u16)>,
    pub rcvtimeo_ms: u64,
    /// The user closed it; a TCP socket lingers until its connection finishes closing.
    /// Connections waiting in a listener's accept queue are orphans too until accepted.
    pub orphan: bool,
    /// listen() was called: the backlog size.
    pub listening: Option<usize>,
    /// For a not-yet-accepted connection: the listening socket it arrived on.
    pub parent: Option<u32>,
}

#[derive(Default)]
pub struct Stats { pub rx: u64, pub tx: u64, pub rx_dropped: u64, pub arp_q: u64 }

pub struct Net {
    nic: alloc::boxed::Box<dyn NetDevice>,
    pub dhcp: dhcp::Dhcp,
    /// Netconsole collector, and how much of the kernel log has been sent.
    pub netconsole: Option<(Ip, u16)>,
    nc_cursor: u64,
    pub nc_sent: u64,
    pub mac: [u8; 6],
    arp: BTreeMap<Ip, [u8; 6]>,
    /// IP packets waiting for an ARP reply: (next hop, packet, queued at tick).
    arp_wait: Vec<(Ip, Vec<u8>, u64)>,
    arp_last_req: BTreeMap<Ip, u64>,
    pub sockets: BTreeMap<u32, Socket>,
    /// IP packets we sent to ourselves, delivered on the next poll.
    loopback: VecDeque<Vec<u8>>,
    next_sock: u32,
    next_port: u16,
    ip_id: u16,
    pub stats: Stats,
}

static NET: SpinLockNoIrq<Option<Net>> = SpinLockNoIrq::new(None);

pub fn with<R>(f: impl FnOnce(&mut Net) -> Result<R, i64>) -> Result<R, i64> {
    let mut g = NET.lock();
    let net = g.as_mut().ok_or(ENETUNREACH)?;
    f(net)
}

pub fn up() -> bool { NET.lock().is_some() }

pub fn checksum(chunks: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    let mut odd: Option<u8> = None;
    for c in chunks {
        for &b in c.iter() {
            match odd.take() {
                Some(hi) => sum += (hi as u32) << 8 | b as u32,
                None => odd = Some(b),
            }
        }
    }
    if let Some(hi) = odd { sum += (hi as u32) << 8; }
    while sum >> 16 != 0 { sum = (sum & 0xFFFF) + (sum >> 16); }
    !(sum as u16)
}

pub fn fmt_ip(ip: Ip) -> String { format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]) }
fn fmt_mac(m: [u8; 6]) -> String {
    format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
}

fn be16(b: &[u8], o: usize) -> u16 { u16::from_be_bytes([b[o], b[o + 1]]) }

impl Net {
    // ---------------- link layer ----------------

    fn send_frame(&mut self, dst: [u8; 6], ethertype: u16, payload: &[u8]) {
        let mut f = Vec::with_capacity(14 + payload.len().max(46));
        f.extend_from_slice(&dst);
        f.extend_from_slice(&self.mac);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.extend_from_slice(payload);
        while f.len() < 60 { f.push(0); } // minimum Ethernet frame
        if self.nic.send(&f) { self.stats.tx += 1; }
    }

    fn arp_request(&mut self, ip: Ip) {
        let now = timer::ticks();
        if let Some(&t) = self.arp_last_req.get(&ip) {
            if now < t + timer::ms_to_ticks(1000) { return; } // at most one request per second
        }
        self.arp_last_req.insert(ip, now);
        let mut p = Vec::with_capacity(28);
        p.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]); // Ethernet/IPv4, request
        p.extend_from_slice(&self.mac);
        p.extend_from_slice(&our_ip()); // 0.0.0.0 before DHCP: an ARP probe
        p.extend_from_slice(&[0; 6]);
        p.extend_from_slice(&ip);
        self.send_frame([0xFF; 6], 0x0806, &p);
    }

    fn handle_arp(&mut self, p: &[u8]) {
        if p.len() < 28 || be16(p, 0) != 1 || be16(p, 2) != 0x0800 { return; }
        let op = be16(p, 6);
        let smac: [u8; 6] = p[8..14].try_into().unwrap();
        let sip: Ip = p[14..18].try_into().unwrap();
        let tip: Ip = p[24..28].try_into().unwrap();
        if !configured() || tip != our_ip() { return; }
        self.arp.insert(sip, smac);
        if op == 1 {
            let mut r = Vec::with_capacity(28);
            r.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]); // reply
            r.extend_from_slice(&self.mac);
            r.extend_from_slice(&our_ip());
            r.extend_from_slice(&smac);
            r.extend_from_slice(&sip);
            self.send_frame(smac, 0x0806, &r);
        }
        // Release packets that were waiting for this address.
        let waiting: Vec<_> = self.arp_wait.iter().filter(|w| w.0 == sip).map(|w| w.1.clone()).collect();
        self.arp_wait.retain(|w| w.0 != sip);
        for pkt in waiting { self.send_frame(smac, 0x0800, &pkt); }
    }

    // ---------------- IPv4 ----------------

    pub fn send_ip(&mut self, dst: Ip, proto: u8, payload: &[u8]) { self.send_ip_from(local_ip(), dst, proto, payload) }

    pub fn send_ip_from(&mut self, src: Ip, dst: Ip, proto: u8, payload: &[u8]) {
        self.ip_id = self.ip_id.wrapping_add(1);
        let total = 20 + payload.len();
        let mut p = Vec::with_capacity(total);
        p.extend_from_slice(&[0x45, 0]);
        p.extend_from_slice(&(total as u16).to_be_bytes());
        p.extend_from_slice(&self.ip_id.to_be_bytes());
        p.extend_from_slice(&[0x40, 0, 64, proto, 0, 0]); // don't fragment, TTL 64
        p.extend_from_slice(&src);
        p.extend_from_slice(&dst);
        let c = checksum(&[&p[..20]]);
        p[10..12].copy_from_slice(&c.to_be_bytes());
        p.extend_from_slice(payload);

        if dst == local_ip() || dst[0] == 127 {
            self.loopback.push_back(p);
            return;
        }
        if dst == [255; 4] || (configured() && dst == broadcast_addr()) { return self.send_frame([0xFF; 6], 0x0800, &p); }
        if !configured() { self.stats.rx_dropped += 1; return; } // no address, no route
        let (ip, mask) = (our_ip(), netmask());
        let local = (0..4).all(|i| dst[i] & mask[i] == ip[i] & mask[i]);
        let hop = if local { dst } else { gateway() };
        if hop == [0; 4] { return; } // off-link and no router
        match self.arp.get(&hop) {
            Some(&mac) => self.send_frame(mac, 0x0800, &p),
            None => {
                self.stats.arp_q += 1;
                self.arp_wait.push((hop, p, timer::ticks()));
                self.arp_request(hop);
            }
        }
    }

    fn handle_ip(&mut self, p: &[u8], from_loopback: bool) {
        if p.len() < 20 || p[0] >> 4 != 4 { return; }
        let ihl = (p[0] & 0x0F) as usize * 4;
        let total = be16(p, 2) as usize;
        if total > p.len() || ihl < 20 || total < ihl { return; }
        if be16(p, 6) & 0x3FFF != 0 { self.stats.rx_dropped += 1; return; } // fragments: unsupported
        let dst: Ip = p[16..20].try_into().unwrap();
        let for_us = dst == local_ip() || dst == [255; 4] || (configured() && dst == broadcast_addr())
            || (from_loopback && dst[0] == 127)
            // Before DHCP has bound, a server may unicast its OFFER/ACK to the new address.
            || (!configured() && p[9] == PROTO_UDP);
        if !for_us { return; }
        let src: Ip = p[12..16].try_into().unwrap();
        let body = &p[ihl..total];
        match p[9] {
            PROTO_ICMP => self.handle_icmp(src, body),
            PROTO_UDP => self.handle_udp(src, dst, body),
            PROTO_TCP => self.handle_tcp(src, dst, body),
            _ => {}
        }
    }

    // ---------------- ICMP ----------------

    fn handle_icmp(&mut self, src: Ip, m: &[u8]) {
        if m.len() < 8 || checksum(&[m]) != 0 { return; }
        match m[0] {
            8 => {
                // Echo request: answer it.
                let mut r = m.to_vec();
                r[0] = 0;
                r[2] = 0; r[3] = 0;
                let c = checksum(&[&r]);
                r[2..4].copy_from_slice(&c.to_be_bytes());
                self.send_ip(src, PROTO_ICMP, &r);
            }
            0 => {
                // Echo reply: to the ping socket whose port is the identifier.
                let id = be16(m, 4);
                if let Some(s) = self.sockets.values_mut().find(|s| matches!(s.proto, Proto::Icmp) && s.local_port == id) {
                    if s.dgrams.len() < 64 { s.dgrams.push_back((m.to_vec(), src, 0)); }
                }
            }
            _ => {}
        }
    }

    // ---------------- UDP ----------------

    fn handle_udp(&mut self, src: Ip, dst: Ip, u: &[u8]) {
        if u.len() < 8 { return; }
        let (sport, dport, len) = (be16(u, 0), be16(u, 2), be16(u, 4) as usize);
        if len < 8 || len > u.len() { return; }
        if be16(u, 6) != 0 && checksum(&[&src, &dst, &[0, PROTO_UDP], &(len as u16).to_be_bytes(), &u[..len]]) != 0 {
            self.stats.rx_dropped += 1;
            return;
        }
        if dport == dhcp::CLIENT_PORT && sport == dhcp::SERVER_PORT {
            let msg = u[8..len].to_vec();
            dhcp::Dhcp::input(self, &msg);
            if self.dhcp.state == dhcp::State::Bound { let r = gateway(); if r != [0; 4] { self.arp_request(r); } }
            return;
        }
        if let Some(s) = self.sockets.values_mut().find(|s| matches!(s.proto, Proto::Udp) && s.local_port == dport) {
            if let Some((rip, rport)) = s.remote {
                if rip != src || rport != sport { return; } // connected: only from the peer
            }
            if s.dgrams.len() < 64 { s.dgrams.push_back((u[8..len].to_vec(), src, sport)); }
        }
    }

    pub fn send_udp(&mut self, sport: u16, dst: Ip, dport: u16, data: &[u8]) { self.send_udp_src(local_ip(), sport, dst, dport, data) }

    /// From our configured address (0.0.0.0 before DHCP has bound: DHCP itself).
    pub fn send_udp_from(&mut self, sport: u16, dst: Ip, dport: u16, data: &[u8]) { self.send_udp_src(our_ip(), sport, dst, dport, data) }

    fn send_udp_src(&mut self, src: Ip, sport: u16, dst: Ip, dport: u16, data: &[u8]) {
        let len = 8 + data.len();
        let mut u = Vec::with_capacity(len);
        u.extend_from_slice(&sport.to_be_bytes());
        u.extend_from_slice(&dport.to_be_bytes());
        u.extend_from_slice(&(len as u16).to_be_bytes());
        u.extend_from_slice(&[0, 0]);
        u.extend_from_slice(data);
        let c = checksum(&[&src, &dst, &[0, PROTO_UDP], &(len as u16).to_be_bytes(), &u]);
        u[6..8].copy_from_slice(&(if c == 0 { 0xFFFF } else { c }).to_be_bytes());
        self.send_ip_from(src, dst, PROTO_UDP, &u);
    }

    // ---------------- TCP ----------------

    fn handle_tcp(&mut self, src: Ip, dst: Ip, t: &[u8]) {
        if t.len() < 20 { return; }
        let len = (t.len() as u16).to_be_bytes();
        if checksum(&[&src, &dst, &[0, PROTO_TCP], &len, t]) != 0 { self.stats.rx_dropped += 1; return; }
        let (sport, dport) = (be16(t, 0), be16(t, 2));
        let seg = tcp::Segment::parse(t);
        let found = self.sockets.values().any(|s| {
            matches!(s.proto, Proto::Tcp(_)) && s.local_port == dport && s.remote == Some((src, sport))
        });
        if !found && seg.flags & (tcp::SYN | tcp::ACK | tcp::RST) == tcp::SYN {
            if let Some(lid) = self.listener_for(dport) {
                self.passive_open(lid, src, sport, dport, &seg);
                return;
            }
        }
        let found = self.sockets.iter_mut().find(|(_, s)| {
            matches!(s.proto, Proto::Tcp(_)) && s.local_port == dport && s.remote == Some((src, sport))
        });
        let Some((_, s)) = found else {
            // Nobody listening: reset (unless it's a reset).
            if seg.flags & tcp::RST == 0 {
                let (seq, ack, fl) = if seg.flags & tcp::ACK != 0 { (seg.ack, 0, tcp::RST) }
                    else { (0, seg.seq.wrapping_add(seg.data.len() as u32 + (seg.flags & tcp::SYN != 0) as u32), tcp::RST | tcp::ACK) };
                let out = tcp::build(dport, sport, seq, ack, fl, 0, &[], src);
                self.send_ip(src, PROTO_TCP, &out);
            }
            return;
        };
        let Proto::Tcp(tcb) = &mut s.proto else { return };
        let (lp, remote) = (s.local_port, s.remote.unwrap());
        let mut out = Vec::new();
        tcb.input(&seg, &mut out);
        tcb.output(&mut out);
        for o in out { let b = tcp::build(lp, remote.1, o.seq, o.ack, o.flags, o.wnd, &o.data, remote.0); self.send_ip(remote.0, PROTO_TCP, &b); }
    }

    fn listener_for(&self, port: u16) -> Option<u32> {
        self.sockets.iter().find(|(_, s)| s.listening.is_some() && s.local_port == port && !s.orphan).map(|(&id, _)| id)
    }

    /// Connections on `lid` not yet handed out by accept() (complete or still handshaking).
    fn backlog_used(&self, lid: u32) -> usize { self.sockets.values().filter(|s| s.parent == Some(lid)).count() }

    /// SYN for a listening port: create the connection's own socket and answer SYN-ACK.
    fn passive_open(&mut self, lid: u32, src: Ip, sport: u16, dport: u16, syn: &tcp::Segment) {
        let backlog = self.sockets[&lid].listening.unwrap_or(0);
        if self.backlog_used(lid) >= backlog { return; } // queue full: drop, the client retries
        let mut out = Vec::new();
        let tcb = Tcb::accept_syn(crate::syscall::rand_u64() as u32, syn, &mut out);
        let id = self.next_sock;
        self.next_sock += 1;
        self.sockets.insert(id, Socket {
            proto: Proto::Tcp(tcb), local_port: dport, remote: Some((src, sport)), dgrams: VecDeque::new(),
            rcvtimeo_ms: 0, orphan: true, listening: None, parent: Some(lid),
        });
        for o in out { let b = tcp::build(dport, sport, o.seq, o.ack, o.flags, o.wnd, &o.data, src); self.send_ip(src, PROTO_TCP, &b); }
    }

    /// Run TCP timers and transmit what each connection has queued.
    fn tcp_timers(&mut self) {
        let mut sends = Vec::new();
        for s in self.sockets.values_mut() {
            if let (Proto::Tcp(tcb), Some(remote)) = (&mut s.proto, s.remote) {
                let mut out = Vec::new();
                tcb.timer(&mut out);
                tcb.output(&mut out);
                for o in out { sends.push((tcp::build(s.local_port, remote.1, o.seq, o.ack, o.flags, o.wnd, &o.data, remote.0), remote.0)); }
            }
        }
        for (b, dst) in sends { self.send_ip(dst, PROTO_TCP, &b); }
        // Forget sockets the user closed whose connections are finished.
        self.sockets.retain(|_, s| !(s.orphan && match &s.proto { Proto::Tcp(t) => t.finished(), _ => true }));
    }

    /// Process received frames and timers. Returns whether anything happened.
    fn poll(&mut self) -> bool {
        let mut did = false;
        for _ in 0..64 {
            let Some(f) = self.nic.recv() else { break };
            did = true;
            self.stats.rx += 1;
            if f.len() < 14 { continue; }
            match be16(&f, 12) {
                0x0806 => self.handle_arp(&f[14..]),
                0x0800 => self.handle_ip(&f[14..], false),
                _ => {}
            }
        }
        if let Some(up) = self.nic.poll_link() {
            did = true;
            if !up && self.dhcp.state != dhcp::State::Init {
                // Link lost: the lease may not be valid on whatever we get plugged into next.
                self.dhcp = dhcp::Dhcp::new(crate::syscall::rand_u64());
                set_config(None);
            }
        }
        dhcp::Dhcp::tick(self);
        did |= self.netconsole_flush();
        // Give up on packets whose next hop never answered ARP (3 s).
        let now = timer::ticks();
        let before = self.arp_wait.len();
        self.arp_wait.retain(|w| now < w.2 + timer::ms_to_ticks(3000));
        did |= self.arp_wait.len() != before;
        for hop in self.arp_wait.iter().map(|w| w.0).collect::<Vec<_>>() { self.arp_request(hop); }
        self.tcp_timers();
        // Packets to ourselves: keep going until the conversation settles (a SYN queues a
        // SYN-ACK which queues an ACK...), bounded so a misbehaving pair can't wedge us.
        for _ in 0..64 {
            if self.loopback.is_empty() { break; }
            did = true;
            while let Some(p) = self.loopback.pop_front() { self.handle_ip(&p, true); }
            self.tcp_timers();
        }
        did
    }

    fn alloc_port(&mut self) -> u16 {
        loop {
            self.next_port = if self.next_port >= 60999 { 49152 } else { self.next_port + 1 };
            let p = self.next_port;
            if !self.sockets.values().any(|s| s.local_port == p) { return p; }
        }
    }
}

// ---------------- public interface (used by the socket system calls) ----------------

static NIC_LINE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// The NIC's PCI interrupt line (its Interrupt Line register), 0 if none.
pub fn nic_irq_line() -> u8 { NIC_LINE.load(core::sync::atomic::Ordering::Relaxed) }

/// Find a NIC (igb family first, then e1000), start the stack, and wait up to
/// `dhcp_wait_ms` for DHCP to configure the interface (it keeps trying in the
/// background after that). Returns a description for the boot log.
pub fn init() -> Result<String, &'static str> { init_with_timeout(6000) }

pub fn init_with_timeout(dhcp_wait_ms: u64) -> Result<String, &'static str> {
    if NET.lock().is_some() { return Ok(String::from("already up")); }
    let nic: alloc::boxed::Box<dyn NetDevice> = if let Some(dev) = igb::Igb::probe() {
        alloc::boxed::Box::new(igb::Igb::init(dev)?)
    } else if let Some(dev) = crate::pci::find(0x8086, 0x100E) {
        let e = e1000::E1000::init(dev)?;
        NIC_LINE.store(e.irq, Ordering::Relaxed);
        alloc::boxed::Box::new(e)
    } else {
        crate::hw::skipped("nic", "no igb-family or e1000 network card on the PCI bus");
        return Err("no supported network card");
    };
    let mac = nic.mac();
    let desc = format!("{} {}, {}", nic.name(), fmt_mac(mac), nic.irq_desc());
    let seed = crate::syscall::rand_u64();
    let net = Net {
        nic, mac, dhcp: dhcp::Dhcp::new(seed), netconsole: netconsole_build_config(), nc_cursor: 0, nc_sent: 0,
        arp: BTreeMap::new(), arp_wait: Vec::new(), arp_last_req: BTreeMap::new(),
        sockets: BTreeMap::new(), loopback: VecDeque::new(), next_sock: 1, next_port: 49152 + (seed % 10000) as u16,
        ip_id: seed as u16, stats: Stats::default(),
    };
    crate::serial_println!("[net] {}", desc);
    *NET.lock() = Some(net);
    let bound = wait_configured(dhcp_wait_ms);
    let link = with(|n| Ok(n.nic.link_up())).unwrap_or(false);
    Ok(if bound {
        format!("{}, {}/{} gw {} dns {} (DHCP)", desc, fmt_ip(our_ip()), dhcp::prefix_len(netmask()), fmt_ip(gateway()),
            dns_server().map(fmt_ip).unwrap_or_else(|| "-".into()))
    } else {
        format!("{}, link {}, no DHCP lease yet (still trying)", desc, if link { "up" } else { "down" })
    })
}

/// Poll the stack until DHCP has configured the interface or `ms` have passed.
pub fn wait_configured(ms: u64) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    while !configured() && !crate::time::tsc_passed(end) {
        poll();
        if x86_64::instructions::interrupts::are_enabled() { x86_64::instructions::hlt(); }
    }
    configured()
}

/// Subnet broadcast address of the configured interface.
pub fn broadcast_addr() -> Ip {
    let (ip, m) = (our_ip(), netmask());
    [ip[0] | !m[0], ip[1] | !m[1], ip[2] | !m[2], ip[3] | !m[3]]
}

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

/// Collector from the build: `RUSTOS_NETCONSOLE=10.0.2.2:6666 cargo build`.
fn netconsole_build_config() -> Option<(Ip, u16)> {
    let t = option_env!("RUSTOS_NETCONSOLE").and_then(parse_target);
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
    /// poll). Waits for an address: a collector off-link needs the gateway.
    fn netconsole_flush(&mut self) -> bool {
        let Some((ip, port)) = self.netconsole else { return false };
        if !configured() { return false; }
        let (text, end) = crate::klog::read_from(self.nc_cursor, 32 * 1024);
        let start = end - text.len() as u64; // later than the cursor if text was overwritten
        let mut sent = 0;
        let mut pos = 0;
        while sent < 32 {
            let Some(nl) = text[pos..].iter().position(|&b| b == b'\n') else { break };
            let line = &text[pos..pos + nl + 1];
            if line.len() > 1 { self.send_udp(NETCONSOLE_SRC_PORT, ip, port, &line[..line.len().min(1400)]); }
            pos += nl + 1;
            sent += 1;
        }
        self.nc_cursor = start + pos as u64;
        self.nc_sent += sent as u64;
        sent > 0
    }
}

/// Keep the stack moving (ARP and DHCP retries, TCP retransmissions, TIME_WAIT) even
/// when no task is inside a socket call: delayed work that re-queues itself, every
/// 10 ms while a protocol timer is running, else every 250 ms. Received frames don't
/// wait for it: the NIC interrupt runs the stack (NET_TASKLET).
pub fn start_background() {
    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    let w = WORK.call_once(|| crate::workqueue::DelayedWork::new("net-timers", || {
        poll();
        WORK.get().unwrap().queue(if busy() { 10 } else { 250 });
    }));
    w.queue(0);
}

/// Is a protocol timer running that wants polling every 10 ms? (DHCP retries in seconds: 250 ms is fine.)
pub fn busy() -> bool {
    let g = NET.lock();
    let Some(n) = g.as_ref() else { return false };
    !n.arp_wait.is_empty() || !n.loopback.is_empty()
        || n.sockets.values().any(|s| matches!(&s.proto, Proto::Tcp(t) if t.timer_active()))
}

pub fn poll() {
    let did = { let mut g = NET.lock(); match g.as_mut() { Some(n) => n.poll(), None => false } };
    if did { bump(); }
}

pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;

pub fn socket(ty: u32, proto: u32) -> Result<u32, i64> {
    let r = with(|n| {
        let proto = match (ty, proto) {
            (SOCK_DGRAM, 1) => Proto::Icmp,
            (SOCK_DGRAM, 0) | (SOCK_DGRAM, 17) => Proto::Udp,
            (SOCK_STREAM, 0) | (SOCK_STREAM, 6) => Proto::Tcp(Tcb::new(crate::syscall::rand_u64() as u32)),
            _ => return Err(EPROTONOSUPPORT),
        };
        let id = n.next_sock;
        n.next_sock += 1;
        let local_port = n.alloc_port();
        n.sockets.insert(id, Socket { proto, local_port, remote: None, dgrams: VecDeque::new(), rcvtimeo_ms: 0, orphan: false, listening: None, parent: None });
        Ok(id)
    });
    r
}

pub fn close(id: u32) {
    let _ = with(|n| {
        let Some(s) = n.sockets.get_mut(&id) else { return Ok(()) };
        match &mut s.proto {
            Proto::Tcp(t) => { t.close(); s.orphan = true; }
            _ => { n.sockets.remove(&id); }
        }
        // Closing a listener drops the connections nobody accepted.
        for s in n.sockets.values_mut().filter(|s| s.parent == Some(id)) {
            s.parent = None;
            if let Proto::Tcp(t) = &mut s.proto { t.close(); }
        }
        Ok(())
    });
    poll(); // send the FIN now
}

pub fn set_rcvtimeo(id: u32, ms: u64) -> Result<(), i64> {
    with(|n| { n.sockets.get_mut(&id).ok_or(EBADF)?.rcvtimeo_ms = ms; Ok(()) })
}

pub fn rcvtimeo(id: u32) -> u64 { with(|n| Ok(n.sockets.get(&id).map(|s| s.rcvtimeo_ms).unwrap_or(0))).unwrap_or(0) }

pub fn bind(id: u32, port: u16) -> Result<(), i64> {
    with(|n| {
        // Only a live unconnected or listening socket owns a port. Connections (accepted
        // ones, or leftovers in TIME_WAIT) don't stop a server re-binding it, which is
        // what SO_REUSEADDR gives you on Linux.
        if port != 0 && n.sockets.iter().any(|(&i, s)| i != id && s.local_port == port && !s.orphan && s.remote.is_none()) {
            return Err(EADDRINUSE);
        }
        let s = n.sockets.get_mut(&id).ok_or(EBADF)?;
        if port != 0 { s.local_port = port; }
        Ok(())
    })
}

pub fn local_port(id: u32) -> u16 { with(|n| Ok(n.sockets.get(&id).map(|s| s.local_port).unwrap_or(0))).unwrap_or(0) }
pub fn peer(id: u32) -> Option<(Ip, u16)> { with(|n| Ok(n.sockets.get(&id).and_then(|s| s.remote))).ok().flatten() }

/// 127.0.0.0/8 is us. Addresses are normalised to our one real address, so loopback
/// traffic uses the same checksums and socket matching as everything else.
pub fn normalize(ip: Ip) -> Ip { if ip[0] == 127 { local_ip() } else { ip } }

/// Start connecting. For TCP this sends the SYN; wait with `connect_result`.
pub fn connect(id: u32, ip: Ip, port: u16) -> Result<(), i64> {
    let ip = normalize(ip);
    with(|n| {
        let s = n.sockets.get_mut(&id).ok_or(EBADF)?;
        if let Proto::Tcp(t) = &mut s.proto {
            if s.remote.is_some() { return Err(if t.established() { EISCONN } else { EALREADY }); }
            t.connect();
        }
        s.remote = Some((ip, port));
        Ok(())
    })?;
    poll();
    Ok(())
}

/// Mark a TCP socket as accepting connections.
pub fn listen(id: u32, backlog: usize) -> Result<(), i64> {
    with(|n| {
        let s = n.sockets.get_mut(&id).ok_or(EBADF)?;
        let Proto::Tcp(t) = &s.proto else { return Err(EOPNOTSUPP) };
        if s.remote.is_some() || t.state != tcp::State::Closed { return Err(EINVAL); }
        s.listening = Some(backlog.clamp(1, 128));
        Ok(())
    })
}

/// Take the oldest established connection off a listener's queue. Ok(None) = none yet.
pub fn accept(id: u32) -> Result<Option<(u32, Ip, u16)>, i64> {
    with(|n| {
        if n.sockets.get(&id).ok_or(EBADF)?.listening.is_none() { return Err(EINVAL); }
        let ready = n.sockets.iter_mut().find(|(_, s)| {
            s.parent == Some(id) && match &s.proto {
                // A connection the peer already finished with is still handed out (reads EOF).
                Proto::Tcp(t) => t.state != tcp::State::SynReceived && t.state != tcp::State::Closed,
                _ => false,
            }
        });
        Ok(ready.map(|(&cid, s)| {
            s.parent = None;
            s.orphan = false;
            let (ip, port) = s.remote.unwrap();
            (cid, ip, port)
        }))
    })
}

/// None while a TCP handshake is still in progress.
pub fn connect_result(id: u32) -> Result<Option<()>, i64> {
    with(|n| match &n.sockets.get(&id).ok_or(EBADF)?.proto {
        Proto::Tcp(t) => t.connect_result(),
        _ => Ok(Some(())),
    })
}

/// Send. Ok(None) means "would block" (TCP send buffer full).
pub fn send(id: u32, data: &[u8], to: Option<(Ip, u16)>) -> Result<Option<usize>, i64> {
    let to = to.map(|(ip, port)| (normalize(ip), port));
    let r = with(|n| {
        let s = n.sockets.get_mut(&id).ok_or(EBADF)?;
        let lp = s.local_port;
        match &mut s.proto {
            Proto::Tcp(t) => t.queue(data),
            Proto::Icmp => {
                let (dst, _) = to.or(s.remote).ok_or(EDESTADDRREQ)?;
                if data.len() < 8 || data[0] != 8 { return Err(EINVAL); } // echo requests only
                if data.len() > 1472 { return Err(EMSGSIZE); }
                let mut m = data.to_vec();
                m[4..6].copy_from_slice(&lp.to_be_bytes()); // identifier = our "port" (like Linux)
                m[2] = 0; m[3] = 0;
                let c = checksum(&[&m]);
                m[2..4].copy_from_slice(&c.to_be_bytes());
                n.send_ip(dst, PROTO_ICMP, &m);
                Ok(Some(data.len()))
            }
            Proto::Udp => {
                let (dst, dport) = to.or(s.remote).ok_or(EDESTADDRREQ)?;
                if data.len() > 1472 { return Err(EMSGSIZE); }
                n.send_udp(lp, dst, dport, data);
                Ok(Some(data.len()))
            }
        }
    });
    poll();
    r
}

/// Receive. Ok(None) means "would block"; Ok(Some((0, ..))) on a stream is end-of-file.
pub fn recv(id: u32, out: &mut [u8]) -> Result<Option<(usize, Ip, u16)>, i64> {
    let r = with(|n| {
        let s = n.sockets.get_mut(&id).ok_or(EBADF)?;
        let remote = s.remote.unwrap_or(([0; 4], 0));
        match &mut s.proto {
            Proto::Tcp(t) => Ok(t.read(out)?.map(|k| (k, remote.0, remote.1))),
            _ => Ok(s.dgrams.pop_front().map(|(d, ip, port)| {
                let k = d.len().min(out.len()); // excess is discarded, like Linux datagrams
                out[..k].copy_from_slice(&d[..k]);
                (k, ip, port)
            })),
        }
    });
    if matches!(r, Ok(Some(_))) { poll(); } // may open the TCP window
    r
}

pub fn describe() -> String {
    let mut s = String::new();
    let g = NET.lock();
    let Some(n) = g.as_ref() else { return String::from("no network interface\n") };
    let _ = writeln!(s, "eth0: {} {}  link {}  {}", n.nic.name(), fmt_mac(n.mac), if n.nic.link_up() { "up" } else { "down" }, n.nic.irq_desc());
    let _ = writeln!(s, "  inet {}/{}  gateway {}  dns {}  (DHCP {:?}, lease {} s from {})", fmt_ip(our_ip()), dhcp::prefix_len(netmask()),
        fmt_ip(gateway()), dns_server().map(fmt_ip).unwrap_or_else(|| "-".into()), n.dhcp.state, n.dhcp.lease.secs, fmt_ip(n.dhcp.lease.server));
    if let Some((ip, port)) = n.netconsole { let _ = writeln!(s, "  netconsole -> {}:{} ({} lines sent)", fmt_ip(ip), port, n.nc_sent); }
    let _ = writeln!(s, "  rx {} packets ({} dropped)  tx {} packets", n.stats.rx, n.stats.rx_dropped, n.stats.tx);
    let _ = writeln!(s, "arp:");
    for (ip, mac) in &n.arp { let _ = writeln!(s, "  {:<15} {}", fmt_ip(*ip), fmt_mac(*mac)); }
    let _ = writeln!(s, "sockets:");
    for (id, so) in &n.sockets {
        let (kind, state) = match &so.proto {
            Proto::Icmp => ("icmp", String::new()),
            Proto::Udp => ("udp", String::new()),
            Proto::Tcp(_) if so.listening.is_some() => ("tcp", String::from("Listen")),
            Proto::Tcp(t) => ("tcp", format!("{:?}", t.state)),
        };
        let remote = so.remote.map(|(ip, p)| format!("{}:{}", fmt_ip(ip), p)).unwrap_or_else(|| "*".into());
        let _ = writeln!(s, "  {:>3} {:<4} :{:<5} -> {:<21} {}", id, kind, so.local_port, remote, state);
    }
    s
}

/// For poll(): (readable, writable, hung up).
pub fn poll_state(id: u32) -> (bool, bool, bool) {
    with(|n| {
        let Some(s) = n.sockets.get(&id) else { return Ok((true, true, true)) };
        if s.listening.is_some() {
            let pending = n.sockets.values().any(|c| c.parent == Some(id)
                && matches!(&c.proto, Proto::Tcp(t) if t.state != tcp::State::SynReceived && t.state != tcp::State::Closed));
            return Ok((pending, false, false));
        }
        Ok(match &s.proto {
            Proto::Tcp(t) => t.poll_state(),
            _ => (!s.dgrams.is_empty(), true, false),
        })
    }).unwrap_or((true, true, true))
}
