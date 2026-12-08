//! A small TCP/IP stack: Ethernet, ARP, IPv4, ICMP (echo + Linux-style ping sockets),
//! UDP and a minimal TCP client, on top of the e1000 driver.
//!
//! Configuration is static and matches QEMU's user-mode network ("slirp"):
//! we are 10.0.2.15/24, the gateway (and NAT to the real internet) is 10.0.2.2, and
//! 10.0.2.3 is a DNS forwarder. Name resolution happens in user space (UDP to port 53).
//!
//! Packets are processed by whoever calls `poll()`: a kernel task every timer tick, and
//! any process inside a socket system call.
pub mod e1000;
mod tcp;

use crate::syscall::errno::*;
use crate::task::timer;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
pub use tcp::Tcb;

pub type Ip = [u8; 4];
pub const OUR_IP: Ip = [10, 0, 2, 15];
pub const GATEWAY: Ip = [10, 0, 2, 2];
pub const NETMASK: Ip = [255, 255, 255, 0];

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

/// Bumped whenever the stack does something a blocked process might care about.
pub static GEN: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 { GEN.load(Ordering::Relaxed) }
fn bump() { GEN.fetch_add(1, Ordering::Relaxed); }

/// Something a blocked process is waiting for might have happened.
pub fn maybe_ready(gen: u64) -> bool { generation() != gen || e1000::rx_pending() }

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
    nic: e1000::E1000,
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

static NET: Mutex<Option<Net>> = Mutex::new(None);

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
        p.extend_from_slice(&OUR_IP);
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
        if tip != OUR_IP { return; }
        self.arp.insert(sip, smac);
        if op == 1 {
            let mut r = Vec::with_capacity(28);
            r.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]); // reply
            r.extend_from_slice(&self.mac);
            r.extend_from_slice(&OUR_IP);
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

    pub fn send_ip(&mut self, dst: Ip, proto: u8, payload: &[u8]) {
        self.ip_id = self.ip_id.wrapping_add(1);
        let total = 20 + payload.len();
        let mut p = Vec::with_capacity(total);
        p.extend_from_slice(&[0x45, 0]);
        p.extend_from_slice(&(total as u16).to_be_bytes());
        p.extend_from_slice(&self.ip_id.to_be_bytes());
        p.extend_from_slice(&[0x40, 0, 64, proto, 0, 0]); // don't fragment, TTL 64
        p.extend_from_slice(&OUR_IP);
        p.extend_from_slice(&dst);
        let c = checksum(&[&p[..20]]);
        p[10..12].copy_from_slice(&c.to_be_bytes());
        p.extend_from_slice(payload);

        if dst == OUR_IP {
            self.loopback.push_back(p);
            return;
        }
        let local = (0..4).all(|i| dst[i] & NETMASK[i] == OUR_IP[i] & NETMASK[i]);
        let hop = if dst == [255; 4] { dst } else if local { dst } else { GATEWAY };
        if hop == [255; 4] { return self.send_frame([0xFF; 6], 0x0800, &p); }
        match self.arp.get(&hop) {
            Some(&mac) => self.send_frame(mac, 0x0800, &p),
            None => {
                self.stats.arp_q += 1;
                self.arp_wait.push((hop, p, timer::ticks()));
                self.arp_request(hop);
            }
        }
    }

    fn handle_ip(&mut self, p: &[u8]) {
        if p.len() < 20 || p[0] >> 4 != 4 { return; }
        let ihl = (p[0] & 0x0F) as usize * 4;
        let total = be16(p, 2) as usize;
        if total > p.len() || ihl < 20 || total < ihl { return; }
        if be16(p, 6) & 0x3FFF != 0 { self.stats.rx_dropped += 1; return; } // fragments: unsupported
        let dst: Ip = p[16..20].try_into().unwrap();
        if dst != OUR_IP && dst != [255; 4] { return; }
        let src: Ip = p[12..16].try_into().unwrap();
        let body = &p[ihl..total];
        match p[9] {
            PROTO_ICMP => self.handle_icmp(src, body),
            PROTO_UDP => self.handle_udp(src, body),
            PROTO_TCP => self.handle_tcp(src, body),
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

    fn handle_udp(&mut self, src: Ip, u: &[u8]) {
        if u.len() < 8 { return; }
        let (sport, dport, len) = (be16(u, 0), be16(u, 2), be16(u, 4) as usize);
        if len < 8 || len > u.len() { return; }
        if let Some(s) = self.sockets.values_mut().find(|s| matches!(s.proto, Proto::Udp) && s.local_port == dport) {
            if let Some((rip, rport)) = s.remote {
                if rip != src || rport != sport { return; } // connected: only from the peer
            }
            if s.dgrams.len() < 64 { s.dgrams.push_back((u[8..len].to_vec(), src, sport)); }
        }
    }

    pub fn send_udp(&mut self, sport: u16, dst: Ip, dport: u16, data: &[u8]) {
        let len = 8 + data.len();
        let mut u = Vec::with_capacity(len);
        u.extend_from_slice(&sport.to_be_bytes());
        u.extend_from_slice(&dport.to_be_bytes());
        u.extend_from_slice(&(len as u16).to_be_bytes());
        u.extend_from_slice(&[0, 0]);
        u.extend_from_slice(data);
        let c = checksum(&[&OUR_IP, &dst, &[0, PROTO_UDP], &(len as u16).to_be_bytes(), &u]);
        u[6..8].copy_from_slice(&(if c == 0 { 0xFFFF } else { c }).to_be_bytes());
        self.send_ip(dst, PROTO_UDP, &u);
    }

    // ---------------- TCP ----------------

    fn handle_tcp(&mut self, src: Ip, t: &[u8]) {
        if t.len() < 20 { return; }
        let len = (t.len() as u16).to_be_bytes();
        if checksum(&[&src, &OUR_IP, &[0, PROTO_TCP], &len, t]) != 0 { self.stats.rx_dropped += 1; return; }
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
                0x0800 => self.handle_ip(&f[14..]),
                _ => {}
            }
        }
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
            while let Some(p) = self.loopback.pop_front() { self.handle_ip(&p); }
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

pub fn init() -> Result<String, &'static str> {
    let nic = e1000::E1000::init()?;
    let mac = nic.mac;
    let irq = nic.irq;
    let link = nic.link_up();
    let seed = crate::syscall::rand_u64();
    let mut net = Net {
        nic, mac, arp: BTreeMap::new(), arp_wait: Vec::new(), arp_last_req: BTreeMap::new(),
        sockets: BTreeMap::new(), loopback: VecDeque::new(), next_sock: 1, next_port: 49152 + (seed % 10000) as u16,
        ip_id: seed as u16, stats: Stats::default(),
    };
    net.arp_request(GATEWAY); // learn the gateway's address right away
    *NET.lock() = Some(net);
    use crate::interrupts::{request_irq, IrqSource, IRQ_RESCHEDULE};
    // Reading ICR acknowledges the card (deasserting its level-triggered line). Packets
    // are processed by `poll`; the interrupt's job is to wake the CPU from `hlt` so a
    // process blocked on a socket gets scheduled promptly.
    fn nic_irq() -> u8 { e1000::ack_irq(); IRQ_RESCHEDULE }
    if irq != 0 && irq != 0xFF {
        if let Err(e) = request_irq(IrqSource::PciIntx(irq), nic_irq) { crate::serial_println!("[net] irq {}: {}", irq, e); }
    }
    NIC_LINE.store(irq, core::sync::atomic::Ordering::Relaxed);
    Ok(format!("e1000 {} irq {}, {}/24 gw {}, link {}", fmt_mac(mac), irq, fmt_ip(OUR_IP), fmt_ip(GATEWAY),
        if link { "up" } else { "down" }))
}

/// Kernel task: keep the stack moving (ARP replies, TCP retransmissions) even when no
/// process is inside a socket call.
pub async fn run() {
    loop {
        poll();
        timer::sleep_ms(10).await;
    }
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
pub fn normalize(ip: Ip) -> Ip { if ip[0] == 127 { OUR_IP } else { ip } }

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
    let _ = writeln!(s, "eth0: e1000 {}  link {}", fmt_mac(n.mac), if n.nic.link_up() { "up" } else { "down" });
    let _ = writeln!(s, "  inet {}/24  gateway {}  dns 10.0.2.3", fmt_ip(OUR_IP), fmt_ip(GATEWAY));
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
