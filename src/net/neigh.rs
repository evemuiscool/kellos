//! Link layer: Ethernet frames in and out, and the neighbour cache that maps next hops
//! to MAC addresses for both families (ARP for IPv4, neighbour discovery for IPv6; the
//! NDP messages themselves are in ipv6.rs).
//!
//! A packet for a next hop with no MAC yet waits in its entry (at most 16) while we ask,
//! once a second, three times; then the entry fails, the packets are dropped and local
//! sockets waiting on them hear "host unreachable".
use super::addr::*;
use super::iface::LO;
use super::Net;
use crate::task::timer;
use alloc::vec::Vec;

pub const PACKET_HOST: u8 = 0;
pub const PACKET_BROADCAST: u8 = 1;
pub const PACKET_MULTICAST: u8 = 2;
pub const PACKET_OTHERHOST: u8 = 3;
pub const PACKET_OUTGOING: u8 = 4;

/// Linux NUD_* states, for /proc/net/arp, netlink and `ip neigh`.
pub const NUD_INCOMPLETE: u16 = 0x01;
pub const NUD_REACHABLE: u16 = 0x02;
pub const NUD_STALE: u16 = 0x04;
pub const NUD_FAILED: u16 = 0x20;
pub const NUD_NOARP: u16 = 0x40;
pub const NUD_PERMANENT: u16 = 0x80;

const QUEUE_MAX: usize = 16;
const PROBES: u8 = 3;
/// Confirmed entries are trusted this long, then kept as stale (still used, re-learned
/// from any packet) until `GC_MS` without news.
const REACHABLE_MS: u64 = 30_000;
const GC_MS: u64 = 600_000;

pub struct Neigh {
    pub mac: Option<[u8; 6]>,
    /// IP packets waiting for the address.
    pub queue: Vec<Vec<u8>>,
    pub probes: u8,
    pub last_probe: u64,
    pub updated: u64,
    pub permanent: bool,
    pub router: bool,
}

impl Neigh {
    pub fn state(&self) -> u16 {
        if self.permanent { return NUD_PERMANENT; }
        match self.mac {
            None => NUD_INCOMPLETE,
            Some(_) if timer::ticks() < self.updated + timer::ms_to_ticks(REACHABLE_MS) => NUD_REACHABLE,
            Some(_) => NUD_STALE,
        }
    }
}

impl Net {
    // ---------------- frames ----------------

    /// Send an Ethernet frame out of `index` (loopback frames are not sent this way).
    pub fn send_frame(&mut self, index: u32, dst: [u8; 6], ethertype: u16, payload: &[u8]) {
        let Some(ifc) = self.iface_mut(index) else { return };
        if !ifc.running() || ifc.dev.is_none() { ifc.stats.tx_dropped += 1; return; }
        let mut f = Vec::with_capacity(14 + payload.len().max(46));
        f.extend_from_slice(&dst);
        f.extend_from_slice(&ifc.mac);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.extend_from_slice(payload);
        while f.len() < 60 { f.push(0); } // minimum Ethernet frame
        if ifc.dev.as_mut().unwrap().send(&f) {
            ifc.stats.tx_packets += 1;
            ifc.stats.tx_bytes += f.len() as u64;
        } else {
            ifc.stats.tx_dropped += 1;
        }
        self.packet_tap(index, &f, PACKET_OUTGOING);
    }

    /// A frame received on `index`.
    pub fn rx_frame(&mut self, index: u32, f: &[u8]) {
        let Some(ifc) = self.iface_mut(index) else { return };
        ifc.stats.rx_packets += 1;
        ifc.stats.rx_bytes += f.len() as u64;
        if f.len() < 14 { ifc.stats.rx_errors += 1; return; }
        let dst: [u8; 6] = f[..6].try_into().unwrap();
        let pkttype = if dst == ifc.mac { PACKET_HOST } else if dst == [0xff; 6] { PACKET_BROADCAST }
            else if dst[0] & 1 != 0 { PACKET_MULTICAST } else { PACKET_OTHERHOST };
        if pkttype == PACKET_MULTICAST { ifc.stats.rx_multicast += 1; }
        let up = ifc.up();
        self.packet_tap(index, f, pkttype);
        if !up || pkttype == PACKET_OTHERHOST { return; }
        let payload = &f[14..];
        match be16(f, 12) {
            ETH_P_ARP => self.arp_rx(index, payload),
            ETH_P_IP => self.ip4_rx(index, payload, pkttype),
            ETH_P_IPV6 => self.ip6_rx(index, payload, pkttype),
            _ => {}
        }
    }

    /// Hand an IP packet to the link: loopback, broadcast/multicast, or a resolved (or
    /// to-be-resolved) neighbour.
    pub fn link_output(&mut self, index: u32, next_hop: Addr, multi: bool, pkt: Vec<u8>) {
        let v6 = pkt.first().is_some_and(|b| b >> 4 == 6);
        let ethertype = if v6 { ETH_P_IPV6 } else { ETH_P_IP };
        if index == LO {
            if let Some(lo) = self.iface_mut(LO) {
                lo.stats.tx_packets += 1;
                lo.stats.tx_bytes += pkt.len() as u64;
            }
            // Packet sockets see loopback traffic with an all-zero Ethernet header.
            if self.sockets.values().any(|s| s.is_packet()) {
                let mut f = alloc::vec![0u8; 14];
                f[12..14].copy_from_slice(&ethertype.to_be_bytes());
                f.extend_from_slice(&pkt);
                self.packet_tap(LO, &f, PACKET_OUTGOING);
            }
            self.loopback.push_back(pkt);
            return;
        }
        if multi {
            let mac = match v4(&next_hop) {
                Some(ip) if !is_multicast(&next_hop) => { let _ = ip; [0xff; 6] }
                _ => multicast_mac(&next_hop),
            };
            return self.send_frame(index, mac, ethertype, &pkt);
        }
        let now = timer::ticks();
        let key = (index, next_hop);
        if let Some(n) = self.neigh.get(&key) {
            if let Some(mac) = n.mac { return self.send_frame(index, mac, ethertype, &pkt); }
        }
        let n = self.neigh.entry(key).or_insert_with(|| Neigh { mac: None, queue: Vec::new(), probes: 0, last_probe: 0, updated: now, permanent: false, router: false });
        if n.queue.len() < QUEUE_MAX { n.queue.push(pkt); }
        if n.probes == 0 { self.solicit(index, next_hop); }
    }

    /// Ask for `ip`'s MAC (ARP request or neighbour solicitation).
    fn solicit(&mut self, index: u32, ip: Addr) {
        let now = timer::ticks();
        if let Some(n) = self.neigh.get_mut(&(index, ip)) {
            n.probes += 1;
            n.last_probe = now;
        }
        match v4(&ip) {
            Some(ip4) => self.arp_request(index, ip4),
            None => self.ndp_solicit(index, &ip, None),
        }
    }

    /// Learn (or confirm) a neighbour's MAC and release packets waiting for it.
    /// `create`: make an entry if there is none (an ARP request to us, a solicitation
    /// with a source link-layer address, an unsolicited advertisement to a known one...).
    pub fn neigh_update(&mut self, index: u32, ip: Addr, mac: [u8; 6], create: bool, router: Option<bool>) {
        if mac == [0; 6] || mac[0] & 1 != 0 { return; }
        let now = timer::ticks();
        let key = (index, ip);
        let waiting = match self.neigh.get_mut(&key) {
            Some(n) => {
                if n.permanent { return; }
                n.mac = Some(mac);
                n.updated = now;
                n.probes = 0;
                if let Some(r) = router { n.router = r; }
                core::mem::take(&mut n.queue)
            }
            None if create => {
                self.neigh.insert(key, Neigh { mac: Some(mac), queue: Vec::new(), probes: 0, last_probe: 0, updated: now, permanent: false, router: router.unwrap_or(false) });
                Vec::new()
            }
            None => return,
        };
        let ethertype = if is_v4(&ip) { ETH_P_IP } else { ETH_P_IPV6 };
        for p in waiting { self.send_frame(index, mac, ethertype, &p); }
    }

    /// Retry unanswered requests; fail them after three; forget old entries.
    pub fn neigh_timers(&mut self) -> bool {
        let now = timer::ticks();
        let sec = timer::ms_to_ticks(1000);
        let mut retry = Vec::new();
        let mut failed = Vec::new();
        for (k, n) in self.neigh.iter() {
            if n.mac.is_some() || n.permanent { continue; }
            if now < n.last_probe + sec { continue; }
            if n.probes >= PROBES { failed.push(*k); } else { retry.push(*k); }
        }
        let did = !retry.is_empty() || !failed.is_empty();
        for k in retry { self.solicit(k.0, k.1); }
        for k in failed {
            if let Some(n) = self.neigh.remove(&k) {
                for p in n.queue { self.local_unreachable(&p); }
            }
        }
        let gc = timer::ms_to_ticks(GC_MS);
        self.neigh.retain(|_, n| n.permanent || n.mac.is_none() || now < n.updated + gc);
        did
    }

    // ---------------- ARP ----------------

    fn arp_request(&mut self, index: u32, ip: Ip) {
        let Some(ifc) = self.iface(index) else { return };
        let src = ifc.src4_for(Some(ip)).unwrap_or([0; 4]); // 0.0.0.0 without an address: a probe
        let mac = ifc.mac;
        let mut p = Vec::with_capacity(28);
        p.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]); // Ethernet/IPv4, request
        p.extend_from_slice(&mac);
        p.extend_from_slice(&src);
        p.extend_from_slice(&[0; 6]);
        p.extend_from_slice(&ip);
        self.send_frame(index, [0xFF; 6], ETH_P_ARP, &p);
    }

    fn arp_rx(&mut self, index: u32, p: &[u8]) {
        if p.len() < 28 || be16(p, 0) != 1 || be16(p, 2) != ETH_P_IP || p[4] != 6 || p[5] != 4 { return; }
        let op = be16(p, 6);
        let smac: [u8; 6] = p[8..14].try_into().unwrap();
        let sip: Ip = p[14..18].try_into().unwrap();
        let tip: Ip = p[24..28].try_into().unwrap();
        let Some(ifc) = self.iface(index) else { return };
        if ifc.flags & super::iface::IFF_NOARP != 0 { return; }
        let mine = ifc.has_v4(tip);
        let mymac = ifc.mac;
        if sip != [0; 4] { self.neigh_update(index, mapped(sip), smac, mine, None); }
        if op == 1 && mine {
            let mut r = Vec::with_capacity(28);
            r.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]); // reply
            r.extend_from_slice(&mymac);
            r.extend_from_slice(&tip);
            r.extend_from_slice(&smac);
            r.extend_from_slice(&sip);
            self.send_frame(index, smac, ETH_P_ARP, &r);
        }
    }

    /// A static entry (`arp -s`, `ip neigh add ... permanent`).
    pub fn neigh_set_static(&mut self, index: u32, ip: Addr, mac: [u8; 6]) {
        let now = timer::ticks();
        let waiting = self.neigh.remove(&(index, ip)).map(|n| n.queue).unwrap_or_default();
        self.neigh.insert((index, ip), Neigh { mac: Some(mac), queue: Vec::new(), probes: 0, last_probe: 0, updated: now, permanent: true, router: false });
        let ethertype = if is_v4(&ip) { ETH_P_IP } else { ETH_P_IPV6 };
        for p in waiting { self.send_frame(index, mac, ethertype, &p); }
    }
}

impl Net {
    /// Resolve `ip` ahead of need (e.g. the gateway once DHCP names it).
    pub fn neigh_probe(&mut self, index: u32, ip: Addr) {
        if self.neigh.contains_key(&(index, ip)) { return; }
        let now = timer::ticks();
        self.neigh.insert((index, ip), Neigh { mac: None, queue: Vec::new(), probes: 0, last_probe: 0, updated: now, permanent: false, router: false });
        self.solicit(index, ip);
    }
}
