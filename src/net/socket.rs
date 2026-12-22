//! Sockets of the IP stack: UDP, ICMP "ping" sockets, TCP, raw IP, packet (AF_PACKET)
//! and netlink. AF_INET and AF_INET6 sockets share one table; an AF_INET6 socket also
//! talks IPv4 through mapped addresses unless IPV6_V6ONLY is set.
//!
//! Every function here takes the lock of the socket's stack (`SockRef::with`); the syscall layer
//! (syscalls.rs) does the blocking, waking on `NET_WQ`.
use super::addr::*;
use super::iface::LO;
use super::tcp::{self, Tcb};
use super::ns::{self, Ns, SockRef};
use super::Net;
use crate::cred::{CAP_NET_ADMIN, CAP_NET_BIND_SERVICE, CAP_NET_RAW};
use crate::syscall::errno::*;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_RAW: u32 = 3;
pub const SOCK_SEQPACKET: u32 = 5;

pub const MSG_OOB: u32 = 0x1;
pub const MSG_PEEK: u32 = 0x2;
pub const MSG_DONTROUTE: u32 = 0x4;
pub const MSG_CTRUNC: u32 = 0x8;
pub const MSG_TRUNC: u32 = 0x20;
pub const MSG_DONTWAIT: u32 = 0x40;
pub const MSG_EOR: u32 = 0x80;
pub const MSG_WAITALL: u32 = 0x100;
pub const MSG_NOSIGNAL: u32 = 0x4000;
pub const MSG_CMSG_CLOEXEC: u32 = 0x4000_0000;

pub const DEFAULT_DGRAM_BUF: usize = 212_992;
pub const EPHEMERAL: core::ops::RangeInclusive<u16> = 32768..=60999;

/// A socket address, as the syscalls exchange them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SockAddr {
    Unspec,
    /// `v6`: present it as sockaddr_in6.
    Inet { addr: Addr, port: u16, scope: u32, v6: bool },
    Packet { proto: u16, ifindex: u32, hatype: u16, pkttype: u8, mac: [u8; 6] },
    Netlink { pid: u32, groups: u32 },
}

/// Link-layer details of a received frame (packet sockets).
#[derive(Clone, Copy, Debug)]
pub struct Ll { pub proto: u16, pub pkttype: u8, pub hatype: u16, pub mac: [u8; 6], pub len: usize }

pub struct Dgram {
    pub data: Vec<u8>,
    pub from: SockAddr,
    /// Interface it arrived on, the destination address, TTL/hop limit and TOS (for
    /// IP_PKTINFO, IP_RECVTTL and friends).
    pub ifindex: u32,
    pub dst: Addr,
    pub ttl: u8,
    pub tos: u8,
    pub ll: Option<Ll>,
}

pub enum Kind {
    Udp,
    /// ICMP / ICMPv6 echo ("ping") sockets: the local port is the echo identifier.
    Icmp,
    Tcp(Tcb),
    /// Raw IP: the protocol is `Socket::protocol`.
    Raw,
    /// AF_PACKET: SOCK_RAW (whole frames) or SOCK_DGRAM (payloads); bound to an
    /// interface (0 = all).
    Packet { ifindex: u32, promisc: Vec<u32> },
    /// AF_NETLINK: the port id (nl_pid) and multicast groups.
    Netlink { pid: u32, groups: u32 },
}

#[derive(Clone)]
pub struct SockOpts {
    pub rcvtimeo_ms: u64,
    pub sndtimeo_ms: u64,
    pub reuseaddr: bool,
    pub reuseport: bool,
    pub broadcast: bool,
    pub ka: tcp::Keepalive,
    pub linger: Option<u32>,
    pub ttl: Option<u8>,
    pub mcast_ttl: u8,
    pub mcast_loop: bool,
    pub mcast_if: Option<u32>,
    pub tos: u8,
    pub hdrincl: bool,
    pub v6only: bool,
    pub recv_ttl: bool,
    pub recv_tos: bool,
    pub pktinfo: bool,
    pub recv_hoplimit: bool,
    /// The cmsg types to report them with: RFC 3542 (52, 50) or RFC 2292 (8, 2) numbering.
    pub hoplimit_cmsg: i32,
    pub pktinfo6_cmsg: i32,
    pub recv_pktinfo6: bool,
    pub recv_tclass: bool,
    pub icmp_filter: u32,
    pub icmp6_filter: [u32; 8],
    pub bind_dev: Option<u32>,
    pub rcvbuf: usize,
    pub sndbuf: usize,
    pub nodelay: bool,
    pub maxseg: Option<usize>,
    /// IPV6_CHECKSUM: offset of the checksum the kernel fills in (raw IPv6).
    pub csum_off: Option<usize>,
    pub auxdata: bool,
    pub timestamp: bool,
    pub priority: u32,
    pub mtu_discover: u32,
    pub ignore_outgoing: bool,
}

impl Default for SockOpts {
    fn default() -> Self {
        SockOpts {
            rcvtimeo_ms: 0, sndtimeo_ms: 0, reuseaddr: false, reuseport: false, broadcast: false,
            ka: tcp::Keepalive::default(), linger: None, ttl: None, mcast_ttl: 1, mcast_loop: true, mcast_if: None, tos: 0,
            hdrincl: false, v6only: false, recv_ttl: false, recv_tos: false, pktinfo: false, recv_hoplimit: false, hoplimit_cmsg: 52, pktinfo6_cmsg: 50,
            recv_pktinfo6: false, recv_tclass: false, icmp_filter: 0, icmp6_filter: [0; 8], bind_dev: None,
            rcvbuf: DEFAULT_DGRAM_BUF, sndbuf: DEFAULT_DGRAM_BUF, nodelay: false, maxseg: None, csum_off: None,
            auxdata: false, timestamp: false, priority: 0, mtu_discover: 1, ignore_outgoing: false,
        }
    }
}

pub struct Socket {
    pub family: u16,
    pub ty: u32,
    pub protocol: u16,
    pub kind: Kind,
    /// Bound local address (ANY4 / ANY6 = any) and port (0 = none yet).
    pub local: Addr,
    pub local_port: u16,
    pub remote: Option<(Addr, u16)>,
    /// Scope (interface) of a link-local IPv6 peer.
    pub scope: u32,
    pub rxq: VecDeque<Dgram>,
    pub rxq_bytes: usize,
    pub opts: SockOpts,
    /// Pending error for SO_ERROR / the next call (ICMP errors on connected sockets).
    pub err: Option<i64>,
    /// The user closed it; a TCP socket lingers until its connection finishes closing.
    /// Connections waiting in a listener's accept queue are orphans too until accepted.
    pub orphan: bool,
    /// listen() was called: the backlog size.
    pub listening: Option<usize>,
    /// For a not-yet-accepted connection: the listening socket it arrived on.
    pub parent: Option<u32>,
    pub shut_rd: bool,
    pub shut_wr: bool,
    /// Multicast groups joined (to leave on close): (interface, group).
    pub groups: Vec<(u32, Addr)>,
    /// The socket's inode number (for /proc/net/*, `netstat -p`).
    pub ino: u64,
    /// bind() gave a specific local address (connect doesn't choose one then, and
    /// dissolving an association keeps it).
    pub addr_bound: bool,
    /// Its maker had CAP_NET_ADMIN: without, whoever it was handed to can't change
    /// anything through it (netlink).
    pub admin: bool,
}

impl Socket {
    pub fn new(family: u16, ty: u32, protocol: u16, kind: Kind) -> Socket {
        let mut opts = SockOpts::default();
        if matches!(kind, Kind::Tcp(_)) { opts.rcvbuf = tcp::DEFAULT_BUF; opts.sndbuf = tcp::DEFAULT_BUF; }
        Socket {
            family, ty, protocol, kind,
            local: if family == AF_INET6 { ANY6 } else { ANY4 }, local_port: 0, remote: None, scope: 0,
            rxq: VecDeque::new(), rxq_bytes: 0, opts, err: None, orphan: false, listening: None, parent: None,
            shut_rd: false, shut_wr: false, groups: Vec::new(), ino: 0, addr_bound: false, admin: false,
        }
    }

    pub fn is_packet(&self) -> bool { matches!(self.kind, Kind::Packet { .. }) }
    pub fn is_tcp(&self) -> bool { matches!(self.kind, Kind::Tcp(_)) }
    pub fn tcb(&self) -> Option<&Tcb> { if let Kind::Tcp(t) = &self.kind { Some(t) } else { None } }
    pub fn is_inet(&self) -> bool { self.family == AF_INET || self.family == AF_INET6 }

    /// Which "port namespace" (bind conflicts are per protocol).
    fn port_class(&self) -> u8 {
        match self.kind { Kind::Udp => 1, Kind::Tcp(_) => 2, Kind::Icmp => 3, _ => 0 }
    }

    /// Does a bound address of this socket cover IPv4 / IPv6 destinations?
    fn covers_v4(&self) -> bool { self.family == AF_INET || (self.family == AF_INET6 && !self.opts.v6only && (self.local == ANY6 || is_v4(&self.local))) }
    fn covers_v6(&self) -> bool { self.family == AF_INET6 && !is_v4(&self.local) }

    /// Would a packet to local address `d` reach this socket's bound address?
    pub fn accepts(&self, d: &Addr) -> bool {
        if is_v4(d) {
            self.covers_v4() && (is_any(&self.local) || self.local == *d)
        } else {
            self.covers_v6() && (self.local == ANY6 || self.local == *d)
        }
    }

    pub fn can_reach(&self, dst: &Addr) -> bool {
        if is_v4(dst) { self.family == AF_INET || (self.family == AF_INET6 && !self.opts.v6only) } else { self.family == AF_INET6 }
    }

    fn queue_dgram(&mut self, d: Dgram) -> bool {
        let size = d.data.len() + 256;
        if self.rxq_bytes + size > self.opts.rcvbuf.max(4096) * 2 || self.shut_rd { return false; }
        self.rxq_bytes += size;
        self.rxq.push_back(d);
        true
    }

    fn pop_dgram(&mut self) -> Option<Dgram> {
        let d = self.rxq.pop_front()?;
        self.rxq_bytes -= d.data.len() + 256;
        Some(d)
    }

    /// The address to show for this socket's end (getsockname).
    pub fn sockname(&self) -> SockAddr {
        match &self.kind {
            Kind::Packet { ifindex, .. } => SockAddr::Packet { proto: self.protocol, ifindex: *ifindex, hatype: 0, pkttype: 0, mac: [0; 6] },
            Kind::Netlink { pid, groups } => SockAddr::Netlink { pid: *pid, groups: *groups },
            _ => {
                let port = if matches!(self.kind, Kind::Raw) { 0 } else { self.local_port };
                SockAddr::Inet { addr: self.local, port, scope: if is_link_local6(&self.local) { self.scope } else { 0 }, v6: self.family == AF_INET6 }
            }
        }
    }
}

/// Do two sockets' bound addresses overlap?
fn addrs_overlap(a: &Socket, b: &Socket, b_local: &Addr) -> bool {
    let b4 = b.family == AF_INET || (b.family == AF_INET6 && !b.opts.v6only && (*b_local == ANY6 || is_v4(b_local)));
    let b6 = b.family == AF_INET6 && !is_v4(b_local);
    ((a.covers_v4() && b4) || (a.covers_v6() && b6)) && (is_any(&a.local) || is_any(b_local) || a.local == *b_local)
}

/// What a receive returned.
pub struct Recv {
    pub n: usize,
    /// The whole datagram's length (MSG_TRUNC).
    pub full: usize,
    pub from: SockAddr,
    pub ifindex: u32,
    pub dst: Addr,
    pub ttl: u8,
    pub tos: u8,
    pub ll: Option<Ll>,
}

impl Net {
    pub fn sock(&mut self, id: u32) -> Result<&mut Socket, i64> { self.sockets.get_mut(&id).ok_or(EBADF) }

    fn alloc_port(&mut self, class: u8, local: &Addr) -> Result<u16, i64> {
        let span = (*EPHEMERAL.end() - *EPHEMERAL.start()) as u32 + 1;
        for _ in 0..span {
            self.next_port = if self.next_port >= *EPHEMERAL.end() || self.next_port < *EPHEMERAL.start() { *EPHEMERAL.start() } else { self.next_port + 1 };
            let p = self.next_port;
            if !self.sockets.values().any(|s| s.port_class() == class && s.local_port == p && (is_any(&s.local) || is_any(local) || s.local == *local)) {
                return Ok(p);
            }
        }
        Err(EAGAIN)
    }

    /// Give an unbound socket an ephemeral port.
    pub fn autobind(&mut self, id: u32) -> Result<(), i64> {
        let s = self.sock(id)?;
        if s.local_port != 0 || matches!(s.kind, Kind::Raw | Kind::Packet { .. } | Kind::Netlink { .. }) { return Ok(()); }
        let (class, local) = (s.port_class(), s.local);
        let p = self.alloc_port(class, &local)?;
        self.sock(id)?.local_port = p;
        Ok(())
    }

    // ---------------- receive paths (from the protocols) ----------------

    /// Hand a datagram to every socket `pred` picks (UDP broadcast/multicast) or the
    /// best one. Returns how many took it.
    pub fn deliver(&mut self, ids: &[u32], d: Dgram) -> usize {
        let mut n = 0;
        for (i, id) in ids.iter().enumerate() {
            let Some(s) = self.sockets.get_mut(id) else { continue };
            let copy = if i + 1 == ids.len() { None } else { Some(Dgram { data: d.data.clone(), ..d.clone_meta() }) };
            if let Some(c) = copy { if s.queue_dgram(c) { n += 1; } } else {
                let meta = d.clone_meta();
                if s.queue_dgram(Dgram { data: d.data, ..meta }) { n += 1; }
                break;
            }
        }
        if n > 0 { super::bump(); }
        n
    }

    /// An error about a packet we sent (`orig`: its IP header and at least 8 bytes of
    /// the transport header), from an ICMP message or the neighbour layer. Hard errors
    /// fail TCP connections still opening and are reported on connected datagram
    /// sockets (like Linux; IP_RECVERR queues are not kept).
    pub fn sock_error(&mut self, orig: &[u8], err: i64) {
        let Some((src, dst, proto, t)) = parse_ip(orig) else { return };
        if t.len() < 4 && proto != PROTO_ICMP && proto != PROTO_ICMPV6 { return; }
        let (sport, dport) = if t.len() >= 4 { (be16(t, 0), be16(t, 2)) } else { (0, 0) };
        for s in self.sockets.values_mut() {
            match &mut s.kind {
                Kind::Tcp(tcb) if proto == PROTO_TCP && s.local_port == sport && s.remote == Some((dst, dport)) && s.local == src => {
                    tcb.icmp_error(err);
                }
                Kind::Udp if proto == PROTO_UDP && s.local_port == sport && s.remote == Some((dst, dport)) => s.err = Some(err),
                _ => {}
            }
        }
        super::bump();
    }

    /// A packet we could not deliver to its next hop: tell its sender.
    pub fn local_unreachable(&mut self, pkt: &[u8]) { self.sock_error(pkt, EHOSTUNREACH); }

    // ---------------- TCP glue ----------------

    /// Send TCP segments for a connection.
    pub fn tcp_xmit(&mut self, local: Addr, lport: u16, remote: (Addr, u16), outs: Vec<tcp::Out>, ttl: Option<u8>, oif: Option<u32>) {
        if outs.is_empty() { return; }
        let Ok(d) = self.route(&remote.0, oif) else {
            // No route any more: the connection will time out (or fail if opening).
            return;
        };
        let src = if is_any(&local) { d.src } else { local };
        for o in outs {
            let mut seg = tcp::build(lport, remote.1, &o);
            let c = l4_checksum(&src, &remote.0, PROTO_TCP, &seg);
            seg[16..18].copy_from_slice(&c.to_be_bytes());
            let _ = self.ip_send(&d, &src, &remote.0, PROTO_TCP, &seg, ttl.unwrap_or(64), 0, true);
        }
    }

    pub fn tcp_rx(&mut self, index: u32, src: Addr, dst: Addr, t: &[u8]) {
        if t.len() < 20 || l4_checksum(&src, &dst, PROTO_TCP, t) != 0 { self.stats.tcp_in_errs += 1; return; }
        let Some(seg) = tcp::Segment::parse(t) else { return };
        self.stats.tcp_in_segs += 1;
        let (sport, dport) = (be16(t, 0), be16(t, 2));
        let conn = self.sockets.iter().find(|(_, s)| s.is_tcp() && s.local_port == dport && s.remote == Some((src, sport)) && s.local == dst)
            .map(|(&id, _)| id);
        let id = match conn {
            Some(id) => id,
            None => {
                if seg.flags & (tcp::SYN | tcp::ACK | tcp::RST) == tcp::SYN {
                    if let Some(lid) = self.listener_for(dport, &dst, index) {
                        self.passive_open(lid, index, src, sport, dst, dport, &seg);
                        return;
                    }
                }
                if let Some(o) = tcp::reset_for(&seg) {
                    self.stats.tcp_out_rsts += 1;
                    self.tcp_xmit(dst, dport, (src, sport), alloc::vec![o], None, None);
                }
                return;
            }
        };
        let s = self.sockets.get_mut(&id).unwrap();
        let (local, lport, remote, ttl, oif) = (s.local, s.local_port, s.remote.unwrap(), s.opts.ttl, s.opts.bind_dev);
        let Kind::Tcp(tcb) = &mut s.kind else { return };
        let was = tcb.state;
        let mut out = Vec::new();
        tcb.input(&seg, &mut out);
        tcb.output(&mut out);
        if was != tcb.state || seg.flags & (tcp::FIN | tcp::RST) != 0 || !seg.data.is_empty() { super::bump(); }
        self.tcp_xmit(local, lport, remote, out, ttl, oif);
    }

    fn listener_for(&self, port: u16, dst: &Addr, index: u32) -> Option<u32> {
        let ok = |s: &Socket| s.listening.is_some() && s.local_port == port && !s.orphan && s.accepts(dst)
            && s.opts.bind_dev.is_none_or(|d| d == index || index == LO);
        // A listener bound to the exact address wins over a wildcard one.
        self.sockets.iter().filter(|(_, s)| ok(s)).max_by_key(|(_, s)| !is_any(&s.local)).map(|(&id, _)| id)
    }

    fn backlog_used(&self, lid: u32) -> usize { self.sockets.values().filter(|s| s.parent == Some(lid)).count() }

    /// SYN for a listening port: create the connection's own socket and answer SYN-ACK.
    fn passive_open(&mut self, lid: u32, index: u32, src: Addr, sport: u16, dst: Addr, dport: u16, syn: &tcp::Segment) {
        let l = &self.sockets[&lid];
        if self.backlog_used(lid) >= l.listening.unwrap_or(0) { self.stats.listen_drops += 1; return; } // queue full: the client retries
        let (family, opts) = (l.family, l.opts.clone());
        let mtu = self.route(&src, None).map(|d| d.mtu).unwrap_or(1500);
        let cfg = tcp_config(&opts, mtu, is_v4(&src));
        let mut out = Vec::new();
        let tcb = Tcb::accept_syn(crate::random::u32(), cfg, syn, &mut out);
        let id = self.next_sock;
        self.next_sock += 1;
        let mut s = Socket::new(family, SOCK_STREAM, PROTO_TCP as u16, Kind::Tcp(tcb));
        s.opts = opts;
        s.local = dst;
        s.local_port = dport;
        s.remote = Some((src, sport));
        s.scope = if is_link_local6(&src) { index } else { 0 };
        s.orphan = true;
        s.parent = Some(lid);
        self.sockets.insert(id, s);
        self.stats.tcp_passive_opens += 1;
        let ttl = self.sockets[&id].opts.ttl;
        self.tcp_xmit(dst, dport, (src, sport), out, ttl, None);
    }

    /// Run TCP timers and transmit what each connection has queued; forget closed
    /// sockets whose connections are done.
    pub fn tcp_timers(&mut self) {
        let mut sends = Vec::new();
        for s in self.sockets.values_mut() {
            let (local, lport, remote, ttl, oif) = (s.local, s.local_port, s.remote, s.opts.ttl, s.opts.bind_dev);
            if let (Kind::Tcp(tcb), Some(remote)) = (&mut s.kind, remote) {
                let was = tcb.state;
                let mut out = Vec::new();
                tcb.timer(&mut out);
                if tcb.state != was { super::bump(); }
                if !out.is_empty() { sends.push((local, lport, remote, out, ttl, oif)); }
            }
        }
        for (l, lp, r, out, ttl, oif) in sends {
            self.stats.tcp_out_segs += out.len() as u64;
            self.tcp_xmit(l, lp, r, out, ttl, oif);
        }
        let before = self.sockets.len();
        self.sockets.retain(|_, s| !(s.orphan && s.parent.is_none() && match &s.kind { Kind::Tcp(t) => t.finished(), _ => true }));
        // Unaccepted connections that died.
        self.sockets.retain(|_, s| !(s.parent.is_some() && s.tcb().is_some_and(|t| t.state == tcp::State::Closed)));
        if self.sockets.len() != before { super::bump(); }
    }

    /// Flush output of one TCP socket (after queueing data or reading).
    fn tcp_push(&mut self, id: u32) {
        let Some(s) = self.sockets.get_mut(&id) else { return };
        let (local, lport, remote, ttl, oif) = (s.local, s.local_port, s.remote, s.opts.ttl, s.opts.bind_dev);
        let (Kind::Tcp(tcb), Some(remote)) = (&mut s.kind, remote) else { return };
        let mut out = Vec::new();
        tcb.output(&mut out);
        self.tcp_xmit(local, lport, remote, out, ttl, oif);
    }
}

impl Dgram {
    fn clone_meta(&self) -> Dgram {
        Dgram { data: Vec::new(), from: self.from, ifindex: self.ifindex, dst: self.dst, ttl: self.ttl, tos: self.tos, ll: self.ll }
    }
}

pub fn tcp_config(o: &SockOpts, mtu: usize, v4: bool) -> tcp::Config {
    let hdr = if v4 { 40 } else { 60 };
    let mss = o.maxseg.unwrap_or(usize::MAX).min(mtu.saturating_sub(hdr)).max(88);
    tcp::Config { mss, rcvbuf: o.rcvbuf, sndbuf: o.sndbuf, ka: o.ka }
}

/// (source, destination, protocol after extension headers, transport bytes) of an IPv4
/// or IPv6 packet.
pub fn parse_ip(p: &[u8]) -> Option<(Addr, Addr, u8, &[u8])> {
    match p.first()? >> 4 {
        4 if p.len() >= 20 => {
            let ihl = (p[0] & 0xf) as usize * 4;
            if ihl < 20 || p.len() < ihl { return None; }
            Some((mapped(p[12..16].try_into().unwrap()), mapped(p[16..20].try_into().unwrap()), p[9], &p[ihl..]))
        }
        6 if p.len() >= 40 => {
            let (mut nh, mut off) = (p[6], 40);
            while matches!(nh, PROTO_HOPOPTS | PROTO_ROUTING | PROTO_DSTOPTS | PROTO_FRAGMENT) && off + 8 <= p.len() {
                let len = if nh == PROTO_FRAGMENT { 8 } else { (p[off + 1] as usize + 1) * 8 };
                nh = p[off];
                off += len;
            }
            Some((p[8..24].try_into().unwrap(), p[24..40].try_into().unwrap(), nh, p.get(off..).unwrap_or(&[])))
        }
        _ => None,
    }
}

// ---------------- the calls (used by syscalls.rs) ----------------

pub fn socket(ns: &Ns, family: u16, ty: u32, protocol: u32) -> Result<SockRef, i64> {
    let proto = protocol as u16;
    let kind = match family {
        AF_INET | AF_INET6 => {
            let icmp = if family == AF_INET { PROTO_ICMP } else { PROTO_ICMPV6 } as u16;
            match (ty, proto) {
                (SOCK_DGRAM, 0) | (SOCK_DGRAM, 17) => Kind::Udp,
                (SOCK_DGRAM, p) if p == icmp => Kind::Icmp,
                (SOCK_STREAM, 0) | (SOCK_STREAM, 6) => Kind::Tcp(Tcb::new(crate::random::u32(), tcp_config(&SockOpts { rcvbuf: tcp::DEFAULT_BUF, sndbuf: tcp::DEFAULT_BUF, ..Default::default() }, 1500, true))),
                (SOCK_RAW, p) if p != 0 && p <= 255 => Kind::Raw,
                (SOCK_RAW, 0) => return Err(EPROTONOSUPPORT),
                (SOCK_STREAM | SOCK_DGRAM, _) => return Err(EPROTONOSUPPORT),
                _ => return Err(ESOCKTNOSUPPORT),
            }
        }
        AF_PACKET => match ty {
            SOCK_RAW | SOCK_DGRAM => Kind::Packet { ifindex: 0, promisc: Vec::new() },
            _ => return Err(ESOCKTNOSUPPORT),
        },
        AF_NETLINK => match ty {
            SOCK_RAW | SOCK_DGRAM => Kind::Netlink { pid: 0, groups: 0 },
            _ => return Err(ESOCKTNOSUPPORT),
        },
        _ => return Err(EAFNOSUPPORT),
    };
    // AF_PACKET's protocol is an Ethernet type in network byte order.
    let protocol = if family == AF_PACKET { u16::from_be(proto) } else { proto };
    if matches!(kind, Kind::Raw | Kind::Packet { .. }) && !ns::capable(ns, CAP_NET_RAW) { return Err(EPERM); }
    let admin = matches!(kind, Kind::Netlink { .. }) && ns::capable(ns, CAP_NET_ADMIN);
    let id = ns::with(ns, |n| {
        let id = n.next_sock;
        n.next_sock += 1;
        let mut s = Socket::new(family, ty, protocol, kind);
        s.admin = admin;
        if s.is_tcp() {
            s.opts.rcvbuf = tcp::DEFAULT_BUF;
            s.opts.sndbuf = tcp::DEFAULT_BUF;
        }
        if matches!(s.kind, Kind::Raw) && family == AF_INET && protocol == PROTO_RAW as u16 { s.opts.hdrincl = true; }
        if matches!(s.kind, Kind::Raw) && family == AF_INET6 && protocol == PROTO_ICMPV6 as u16 { s.opts.csum_off = Some(2); }
        n.sockets.insert(id, s);
        Ok(id)
    })?;
    Ok(SockRef { ns: ns.clone(), id })
}

pub fn set_ino(h: &SockRef, ino: u64) { let _ = h.with(|n| { if let Ok(s) = n.sock(h.id) { s.ino = ino; } Ok(()) }); }

pub fn close(h: &SockRef) {
    let id = h.id;
    let _ = h.with(|n| {
        let Some(s) = n.sockets.get_mut(&id) else { return Ok(()) };
        let linger0 = s.opts.linger == Some(0);
        let groups = core::mem::take(&mut s.groups);
        let (local, lport, remote, ttl, oif) = (s.local, s.local_port, s.remote, s.opts.ttl, s.opts.bind_dev);
        let mut out = Vec::new();
        match &mut s.kind {
            Kind::Tcp(t) => { t.close(linger0, &mut out); s.orphan = true; }
            Kind::Packet { promisc, .. } => {
                let p = core::mem::take(promisc);
                n.sockets.remove(&id);
                for i in p { n.set_promisc(i, false); }
            }
            _ => { n.sockets.remove(&id); }
        }
        for (i, g) in groups { n.leave_group(i, &g); }
        if let Some(r) = remote { n.tcp_xmit(local, lport, r, out, ttl, oif); }
        // Closing a listener resets the connections nobody accepted.
        let children: Vec<u32> = n.sockets.iter().filter(|(_, s)| s.parent == Some(id)).map(|(&c, _)| c).collect();
        for c in children {
            let s = n.sockets.get_mut(&c).unwrap();
            s.parent = None;
            let (local, lport, remote) = (s.local, s.local_port, s.remote);
            let mut out = Vec::new();
            if let Kind::Tcp(t) = &mut s.kind { t.close(true, &mut out); }
            if let Some(r) = remote { n.tcp_xmit(local, lport, r, out, None, None); }
        }
        super::bump();
        Ok(())
    });
    if h.ns.is_none() { super::genetlink::closed(id); }
    h.poll();
}

pub fn bind(h: &SockRef, a: SockAddr) -> Result<(), i64> {
    let id = h.id;
    h.with(|n| {
        let s = n.sock(id)?;
        match (&mut s.kind, a) {
            (Kind::Packet { ifindex, .. }, SockAddr::Packet { proto, ifindex: i, .. }) => {
                *ifindex = i;
                if proto != 0 { s.protocol = proto; }
                return Ok(());
            }
            (Kind::Netlink { groups, .. }, SockAddr::Netlink { pid: p, groups: g }) => {
                let want = if p != 0 { p } else { crate::process::with_current(|pr| crate::pidns::shown_in(&pr.pid_ns, pr.tgid)) as u32 };
                *groups = g;
                let _ = want;
                let taken = |n: &Net, x: u32| n.sockets.iter().any(|(&o, s)| o != id && matches!(s.kind, Kind::Netlink { pid, .. } if pid == x));
                let mut chosen = want;
                if taken(n, chosen) {
                    if p != 0 { return Err(EADDRINUSE); }
                    chosen = 0x8000_0000 | id;
                }
                if let Kind::Netlink { pid, .. } = &mut n.sock(id)?.kind { *pid = chosen; }
                return Ok(());
            }
            (Kind::Packet { .. } | Kind::Netlink { .. }, _) => return Err(EINVAL),
            _ => {}
        }
        let SockAddr::Inet { addr, port, scope, .. } = a else { return Err(EAFNOSUPPORT) };
        if s.family == AF_INET && !is_v4(&addr) { return Err(EAFNOSUPPORT); }
        if s.family == AF_INET6 && is_v4(&addr) && s.opts.v6only { return Err(EINVAL); }
        if s.local_port != 0 && !matches!(s.kind, Kind::Raw) || s.listening.is_some() { return Err(EINVAL); }
        let low = (1..1024).contains(&port) && matches!(s.port_class(), 1 | 2);
        let addr = if s.family == AF_INET6 && addr == ANY4 { ANY4 } else { addr };
        let (class, reuse, reuseport) = (s.port_class(), s.opts.reuseaddr, s.opts.reuseport);
        let bcast_or_mcast = v4(&addr).is_some_and(|ip| ip == [255; 4]) || is_multicast(&addr);
        // (On Linux, too, a namespace whose `lo` was never up lets 127.0.0.1 be bound.)
        let fresh = is_loopback(&addr) && is_v4(&addr) && n.iface(LO).is_some_and(|l| l.v4.is_empty());
        if !is_any(&addr) && !bcast_or_mcast && !fresh && !n.is_local(&addr) {
            // Linux would need IP_FREEBIND; a just-added IPv6 address still doing DAD counts.
            return Err(EADDRNOTAVAIL);
        }
        if low && !ns::capable(&h.ns, CAP_NET_BIND_SERVICE) { return Err(EACCES); }
        let port = if port == 0 && class != 0 {
            n.alloc_port(class, &addr)?
        } else { port };
        if port != 0 && class != 0 {
            let me = n.sockets.get(&id).unwrap();
            let conflict = n.sockets.iter().any(|(&o, x)| {
                o != id && x.port_class() == class && x.local_port == port && !x.orphan
                    && (class != 2 || x.remote.is_none() || x.listening.is_some())
                    && addrs_overlap(x, me, &addr)
                    && !(reuseport && x.opts.reuseport)
                    && !(reuse && x.opts.reuseaddr && (class != 2 || x.listening.is_none()))
            });
            if conflict { return Err(EADDRINUSE); }
        }
        let s = n.sock(id)?;
        s.local = addr;
        s.local_port = port;
        s.addr_bound = !is_any(&addr);
        if is_link_local6(&addr) { s.scope = scope; }
        Ok(())
    })
}

/// Start connecting. TCP: sends the SYN; Ok(false) = in progress (wait with
/// `connect_result`). Datagram sockets just record the peer.
pub fn connect(h: &SockRef, a: SockAddr) -> Result<bool, i64> {
    let id = h.id;
    let r = h.with(|n| {
        let s = n.sock(id)?;
        let (addr, port, scope) = match a {
            SockAddr::Inet { addr, port, scope, .. } => (addr, port, scope),
            SockAddr::Unspec => {
                if s.is_tcp() { return Err(EINVAL); }
                s.remote = None; // dissolve the association
                // ... and forget the source address connect chose (Linux: unless bound).
                // glibc's getaddrinfo reuses one AF_INET6 socket for IPv6 then IPv4
                // peers this way and expects a v4-mapped source for the second.
                if !s.addr_bound { s.local = if s.family == AF_INET6 { ANY6 } else { ANY4 }; }
                return Ok(true);
            }
            SockAddr::Netlink { .. } if matches!(s.kind, Kind::Netlink { .. }) => return Ok(true),
            _ => return Err(EAFNOSUPPORT),
        };
        if !s.can_reach(&addr) { return Err(if s.family == AF_INET { EAFNOSUPPORT } else { ENETUNREACH }); }
        let addr = if is_any(&addr) { if is_v4(&addr) { mapped([127, 0, 0, 1]) } else { LOOPBACK6 } } else { addr };
        if let Kind::Tcp(t) = &s.kind {
            if s.listening.is_some() { return Err(EISCONN); }
            if s.remote.is_some() {
                return Err(match t.state {
                    tcp::State::SynSent | tcp::State::SynReceived => EALREADY,
                    tcp::State::Closed => t.err.unwrap_or(ECONNREFUSED),
                    _ => EISCONN,
                });
            }
        }
        if is_v4(&addr) && v4(&addr).is_some_and(|ip| n.is_bcast4(ip)) && !n.sock(id)?.opts.broadcast
            && !n.sock(id)?.is_tcp() {
            return Err(EACCES);
        }
        let oif = { let s = n.sock(id)?; s.opts.bind_dev.or((scope != 0 && is_link_local6(&addr)).then_some(scope)) };
        let d = n.route(&addr, oif)?;
        let s = n.sock(id)?;
        if is_any(&s.local) && !matches!(s.kind, Kind::Raw) {
            if d.src == ANY6 || d.src == ANY4 { return Err(ENETUNREACH); }
            s.local = d.src;
        }
        s.remote = Some((addr, port));
        if is_link_local6(&addr) { s.scope = d.ifindex; }
        let is_tcp = s.is_tcp();
        n.autobind(id)?;
        if is_tcp {
            // Unique 4-tuple: a connection with the same ports already? choose another.
            let s = n.sock(id)?;
            let (local, lport) = (s.local, s.local_port);
            let clash = n.sockets.iter().any(|(&o, x)| o != id && x.is_tcp() && x.local_port == lport && x.local == local && x.remote == Some((addr, port)));
            if clash { return Err(EADDRNOTAVAIL); }
            let s = n.sock(id)?;
            let cfg = tcp_config(&s.opts, d.mtu, is_v4(&addr));
            let (local, lport, ttl) = (s.local, s.local_port, s.opts.ttl);
            let mut t = Tcb::new(crate::random::u32(), cfg);
            let mut out = Vec::new();
            t.connect(&mut out);
            s.kind = Kind::Tcp(t);
            n.stats.tcp_active_opens += 1;
            n.tcp_xmit(local, lport, (addr, port), out, ttl, oif);
            return Ok(false);
        }
        Ok(true)
    });
    h.poll();
    r
}

pub fn connect_result(h: &SockRef) -> Result<Option<()>, i64> {
    let id = h.id;
    h.with(|n| {
        let s = n.sock(id)?;
        match &mut s.kind {
            Kind::Tcp(t) => {
                let r = t.connect_result();
                if let Err(e) = r { if t.err == Some(e) { t.err = None; } }
                r
            }
            _ => Ok(Some(())),
        }
    })
}

pub fn listen(h: &SockRef, backlog: i64) -> Result<(), i64> {
    let id = h.id;
    h.with(|n| {
        let s = n.sock(id)?;
        let Kind::Tcp(t) = &s.kind else { return Err(EOPNOTSUPP) };
        if s.remote.is_some() || t.state != tcp::State::Closed { return Err(EINVAL); }
        let backlog = backlog.clamp(1, 4096) as usize;
        let need_port = s.local_port == 0;
        if let Some(b) = s.listening.as_mut() { *b = backlog; return Ok(()); }
        if need_port { n.autobind(id)?; }
        n.sock(id)?.listening = Some(backlog);
        Ok(())
    })
}

/// Take the oldest established connection off a listener's queue. Ok(None) = none yet.
pub fn accept(h: &SockRef) -> Result<Option<SockRef>, i64> {
    let id = h.id;
    h.with(|n| {
        let s = n.sock(id)?;
        if s.listening.is_none() { return Err(EINVAL); }
        let ready = n.sockets.iter_mut().find(|(_, s)| {
            s.parent == Some(id) && matches!(&s.kind, Kind::Tcp(t) if t.state != tcp::State::SynReceived && t.state != tcp::State::Closed)
        });
        Ok(ready.map(|(&cid, s)| { s.parent = None; s.orphan = false; SockRef { ns: h.ns.clone(), id: cid } }))
    })
}

/// Send. Ok(None) means "would block" (TCP send buffer full).
pub fn send(h: &SockRef, data: &[u8], to: Option<SockAddr>, flags: u32, src: Option<(Addr, u32)>) -> Result<Option<usize>, i64> {
    let id = h.id;
    let mut netlink = None;
    let r = h.with(|n| {
        let s = n.sock(id)?;
        if let Some(e) = s.err.take() { return Err(e); }
        if s.shut_wr { return Err(EPIPE); }
        match &mut s.kind {
            Kind::Tcp(t) => {
                if s.listening.is_some() || s.remote.is_none() { return Err(ENOTCONN); }
                let r = t.queue(data);
                if matches!(r, Ok(Some(_))) { n.tcp_push(id); }
                r
            }
            // Answered below, without the lock: generic netlink families may sleep,
            // rtnetlink may change another namespace.
            Kind::Netlink { .. } => { netlink = Some(s.protocol); Ok(Some(data.len())) }
            Kind::Packet { ifindex, .. } => {
                let bound = *ifindex;
                let (ty, proto) = (s.ty, s.protocol);
                let (to_if, to_proto, to_mac) = match to {
                    Some(SockAddr::Packet { ifindex, proto, mac, .. }) => (ifindex, proto, Some(mac)),
                    Some(_) => return Err(EINVAL),
                    None => (0, 0, None),
                };
                let index = if to_if != 0 { to_if } else { bound };
                if index == 0 { return Err(ENXIO); }
                n.packet_send(index, ty, if to_proto != 0 { to_proto } else { proto }, to_mac, data).map(Some)
            }
            _ => n.dgram_send(id, data, to, flags, src).map(Some),
        }
    });
    match netlink {
        Some(super::netlink::NETLINK_GENERIC) => super::genetlink::request(h, data),
        Some(_) => super::netlink::request(h, data),
        None => {}
    }
    h.poll();
    r
}

/// Receive. Ok(None) means "would block"; Ok(Some) with n = 0 on a stream is EOF.
pub fn recv(h: &SockRef, out: &mut [u8], flags: u32) -> Result<Option<Recv>, i64> {
    let id = h.id;
    let peek = flags & MSG_PEEK != 0;
    let r = h.with(|n| {
        let s = n.sock(id)?;
        let remote = s.remote;
        let family = s.family;
        let scope = s.scope;
        match &mut s.kind {
            Kind::Tcp(t) => {
                if s.listening.is_some() { return Err(ENOTCONN); }
                let r = t.read(out, peek)?;
                let (ra, rp) = remote.unwrap_or((ANY6, 0));
                let from = SockAddr::Inet { addr: ra, port: rp, scope, v6: family == AF_INET6 };
                Ok(r.map(|k| Recv { n: k, full: k, from, ifindex: 0, dst: ANY6, ttl: 0, tos: 0, ll: None }))
            }
            _ => {
                if s.rxq.is_empty() {
                    if let Some(e) = s.err.take() { return Err(e); }
                    if s.shut_rd { return Ok(Some(Recv { n: 0, full: 0, from: SockAddr::Unspec, ifindex: 0, dst: ANY6, ttl: 0, tos: 0, ll: None })); }
                    return Ok(None);
                }
                let d = if peek { s.rxq.front().map(|d| Dgram { data: d.data.clone(), ..d.clone_meta() }).unwrap() } else { s.pop_dgram().unwrap() };
                let k = d.data.len().min(out.len()); // excess is discarded, like Linux datagrams
                out[..k].copy_from_slice(&d.data[..k]);
                let from = match d.from {
                    SockAddr::Inet { addr, port, scope, .. } => SockAddr::Inet { addr, port, scope, v6: family == AF_INET6 },
                    f => f,
                };
                Ok(Some(Recv { n: k, full: d.data.len(), from, ifindex: d.ifindex, dst: d.dst, ttl: d.ttl, tos: d.tos, ll: d.ll }))
            }
        }
    });
    if matches!(r, Ok(Some(_))) && !peek {
        // Reading may have opened the TCP window.
        let _ = h.with(|n| { n.tcp_push(id); Ok(()) });
    }
    r
}

pub fn shutdown(h: &SockRef, how: u64) -> Result<(), i64> {
    let id = h.id;
    if how > 2 { return Err(EINVAL); }
    let r = h.with(|n| {
        let s = n.sock(id)?;
        let (rd, wr) = (how == 0 || how == 2, how == 1 || how == 2);
        match &mut s.kind {
            Kind::Tcp(t) => {
                if s.listening.is_some() {
                    // Like Linux: shutting a listener down stops it (accept fails).
                    s.listening = None;
                    s.shut_rd = true;
                    return Ok(());
                }
                if !t.synchronized() && t.state != tcp::State::SynSent { return Err(ENOTCONN); }
                if rd { t.shutdown_read(); s.shut_rd = true; }
                if wr { t.shutdown_write(); s.shut_wr = true; }
            }
            _ => {
                if s.remote.is_none() && matches!(s.kind, Kind::Udp | Kind::Icmp) { return Err(ENOTCONN); }
                if rd { s.shut_rd = true; }
                if wr { s.shut_wr = true; }
            }
        }
        super::bump();
        Ok(())
    });
    let _ = h.with(|n| { n.tcp_push(id); Ok(()) });
    h.poll();
    r
}

pub fn getname(h: &SockRef, peer: bool) -> Result<SockAddr, i64> {
    let id = h.id;
    h.with(|n| {
        let s = n.sock(id)?;
        if !peer {
            // A packet socket's name carries its interface's hardware address (arping
            // puts it in its ARP requests).
            if let SockAddr::Packet { proto, ifindex, .. } = s.sockname() {
                let (hatype, mac) = n.iface(ifindex).map(|i| (i.hatype(), i.mac)).unwrap_or((0, [0; 6]));
                return Ok(SockAddr::Packet { proto, ifindex, hatype, pkttype: 0, mac });
            }
            return Ok(n.sock(id)?.sockname());
        }
        match (&s.kind, s.remote) {
            (Kind::Tcp(t), Some(_)) if !t.synchronized() && t.state != tcp::State::SynReceived => Err(ENOTCONN),
            (_, Some((addr, port))) => Ok(SockAddr::Inet { addr, port, scope: if is_link_local6(&addr) { s.scope } else { 0 }, v6: s.family == AF_INET6 }),
            (Kind::Netlink { .. }, _) => Ok(SockAddr::Netlink { pid: 0, groups: 0 }),
            _ => Err(ENOTCONN),
        }
    })
}

/// For poll(): (readable, writable, hung up).
pub fn poll_state(h: &SockRef) -> (bool, bool, bool) {
    let id = h.id;
    h.with(|n| {
        let Some(s) = n.sockets.get(&id) else { return Ok((true, true, true)) };
        if s.listening.is_some() {
            let pending = n.sockets.values().any(|c| c.parent == Some(id)
                && matches!(&c.kind, Kind::Tcp(t) if t.state != tcp::State::SynReceived && t.state != tcp::State::Closed));
            return Ok((pending || s.shut_rd, false, false));
        }
        Ok(match &s.kind {
            Kind::Tcp(t) if s.remote.is_none() => (false, false, true),
            Kind::Tcp(t) => {
                let (r, w, h) = t.poll_state();
                (r || s.err.is_some(), w && !s.shut_wr, h)
            }
            _ => (!s.rxq.is_empty() || s.err.is_some() || s.shut_rd, !s.shut_wr, s.shut_rd && s.shut_wr),
        })
    }).unwrap_or((true, true, true))
}

pub fn timeouts(h: &SockRef) -> (u64, u64) {
    let id = h.id;
    h.with(|n| Ok(n.sockets.get(&id).map(|s| (s.opts.rcvtimeo_ms, s.opts.sndtimeo_ms)).unwrap_or((0, 0)))).unwrap_or((0, 0))
}

pub fn family_of(h: &SockRef) -> (u16, u32) {
    let id = h.id;
    h.with(|n| Ok(n.sockets.get(&id).map(|s| (s.family, s.ty)).unwrap_or((0, 0)))).unwrap_or((0, 0))
}

// ---------------- datagram sending ----------------

impl Net {
    fn dgram_send(&mut self, id: u32, data: &[u8], to: Option<SockAddr>, flags: u32, src_override: Option<(Addr, u32)>) -> Result<usize, i64> {
        let s = self.sock(id)?;
        let (dst, dport, scope) = match to {
            Some(SockAddr::Inet { addr, port, scope, .. }) => {
                if s.family == AF_INET && !is_v4(&addr) { return Err(EAFNOSUPPORT); }
                if !s.can_reach(&addr) { return Err(ENETUNREACH); }
                (addr, port, scope)
            }
            Some(SockAddr::Unspec) | None => {
                let (a, p) = s.remote.ok_or(if matches!(s.kind, Kind::Raw) { EDESTADDRREQ } else { EDESTADDRREQ })?;
                (a, p, s.scope)
            }
            Some(_) => return Err(EINVAL),
        };
        let dst = if is_any(&dst) && !matches!(s.kind, Kind::Raw) { if is_v4(&dst) { mapped([127, 0, 0, 1]) } else { LOOPBACK6 } } else { dst };
        let v4dst = is_v4(&dst);
        let bcast = v4(&dst).is_some_and(|ip| self.is_bcast4(ip));
        let s = self.sock(id)?;
        if bcast && !s.opts.broadcast && !(matches!(s.kind, Kind::Raw) && s.opts.hdrincl) { return Err(EACCES); }
        let mcast = is_multicast(&dst);
        let mut oif = s.opts.bind_dev
            .or(src_override.map(|x| x.1).filter(|&i| i != 0))
            .or((scope != 0 && (is_link_local6(&dst) || mcast)).then_some(scope));
        if mcast && oif.is_none() { oif = s.opts.mcast_if; }
        if flags & MSG_DONTROUTE != 0 && oif.is_none() { oif = self.iface_for_gateway(&dst); }
        let d = self.route(&dst, oif)?;
        let s = self.sock(id)?;
        let ttl = if mcast { s.opts.mcast_ttl } else { s.opts.ttl.unwrap_or(64) };
        let tos = s.opts.tos;
        let src = match src_override.map(|x| x.0).filter(|a| !is_any(a)) {
            Some(a) => a,
            None if !is_any(&s.local) && !is_multicast(&s.local) && !v4(&s.local).is_some_and(|ip| ip == [255; 4]) => s.local,
            None => d.src,
        };
        if is_v4(&src) != v4dst && !is_any(&src) { return Err(EINVAL); }
        let df = s.opts.mtu_discover == 2 || s.opts.mtu_discover == 3;
        match &s.kind {
            Kind::Udp => {
                if data.len() > if v4dst { 65507 } else { 65527 } { return Err(EMSGSIZE); }
                let sport = s.local_port;
                let mut u = Vec::with_capacity(8 + data.len());
                u.extend_from_slice(&sport.to_be_bytes());
                u.extend_from_slice(&dport.to_be_bytes());
                u.extend_from_slice(&((8 + data.len()) as u16).to_be_bytes());
                u.extend_from_slice(&[0, 0]);
                u.extend_from_slice(data);
                let c = l4_checksum(&src, &dst, PROTO_UDP, &u);
                u[6..8].copy_from_slice(&(if c == 0 { 0xFFFF } else { c }).to_be_bytes());
                self.stats.udp_out += 1;
                self.ip_send(&d, &src, &dst, PROTO_UDP, &u, ttl, tos, df)?;
                Ok(data.len())
            }
            Kind::Icmp => {
                let (req, proto) = if v4dst { (8, PROTO_ICMP) } else { (128, PROTO_ICMPV6) };
                if data.len() < 8 || data[0] != req { return Err(EINVAL); } // echo requests only
                if data.len() > 65507 { return Err(EMSGSIZE); }
                let mut m = data.to_vec();
                m[4..6].copy_from_slice(&s.local_port.to_be_bytes()); // identifier = our "port" (like Linux)
                m[2] = 0; m[3] = 0;
                let c = if v4dst { checksum(&[&m]) } else { l4_checksum(&src, &dst, PROTO_ICMPV6, &m) };
                m[2..4].copy_from_slice(&c.to_be_bytes());
                self.ip_send(&d, &src, &dst, proto, &m, ttl, tos, false)?;
                Ok(data.len())
            }
            Kind::Raw => {
                let proto = s.protocol as u8;
                if v4dst && s.opts.hdrincl {
                    self.ip4_send_hdrincl(&d, data)?;
                    return Ok(data.len());
                }
                let mut m = data.to_vec();
                if let Some(off) = s.opts.csum_off.filter(|_| !v4dst) {
                    if off + 2 > m.len() { return Err(EINVAL); }
                    m[off] = 0; m[off + 1] = 0;
                    let c = l4_checksum(&src, &dst, proto, &m);
                    m[off..off + 2].copy_from_slice(&c.to_be_bytes());
                }
                self.ip_send(&d, &src, &dst, proto, &m, ttl, tos, df)?;
                Ok(data.len())
            }
            _ => Err(EOPNOTSUPP),
        }
    }

    pub fn join_group(&mut self, index: u32, g: &Addr) {
        let Some(ifc) = self.iface_mut(index) else { return };
        match v4(g) {
            Some(ip) => match ifc.groups4.iter_mut().find(|x| x.0 == ip) { Some(x) => x.1 += 1, None => ifc.groups4.push((ip, 1)) },
            None => {
                let new = match ifc.groups6.iter_mut().find(|x| x.0 == *g) { Some(x) => { x.1 += 1; false } None => { ifc.groups6.push((*g, 1)); true } };
                if new { self.mld_report(index, *g); }
            }
        }
    }

    pub fn leave_group(&mut self, index: u32, g: &Addr) {
        let Some(ifc) = self.iface_mut(index) else { return };
        match v4(g) {
            Some(ip) => { if let Some(x) = ifc.groups4.iter_mut().find(|x| x.0 == ip) { x.1 -= 1; } ifc.groups4.retain(|x| x.1 > 0); }
            None => { if let Some(x) = ifc.groups6.iter_mut().find(|x| x.0 == *g) { x.1 -= 1; } ifc.groups6.retain(|x| x.1 > 0); }
        }
    }

    /// The default interface for multicast membership without one named.
    pub fn default_mcast_iface(&self) -> u32 {
        self.ifaces.iter().find(|i| !i.is_loopback() && i.running()).or(self.primary()).map(|i| i.index).unwrap_or(LO)
    }
}
