//! Raw IP sockets and packet (AF_PACKET) sockets.
//!
//! - Raw IPv4 sockets get a copy of every packet of their protocol addressed to us,
//!   IP header included (ICMP ones filtered by ICMP_FILTER); they send with a header
//!   the kernel writes, or their own with IP_HDRINCL (always for IPPROTO_RAW).
//! - Raw IPv6 sockets get the payload only (ICMPv6 ones filtered by ICMP6_FILTER); the
//!   kernel computes ICMPv6 checksums, and others' at IPV6_CHECKSUM.
//! - Packet sockets see every frame of their Ethernet type (or all, ETH_P_ALL) in and
//!   out of their interface (or all of them), with the link-layer header (SOCK_RAW) or
//!   without (SOCK_DGRAM); loopback frames carry an all-zero Ethernet header. They send
//!   whole frames (SOCK_RAW) or payloads the kernel puts a header on (SOCK_DGRAM).
use super::addr::*;
use super::iface::LO;
use super::neigh::PACKET_OUTGOING;
use super::socket::{Dgram, Kind, Ll, SockAddr, SOCK_DGRAM, SOCK_RAW};
use super::Net;
use crate::syscall::errno::*;
use alloc::vec::Vec;

impl Net {
    /// Copies of an IPv4 packet for raw sockets of its protocol. Returns whether any
    /// socket exists for it (so the protocol is not "unreachable").
    pub fn raw4_deliver(&mut self, index: u32, p: &[u8], proto: u8) -> bool {
        let src: Addr = mapped(p[12..16].try_into().unwrap());
        let dst: Addr = mapped(p[16..20].try_into().unwrap());
        let ihl = (p[0] & 0xf) as usize * 4;
        let icmp_type = p.get(ihl).copied().unwrap_or(0);
        let mut any = false;
        let ids: Vec<u32> = self.sockets.iter().filter(|(_, s)| {
            matches!(s.kind, Kind::Raw) && s.family == AF_INET && s.protocol as u8 == proto
                && (is_any(&s.local) || s.local == dst)
                && s.remote.is_none_or(|r| r.0 == src)
                && s.opts.bind_dev.is_none_or(|d| d == index)
        }).map(|(&id, s)| { any = true; (id, s) })
            .filter(|(_, s)| !(proto == PROTO_ICMP && icmp_type < 32 && s.opts.icmp_filter & (1 << icmp_type) != 0))
            .map(|(id, _)| id).collect();
        if !ids.is_empty() {
            let d = Dgram { data: p.to_vec(), from: SockAddr::Inet { addr: src, port: 0, scope: 0, v6: false }, ifindex: index, dst, ttl: p[8], tos: p[1], ll: None };
            self.deliver(&ids, d);
        }
        any
    }

    pub fn raw6_deliver(&mut self, index: u32, src: &Ip6, dst: &Ip6, proto: u8, body: &[u8], hop: u8, tclass: u8) -> bool {
        let icmp_type = body.first().copied().unwrap_or(0) as usize;
        let mut any = false;
        let ids: Vec<u32> = self.sockets.iter().filter(|(_, s)| {
            matches!(s.kind, Kind::Raw) && s.family == AF_INET6 && s.protocol as u8 == proto
                && (s.local == ANY6 || s.local == *dst)
                && s.remote.is_none_or(|r| r.0 == *src)
                && s.opts.bind_dev.is_none_or(|d| d == index)
        }).map(|(&id, s)| { any = true; (id, s) })
            .filter(|(_, s)| !(proto == PROTO_ICMPV6 && s.opts.icmp6_filter[icmp_type >> 5] & (1 << (icmp_type & 31)) != 0))
            .map(|(id, _)| id).collect();
        if !ids.is_empty() {
            let scope = if is_link_local6(src) { index } else { 0 };
            let d = Dgram { data: body.to_vec(), from: SockAddr::Inet { addr: *src, port: 0, scope, v6: true }, ifindex: index, dst: *dst, ttl: hop, tos: tclass, ll: None };
            self.deliver(&ids, d);
        }
        any
    }

    /// Show a frame (received, or `PACKET_OUTGOING`) to the packet sockets.
    pub fn packet_tap(&mut self, index: u32, f: &[u8], pkttype: u8) {
        if f.len() < 14 { return; }
        let ethertype = be16(f, 12);
        let hatype = self.iface(index).map(|i| i.hatype()).unwrap_or(1);
        let ids: Vec<(u32, u32)> = self.sockets.iter().filter_map(|(&id, s)| match &s.kind {
            Kind::Packet { ifindex, .. } if (*ifindex == 0 || *ifindex == index)
                && (s.protocol == ETH_P_ALL || s.protocol == ethertype)
                && s.protocol != 0
                && !(pkttype == PACKET_OUTGOING && (s.opts.ignore_outgoing || s.protocol != ETH_P_ALL)) => Some((id, s.ty)),
            _ => None,
        }).collect();
        if ids.is_empty() { return; }
        let (src_mac, dst_mac): ([u8; 6], [u8; 6]) = (f[6..12].try_into().unwrap(), f[..6].try_into().unwrap());
        let mac = if pkttype == PACKET_OUTGOING { dst_mac } else { src_mac };
        let _ = dst_mac;
        for (id, ty) in ids {
            let data = if ty == SOCK_RAW { f.to_vec() } else { f[14..].to_vec() };
            let ll = Ll { proto: ethertype, pkttype, hatype, mac, len: f.len() };
            let d = Dgram {
                data, from: SockAddr::Packet { proto: ethertype, ifindex: index, hatype, pkttype, mac },
                ifindex: index, dst: ANY6, ttl: 0, tos: 0, ll: Some(ll),
            };
            self.deliver(&[id], d);
        }
    }

    /// Send from a packet socket out of `index`.
    pub fn packet_send(&mut self, index: u32, ty: u32, proto: u16, to: Option<[u8; 6]>, data: &[u8]) -> Result<usize, i64> {
        let ifc = self.iface(index).ok_or(ENXIO)?;
        if !ifc.up() { return Err(ENETDOWN); }
        let mtu = ifc.mtu;
        if index == LO {
            // Loopback: an IP packet behind a (zero) Ethernet header.
            let payload = if ty == SOCK_RAW { if data.len() < 14 { return Err(EINVAL); } &data[14..] } else { data };
            if payload.len() > mtu { return Err(EMSGSIZE); }
            self.loopback.push_back(payload.to_vec());
            return Ok(data.len());
        }
        if ty == SOCK_DGRAM {
            if data.len() > mtu { return Err(EMSGSIZE); }
            let dst = to.ok_or(EDESTADDRREQ)?;
            self.send_frame(index, dst, proto, data);
        } else {
            if data.len() < 14 { return Err(EINVAL); }
            if data.len() > mtu + 14 { return Err(EMSGSIZE); }
            // The frame as given (its source MAC included).
            let Some(ifc) = self.iface_mut(index) else { return Err(ENXIO) };
            let Some(dev) = ifc.dev.as_mut() else { return Err(ENXIO) };
            let mut f = data.to_vec();
            while f.len() < 60 { f.push(0); }
            if dev.send(&f) { ifc.stats.tx_packets += 1; ifc.stats.tx_bytes += f.len() as u64; } else { return Err(ENOBUFS); }
            self.packet_tap(index, &f, PACKET_OUTGOING);
        }
        Ok(data.len())
    }
}
