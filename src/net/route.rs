//! Routing: one table for both families (IPv4 routes have mapped destinations and
//! prefix lengths of 96 + the IPv4 one). Lookup is longest prefix, then lowest metric,
//! over interfaces that are up with carrier. Local addresses (on any interface) and
//! 127/8, ::1 are delivered through `lo` before the table is consulted.
use super::addr::*;
use super::iface::LO;
use super::Net;
use crate::syscall::errno::*;
use crate::task::timer;

pub const RTPROT_KERNEL: u8 = 2;
pub const RTPROT_BOOT: u8 = 3;
pub const RTPROT_STATIC: u8 = 4;
pub const RTPROT_RA: u8 = 9;
pub const RTPROT_DHCP: u8 = 16;

pub const RT_SCOPE_UNIVERSE: u8 = 0;
pub const RT_SCOPE_LINK: u8 = 253;
pub const RT_SCOPE_HOST: u8 = 254;

#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    pub dst: Addr,
    pub plen: u8,
    pub gw: Option<Addr>,
    pub ifindex: u32,
    pub metric: u32,
    pub proto: u8,
    pub scope: u8,
    pub prefsrc: Option<Addr>,
    /// Tick it expires at (routes from router advertisements).
    pub expires: Option<u64>,
}

impl Route {
    pub fn new(dst: Addr, plen: u8, gw: Option<Addr>, ifindex: u32, metric: u32, proto: u8, scope: u8) -> Route {
        Route { dst: mask(&dst, plen), plen, gw, ifindex, metric, proto, scope, prefsrc: None, expires: None }
    }
    pub fn with_src(mut self, s: Addr) -> Route { self.prefsrc = Some(s); self }
    pub fn is_v4(&self) -> bool { self.plen >= 96 && is_v4(&self.dst) }
    /// The IPv4 prefix length.
    pub fn plen4(&self) -> u8 { self.plen.saturating_sub(96) }
    pub fn family_plen(&self) -> u8 { if self.is_v4() { self.plen4() } else { self.plen } }
}

/// Where a packet goes.
#[derive(Clone, Copy, Debug)]
pub struct Dest {
    pub ifindex: u32,
    pub next_hop: Addr,
    pub src: Addr,
    pub mtu: usize,
    /// Broadcast or multicast (no neighbour resolution).
    pub multi: bool,
}

impl Net {
    /// Route a packet to `dst`, optionally leaving through `oif` only.
    pub fn route(&self, dst: &Addr, oif: Option<u32>) -> Result<Dest, i64> {
        let v4dst = v4(dst);
        // Local delivery.
        if self.is_local(dst) {
            let src = if is_loopback(dst) { if is_v4(dst) { mapped([127, 0, 0, 1]) } else { LOOPBACK6 } } else { *dst };
            let mtu = self.iface(LO).map(|l| l.mtu).unwrap_or(65536);
            return Ok(Dest { ifindex: LO, next_hop: *dst, src, mtu, multi: false });
        }
        if is_loopback(dst) { return Err(ENETUNREACH); } // `lo` is down
        // Broadcast and multicast: out of `oif`, or the first running Ethernet interface.
        let bcast = v4dst.is_some_and(|ip| self.is_bcast4(ip));
        if bcast || is_multicast(dst) || (is_link_local6(dst) && v4dst.is_none()) {
            let ifc = match oif {
                Some(i) => self.iface(i).ok_or(ENODEV)?,
                None => {
                    let owner = v4dst.and_then(|ip| self.ifaces.iter().find(|i| ip != [255; 4] && i.is_bcast4(ip)));
                    owner.or_else(|| self.ifaces.iter().find(|i| !i.is_loopback() && i.running())).ok_or(ENETUNREACH)?
                }
            };
            if !ifc.up() { return Err(ENETUNREACH); }
            let src = match v4dst {
                Some(_) => mapped(ifc.src4_for(None).unwrap_or([0; 4])),
                None => ifc.src6_for(dst).unwrap_or(ANY6),
            };
            let multi = bcast || is_multicast(dst);
            let mtu = if v4dst.is_some() { ifc.mtu } else { ifc.mtu6 };
            return Ok(Dest { ifindex: ifc.index, next_hop: *dst, src, mtu, multi });
        }
        let now = timer::ticks();
        let best = self.routes.iter()
            .filter(|r| r.is_v4() == v4dst.is_some())
            .filter(|r| oif.is_none_or(|o| o == r.ifindex))
            .filter(|r| r.expires.is_none_or(|t| now < t))
            .filter(|r| prefix_eq(&r.dst, dst, r.plen))
            .filter(|r| self.iface(r.ifindex).is_some_and(|i| i.running()))
            .max_by(|a, b| a.plen.cmp(&b.plen).then(b.metric.cmp(&a.metric)));
        let r = match best {
            Some(r) => r,
            None => {
                // Bound to a device with no route: treat the destination as on-link
                // (what SO_BINDTODEVICE users like DHCP clients expect).
                if let Some(i) = oif.and_then(|o| self.iface(o)).filter(|i| i.running()) {
                    let src = match v4dst { Some(d) => mapped(i.src4_for(Some(d)).unwrap_or([0; 4])), None => i.src6_for(dst).unwrap_or(ANY6) };
                    return Ok(Dest { ifindex: i.index, next_hop: *dst, src, mtu: if v4dst.is_some() { i.mtu } else { i.mtu6 }, multi: false });
                }
                return Err(ENETUNREACH);
            }
        };
        let ifc = self.iface(r.ifindex).ok_or(ENETUNREACH)?;
        let next_hop = r.gw.unwrap_or(*dst);
        let src = match r.prefsrc {
            Some(s) => s,
            None => match v4dst {
                Some(_) => mapped(ifc.src4_for(v4(&next_hop)).or_else(|| self.any_v4()).ok_or(EADDRNOTAVAIL)?),
                None => ifc.src6_for(dst).or_else(|| self.any_v6(dst)).ok_or(EADDRNOTAVAIL)?,
            },
        };
        Ok(Dest { ifindex: r.ifindex, next_hop, src, mtu: if v4dst.is_some() { ifc.mtu } else { ifc.mtu6 }, multi: false })
    }

    fn any_v4(&self) -> Option<Ip> { self.ifaces.iter().filter(|i| !i.is_loopback()).find_map(|i| i.v4.first().map(|a| a.ip)) }
    fn any_v6(&self, dst: &Ip6) -> Option<Ip6> { self.ifaces.iter().filter(|i| !i.is_loopback()).find_map(|i| i.src6_for(dst)) }

    pub fn add_route(&mut self, r: Route, replace: bool) -> Result<(), i64> {
        if let Some(gw) = r.gw {
            if is_v4(&gw) != r.is_v4() && r.plen != 0 { return Err(EINVAL); }
        }
        if self.iface(r.ifindex).is_none() { return Err(ENODEV); }
        if let Some(pos) = self.routes.iter().position(|x| x.dst == r.dst && x.plen == r.plen && x.metric == r.metric && x.is_v4() == r.is_v4()) {
            if !replace { return Err(EEXIST); }
            self.routes[pos] = r;
        } else {
            self.routes.push(r);
        }
        self.changed();
        Ok(())
    }

    /// Delete the first route matching `dst/plen` (and the gateway, interface and metric
    /// when given).
    pub fn del_route(&mut self, dst: &Addr, plen: u8, gw: Option<Addr>, ifindex: Option<u32>, metric: Option<u32>) -> Result<(), i64> {
        let dst = mask(dst, plen);
        let pos = self.routes.iter().position(|r| r.dst == dst && r.plen == plen
            && (r.is_v4() == (plen >= 96 && is_v4(&dst)))
            && gw.is_none_or(|g| r.gw == Some(g)) && ifindex.is_none_or(|i| r.ifindex == i) && metric.is_none_or(|m| r.metric == m))
            .ok_or(ESRCH)?;
        self.routes.remove(pos);
        self.changed();
        Ok(())
    }

    /// The interface through which `gw` is on-link (for routes added without a device).
    pub fn iface_for_gateway(&self, gw: &Addr) -> Option<u32> {
        if let Some(ip) = v4(gw) {
            self.ifaces.iter().find(|i| i.v4.iter().any(|a| prefix_eq(&mapped(a.ip), gw, 96 + a.plen))).map(|i| i.index)
                .or_else(|| self.routes.iter().filter(|r| r.is_v4() && r.gw.is_none() && prefix_eq(&r.dst, &mapped(ip), r.plen)).max_by_key(|r| r.plen).map(|r| r.ifindex))
        } else {
            self.routes.iter().filter(|r| !r.is_v4() && r.gw.is_none() && prefix_eq(&r.dst, gw, r.plen) && r.ifindex != LO)
                .max_by_key(|r| r.plen).map(|r| r.ifindex)
                .or_else(|| if is_link_local6(gw) { self.ifaces.iter().find(|i| !i.is_loopback()).map(|i| i.index) } else { None })
        }
    }

    pub fn expire_routes(&mut self) {
        let now = timer::ticks();
        let before = self.routes.len();
        self.routes.retain(|r| r.expires.is_none_or(|t| now < t));
        if self.routes.len() != before { self.changed(); }
    }
}
