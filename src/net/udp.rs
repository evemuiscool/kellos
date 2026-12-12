//! UDP (RFC 768) receive side; sending is in socket.rs. Unicast datagrams go to the
//! best-matching socket (connected over bound over wildcard); broadcast and multicast
//! ones to every socket on the port. A unicast datagram nobody wants is answered with
//! ICMP port unreachable.
use super::addr::*;
use super::socket::{Dgram, Kind, SockAddr};
use super::Net;
use alloc::vec::Vec;

impl Net {
    pub fn udp_rx(&mut self, index: u32, src: Addr, dst: Addr, u: &[u8], ttl: u8, tos: u8, multi: bool, pkt: &[u8]) {
        self.stats.udp_in += 1;
        if u.len() < 8 { self.stats.udp_in_errors += 1; return; }
        let (sport, dport, len) = (be16(u, 0), be16(u, 2), be16(u, 4) as usize);
        if len < 8 || len > u.len() { self.stats.udp_in_errors += 1; return; }
        let csum = be16(u, 6);
        let v6 = !is_v4(&src);
        if (csum != 0 || v6) && l4_checksum(&src, &dst, PROTO_UDP, &u[..len]) != 0 { self.stats.udp_in_errors += 1; return; }
        let data = &u[8..len];
        // The kernel's DHCP client.
        if !v6 && dport == super::dhcp::CLIENT_PORT && sport == super::dhcp::SERVER_PORT
            && self.iface(index).is_some_and(|i| i.dhcp.is_some())
        {
            super::dhcp::Dhcp::input(self, index, data);
            return;
        }
        let matches = |s: &super::socket::Socket| -> Option<u8> {
            if !matches!(s.kind, Kind::Udp) || s.local_port != dport || s.shut_rd { return None; }
            let bound_dev_ok = s.opts.bind_dev.is_none_or(|d| d == index || index == super::iface::LO);
            if !bound_dev_ok { return None; }
            let local_ok = if multi {
                // Broadcast/multicast: wildcard sockets and ones bound to that address.
                (if is_v4(&dst) { s.covers_v4_pub() } else { s.family == super::addr::AF_INET6 }) && (is_any(&s.local) || s.local == dst)
            } else { s.accepts(&dst) };
            if !local_ok { return None; }
            match s.remote {
                Some((ra, rp)) if ra != src || rp != sport => None,
                Some(_) => Some(3),
                None => Some(if is_any(&s.local) { 1 } else { 2 }),
            }
        };
        let mut cands: Vec<(u8, u32)> = self.sockets.iter().filter_map(|(&id, s)| matches(s).map(|score| (score, id))).collect();
        if cands.is_empty() {
            self.stats.udp_no_ports += 1;
            if !multi {
                if v6 { self.icmp6_error(pkt, 1, 4, 0); } else { self.icmp4_error(pkt, 3, 3, 0); }
            }
            return;
        }
        let ids: Vec<u32> = if multi {
            cands.iter().map(|c| c.1).collect()
        } else {
            cands.sort_by(|a, b| b.0.cmp(&a.0));
            alloc::vec![cands[0].1]
        };
        let scope = if is_link_local6(&src) { index } else { 0 };
        let d = Dgram { data: data.to_vec(), from: SockAddr::Inet { addr: src, port: sport, scope, v6 }, ifindex: index, dst, ttl, tos, ll: None };
        if self.deliver(&ids, d) == 0 { self.stats.udp_rcvbuf_errors += 1; }
    }
}

impl super::socket::Socket {
    pub fn covers_v4_pub(&self) -> bool {
        self.family == super::addr::AF_INET || (self.family == super::addr::AF_INET6 && !self.opts.v6only && (self.local == ANY6 || is_v4(&self.local)))
    }
}
