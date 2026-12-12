//! IPv6 (RFC 8200), ICMPv6 (RFC 4443), neighbour discovery and stateless address
//! autoconfiguration (RFC 4861, 4862), and MLDv2 reports (RFC 3810).
//!
//! - Every Ethernet interface gets a link-local address from its MAC (EUI-64) when its
//!   link comes up. Each address passes duplicate address detection first (one
//!   solicitation, then 1 s of silence).
//! - Then up to three router solicitations, 4 s apart. A router advertisement gives a
//!   default route, on-link prefixes, global addresses from prefixes with the A flag,
//!   the link MTU and DNS servers (RDNSS); all with the lifetimes it states.
//! - Extension headers: hop-by-hop, routing (segments left must be 0), destination
//!   options are skipped; fragments are reassembled. Datagrams larger than the path MTU
//!   are fragmented at the source.
use super::addr::*;
use super::frag;
use super::iface::{Dad, LO};
use super::neigh::PACKET_MULTICAST;
use super::route::{Dest, Route, RTPROT_RA, RT_SCOPE_UNIVERSE};
use super::socket::{Dgram, Kind, SockAddr};
use super::Net;
use crate::syscall::errno::*;
use crate::task::timer;
use alloc::vec::Vec;

const ICMP6_DST_UNREACH: u8 = 1;
const ICMP6_PACKET_TOO_BIG: u8 = 2;
const ICMP6_TIME_EXCEEDED: u8 = 3;
const ICMP6_PARAM_PROB: u8 = 4;
const ECHO_REQUEST: u8 = 128;
const ECHO_REPLY: u8 = 129;
const MLD_QUERY: u8 = 130;
const ROUTER_SOLICIT: u8 = 133;
const ROUTER_ADVERT: u8 = 134;
const NEIGHBOR_SOLICIT: u8 = 135;
const NEIGHBOR_ADVERT: u8 = 136;
const MLDV2_REPORT: u8 = 143;

const RS_MAX: u8 = 3;
const RS_INTERVAL_MS: u64 = 4000;

impl Net {
    pub fn ip6_send(&mut self, d: &Dest, src: &Ip6, dst: &Ip6, next: u8, payload: &[u8], hop: u8, tclass: u8) -> Result<(), i64> {
        if payload.len() > 65535 { return Err(EMSGSIZE); }
        let hop = if is_multicast(dst) && hop == 64 { 1 } else { hop };
        let mut p = Vec::with_capacity(40 + payload.len());
        p.extend_from_slice(&[0x60 | (tclass >> 4), tclass << 4, 0, 0]);
        p.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        p.push(next);
        p.push(hop);
        p.extend_from_slice(src);
        p.extend_from_slice(dst);
        self.stats.ip6_out_requests += 1;
        let mtu = d.mtu.max(1280);
        if p.len() + payload.len() <= mtu {
            p.extend_from_slice(payload);
            self.link_output(d.ifindex, d.next_hop, d.multi, p);
            return Ok(());
        }
        // Fragment at the source: header + fragment header + chunks of 8n bytes.
        self.frag6_id = self.frag6_id.wrapping_add(1);
        let id = self.frag6_id;
        let step = (mtu - 48) & !7;
        let mut off = 0;
        while off < payload.len() {
            let n = step.min(payload.len() - off);
            let more = off + n < payload.len();
            let mut f = Vec::with_capacity(48 + n);
            f.extend_from_slice(&p[..40]);
            f[4..6].copy_from_slice(&((8 + n) as u16).to_be_bytes());
            f[6] = PROTO_FRAGMENT;
            f.push(next);
            f.push(0);
            f.extend_from_slice(&((off as u16) | more as u16).to_be_bytes());
            f.extend_from_slice(&id.to_be_bytes());
            f.extend_from_slice(&payload[off..off + n]);
            self.stats.ip6_frag_creates += 1;
            self.link_output(d.ifindex, d.next_hop, d.multi, f);
            off += n;
        }
        Ok(())
    }

    /// Send an ICMPv6 message (checksum filled in here).
    pub fn icmp6_send(&mut self, d: &Dest, src: &Ip6, dst: &Ip6, mut m: Vec<u8>, hop: u8) {
        m[2] = 0; m[3] = 0;
        let c = l4_checksum(src, dst, PROTO_ICMPV6, &m);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        self.stats.icmp6_out += 1;
        let _ = self.ip6_send(d, src, dst, PROTO_ICMPV6, &m, hop, 0);
    }

    /// A destination on one interface (NDP and friends): no routing.
    fn onlink(&self, index: u32, dst: &Ip6) -> Dest {
        let mtu = self.iface(index).map(|i| i.mtu6).unwrap_or(1280);
        Dest { ifindex: index, next_hop: *dst, src: ANY6, mtu, multi: is_multicast(dst) }
    }

    pub fn ip6_rx(&mut self, index: u32, p: &[u8], pkttype: u8) {
        self.stats.ip6_in_receives += 1;
        if p.len() < 40 || p[0] >> 4 != 6 { return; }
        let plen = be16(p, 4) as usize;
        if 40 + plen > p.len() { return; }
        let p = &p[..40 + plen];
        let src: Ip6 = p[8..24].try_into().unwrap();
        let dst: Ip6 = p[24..40].try_into().unwrap();
        let hop = p[7];
        let tclass = (p[0] << 4) | (p[1] >> 4);
        let Some(ifc) = self.iface(index) else { return };
        if index != LO && (src == LOOPBACK6 || dst == LOOPBACK6) { return; }
        if is_multicast(&src) { return; }
        let mcast = is_multicast(&dst);
        let tentative = ifc.v6.iter().any(|a| a.ip == dst && matches!(a.dad, Dad::Tentative { .. }));
        let for_us = if mcast { ifc.joined6(&dst) } else { self.is_local(&dst) };
        if !for_us { self.stats.ip6_in_addr_errors += 1; return; }
        // Walk the extension headers.
        let (mut nh, mut off) = (p[6], 40usize);
        loop {
            match nh {
                PROTO_HOPOPTS | PROTO_DSTOPTS | PROTO_ROUTING => {
                    if off + 8 > p.len() { return; }
                    let len = (p[off + 1] as usize + 1) * 8;
                    if off + len > p.len() { return; }
                    if nh == PROTO_ROUTING && p[off + 3] != 0 {
                        // Segments left: we are not a router.
                        return self.icmp6_error(p, ICMP6_PARAM_PROB, 0, (off + 2) as u32);
                    }
                    nh = p[off];
                    off += len;
                }
                PROTO_FRAGMENT => {
                    if off + 8 > p.len() { return; }
                    let fo = be16(p, off + 2);
                    let id = be32(p, off + 4);
                    let next = p[off];
                    let data = &p[off + 8..];
                    if fo & 0xFFF9 == 0 {
                        // An atomic fragment (offset 0, no more): just the payload.
                        nh = next;
                        off += 8;
                        continue;
                    }
                    let key = frag::Key { src, dst, proto: 0, id };
                    let mut hdr = p[..40].to_vec();
                    hdr[6] = next;
                    let first = (fo & 0xFFF8) == 0;
                    self.stats.ip6_reasm_reqds += 1;
                    let Some((h, body)) = self.frags.add(key, (fo & 0xFFF8) as usize, fo & 1 != 0, data, first.then_some(&hdr[..])) else { return };
                    let mut whole = h;
                    let len = body.len() as u16;
                    whole[4..6].copy_from_slice(&len.to_be_bytes());
                    whole.extend_from_slice(&body);
                    self.stats.ip6_reasm_oks += 1;
                    return self.ip6_rx(index, &whole, pkttype);
                }
                _ => break,
            }
        }
        let body = &p[off..];
        // A tentative address only hears neighbour discovery.
        if tentative && !(nh == PROTO_ICMPV6 && body.first().is_some_and(|&t| t == NEIGHBOR_SOLICIT || t == NEIGHBOR_ADVERT)) { return; }
        let raw = self.raw6_deliver(index, &src, &dst, nh, body, hop, tclass);
        self.stats.ip6_in_delivers += 1;
        match nh {
            PROTO_ICMPV6 => self.icmp6_rx(index, &src, &dst, hop, body, p, mcast),
            PROTO_UDP => self.udp_rx(index, src, dst, body, hop, tclass, mcast || pkttype == PACKET_MULTICAST, p),
            PROTO_TCP if !mcast => self.tcp_rx(index, src, dst, body),
            PROTO_NONE => {}
            _ if !raw && !mcast => self.icmp6_error(p, ICMP6_PARAM_PROB, 1, 6),
            _ => {}
        }
    }

    fn icmp6_rx(&mut self, index: u32, src: &Ip6, dst: &Ip6, hop: u8, m: &[u8], pkt: &[u8], mcast: bool) {
        self.stats.icmp6_in += 1;
        if m.len() < 4 || l4_checksum(src, dst, PROTO_ICMPV6, m) != 0 { self.stats.icmp6_in_errors += 1; return; }
        match m[0] {
            ECHO_REQUEST if m.len() >= 8 => {
                let mut r = m.to_vec();
                r[0] = ECHO_REPLY;
                let from = if mcast { self.iface(index).and_then(|i| i.src6_for(src)) } else { Some(*dst) };
                let Some(from) = from else { return };
                let oif = (is_link_local6(src) || index == LO).then_some(index).filter(|&i| i != LO);
                if let Ok(d) = self.route(src, oif) { self.icmp6_send(&d, &from, src, r, 64); }
            }
            ECHO_REPLY if m.len() >= 8 => {
                let id = be16(m, 4);
                let target: Vec<u32> = self.sockets.iter()
                    .filter(|(_, s)| matches!(s.kind, Kind::Icmp) && s.family == AF_INET6 && s.local_port == id && s.accepts(dst))
                    .map(|(&i, _)| i).take(1).collect();
                let d = Dgram { data: m.to_vec(), from: SockAddr::Inet { addr: *src, port: 0, scope: if is_link_local6(src) { index } else { 0 }, v6: true },
                    ifindex: index, dst: *dst, ttl: hop, tos: 0, ll: None };
                self.deliver(&target, d);
            }
            ICMP6_DST_UNREACH | ICMP6_PACKET_TOO_BIG | ICMP6_TIME_EXCEEDED | ICMP6_PARAM_PROB if m.len() >= 48 => {
                let orig = &m[8..];
                let err = match (m[0], m[1]) {
                    (ICMP6_DST_UNREACH, 1) => EACCES,
                    (ICMP6_DST_UNREACH, 4) => ECONNREFUSED,
                    (ICMP6_DST_UNREACH, 0) => ENETUNREACH,
                    (ICMP6_DST_UNREACH, _) => EHOSTUNREACH,
                    (ICMP6_PACKET_TOO_BIG, _) => EMSGSIZE,
                    (ICMP6_PARAM_PROB, _) => EPROTO,
                    _ => EHOSTUNREACH,
                };
                if m[0] == ICMP6_PACKET_TOO_BIG {
                    // Remember a smaller path MTU on this link (no per-destination cache).
                    let mtu = be32(m, 4) as usize;
                    if let Some(ifc) = self.iface_mut(index) { if mtu >= 1280 && mtu < ifc.mtu6 { ifc.mtu6 = mtu; } }
                } else if m[0] == ICMP6_DST_UNREACH {
                    self.sock_error(orig, err);
                }
            }
            NEIGHBOR_SOLICIT if hop == 255 && m.len() >= 24 => self.ns_rx(index, src, dst, m),
            NEIGHBOR_ADVERT if hop == 255 && m.len() >= 24 => self.na_rx(index, m),
            ROUTER_ADVERT if hop == 255 && m.len() >= 16 && is_link_local6(src) => self.ra_rx(index, src, m),
            MLD_QUERY => {
                let groups: Vec<Ip6> = self.iface(index).map(|i| {
                    let mut g: Vec<Ip6> = i.v6.iter().map(|a| solicited_node(&a.ip)).collect();
                    g.extend(i.groups6.iter().map(|x| x.0));
                    g
                }).unwrap_or_default();
                for g in groups { self.mld_report(index, g); }
            }
            ROUTER_SOLICIT => {} // we are not a router
            _ => {}
        }
        let _ = pkt;
    }

    /// Send an ICMPv6 error about `orig` (an IPv6 packet we received).
    pub fn icmp6_error(&mut self, orig: &[u8], ty: u8, code: u8, info: u32) {
        if orig.len() < 40 { return; }
        let src: Ip6 = orig[8..24].try_into().unwrap();
        let dst: Ip6 = orig[24..40].try_into().unwrap();
        if src == ANY6 || is_multicast(&src) || (is_multicast(&dst) && ty != ICMP6_PACKET_TOO_BIG) { return; }
        if orig[6] == PROTO_ICMPV6 && orig.len() > 40 && orig[40] < 128 { return; }
        let Ok(d) = self.route(&src, None) else { return };
        let from = if self.is_local(&dst) { dst } else { d.src };
        let n = orig.len().min(1280 - 48);
        let mut m = Vec::with_capacity(8 + n);
        m.extend_from_slice(&[ty, code, 0, 0]);
        m.extend_from_slice(&info.to_be_bytes());
        m.extend_from_slice(&orig[..n]);
        self.icmp6_send(&d, &from, &src, m, 64);
    }

    // ---------------- neighbour discovery ----------------

    /// Neighbour solicitation for `target` (to its solicited-node group). With `dad`,
    /// from :: and without our link-layer address (duplicate address detection).
    pub fn ndp_solicit(&mut self, index: u32, target: &Ip6, dad: Option<()>) {
        let Some(ifc) = self.iface(index) else { return };
        let mac = ifc.mac;
        let src = if dad.is_some() { ANY6 } else { ifc.src6_for(target).unwrap_or(ANY6) };
        let mut m = alloc::vec![NEIGHBOR_SOLICIT, 0, 0, 0, 0, 0, 0, 0];
        m.extend_from_slice(target);
        if src != ANY6 { m.extend_from_slice(&[1, 1]); m.extend_from_slice(&mac); }
        let dst = solicited_node(target);
        let d = self.onlink(index, &dst);
        self.icmp6_send(&d, &src, &dst, m, 255);
    }

    fn ns_rx(&mut self, index: u32, src: &Ip6, dst: &Ip6, m: &[u8]) {
        let target: Ip6 = m[8..24].try_into().unwrap();
        if is_multicast(&target) { return; }
        let slla = nd_option(&m[24..], 1).filter(|o| o.len() >= 6).map(|o| <[u8; 6]>::try_from(&o[..6]).unwrap());
        let Some(ifc) = self.iface_mut(index) else { return };
        let mymac = ifc.mac;
        let Some(a) = ifc.v6.iter_mut().find(|a| a.ip == target) else { return };
        if *src == ANY6 {
            // Someone else's duplicate address detection.
            if matches!(a.dad, Dad::Tentative { .. }) {
                crate::serial_println!("[ipv6] {}: {} is in use by another host (DAD)", index, fmt_ip6(&target));
                a.dad = Dad::Failed;
                return;
            }
            if !is_multicast(dst) { return; }
            // Defend our address: advertise to all nodes.
            let m = na(target, mymac, false);
            let d = self.onlink(index, &ALL_NODES6);
            self.icmp6_send(&d, &target, &ALL_NODES6, m, 255);
            return;
        }
        if !a.usable() { return; }
        if let Some(mac) = slla { self.neigh_update(index, *src, mac, true, None); }
        let m = na(target, mymac, true);
        let d = Dest { ifindex: index, next_hop: *src, src: target, mtu: 1280, multi: false };
        self.icmp6_send(&d, &target, src, m, 255);
    }

    fn na_rx(&mut self, index: u32, m: &[u8]) {
        let target: Ip6 = m[8..24].try_into().unwrap();
        let flags = m[4];
        let router = flags & 0x80 != 0;
        if let Some(ifc) = self.iface_mut(index) {
            if let Some(a) = ifc.v6.iter_mut().find(|a| a.ip == target) {
                if matches!(a.dad, Dad::Tentative { .. }) {
                    crate::serial_println!("[ipv6] {} is in use by another host (DAD)", fmt_ip6(&target));
                    a.dad = Dad::Failed;
                }
                return;
            }
        }
        if let Some(mac) = nd_option(&m[24..], 2).filter(|o| o.len() >= 6) {
            self.neigh_update(index, target, mac[..6].try_into().unwrap(), false, Some(router));
        }
    }

    fn ra_rx(&mut self, index: u32, src: &Ip6, m: &[u8]) {
        let now = timer::ticks();
        let ticks = |s: u32| now + timer::ms_to_ticks(s as u64 * 1000);
        let cur_hop = m[4];
        let lifetime = be16(m, 6) as u32;
        let opts = &m[16..];
        let Some(ifc) = self.iface_mut(index) else { return };
        if ifc.is_loopback() { return; }
        if cur_hop != 0 { ifc.hop_limit6 = cur_hop; }
        ifc.rs_sent = RS_MAX; // answered: stop soliciting
        let first = !self.routes.iter().any(|r| r.ifindex == index && r.proto == RTPROT_RA);
        // Default route.
        self.routes.retain(|r| !(r.ifindex == index && r.plen == 0 && !r.is_v4() && r.gw == Some(*src) && r.proto == RTPROT_RA));
        if lifetime > 0 {
            let mut r = Route::new(ANY6, 0, Some(*src), index, 1024, RTPROT_RA, RT_SCOPE_UNIVERSE);
            r.expires = Some(ticks(lifetime));
            self.routes.push(r);
        }
        let mut i = 0;
        while i + 2 <= opts.len() {
            let (t, len) = (opts[i], opts[i + 1] as usize * 8);
            if len == 0 || i + len > opts.len() { break; }
            let o = &opts[i..i + len];
            match t {
                1 if len >= 8 => self.neigh_update(index, *src, o[2..8].try_into().unwrap(), true, Some(true)),
                3 if len == 32 => {
                    let plen = o[2];
                    let (onlink, auto) = (o[3] & 0x80 != 0, o[3] & 0x40 != 0);
                    let valid = be32(o, 4);
                    let pref = be32(o, 8);
                    let prefix: Ip6 = mask(&o[16..32].try_into().unwrap(), plen);
                    if is_link_local6(&prefix) || pref > valid { i += len; continue; }
                    if onlink {
                        self.routes.retain(|r| !(r.ifindex == index && r.dst == prefix && r.plen == plen && r.proto == RTPROT_RA));
                        if valid > 0 {
                            let mut r = Route::new(prefix, plen, None, index, 256, RTPROT_RA, RT_SCOPE_UNIVERSE);
                            if valid != u32::MAX { r.expires = Some(ticks(valid)); }
                            self.routes.push(r);
                        }
                    }
                    let autoconf = self.iface(index).is_some_and(|i| i.autoconf6);
                    if auto && plen == 64 && autoconf {
                        let mut a = prefix;
                        a[8..].copy_from_slice(&eui64(self.iface(index).unwrap().mac));
                        let life = |x: u32| (x != u32::MAX).then_some(x as u64);
                        if valid == 0 {
                            let _ = self.del_addr6(index, &a);
                        } else {
                            let new = !self.iface(index).unwrap().has_v6(&a);
                            let _ = self.add_addr6(index, a, 64, true, false, life(valid), life(pref));
                            if new { crate::serial_println!("[ipv6] {}: SLAAC address {}/64 from {}", index, fmt_ip6(&a), fmt_ip6(src)); }
                        }
                    }
                }
                5 if len == 8 => {
                    let mtu = be32(o, 4) as usize;
                    if let Some(ifc) = self.iface_mut(index) { if mtu >= 1280 && mtu <= ifc.mtu { ifc.mtu6 = mtu; } }
                }
                25 if len >= 24 => {
                    let life = be32(o, 4);
                    let Some(ifc) = self.iface_mut(index) else { break };
                    for a in o[8..].chunks_exact(16) {
                        let a: Ip6 = a.try_into().unwrap();
                        ifc.dns.retain(|d| *d != a);
                        if life > 0 { ifc.dns.push(a); }
                    }
                }
                _ => {}
            }
            i += len;
        }
        if first && lifetime > 0 { crate::serial_println!("[ipv6] {}: default router {}", index, fmt_ip6(src)); }
        self.changed();
    }

    fn router_solicit(&mut self, index: u32) {
        let Some(ifc) = self.iface(index) else { return };
        let Some(ll) = ifc.link_local6() else { return };
        let mac = ifc.mac;
        let mut m = alloc::vec![ROUTER_SOLICIT, 0, 0, 0, 0, 0, 0, 0, 1, 1];
        m.extend_from_slice(&mac);
        let d = self.onlink(index, &ALL_ROUTERS6);
        self.icmp6_send(&d, &ll, &ALL_ROUTERS6, m, 255);
    }

    /// Announce membership of `group` (MLDv2, so switches that snoop forward it to us).
    pub fn mld_report(&mut self, index: u32, group: Ip6) {
        let Some(ifc) = self.iface(index) else { return };
        if ifc.is_loopback() || !ifc.running() { return; }
        let src = ifc.link_local6().unwrap_or(ANY6);
        let mut m = alloc::vec![MLDV2_REPORT, 0, 0, 0, 0, 0, 0, 1, 4, 0, 0, 0];
        m.extend_from_slice(&group);
        let c = l4_checksum(&src, &MLDV2_ROUTERS6, PROTO_ICMPV6, &m);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        // Hop-by-hop header with Router Alert (MLD), then the report.
        let mut payload = alloc::vec![PROTO_ICMPV6, 0, 5, 2, 0, 0, 1, 0];
        payload.extend_from_slice(&m);
        let d = self.onlink(index, &MLDV2_ROUTERS6);
        let _ = self.ip6_send(&d, &src, &MLDV2_ROUTERS6, PROTO_HOPOPTS, &payload, 1, 0);
    }

    /// Duplicate address detection, router solicitation, lifetimes.
    pub fn ip6_timers(&mut self) -> bool {
        let now = timer::ticks();
        let mut did = false;
        let mut solicit = Vec::new();
        let mut rs = Vec::new();
        let mut expired = Vec::new();
        for ifc in self.ifaces.iter_mut() {
            if !ifc.running() || ifc.is_loopback() { continue; }
            for a in ifc.v6.iter_mut() {
                if let Dad::Tentative { until, sent } = a.dad {
                    if !sent { solicit.push((ifc.index, a.ip)); a.dad = Dad::Tentative { until, sent: true }; did = true; }
                    else if now >= until {
                        a.dad = Dad::Preferred;
                        did = true;
                        if is_link_local6(&a.ip) && ifc.rs_sent == 0 { ifc.rs_next = now; }
                    }
                }
                if a.valid_until.is_some_and(|t| now >= t) { expired.push((ifc.index, a.ip)); }
            }
            if ifc.rs_sent < RS_MAX && ifc.rs_next != 0 && now >= ifc.rs_next && ifc.link_local6().is_some() {
                ifc.rs_sent += 1;
                ifc.rs_next = now + timer::ms_to_ticks(RS_INTERVAL_MS);
                rs.push(ifc.index);
            }
        }
        for (i, ip) in solicit { self.ndp_solicit(i, &ip, Some(())); }
        for i in rs { self.router_solicit(i); did = true; }
        for (i, ip) in expired { let _ = self.del_addr6(i, &ip); did = true; }
        if did { self.changed(); }
        did
    }

    /// Any duplicate address detection or solicitation in progress (fast polling)?
    pub fn ip6_busy(&self) -> bool {
        self.ifaces.iter().any(|i| i.running() && (i.v6.iter().any(|a| matches!(a.dad, Dad::Tentative { .. })) || (i.rs_sent < RS_MAX && i.rs_next != 0)))
    }
}

/// A neighbour advertisement for `target` with our link-layer address.
fn na(target: Ip6, mac: [u8; 6], solicited: bool) -> Vec<u8> {
    let mut m = alloc::vec![NEIGHBOR_ADVERT, 0, 0, 0, if solicited { 0x60 } else { 0x20 }, 0, 0, 0];
    m.extend_from_slice(&target);
    m.extend_from_slice(&[2, 1]);
    m.extend_from_slice(&mac);
    m
}

/// The body of the first NDP option of type `t`.
fn nd_option(mut o: &[u8], t: u8) -> Option<&[u8]> {
    while o.len() >= 2 {
        let len = o[1] as usize * 8;
        if len == 0 || len > o.len() { return None; }
        if o[0] == t { return Some(&o[2..len]); }
        o = &o[len..];
    }
    None
}
