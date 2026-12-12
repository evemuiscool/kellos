//! IPv4 (RFC 791) and ICMP (RFC 792): header checks, local / broadcast / multicast
//! delivery (no forwarding), fragmentation of datagrams larger than the interface MTU
//! (unless DF) and reassembly of fragments, echo replies, and ICMP errors both ways
//! (port/protocol unreachable sent; unreachable/time exceeded received and reported to
//! the sockets they concern).
use super::addr::*;
use super::frag;
use super::iface::LO;
use super::neigh::{PACKET_BROADCAST, PACKET_MULTICAST};
use super::route::Dest;
use super::Net;
use crate::syscall::errno::*;
use alloc::vec::Vec;

impl Net {
    /// Send a transport payload to `dst` along `d` (either family).
    pub fn ip_send(&mut self, d: &Dest, src: &Addr, dst: &Addr, proto: u8, payload: &[u8], ttl: u8, tos: u8, df: bool) -> Result<(), i64> {
        match (v4(src), v4(dst)) {
            (Some(s), Some(t)) => self.ip4_send(d, s, t, proto, payload, ttl, tos, df),
            (None, None) => self.ip6_send(d, src, dst, proto, payload, ttl, tos),
            (None, Some(t)) if is_any(src) => self.ip4_send(d, [0; 4], t, proto, payload, ttl, tos, df),
            _ => Err(EAFNOSUPPORT),
        }
    }

    pub fn ip4_send(&mut self, d: &Dest, src: Ip, dst: Ip, proto: u8, payload: &[u8], ttl: u8, tos: u8, df: bool) -> Result<(), i64> {
        if payload.len() + 20 > 65535 { return Err(EMSGSIZE); }
        self.ip_id = self.ip_id.wrapping_add(1);
        let total = 20 + payload.len();
        let mut p = Vec::with_capacity(total);
        p.extend_from_slice(&[0x45, tos]);
        p.extend_from_slice(&(total as u16).to_be_bytes());
        p.extend_from_slice(&self.ip_id.to_be_bytes());
        p.extend_from_slice(&[if df { 0x40 } else { 0 }, 0, ttl, proto, 0, 0]);
        p.extend_from_slice(&src);
        p.extend_from_slice(&dst);
        let c = checksum(&[&p[..20]]);
        p[10..12].copy_from_slice(&c.to_be_bytes());
        p.extend_from_slice(payload);
        self.stats.ip_out_requests += 1;
        self.ip4_output(d, p)
    }

    /// IP_HDRINCL: the caller wrote the header; we fill in the total length, the
    /// checksum, a zero ID and a zero source, like Linux.
    pub fn ip4_send_hdrincl(&mut self, d: &Dest, data: &[u8]) -> Result<(), i64> {
        if data.len() < 20 || data[0] >> 4 != 4 { return Err(EINVAL); }
        let ihl = (data[0] & 0xf) as usize * 4;
        if ihl < 20 || ihl > data.len() { return Err(EINVAL); }
        let mut p = data.to_vec();
        let total = p.len() as u16;
        p[2..4].copy_from_slice(&total.to_be_bytes());
        if p[4..6] == [0, 0] { self.ip_id = self.ip_id.wrapping_add(1); p[4..6].copy_from_slice(&self.ip_id.to_be_bytes()); }
        if p[12..16] == [0; 4] { if let Some(s) = v4(&d.src) { p[12..16].copy_from_slice(&s); } }
        p[10] = 0; p[11] = 0;
        let c = checksum(&[&p[..ihl]]);
        p[10..12].copy_from_slice(&c.to_be_bytes());
        self.ip4_output(d, p)
    }

    /// Fragment if needed, then out through the link.
    fn ip4_output(&mut self, d: &Dest, p: Vec<u8>) -> Result<(), i64> {
        let mtu = d.mtu.max(68);
        if p.len() <= mtu {
            self.link_output(d.ifindex, d.next_hop, d.multi, p);
            return Ok(());
        }
        if p[6] & 0x40 != 0 { return Err(EMSGSIZE); } // DF
        let ihl = (p[0] & 0xf) as usize * 4;
        let (hdr, body) = p.split_at(ihl);
        let step = (mtu - ihl) & !7;
        let base_off = (be16(&p, 6) & 0x1fff) as usize * 8;
        let base_mf = p[6] & 0x20 != 0;
        let mut off = 0;
        while off < body.len() {
            let n = step.min(body.len() - off);
            let last = off + n == body.len();
            let mut f = Vec::with_capacity(ihl + n);
            f.extend_from_slice(hdr);
            f.extend_from_slice(&body[off..off + n]);
            f[2..4].copy_from_slice(&((ihl + n) as u16).to_be_bytes());
            let fo = ((base_off + off) / 8) as u16 | if !last || base_mf { 0x2000 } else { 0 };
            f[6..8].copy_from_slice(&fo.to_be_bytes());
            f[10] = 0; f[11] = 0;
            let c = checksum(&[&f[..ihl]]);
            f[10..12].copy_from_slice(&c.to_be_bytes());
            self.stats.ip_frag_creates += 1;
            self.link_output(d.ifindex, d.next_hop, d.multi, f);
            off += n;
        }
        self.stats.ip_frag_oks += 1;
        Ok(())
    }

    pub fn ip4_rx(&mut self, index: u32, p: &[u8], pkttype: u8) {
        self.stats.ip_in_receives += 1;
        if p.len() < 20 || p[0] >> 4 != 4 { self.stats.ip_in_hdr_errors += 1; return; }
        let ihl = (p[0] & 0x0F) as usize * 4;
        let total = be16(p, 2) as usize;
        if total > p.len() || ihl < 20 || total < ihl || (index != LO && checksum(&[&p[..ihl]]) != 0) {
            self.stats.ip_in_hdr_errors += 1;
            return;
        }
        let p = &p[..total];
        let src: Ip = p[12..16].try_into().unwrap();
        let dst: Ip = p[16..20].try_into().unwrap();
        let proto = p[9];
        let Some(ifc) = self.iface(index) else { return };
        // Martians: 127/8 only on loopback.
        if index != LO && (src[0] == 127 || dst[0] == 127) { self.stats.ip_in_addr_errors += 1; return; }
        let bcast = ifc.is_bcast4(dst) || pkttype == PACKET_BROADCAST && dst == [255; 4];
        let mcast = is_multicast(&mapped(dst));
        let for_us = self.is_local(&mapped(dst)) || bcast || (mcast && ifc.joined4(dst))
            // The kernel DHCP client takes unicast replies before the address is set.
            || (ifc.dhcp.is_some() && proto == PROTO_UDP && total >= ihl + 4 && be16(p, ihl + 2) == super::dhcp::CLIENT_PORT);
        if !for_us { self.stats.ip_in_addr_errors += 1; return; }
        let ttl = p[8];
        let tos = p[1];
        // Fragments.
        let fo = be16(p, 6);
        let owned;
        let p = if fo & 0x3FFF != 0 {
            let key = frag::Key { src: mapped(src), dst: mapped(dst), proto, id: be16(p, 4) as u32 };
            let off = (fo & 0x1FFF) as usize * 8;
            let more = fo & 0x2000 != 0;
            self.stats.ip_reasm_reqds += 1;
            let Some((hdr, body)) = self.frags.add(key, off, more, &p[ihl..], (off == 0).then(|| &p[..ihl])) else { return };
            let mut whole = hdr;
            whole.extend_from_slice(&body);
            let len = whole.len() as u16;
            whole[2..4].copy_from_slice(&len.to_be_bytes());
            whole[6] = 0; whole[7] = 0;
            self.stats.ip_reasm_oks += 1;
            owned = whole;
            &owned[..]
        } else { p };
        let body = &p[ihl..];
        let raw_taken = self.raw4_deliver(index, p, proto);
        self.stats.ip_in_delivers += 1;
        let (s, t) = (mapped(src), mapped(dst));
        match proto {
            PROTO_ICMP => self.icmp4_rx(index, src, dst, body, bcast || mcast, p),
            PROTO_UDP => self.udp_rx(index, s, t, body, ttl, tos, bcast || mcast, p),
            PROTO_TCP if !bcast && !mcast => self.tcp_rx(index, s, t, body),
            _ if !raw_taken && !bcast && !mcast => self.icmp4_error(p, 3, 2, 0), // protocol unreachable
            _ => {}
        }
    }

    fn icmp4_rx(&mut self, index: u32, src: Ip, dst: Ip, m: &[u8], multi: bool, pkt: &[u8]) {
        self.stats.icmp_in += 1;
        if m.len() < 8 || checksum(&[m]) != 0 { self.stats.icmp_in_errors += 1; return; }
        match m[0] {
            8 if !multi => {
                // Echo request: answer it (not when sent to a broadcast address).
                let mut r = m.to_vec();
                r[0] = 0;
                r[2] = 0; r[3] = 0;
                let c = checksum(&[&r]);
                r[2..4].copy_from_slice(&c.to_be_bytes());
                if let Ok(d) = self.route(&mapped(src), None) {
                    let _ = self.ip4_send(&d, dst, src, PROTO_ICMP, &r, 64, pkt[1], false);
                    self.stats.icmp_out += 1;
                }
            }
            0 => {
                // Echo reply: to the ping socket whose port is the identifier.
                let id = be16(m, 4);
                let target: Vec<u32> = self.sockets.iter()
                    .filter(|(_, s)| matches!(s.kind, super::socket::Kind::Icmp) && s.local_port == id && s.accepts(&mapped(dst))
                        && s.remote.is_none_or(|r| r.0 == mapped(src)))
                    .map(|(&i, _)| i).take(1).collect();
                let d = super::socket::Dgram {
                    data: m.to_vec(), from: super::socket::SockAddr::Inet { addr: mapped(src), port: 0, scope: 0, v6: false },
                    ifindex: index, dst: mapped(dst), ttl: pkt[8], tos: pkt[1], ll: None,
                };
                self.deliver(&target, d);
            }
            3 | 11 | 12 | 4 => {
                let orig = &m[8..];
                if orig.len() < 28 { return; }
                let err = match (m[0], m[1]) {
                    (3, 0) | (3, 6) => ENETUNREACH,
                    (3, 2) => ENOPROTOOPT,
                    (3, 3) => ECONNREFUSED,
                    (3, 4) => EMSGSIZE,
                    (3, 9) | (3, 10) | (3, 13) => EACCES,
                    (3, _) => EHOSTUNREACH,
                    (12, _) => EPROTO,
                    _ => EHOSTUNREACH,
                };
                // Time exceeded and "fragmentation needed" are soft for everything.
                if m[0] == 3 && m[1] != 4 { self.sock_error(orig, err); }
            }
            _ => {}
        }
    }

    /// Send an ICMP error about `orig` (an IPv4 packet we received).
    pub fn icmp4_error(&mut self, orig: &[u8], ty: u8, code: u8, info: u32) {
        if orig.len() < 20 { return; }
        let src: Ip = orig[12..16].try_into().unwrap();
        let dst: Ip = orig[16..20].try_into().unwrap();
        // Never about ICMP errors, fragments past the first, or to broadcast/unspecified.
        if orig[9] == PROTO_ICMP && orig.len() > 20 && !matches!(orig[(orig[0] & 0xf) as usize * 4], 0 | 8) { return; }
        if be16(orig, 6) & 0x1FFF != 0 || src == [0; 4] || is_multicast(&mapped(src)) || src == [255; 4] { return; }
        if self.ifaces.iter().any(|i| i.is_bcast4(src)) { return; }
        let Ok(d) = self.route(&mapped(src), None) else { return };
        let from = if self.is_local(&mapped(dst)) { dst } else { v4(&d.src).unwrap_or([0; 4]) };
        let n = orig.len().min(576 - 28);
        let mut m = Vec::with_capacity(8 + n);
        m.extend_from_slice(&[ty, code, 0, 0]);
        m.extend_from_slice(&info.to_be_bytes());
        m.extend_from_slice(&orig[..n]);
        let c = checksum(&[&m]);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        self.stats.icmp_out += 1;
        let _ = self.ip4_send(&d, from, src, PROTO_ICMP, &m, 64, 0xc0, false);
    }

    /// Packets the stack sent to itself, delivered as if received on `lo`.
    pub fn loopback_rx(&mut self, p: Vec<u8>) {
        if let Some(lo) = self.iface_mut(LO) {
            lo.stats.rx_packets += 1;
            lo.stats.rx_bytes += p.len() as u64;
        }
        match p.first().map(|b| b >> 4) {
            Some(4) => self.ip4_rx(LO, &p, super::neigh::PACKET_HOST),
            Some(6) => self.ip6_rx(LO, &p, super::neigh::PACKET_HOST),
            _ => {}
        }
    }
}

pub fn is_mcast_pkt(t: u8) -> bool { t == PACKET_MULTICAST || t == PACKET_BROADCAST }
