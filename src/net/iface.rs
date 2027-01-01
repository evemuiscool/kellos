//! Network interfaces: `lo` (index 1) and one `ethN` per network card, each with its
//! flags, MTU, IPv4 and IPv6 addresses, counters, and (Ethernet only) a DHCP client and
//! IPv6 router solicitation state.
//!
//! Adding an address adds its connected route ("proto kernel"), like Linux. Taking an
//! interface down deletes the routes through it and its automatic IPv6 addresses;
//! bringing it up again restores the connected routes and starts IPv6 (link-local
//! address, duplicate address detection, router solicitation) and DHCP again.
use super::addr::*;
use super::route::{Route, RTPROT_KERNEL, RT_SCOPE_HOST, RT_SCOPE_LINK, RT_SCOPE_UNIVERSE};
use super::{dhcp, Net, NetDevice};
use crate::syscall::errno::*;
use crate::task::timer;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

pub const IFF_UP: u32 = 0x1;
pub const IFF_BROADCAST: u32 = 0x2;
pub const IFF_LOOPBACK: u32 = 0x8;
pub const IFF_RUNNING: u32 = 0x40;
pub const IFF_NOARP: u32 = 0x80;
pub const IFF_PROMISC: u32 = 0x100;
pub const IFF_ALLMULTI: u32 = 0x200;
pub const IFF_MULTICAST: u32 = 0x1000;
pub const IFF_LOWER_UP: u32 = 0x10000;

pub const ARPHRD_ETHER: u16 = 1;
pub const ARPHRD_LOOPBACK: u16 = 772;

pub const LO: u32 = 1;

#[derive(Clone, Debug)]
pub struct V4Addr {
    pub ip: Ip,
    pub plen: u8,
    pub bcast: Ip,
    /// From the kernel's DHCP client (removed when the lease goes).
    pub dynamic: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dad {
    /// Duplicate address detection running: usable once the tick passes.
    Tentative { until: u64, sent: bool },
    Preferred,
    /// Someone else has it.
    Failed,
}

#[derive(Clone, Debug)]
pub struct V6Addr {
    pub ip: Ip6,
    pub plen: u8,
    pub dad: Dad,
    /// Stateless autoconfiguration (from a router advertisement) or the link-local one:
    /// dropped when the interface goes down.
    pub auto: bool,
    /// Lifetimes (ticks), from the router advertisement; None = forever.
    pub valid_until: Option<u64>,
    pub pref_until: Option<u64>,
}

impl V6Addr {
    pub fn usable(&self) -> bool { self.dad == Dad::Preferred }
    pub fn deprecated(&self) -> bool { self.pref_until.is_some_and(|t| timer::ticks() >= t) }
    pub fn scope(&self) -> u8 { scope6(&self.ip) }
}

/// RT_SCOPE of an IPv6 address.
pub fn scope6(a: &Ip6) -> u8 {
    if *a == LOOPBACK6 { RT_SCOPE_HOST } else if is_link_local6(a) { RT_SCOPE_LINK } else { RT_SCOPE_UNIVERSE }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct IfStats {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub rx_multicast: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
}

pub struct Iface {
    pub index: u32,
    pub name: String,
    /// The card; None for loopback.
    pub dev: Option<Box<dyn NetDevice>>,
    pub mac: [u8; 6],
    pub mtu: usize,
    pub flags: u32,
    /// Carrier (link up).
    pub link: bool,
    pub v4: Vec<V4Addr>,
    pub v6: Vec<V6Addr>,
    /// The kernel's DHCP client; None when the interface is configured by hand (or by a
    /// user-space DHCP client) or is loopback.
    pub dhcp: Option<dhcp::Dhcp>,
    /// DNS servers learned on this interface (DHCP option 6, RA RDNSS option).
    pub dns: Vec<Addr>,
    pub stats: IfStats,
    pub txqlen: u32,
    /// IPv6 hop limit and MTU from router advertisements.
    pub hop_limit6: u8,
    pub mtu6: usize,
    /// Router solicitations sent, and when the next one is due (tick).
    pub rs_sent: u8,
    pub rs_next: u64,
    /// IPv6 multicast groups joined by sockets (with counts).
    pub groups6: Vec<(Ip6, u32)>,
    pub groups4: Vec<(Ip, u32)>,
    /// Packet sockets asking for promiscuous mode.
    pub promisc_refs: u32,
    /// Allow kernel autoconfiguration of IPv6 (SLAAC) on this interface.
    pub autoconf6: bool,
}

impl Iface {
    pub fn new(index: u32, name: String, dev: Option<Box<dyn NetDevice>>) -> Iface {
        let lo = dev.is_none();
        let mac = dev.as_ref().map(|d| d.mac()).unwrap_or([0; 6]);
        let link = dev.as_ref().map(|d| d.link_up()).unwrap_or(true);
        Iface {
            index, name, dev, mac,
            mtu: if lo { 65536 } else { 1500 },
            flags: if lo { IFF_LOOPBACK } else { IFF_BROADCAST | IFF_MULTICAST },
            link, v4: Vec::new(), v6: Vec::new(),
            dhcp: None, dns: Vec::new(), stats: IfStats::default(), txqlen: if lo { 1000 } else { 1000 },
            hop_limit6: 64, mtu6: if lo { 65536 } else { 1500 }, rs_sent: 0, rs_next: 0,
            groups6: Vec::new(), groups4: Vec::new(), promisc_refs: 0, autoconf6: true,
        }
    }

    pub fn is_loopback(&self) -> bool { self.dev.is_none() }
    pub fn up(&self) -> bool { self.flags & IFF_UP != 0 }
    /// Up with carrier: packets can go out.
    pub fn running(&self) -> bool { self.up() && self.link }
    /// The flags as SIOCGIFFLAGS / RTM_NEWLINK report them.
    pub fn report_flags(&self) -> u32 {
        let mut f = self.flags;
        if self.running() { f |= IFF_RUNNING | IFF_LOWER_UP; }
        if self.promisc_refs > 0 { f |= IFF_PROMISC; }
        f
    }
    pub fn hatype(&self) -> u16 { if self.is_loopback() { ARPHRD_LOOPBACK } else { ARPHRD_ETHER } }
    pub fn link_local6(&self) -> Option<Ip6> { self.v6.iter().find(|a| is_link_local6(&a.ip) && a.usable()).map(|a| a.ip) }
    pub fn has_v4(&self, ip: Ip) -> bool { self.v4.iter().any(|a| a.ip == ip) }
    pub fn has_v6(&self, ip: &Ip6) -> bool { self.v6.iter().any(|a| a.ip == *ip && a.dad != Dad::Failed) }
    /// Is `ip` a broadcast address on this interface?
    pub fn is_bcast4(&self, ip: Ip) -> bool { ip == [255; 4] || self.v4.iter().any(|a| a.bcast == ip && a.plen < 31) }
    /// The address we would use as the source towards on-link `dst` (the first one in
    /// its subnet, else the first one).
    pub fn src4_for(&self, dst: Option<Ip>) -> Option<Ip> {
        if let Some(d) = dst {
            if let Some(a) = self.v4.iter().find(|a| prefix_eq(&mapped(a.ip), &mapped(d), 96 + a.plen)) { return Some(a.ip); }
        }
        self.v4.first().map(|a| a.ip)
    }
    /// IPv6 source for `dst` (RFC 6724, the rules that matter here: same scope, not
    /// deprecated, longest matching prefix).
    pub fn src6_for(&self, dst: &Ip6) -> Option<Ip6> {
        let want = if is_multicast(dst) { if dst[1] & 0x0f <= 2 { RT_SCOPE_LINK } else { RT_SCOPE_UNIVERSE } } else { scope6(dst) };
        let mut best: Option<(&V6Addr, (bool, bool, usize))> = None;
        for a in self.v6.iter().filter(|a| a.usable()) {
            let key = (a.scope() == want, !a.deprecated(), (0..=128u8).rev().find(|&l| prefix_eq(&a.ip, dst, l)).unwrap_or(0) as usize);
            if best.as_ref().map_or(true, |b| key > b.1) { best = Some((a, key)); }
        }
        best.map(|b| b.0.ip)
    }
    pub fn joined6(&self, g: &Ip6) -> bool {
        *g == ALL_NODES6 || self.groups6.iter().any(|x| x.0 == *g)
            || self.v6.iter().any(|a| solicited_node(&a.ip) == *g)
    }
    pub fn joined4(&self, g: Ip) -> bool { g == [224, 0, 0, 1] || self.groups4.iter().any(|x| x.0 == g) }
}

/// The index for a new interface, in whatever namespace: it can keep it when it moves.
/// Indexes aren't reused, so a socket still holding a closed TAP's index can't end up on
/// another interface.
pub fn next_index() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(LO + 1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A random locally administered unicast address.
pub fn random_mac() -> [u8; 6] {
    let r = crate::random::u64().to_le_bytes();
    [(r[0] & 0xfe) | 0x02, r[1], r[2], r[3], r[4], r[5]]
}

/// Linux's dev_valid_name.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 15 && s != "." && s != ".."
        && !s.bytes().any(|b| b == b'/' || b == b':' || b.is_ascii_whitespace())
}

impl Net {
    pub fn iface(&self, index: u32) -> Option<&Iface> { self.ifaces.iter().find(|i| i.index == index) }
    pub fn iface_mut(&mut self, index: u32) -> Option<&mut Iface> { self.ifaces.iter_mut().find(|i| i.index == index) }
    pub fn iface_by_name(&self, name: &str) -> Option<&Iface> { self.ifaces.iter().find(|i| i.name == name) }
    /// The first interface with an IPv4 address (not loopback), else eth0, if any.
    pub fn primary(&self) -> Option<&Iface> {
        let mut cards = self.ifaces.iter().filter(|i| !i.is_loopback());
        cards.clone().find(|i| !i.v4.is_empty()).or_else(|| cards.next())
    }
    /// Which interface owns local address `a` (any interface: the weak host model). `lo`
    /// has its addresses only while it is up.
    pub fn local_iface(&self, a: &Addr) -> Option<u32> {
        match v4(a) {
            Some(ip) => {
                if ip[0] == 127 { return self.lo_up().then_some(LO); }
                self.ifaces.iter().find(|i| i.has_v4(ip)).map(|i| i.index)
            }
            None => {
                if *a == LOOPBACK6 { return self.lo_up().then_some(LO); }
                self.ifaces.iter().find(|i| i.v6.iter().any(|x| x.ip == *a && x.dad != Dad::Failed)).map(|i| i.index)
            }
        }
    }
    pub fn lo_up(&self) -> bool { self.iface(LO).is_some_and(|i| i.up()) }
    pub fn is_local(&self, a: &Addr) -> bool { self.local_iface(a).is_some() }
    /// Is `ip` a broadcast address (of any interface)? Our own addresses never are, even
    /// if one was also set as a broadcast address (SIOCSIFBRDADDR).
    pub fn is_bcast4(&self, ip: Ip) -> bool {
        ip == [255; 4] || !self.is_local(&mapped(ip)) && self.ifaces.iter().any(|i| i.is_bcast4(ip))
    }

    // ---------------- IPv4 addresses ----------------

    pub fn add_addr4(&mut self, index: u32, ip: Ip, plen: u8, bcast: Option<Ip>, dynamic: bool) -> Result<(), i64> {
        if plen > 32 { return Err(EINVAL); }
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        let bcast = bcast.unwrap_or_else(|| {
            let m = v4_mask(plen);
            if plen >= 31 { [0; 4] } else { [ip[0] | !m[0], ip[1] | !m[1], ip[2] | !m[2], ip[3] | !m[3]] }
        });
        if let Some(a) = ifc.v4.iter_mut().find(|a| a.ip == ip) {
            let old = a.plen;
            a.plen = plen;
            a.bcast = bcast;
            a.dynamic = dynamic;
            if old != plen { self.del_connected4(index, ip, old); self.add_connected4(index, ip, plen); }
        } else {
            ifc.v4.push(V4Addr { ip, plen, bcast, dynamic });
            self.add_connected4(index, ip, plen);
        }
        self.changed();
        Ok(())
    }

    pub fn del_addr4(&mut self, index: u32, ip: Ip) -> Result<(), i64> {
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        let pos = ifc.v4.iter().position(|a| a.ip == ip).ok_or(EADDRNOTAVAIL)?;
        let a = ifc.v4.remove(pos);
        self.del_connected4(index, a.ip, a.plen);
        // Routes whose preferred source was this address go with it.
        self.routes.retain(|r| r.prefsrc != Some(mapped(ip)));
        self.changed();
        Ok(())
    }

    fn add_connected4(&mut self, index: u32, ip: Ip, plen: u8) {
        if index == LO || plen >= 32 || !self.iface(index).is_some_and(|i| i.up()) { return; }
        let dst = mask(&mapped(ip), 96 + plen);
        if self.routes.iter().any(|r| r.dst == dst && r.plen == 96 + plen && r.ifindex == index && r.proto == RTPROT_KERNEL) { return; }
        self.routes.push(Route::new(dst, 96 + plen, None, index, 0, RTPROT_KERNEL, RT_SCOPE_LINK).with_src(mapped(ip)));
    }

    fn del_connected4(&mut self, index: u32, ip: Ip, plen: u8) {
        let dst = mask(&mapped(ip), 96 + plen);
        // Keep it if another address on the interface is in the same subnet.
        if self.iface(index).is_some_and(|i| i.v4.iter().any(|a| a.plen == plen && mask(&mapped(a.ip), 96 + plen) == dst)) { return; }
        self.routes.retain(|r| !(r.dst == dst && r.plen == 96 + plen && r.ifindex == index && r.proto == RTPROT_KERNEL));
    }

    // ---------------- IPv6 addresses ----------------

    /// Add an IPv6 address; it is tentative until duplicate address detection passes
    /// (at once with `nodad`, and always on loopback).
    pub fn add_addr6(&mut self, index: u32, ip: Ip6, plen: u8, auto: bool, nodad: bool, valid: Option<u64>, pref: Option<u64>) -> Result<(), i64> {
        if plen > 128 { return Err(EINVAL); }
        let now = timer::ticks();
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        let dad = if nodad || ifc.is_loopback() { Dad::Preferred } else { Dad::Tentative { until: now + timer::ms_to_ticks(1000), sent: false } };
        let valid_until = valid.map(|s| now + timer::ms_to_ticks(s.saturating_mul(1000)));
        let pref_until = pref.map(|s| now + timer::ms_to_ticks(s.saturating_mul(1000)));
        if let Some(a) = ifc.v6.iter_mut().find(|a| a.ip == ip) {
            a.valid_until = valid_until;
            a.pref_until = pref_until;
            a.plen = plen;
            return Ok(());
        }
        ifc.v6.push(V6Addr { ip, plen, dad, auto, valid_until, pref_until });
        if index != LO && plen < 128 && !is_link_local6(&ip) {
            let dst = mask(&ip, plen);
            if !self.routes.iter().any(|r| r.dst == dst && r.plen == plen && r.ifindex == index) {
                self.routes.push(Route::new(dst, plen, None, index, 256, RTPROT_KERNEL, RT_SCOPE_UNIVERSE));
            }
        }
        if index != LO { self.mld_report(index, solicited_node(&ip)); }
        self.changed();
        Ok(())
    }

    pub fn del_addr6(&mut self, index: u32, ip: &Ip6) -> Result<(), i64> {
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        let pos = ifc.v6.iter().position(|a| a.ip == *ip).ok_or(EADDRNOTAVAIL)?;
        let a = ifc.v6.remove(pos);
        if a.plen < 128 && !is_link_local6(&a.ip) {
            let dst = mask(&a.ip, a.plen);
            let still = self.iface(index).is_some_and(|i| i.v6.iter().any(|x| x.plen == a.plen && mask(&x.ip, a.plen) == dst));
            if !still { self.routes.retain(|r| !(r.dst == dst && r.plen == a.plen && r.ifindex == index && r.proto == RTPROT_KERNEL)); }
        }
        self.changed();
        Ok(())
    }

    // ---------------- up / down ----------------

    pub fn set_up(&mut self, index: u32, up: bool) -> Result<(), i64> {
        // A fuzzed program must not cut the VM off from syzkaller.
        #[cfg(kellos_kcov)]
        if !up && self.initial && index != LO && self.primary().is_some_and(|i| i.index == index) { return Err(EPERM); }
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        if ifc.up() == up { return Ok(()); }
        if up { if let Some(d) = &ifc.dev { d.can_up()?; } }
        if up { ifc.flags |= IFF_UP; } else { ifc.flags &= !IFF_UP; }
        if let Some(d) = ifc.dev.as_mut() { d.set_up(up); }
        crate::serial_println!("[net] {} {}", ifc.name, if up { "up" } else { "down" });
        if up {
            if index == LO {
                if ifc.v4.is_empty() { self.add_addr4(LO, [127, 0, 0, 1], 8, None, false)?; }
                self.add_addr6(LO, LOOPBACK6, 128, false, true, None, None)?; // (or has it)
            }
            let ifc = self.iface(index).ok_or(ENODEV)?;
            let addrs: Vec<(Ip, u8)> = ifc.v4.iter().map(|a| (a.ip, a.plen)).collect();
            for (ip, plen) in addrs { self.add_connected4(index, ip, plen); }
            if index == LO {
                self.routes.push(Route::new(LOOPBACK6, 128, None, LO, 256, RTPROT_KERNEL, RT_SCOPE_HOST));
            }
            self.start_link(index);
        } else {
            self.stop_link(index);
            self.routes.retain(|r| r.ifindex != index);
            self.neigh.retain(|k, _| k.0 != index);
        }
        self.changed();
        Ok(())
    }

    /// The interface came up with carrier: IPv6 link-local address and the DHCP client.
    pub fn start_link(&mut self, index: u32) {
        let Some(ifc) = self.iface_mut(index) else { return };
        if ifc.is_loopback() || !ifc.running() { return; }
        let mut ll = [0u8; 16];
        ll[0] = 0xfe;
        ll[1] = 0x80;
        ll[8..].copy_from_slice(&eui64(ifc.mac));
        ifc.rs_sent = 0;
        ifc.rs_next = 0;
        if let Some(d) = ifc.dhcp.as_mut() { d.restart(); }
        let _ = self.add_addr6(index, ll, 64, true, false, None, None);
        if !self.routes.iter().any(|r| r.ifindex == index && r.plen == 64 && r.dst[..2] == [0xfe, 0x80]) {
            let mut dst = [0u8; 16];
            dst[0] = 0xfe;
            dst[1] = 0x80;
            self.routes.push(Route::new(dst, 64, None, index, 256, RTPROT_KERNEL, RT_SCOPE_UNIVERSE));
        }
    }

    /// Carrier lost or interface taken down: forget what the link told us.
    pub fn stop_link(&mut self, index: u32) {
        let Some(ifc) = self.iface_mut(index) else { return };
        ifc.v6.retain(|a| !a.auto);
        ifc.dns.retain(|d| is_v4(d));
        if ifc.dhcp.is_some() {
            // The lease may not be valid on whatever the cable gets plugged into next.
            ifc.dhcp.as_mut().unwrap().restart();
            let dynamic: Vec<Ip> = ifc.v4.iter().filter(|a| a.dynamic).map(|a| a.ip).collect();
            ifc.dns.clear();
            for ip in dynamic { let _ = self.del_addr4(index, ip); }
        }
        self.routes.retain(|r| !(r.ifindex == index && (r.proto == super::route::RTPROT_RA || r.proto == super::route::RTPROT_DHCP)));
        self.routes.retain(|r| !(r.ifindex == index && r.dst[..2] == [0xfe, 0x80] && r.plen == 64));
    }

    pub fn link_changed(&mut self, index: u32, up: bool) {
        let Some(ifc) = self.iface_mut(index) else { return };
        if ifc.link == up { return; }
        ifc.link = up;
        crate::serial_println!("[net] {}: link {}", ifc.name, if up { "up" } else { "down" });
        if up { self.start_link(index); } else { self.stop_link(index); }
        self.changed();
    }

    /// The kernel DHCP client stops on an interface someone configures by hand.
    pub fn manual_config(&mut self, index: u32) {
        if let Some(ifc) = self.iface_mut(index) {
            if ifc.dhcp.take().is_some() {
                crate::serial_println!("[net] {}: configured by hand, kernel DHCP client stopped", ifc.name);
                for a in ifc.v4.iter_mut() { a.dynamic = false; }
                ifc.dns.retain(|d| !is_v4(d));
                // Its default route stays (it is what was configured) but is now static.
                for r in self.routes.iter_mut().filter(|r| r.ifindex == index && r.proto == super::route::RTPROT_DHCP) {
                    r.proto = super::route::RTPROT_BOOT;
                }
            }
        }
    }

    pub fn set_mtu(&mut self, index: u32, mtu: usize) -> Result<(), i64> {
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        let max = if ifc.is_loopback() { 65536 } else { 1500 };
        if !(68..=max).contains(&mtu) { return Err(EINVAL); }
        ifc.mtu = mtu;
        ifc.mtu6 = mtu; // a router advertisement's MTU option may lower it again
        self.changed();
        Ok(())
    }

    pub fn set_promisc(&mut self, index: u32, on: bool) {
        if let Some(ifc) = self.iface_mut(index) {
            let was = ifc.promisc_refs > 0;
            if on { ifc.promisc_refs += 1; } else { ifc.promisc_refs = ifc.promisc_refs.saturating_sub(1); }
            let now = ifc.promisc_refs > 0;
            if was != now {
                if let Some(d) = ifc.dev.as_mut() { d.set_promisc(now); }
                crate::serial_println!("[net] {}: promiscuous mode {}", ifc.name, if now { "on" } else { "off" });
            }
        }
    }

    /// SIOCSIFHWADDR / RTM_NEWLINK IFLA_ADDRESS. The same address again is always fine.
    pub fn set_mac(&mut self, index: u32, mac: [u8; 6]) -> Result<(), i64> {
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        if ifc.mac == mac { return Ok(()); }
        if mac[0] & 1 != 0 || mac == [0; 6] { return Err(EADDRNOTAVAIL); }
        let Some(dev) = ifc.dev.as_mut() else { return Err(EOPNOTSUPP) };
        if !dev.set_mac(mac) { return Err(EOPNOTSUPP); }
        ifc.mac = mac;
        // As Linux does: resolving the neighbours again tells them the new address.
        self.neigh.retain(|k, _| k.0 != index);
        self.changed();
        Ok(())
    }

    /// Delete an interface that went away (a TAP device whose file was closed): down
    /// first, which drops its routes and neighbours, then gone. Sockets still naming its
    /// index find no interface (ENODEV), as on Linux.
    pub fn remove_iface(&mut self, index: u32) {
        if index == LO { return; }
        let _ = self.set_up(index, false);
        self.ifaces.retain(|i| i.index != index);
        self.routes.retain(|r| r.ifindex != index);
        self.neigh.retain(|k, _| k.0 != index);
        self.changed();
    }

    /// Take an interface out to move it to another namespace: down, and without what it
    /// was configured with here.
    pub fn detach(&mut self, index: u32) -> Option<Iface> {
        let _ = self.set_up(index, false);
        let pos = self.ifaces.iter().position(|i| i.index == index)?;
        let mut old = self.ifaces.remove(pos);
        if old.promisc_refs > 0 { if let Some(d) = old.dev.as_mut() { d.set_promisc(false); } }
        self.changed();
        let mut i = Iface::new(index, old.name, old.dev);
        i.mac = old.mac;
        i.link = old.link;
        i.txqlen = old.txqlen;
        (i.mtu, i.mtu6) = (old.mtu, old.mtu);
        i.stats = old.stats;
        Some(i)
    }

    /// Rename it unless that is its name already.
    pub fn rename_if(&mut self, index: u32, name: &str) -> Result<(), i64> {
        if self.iface(index).ok_or(ENODEV)?.name == name { Ok(()) } else { self.rename(index, name) }
    }

    pub fn rename(&mut self, index: u32, name: &str) -> Result<(), i64> {
        if !valid_name(name) { return Err(EINVAL); }
        if self.ifaces.iter().any(|i| i.name == name && i.index != index) { return Err(EEXIST); }
        let ifc = self.iface_mut(index).ok_or(ENODEV)?;
        if ifc.up() { return Err(EBUSY); }
        ifc.name = String::from(name);
        Ok(())
    }

    /// Something about addresses or routes changed: refresh the lock-free copies.
    pub fn changed(&mut self) {
        super::bump();
        if !self.initial { return; }
        let p = self.primary();
        let a = p.and_then(|i| i.v4.first()).cloned();
        let gw = self.routes.iter().filter(|r| r.plen == 96 && is_v4(&r.dst) && r.gw.is_some())
            .min_by_key(|r| r.metric).and_then(|r| r.gw.and_then(|g| v4(&g)));
        let dns = self.dns_servers().into_iter().find_map(|d| v4(&d));
        super::set_cfg(a.as_ref().map(|a| a.ip).unwrap_or([0; 4]), a.as_ref().map(|a| v4_mask(a.plen)).unwrap_or([0; 4]), gw.unwrap_or([0; 4]), dns.unwrap_or([0; 4]));
    }

    /// All DNS servers: IPv4 ones first (interface order), then IPv6.
    pub fn dns_servers(&self) -> Vec<Addr> {
        let mut v: Vec<Addr> = Vec::new();
        for pass in [true, false] {
            for d in self.static_dns.iter().chain(self.ifaces.iter().flat_map(|i| i.dns.iter())) {
                if is_v4(d) == pass && !v.contains(d) { v.push(*d); }
            }
        }
        v
    }
}
