//! DHCP client (RFC 2131), one per Ethernet interface: DISCOVER -> OFFER -> REQUEST ->
//! ACK, then renewal at T1 (unicast to the server), rebinding at T2 (broadcast), and
//! starting over when the lease expires or the server NAKs. The ACK gives the interface
//! its address, netmask, default route (metric 100 + n for ethN) and DNS servers
//! (option 6); until then the interface has no IPv4 address.
//!
//! Driven by `Net::poll` (timers) and by UDP datagrams to port 68. The client stops for
//! good on an interface someone configures by hand (`ifconfig`, `ip addr`, udhcpc...).
use super::addr::{mapped, v4_plen, Addr};
use super::route::{Route, RTPROT_DHCP, RT_SCOPE_UNIVERSE};
use super::{Ip, Net};
use crate::task::timer;
use alloc::vec::Vec;

pub const CLIENT_PORT: u16 = 68;
pub const SERVER_PORT: u16 = 67;
const MAGIC: [u8; 4] = [99, 130, 83, 99];

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Waiting for the link before the first DISCOVER.
    Init,
    Selecting,
    Requesting,
    Bound,
    Renewing,
    Rebinding,
}

/// What the server gave us.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lease {
    pub ip: Ip,
    pub mask: Ip,
    pub router: Ip,
    pub dns: Ip,
    /// Further DNS servers from option 6.
    pub dns_more: [Ip; 2],
    pub server: Ip,
    /// Lease length and renewal/rebinding times, seconds.
    pub secs: u32,
    pub t1: u32,
    pub t2: u32,
}

pub struct Dhcp {
    pub state: State,
    xid: u32,
    /// The offer being requested, then the lease held.
    pub lease: Lease,
    /// Tick the current state's exchange started / the lease was obtained.
    started: u64,
    bound_at: u64,
    /// Next retransmission (tick) and the current backoff.
    next_tx: u64,
    backoff_ms: u64,
    pub acks: u32,
}

/// A parsed DHCP reply.
#[derive(Debug, Default)]
pub struct Reply { pub kind: u8, pub xid: u32, pub yiaddr: Ip, pub chaddr: [u8; 6], pub opts: Lease }

impl Dhcp {
    pub fn new(seed: u64) -> Dhcp {
        Dhcp { state: State::Init, xid: seed as u32, lease: Lease::default(), started: 0, bound_at: 0, next_tx: 0, backoff_ms: 0, acks: 0 }
    }

    fn ms(&self, now: u64, since: u64) -> u64 { (now - since.min(now)) * 1000 / timer::ms_to_ticks(1000).max(1) }

    /// Start over (link went down and up, interface brought up again).
    pub fn restart(&mut self) {
        self.state = State::Init;
        self.lease = Lease::default();
    }

    /// Timers: (re)transmit and move between states. Called from `Net::poll`.
    pub fn tick(net: &mut Net, index: u32) {
        let now = timer::ticks();
        let Some(ifc) = net.iface_mut(index) else { return };
        let running = ifc.running();
        let mac = ifc.mac;
        let Some(d) = ifc.dhcp.as_mut() else { return };
        match d.state {
            State::Init => {
                if !running { return; }
                d.xid = d.xid.wrapping_mul(1_103_515_245).wrapping_add(12345);
                d.state = State::Selecting;
                d.started = now;
                d.backoff_ms = 1000;
                d.next_tx = now;
            }
            State::Bound => {
                if d.ms(now, d.bound_at) >= d.lease.t1 as u64 * 1000 {
                    crate::serial_println!("[dhcp] renewing lease on {}", super::fmt_ip(d.lease.ip));
                    d.state = State::Renewing;
                    d.started = now;
                    d.backoff_ms = 2000;
                    d.next_tx = now;
                }
                return;
            }
            _ => {}
        }
        // Lease timeline while renewing/rebinding.
        if matches!(d.state, State::Renewing | State::Rebinding) {
            let held = d.ms(now, d.bound_at);
            if held >= d.lease.secs as u64 * 1000 {
                crate::serial_println!("[dhcp] lease on {} expired", super::fmt_ip(d.lease.ip));
                let old = d.lease;
                d.state = State::Init;
                net.dhcp_unbound(index, &old);
                return;
            }
            if d.state == State::Renewing && held >= d.lease.t2 as u64 * 1000 {
                d.state = State::Rebinding;
                d.next_tx = now;
            }
        }
        // Selecting/Requesting give up after 10 s and start again.
        if matches!(d.state, State::Selecting | State::Requesting) && d.ms(now, d.started) > 10_000 {
            crate::serial_println!("[dhcp] no answer, restarting");
            d.state = State::Init;
            return;
        }
        if now < d.next_tx { return; }
        d.next_tx = now + timer::ms_to_ticks(d.backoff_ms);
        d.backoff_ms = (d.backoff_ms * 2).min(16_000);
        let (state, lease, xid) = (d.state, d.lease, d.xid);
        match state {
            State::Selecting => {
                let m = build(DISCOVER, xid, mac, [0; 4], None, None);
                net.dhcp_send(index, [0; 4], [255; 4], &m);
            }
            State::Requesting => {
                let m = build(REQUEST, xid, mac, [0; 4], Some(lease.ip), Some(lease.server));
                net.dhcp_send(index, [0; 4], [255; 4], &m);
            }
            State::Renewing => {
                let m = build(REQUEST, xid, mac, lease.ip, None, None);
                net.dhcp_send(index, lease.ip, lease.server, &m);
            }
            State::Rebinding => {
                let m = build(REQUEST, xid, mac, lease.ip, None, None);
                net.dhcp_send(index, lease.ip, [255; 4], &m);
            }
            State::Init | State::Bound => {}
        }
    }

    /// A datagram to port 68 on interface `index`.
    pub fn input(net: &mut Net, index: u32, payload: &[u8]) {
        let Some(r) = parse(payload) else { return };
        let Some(ifc) = net.iface_mut(index) else { return };
        let mac = ifc.mac;
        let Some(d) = ifc.dhcp.as_mut() else { return };
        if r.xid != d.xid || r.chaddr != mac { return; }
        let now = timer::ticks();
        match (d.state, r.kind) {
            (State::Selecting, OFFER) => {
                d.lease = r.opts;
                d.lease.ip = r.yiaddr;
                crate::serial_println!("[dhcp] offer {} from {}", super::fmt_ip(r.yiaddr), super::fmt_ip(r.opts.server));
                d.state = State::Requesting;
                d.started = now;
                d.backoff_ms = 1000;
                d.next_tx = now; // send the REQUEST right away
                Dhcp::tick(net, index);
            }
            (State::Requesting | State::Renewing | State::Rebinding, ACK) => {
                let mut l = r.opts;
                l.ip = r.yiaddr;
                if l.server == [0; 4] { l.server = d.lease.server; }
                if l.secs == 0 { l.secs = 3600; }
                if l.secs == u32::MAX { l.secs = u32::MAX / 2; } // "infinite"
                if l.t1 == 0 || l.t1 >= l.secs { l.t1 = l.secs / 2; }
                if l.t2 == 0 || l.t2 >= l.secs || l.t2 < l.t1 { l.t2 = (l.secs as u64 * 7 / 8) as u32; }
                if l.mask == [0; 4] { l.mask = [255, 255, 255, 0]; }
                let renewed = d.state != State::Requesting && d.lease.ip == l.ip;
                let old = d.lease;
                d.lease = l;
                d.state = State::Bound;
                d.bound_at = now;
                d.acks += 1;
                crate::serial_println!("[dhcp] {} {}/{} gateway {} dns {} lease {} s (server {})",
                    if renewed { "renewed" } else { "bound" }, super::fmt_ip(l.ip), prefix_len(l.mask),
                    super::fmt_ip(l.router), super::fmt_ip(l.dns), l.secs, super::fmt_ip(l.server));
                if !renewed && old.ip != [0; 4] { net.dhcp_unbound(index, &old); }
                net.dhcp_bound(index, &l);
            }
            (State::Requesting | State::Renewing | State::Rebinding, NAK) => {
                crate::serial_println!("[dhcp] NAK from {}: starting over", super::fmt_ip(r.opts.server));
                let old = d.lease;
                d.state = State::Init;
                net.dhcp_unbound(index, &old);
            }
            _ => {}
        }
    }

    /// For tests: pretend the renewal time has come.
    /// Start renewing now, as if T1 had passed (tests; `bound_at` can't be moved back by
    /// T1 when the machine has been up for less than that).
    pub fn force_renew(&mut self) {
        if self.state == State::Bound {
            crate::serial_println!("[dhcp] renewing lease on {} (forced)", super::fmt_ip(self.lease.ip));
            let now = timer::ticks();
            self.state = State::Renewing;
            self.started = now;
            self.backoff_ms = 2000;
            self.next_tx = now;
        }
    }
}

pub fn prefix_len(mask: Ip) -> u32 { u32::from_be_bytes(mask).count_ones() }

/// A BOOTREQUEST with message type `kind`.
pub fn build(kind: u8, xid: u32, mac: [u8; 6], ciaddr: Ip, requested: Option<Ip>, server: Option<Ip>) -> Vec<u8> {
    let mut m = alloc::vec![0u8; 240];
    m[0] = 1; // BOOTREQUEST
    m[1] = 1; // Ethernet
    m[2] = 6;
    m[4..8].copy_from_slice(&xid.to_be_bytes());
    // Broadcast flag while we have no address (replies can't be unicast to us yet).
    if ciaddr == [0; 4] { m[10] = 0x80; }
    m[12..16].copy_from_slice(&ciaddr);
    m[28..34].copy_from_slice(&mac);
    m[236..240].copy_from_slice(&MAGIC);
    m.extend_from_slice(&[53, 1, kind]);
    m.extend_from_slice(&[61, 7, 1]); // client identifier: hardware type + MAC
    m.extend_from_slice(&mac);
    if let Some(ip) = requested { m.extend_from_slice(&[50, 4]); m.extend_from_slice(&ip); }
    if let Some(ip) = server { m.extend_from_slice(&[54, 4]); m.extend_from_slice(&ip); }
    m.extend_from_slice(&[55, 7, 1, 3, 6, 15, 51, 58, 59]); // mask, router, DNS, domain, lease, T1, T2
    m.extend_from_slice(&[12, 7]);
    m.extend_from_slice(b"rust-os");
    m.push(255);
    while m.len() < 300 { m.push(0); } // BOOTP minimum size; some servers insist
    m
}

pub fn parse(p: &[u8]) -> Option<Reply> {
    if p.len() < 240 || p[0] != 2 || p[236..240] != MAGIC { return None; }
    let mut r = Reply {
        xid: u32::from_be_bytes(p[4..8].try_into().unwrap()),
        yiaddr: p[16..20].try_into().unwrap(),
        chaddr: p[28..34].try_into().unwrap(),
        ..Default::default()
    };
    let mut i = 240;
    while i < p.len() {
        let code = p[i];
        if code == 255 { break; }
        if code == 0 { i += 1; continue; }
        let len = *p.get(i + 1)? as usize;
        let v = p.get(i + 2..i + 2 + len)?;
        let ip = || -> Ip { if v.len() >= 4 { v[..4].try_into().unwrap() } else { [0; 4] } };
        let u32v = || if v.len() >= 4 { u32::from_be_bytes(v[..4].try_into().unwrap()) } else { 0 };
        match code {
            53 if len >= 1 => r.kind = v[0],
            1 => r.opts.mask = ip(),
            3 => r.opts.router = ip(),
            6 => {
                r.opts.dns = ip();
                for (k, more) in r.opts.dns_more.iter_mut().enumerate() {
                    if v.len() >= 8 + 4 * k { *more = v[4 + 4 * k..8 + 4 * k].try_into().unwrap(); }
                }
            }
            51 => r.opts.secs = u32v(),
            54 => r.opts.server = ip(),
            58 => r.opts.t1 = u32v(),
            59 => r.opts.t2 = u32v(),
            _ => {}
        }
        i += 2 + len;
    }
    (r.kind != 0).then_some(r)
}

#[test_case]
fn dhcp_messages_round_trip() {
    let mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    let m = build(REQUEST, 0xDEADBEEF, mac, [0; 4], Some([10, 0, 2, 15]), Some([10, 0, 2, 2]));
    assert_eq!(m.len(), 300);
    assert_eq!(m[10], 0x80, "broadcast flag without an address");
    // Turn it into a server's ACK with options.
    let mut a = m[..240].to_vec();
    a[0] = 2;
    a[16..20].copy_from_slice(&[10, 0, 2, 15]);
    a.extend_from_slice(&[53, 1, ACK, 1, 4, 255, 255, 255, 0, 3, 4, 10, 0, 2, 2, 6, 8, 10, 0, 2, 3, 8, 8, 8, 8,
        51, 4, 0, 1, 0x51, 0x80, 54, 4, 10, 0, 2, 2, 0, 255]);
    let r = parse(&a).unwrap();
    assert_eq!((r.kind, r.xid, r.yiaddr, r.chaddr), (ACK, 0xDEADBEEF, [10, 0, 2, 15], mac));
    assert_eq!(r.opts, Lease { ip: [0; 4], mask: [255, 255, 255, 0], router: [10, 0, 2, 2], dns: [10, 0, 2, 3],
        dns_more: [[8, 8, 8, 8], [0; 4]], server: [10, 0, 2, 2], secs: 86400, t1: 0, t2: 0 });
    assert_eq!(prefix_len([255, 255, 255, 0]), 24);
}

impl Net {
    /// Send a DHCP message out of `index` (from 0.0.0.0 before we have a lease).
    fn dhcp_send(&mut self, index: u32, src: Ip, dst: Ip, m: &[u8]) {
        let (s, t) = (mapped(src), mapped(dst));
        let mut u = alloc::vec::Vec::with_capacity(8 + m.len());
        u.extend_from_slice(&CLIENT_PORT.to_be_bytes());
        u.extend_from_slice(&SERVER_PORT.to_be_bytes());
        u.extend_from_slice(&((8 + m.len()) as u16).to_be_bytes());
        u.extend_from_slice(&[0, 0]);
        u.extend_from_slice(m);
        let c = super::addr::l4_checksum(&s, &t, super::addr::PROTO_UDP, &u);
        u[6..8].copy_from_slice(&(if c == 0 { 0xFFFF } else { c }).to_be_bytes());
        let d = if dst == [255; 4] {
            let mtu = self.iface(index).map(|i| i.mtu).unwrap_or(1500);
            super::route::Dest { ifindex: index, next_hop: t, src: s, mtu, multi: true }
        } else {
            match self.route(&t, Some(index)) { Ok(d) => d, Err(_) => return }
        };
        let _ = self.ip4_send(&d, src, dst, super::addr::PROTO_UDP, &u, 64, 0x10, false);
    }

    fn dhcp_bound(&mut self, index: u32, l: &Lease) {
        let _ = self.add_addr4(index, l.ip, v4_plen(l.mask), None, true);
        self.routes.retain(|r| !(r.ifindex == index && r.proto == RTPROT_DHCP));
        if l.router != [0; 4] {
            let metric = 100 + index.saturating_sub(2);
            let r = Route::new(mapped([0; 4]), 96, Some(mapped(l.router)), index, metric, RTPROT_DHCP, RT_SCOPE_UNIVERSE).with_src(mapped(l.ip));
            self.routes.push(r);
        }
        if let Some(ifc) = self.iface_mut(index) {
            ifc.dns.retain(|d| super::addr::v4(d).is_none());
            let servers: alloc::vec::Vec<Addr> = core::iter::once(l.dns).chain(l.dns_more).filter(|d| *d != [0; 4]).map(mapped).collect();
            for (k, d) in servers.into_iter().enumerate() { ifc.dns.insert(k, d); }
        }
        self.changed();
        // Learn the gateway's MAC now, so the first packet doesn't wait for it.
        if l.router != [0; 4] { self.neigh_probe(index, mapped(l.router)); }
    }

    fn dhcp_unbound(&mut self, index: u32, l: &Lease) {
        if l.ip != [0; 4] && self.iface(index).is_some_and(|i| i.v4.iter().any(|a| a.ip == l.ip && a.dynamic)) {
            let _ = self.del_addr4(index, l.ip);
        }
        self.routes.retain(|r| !(r.ifindex == index && r.proto == RTPROT_DHCP));
        if let Some(ifc) = self.iface_mut(index) { ifc.dns.retain(|d| super::addr::v4(d).is_none()); }
        self.changed();
    }
}
