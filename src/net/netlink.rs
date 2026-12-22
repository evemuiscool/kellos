//! rtnetlink (NETLINK_ROUTE): what `ip`, musl's getifaddrs()/if_nameindex() and
//! friends use to see and change interfaces, addresses, routes and neighbours.
//!
//! Requests are answered at once, into the socket's receive queue: dumps as
//! NLM_F_MULTI messages packed into datagrams of up to 4 KiB, then NLMSG_DONE; other
//! requests with their answer and/or an NLMSG_ERROR acknowledgement, each in a datagram
//! of its own (as Linux sends them). Replies carry the requester's port id and sequence
//! number. Change notifications to multicast groups are not sent (`ip monitor` hears
//! nothing).
//!
//! NETLINK_GENERIC requests go to genetlink.rs, outside the stack's lock.
use super::addr::*;
use super::iface::{Dad, Iface, LO};
use super::neigh::{NUD_FAILED, NUD_INCOMPLETE, NUD_NOARP, NUD_PERMANENT};
use super::route::{Route, RTPROT_BOOT, RTPROT_KERNEL, RT_SCOPE_HOST, RT_SCOPE_LINK, RT_SCOPE_UNIVERSE};
use super::socket::{Dgram, Kind, SockAddr};
use super::ns::{self, Ns};
use super::{Net, SockRef};
use crate::syscall::errno::*;
use crate::task::timer;
use alloc::vec::Vec;

pub const NETLINK_ROUTE: u16 = 0;
pub const NETLINK_GENERIC: u16 = 16;

const NLMSG_NOOP: u16 = 1;
pub const NLMSG_ERROR: u16 = 2;
pub const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_SETLINK: u16 = 19;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;
const RTM_NEWNEIGH: u16 = 28;
const RTM_DELNEIGH: u16 = 29;
const RTM_GETNEIGH: u16 = 30;

pub const NLM_F_REQUEST: u16 = 0x1;
pub const NLM_F_MULTI: u16 = 0x2;
pub const NLM_F_ACK: u16 = 0x4;
pub const NLM_F_DUMP: u16 = 0x300;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_QDISC: u16 = 6;
const IFLA_STATS: u16 = 7;
const IFLA_LINK: u16 = 5;
const IFLA_TXQLEN: u16 = 13;
const IFLA_OPERSTATE: u16 = 16;
const IFLA_LINKMODE: u16 = 17;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_PID: u16 = 19;
const IFLA_STATS64: u16 = 23;
const IFLA_GROUP: u16 = 27;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_PROMISCUITY: u16 = 30;
const IFLA_CARRIER: u16 = 33;
const IFLA_LINK_NETNSID: u16 = 37;
const IFLA_MIN_MTU: u16 = 50;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
const IFLA_MAX_MTU: u16 = 51;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;
const IFA_CACHEINFO: u16 = 6;
const IFA_FLAGS: u16 = 8;
const IFA_F_NODAD: u32 = 0x02;
const IFA_F_DADFAILED: u32 = 0x08;
const IFA_F_DEPRECATED: u32 = 0x20;
const IFA_F_TENTATIVE: u32 = 0x40;
const IFA_F_PERMANENT: u32 = 0x80;

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;
const RTA_TABLE: u16 = 15;
const RT_TABLE_MAIN: u8 = 254;
const RTN_UNICAST: u8 = 1;

const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;

const IF_OPER_DOWN: u8 = 2;
const IF_OPER_UP: u8 = 6;
const IF_OPER_UNKNOWN: u8 = 0;

/// A message under construction.
pub struct Msg(Vec<u8>);

impl Msg {
    pub fn new(ty: u16, flags: u16, seq: u32, pid: u32) -> Msg {
        let mut v = Vec::with_capacity(256);
        v.extend_from_slice(&[0; 4]);
        v.extend_from_slice(&ty.to_ne_bytes());
        v.extend_from_slice(&flags.to_ne_bytes());
        v.extend_from_slice(&seq.to_ne_bytes());
        v.extend_from_slice(&pid.to_ne_bytes());
        Msg(v)
    }
    pub fn put(&mut self, b: &[u8]) { self.0.extend_from_slice(b); }
    pub fn attr(&mut self, ty: u16, val: &[u8]) {
        let len = 4 + val.len();
        self.0.extend_from_slice(&(len as u16).to_ne_bytes());
        self.0.extend_from_slice(&ty.to_ne_bytes());
        self.0.extend_from_slice(val);
        while self.0.len() % 4 != 0 { self.0.push(0); }
    }
    pub fn attr_u32(&mut self, ty: u16, v: u32) { self.attr(ty, &v.to_ne_bytes()); }
    pub fn attr_u64(&mut self, ty: u16, v: u64) { self.attr(ty, &v.to_ne_bytes()); }
    pub fn flag(&mut self, ty: u16) { self.attr(ty, &[]); }
    /// Start a nested attribute; `end` it with what this returned.
    pub fn nest(&mut self, ty: u16) -> usize {
        let at = self.0.len();
        self.0.extend_from_slice(&0u16.to_ne_bytes());
        self.0.extend_from_slice(&(ty | 0x8000).to_ne_bytes()); // NLA_F_NESTED
        at
    }
    pub fn end(&mut self, at: usize) {
        let len = (self.0.len() - at) as u16;
        self.0[at..at + 2].copy_from_slice(&len.to_ne_bytes());
    }
    pub fn attr_str(&mut self, ty: u16, s: &str) {
        let mut b = Vec::from(s.as_bytes());
        b.push(0);
        self.attr(ty, &b);
    }
    pub fn done(mut self) -> Vec<u8> {
        let len = self.0.len() as u32;
        self.0[..4].copy_from_slice(&len.to_ne_bytes());
        self.0
    }
}

/// Attributes of a request: (type, value).
pub fn attrs(mut b: &[u8]) -> Vec<(u16, &[u8])> {
    let mut v = Vec::new();
    while b.len() >= 4 {
        let len = u16::from_ne_bytes([b[0], b[1]]) as usize;
        let ty = u16::from_ne_bytes([b[2], b[3]]) & 0x3fff;
        if len < 4 || len > b.len() { break; }
        v.push((ty, &b[4..len]));
        let adv = (len + 3) & !3;
        if adv >= b.len() { break; }
        b = &b[adv..];
    }
    v
}

pub fn get<'a>(a: &[(u16, &'a [u8])], t: u16) -> Option<&'a [u8]> { a.iter().find(|x| x.0 == t).map(|x| x.1) }
pub fn get_u32(a: &[(u16, &[u8])], t: u16) -> Option<u32> { get(a, t).filter(|v| v.len() >= 4).map(|v| u32::from_ne_bytes(v[..4].try_into().unwrap())) }
fn ip_attr(family: u8, v: &[u8]) -> Option<Addr> {
    match family as u16 {
        AF_INET if v.len() >= 4 => Some(mapped(v[..4].try_into().unwrap())),
        AF_INET6 if v.len() >= 16 => Some(v[..16].try_into().unwrap()),
        _ => None,
    }
}
fn addr_bytes(a: &Addr) -> Vec<u8> { match v4(a) { Some(ip) => ip.to_vec(), None => a.to_vec() } }

/// The socket's port id, chosen on its first send if it has none (like Linux).
pub fn autobind(n: &mut Net, id: u32) -> Option<u32> {
    let s = n.sockets.get(&id)?;
    let Kind::Netlink { pid, .. } = s.kind else { return None };
    if pid != 0 { return Some(pid); }
    let p = crate::process::with_current(|pr| crate::pidns::shown_in(&pr.pid_ns, pr.tgid)) as u32;
    let p = if n.sockets.iter().any(|(&o, s)| o != id && matches!(s.kind, Kind::Netlink { pid, .. } if pid == p)) { 0x8000_0000 | id } else { p };
    if let Some(s) = n.sockets.get_mut(&id) { if let Kind::Netlink { pid, .. } = &mut s.kind { *pid = p; } }
    Some(p)
}

/// The messages of a datagram: (type, flags, seq, whole message).
pub fn messages(data: &[u8]) -> Vec<(u16, u16, u32, &[u8])> {
    let mut v = Vec::new();
    let mut off = 0;
    while off + 16 <= data.len() {
        let len = u32::from_ne_bytes(data[off..off + 4].try_into().unwrap()) as usize;
        if len < 16 || off + len > data.len() { break; }
        let m = &data[off..off + len];
        off += (len + 3) & !3;
        v.push((u16::from_ne_bytes([m[4], m[5]]), u16::from_ne_bytes([m[6], m[7]]), u32::from_ne_bytes(m[8..12].try_into().unwrap()), m));
    }
    v
}

/// Handle a datagram a netlink socket sent (NETLINK_ROUTE and protocols we don't have;
/// NETLINK_GENERIC goes to genetlink.rs). Called without the stack's lock: an interface
/// may go to another namespace.
pub fn request(s: &SockRef, data: &[u8]) {
    let Ok((pid, proto, admin)) = s.with(|n| {
        let k = n.sock(s.id)?;
        let (proto, admin) = (k.protocol, k.admin);
        Ok((autobind(n, s.id).ok_or(EBADF)?, proto, admin))
    }) else { return };
    let admin = admin && ns::capable(&s.ns, crate::cred::CAP_NET_ADMIN);
    let mut replies: Vec<Vec<u8>> = Vec::new();
    for (ty, flags, seq, m) in messages(data) {
        if flags & NLM_F_REQUEST == 0 || ty == NLMSG_NOOP { continue; }
        let body = &m[16..];
        let r = match ty {
            _ if proto != NETLINK_ROUTE => Err(EOPNOTSUPP),
            // Of each kind's four (NEW, DEL, GET, SET) only GET is for everyone.
            _ if ty >= RTM_NEWLINK && ty & 3 != 2 && !admin => Err(EPERM),
            RTM_NEWLINK | RTM_SETLINK => new_link(&s.ns, flags, body),
            RTM_DELLINK => s.with(|n| n.del_link(body)),
            _ => s.with(|n| n.rtnl(ty, flags, seq, pid, body, &mut replies)),
        };
        if let Err(e) = r { replies.push(ack(m, seq, pid, e)); } else if flags & NLM_F_ACK != 0 { replies.push(ack(m, seq, pid, 0)); }
    }
    let _ = s.with(|n| { send_replies(n, s.id, replies); Ok(()) });
}

/// struct ifinfomsg and its attributes: (index, flags, which flags to change, attributes).
fn link_args(b: &[u8]) -> Result<(u32, u32, u32, Vec<(u16, &[u8])>), i64> {
    if b.len() < 16 { return Err(EINVAL); }
    let word = |i: usize| u32::from_ne_bytes(b[i..i + 4].try_into().unwrap());
    Ok((word(4), word(8), if word(12) == 0 { u32::MAX } else { word(12) }, attrs(&b[16..])))
}

/// The namespace IFLA_NET_NS_PID or IFLA_NET_NS_FD names, which the current process must
/// be able to configure. (A process's number is the one it has in the PID namespace of
/// whoever asks.)
fn target_ns(a: &[(u16, &[u8])]) -> Result<Option<Ns>, i64> {
    let to = if let Some(pid) = get_u32(a, IFLA_NET_NS_PID) {
        crate::pidns::arg(pid as u64).and_then(crate::process::net_ns).ok_or(ESRCH)?
    } else if let Some(fd) = get_u32(a, IFLA_NET_NS_FD) {
        let f = crate::vfs::syscalls::get_file(fd as u64)?;
        match crate::vfs::procfs::ns_of_file(&f) { Some(crate::vfs::procfs::NsRef::Net(n)) => n, _ => return Err(EINVAL) }
    } else { return Ok(None) };
    if !ns::capable(&to, crate::cred::CAP_NET_ADMIN) { return Err(EPERM); }
    Ok(Some(to))
}

/// RTM_NEWLINK / RTM_SETLINK: make an interface, or change (and move) one of `ns`.
fn new_link(ns: &Ns, flags: u16, b: &[u8]) -> Result<(), i64> {
    let (index, fl, change, a) = link_args(b)?;
    let name = get(&a, IFLA_IFNAME).map(cstr);
    let to = target_ns(&a)?;
    let found = ns::with(ns, |n| Ok(match (index, &name) {
        (0, Some(name)) => n.iface_by_name(name).map(|i| i.index),
        (0, None) => None,
        _ => Some(n.iface(index).ok_or(ENODEV)?.index),
    }))?;
    let Some(index) = found else {
        if flags & NLM_F_CREATE == 0 { return Err(ENODEV); }
        return create_link(ns, to, name.as_deref(), fl, change, &a);
    };
    if flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
    match to {
        None => ns::with(ns, |n| n.change_link(index, name.as_deref(), fl, change, &a)),
        Some(to) => {
            ns::move_iface(ns, index, &to, name.as_deref())?;
            ns::with(&to, |n| n.change_link(index, None, fl, change, &a))
        }
    }
}

/// `ip link add`: only veth pairs, for now.
fn create_link(ns: &Ns, to: Option<Ns>, name: Option<&str>, fl: u32, change: u32, a: &[(u16, &[u8])]) -> Result<(), i64> {
    let info = attrs(get(a, IFLA_LINKINFO).unwrap_or(&[]));
    if get(&info, IFLA_INFO_KIND).map(cstr).as_deref() != Some("veth") { return Err(EOPNOTSUPP); }
    let data = attrs(get(&info, IFLA_INFO_DATA).unwrap_or(&[]));
    let (_, pfl, pchange, pa) = match get(&data, VETH_INFO_PEER) { Some(p) => link_args(p)?, None => (0, 0, 0, Vec::new()) };
    let pname = get(&pa, IFLA_IFNAME).map(cstr);
    let ends = [to.unwrap_or_else(|| ns.clone()), target_ns(&pa)?.unwrap_or_else(|| ns.clone())];
    let (i, p) = super::veth::create(&ends[0], name, &ends[1], pname.as_deref())?;
    ns::with(&ends[0], |n| n.change_link(i, None, fl, change, a))
        .and_then(|_| ns::with(&ends[1], |n| n.change_link(p, None, pfl, pchange, &pa)))
        .inspect_err(|_| { let _ = ns::with(&ends[0], |n| { n.remove_iface(i); Ok(()) }); }) // and the other goes too
}

/// Queue replies on socket `id`: the messages of a dump (NLM_F_MULTI, and the NLMSG_DONE
/// that ends it) packed into datagrams of up to 4 KiB, every other message alone.
pub fn send_replies(n: &mut Net, id: u32, replies: Vec<Vec<u8>>) {
    let mut dgram: Vec<u8> = Vec::new();
    let mut out: Vec<Vec<u8>> = Vec::new();
    for r in replies {
        let flags = u16::from_ne_bytes([r[6], r[7]]);
        let ty = u16::from_ne_bytes([r[4], r[5]]);
        let multi = flags & NLM_F_MULTI != 0;
        if !dgram.is_empty() && (!multi || dgram.len() + r.len() > 4096) { out.push(core::mem::take(&mut dgram)); }
        dgram.extend_from_slice(&r);
        if !multi || ty == NLMSG_DONE { out.push(core::mem::take(&mut dgram)); }
    }
    if !dgram.is_empty() { out.push(dgram); }
    for d in out {
        let dg = Dgram { data: d, from: SockAddr::Netlink { pid: 0, groups: 0 }, ifindex: 0, dst: ANY6, ttl: 0, tos: 0, ll: None };
        n.deliver(&[id], dg);
    }
}

/// Send a notification to the sockets of `protocol` that joined multicast `group` (1 to 32).
pub fn multicast(n: &mut Net, protocol: u16, group: u32, msg: Vec<u8>) {
    if !(1..=32).contains(&group) { return; }
    let ids: Vec<u32> = n.sockets.iter()
        .filter(|(_, s)| s.protocol == protocol && matches!(s.kind, Kind::Netlink { groups, .. } if groups & 1 << (group - 1) != 0))
        .map(|(&id, _)| id).collect();
    if ids.is_empty() { return; }
    let dg = Dgram { data: msg, from: SockAddr::Netlink { pid: 0, groups: 1 << (group - 1) }, ifindex: 0, dst: ANY6, ttl: 0, tos: 0, ll: None };
    n.deliver(&ids, dg);
}

pub fn ack(req: &[u8], seq: u32, pid: u32, err: i64) -> Vec<u8> {
    let mut m = Msg::new(NLMSG_ERROR, 0, seq, pid);
    m.put(&(-(err.abs()) as i32).to_ne_bytes()); // negative errno; 0 = ACK
    m.put(&req[..16.min(req.len())]); // the request's header (NETLINK_CAP_ACK-style)
    m.done()
}

pub fn done_msg(seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Msg::new(NLMSG_DONE, NLM_F_MULTI, seq, pid);
    m.put(&0i32.to_ne_bytes());
    m.done()
}

impl Net {
    fn rtnl(&mut self, ty: u16, flags: u16, seq: u32, pid: u32, b: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), i64> {
        let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
        match ty {
            RTM_GETLINK => {
                let want = if b.len() >= 16 { i32::from_ne_bytes(b[4..8].try_into().unwrap()) as u32 } else { 0 };
                let a = if b.len() > 16 { attrs(&b[16..]) } else { Vec::new() };
                let name = get(&a, IFLA_IFNAME).map(cstr);
                if dump {
                    for i in &self.ifaces { out.push(self.link_msg(i, RTM_NEWLINK, NLM_F_MULTI, seq, pid)); }
                    out.push(done_msg(seq, pid));
                } else {
                    let i = self.ifaces.iter().find(|i| (want != 0 && i.index == want) || name.as_deref().is_some_and(|n| n == i.name)).ok_or(ENODEV)?;
                    out.push(self.link_msg(i, RTM_NEWLINK, 0, seq, pid));
                }
                Ok(())
            }
            RTM_GETADDR => {
                let fam = b.first().copied().unwrap_or(0) as u16;
                for i in &self.ifaces {
                    if fam != AF_INET6 { for a in &i.v4 { out.push(addr4_msg(i, a, NLM_F_MULTI, seq, pid)); } }
                    if fam != AF_INET { for a in &i.v6 { out.push(addr6_msg(i, a, NLM_F_MULTI, seq, pid)); } }
                }
                out.push(done_msg(seq, pid));
                Ok(())
            }
            RTM_NEWADDR | RTM_DELADDR => {
                if b.len() < 8 { return Err(EINVAL); }
                let (fam, plen, ifa_flags, index) = (b[0], b[1], b[2] as u32, u32::from_ne_bytes(b[4..8].try_into().unwrap()));
                let a = attrs(&b[8..]);
                let flags32 = get_u32(&a, IFA_FLAGS).unwrap_or(ifa_flags);
                let local = get(&a, IFA_LOCAL).or(get(&a, IFA_ADDRESS)).and_then(|v| ip_attr(fam, v));
                if self.iface(index).is_none() { return Err(ENODEV); }
                match (fam as u16, ty) {
                    (AF_INET, RTM_NEWADDR) => {
                        let ip = v4(&local.ok_or(EINVAL)?).unwrap();
                        let exists = self.iface(index).unwrap().has_v4(ip);
                        if exists && flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
                        let bcast = get(&a, IFA_BROADCAST).and_then(|v| ip_attr(fam, v)).and_then(|x| v4(&x));
                        self.manual_config(index);
                        self.add_addr4(index, ip, plen, bcast, false)
                    }
                    (AF_INET, _) => {
                        let ifc = self.iface(index).unwrap();
                        let ip = match local { Some(l) => v4(&l).unwrap(), None => ifc.v4.iter().find(|x| plen == 0 || x.plen == plen).map(|x| x.ip).ok_or(EADDRNOTAVAIL)? };
                        self.manual_config(index);
                        self.del_addr4(index, ip)
                    }
                    (AF_INET6, RTM_NEWADDR) => {
                        let ip = local.ok_or(EINVAL)?;
                        if self.iface(index).unwrap().has_v6(&ip) && flags & NLM_F_EXCL != 0 { return Err(EEXIST); }
                        self.add_addr6(index, ip, plen, false, flags32 & IFA_F_NODAD != 0, None, None)
                    }
                    (AF_INET6, _) => self.del_addr6(index, &local.ok_or(EINVAL)?),
                    _ => Err(EAFNOSUPPORT),
                }
            }
            RTM_GETROUTE => {
                let fam = b.first().copied().unwrap_or(0) as u16;
                if dump {
                    for r in self.routes.iter() {
                        if (fam == AF_INET && !r.is_v4()) || (fam == AF_INET6 && r.is_v4()) { continue; }
                        out.push(route_msg(r, RTM_NEWROUTE, NLM_F_MULTI, seq, pid));
                    }
                    out.push(done_msg(seq, pid));
                    return Ok(());
                }
                // `ip route get ADDR`.
                if b.len() < 12 { return Err(EINVAL); }
                let a = attrs(&b[12..]);
                let dst = get(&a, RTA_DST).and_then(|v| ip_attr(b[0], v)).ok_or(EINVAL)?;
                let oif = get_u32(&a, RTA_OIF);
                let d = self.route(&dst, oif)?;
                let plen = if is_v4(&dst) { 128 } else { 128 };
                let mut r = Route::new(dst, plen, (d.next_hop != dst).then_some(d.next_hop), d.ifindex, 0, RTPROT_BOOT, RT_SCOPE_UNIVERSE);
                r.prefsrc = Some(d.src);
                out.push(route_msg(&r, RTM_NEWROUTE, 0, seq, pid));
                Ok(())
            }
            RTM_NEWROUTE | RTM_DELROUTE => {
                if b.len() < 12 { return Err(EINVAL); }
                let (fam, dst_len, proto, scope, rtype) = (b[0], b[1], b[5], b[6], b[7]);
                if rtype != RTN_UNICAST && rtype != 0 && ty == RTM_NEWROUTE { return Err(EOPNOTSUPP); }
                let a = attrs(&b[12..]);
                let any = if fam as u16 == AF_INET { ANY4 } else { ANY6 };
                let dst = get(&a, RTA_DST).and_then(|v| ip_attr(fam, v)).unwrap_or(any);
                let gw = get(&a, RTA_GATEWAY).and_then(|v| ip_attr(fam, v));
                let oif = get_u32(&a, RTA_OIF);
                let metric = get_u32(&a, RTA_PRIORITY);
                let src = get(&a, RTA_PREFSRC).and_then(|v| ip_attr(fam, v));
                let plen = if fam as u16 == AF_INET { 96 + dst_len.min(32) } else { dst_len.min(128) };
                if ty == RTM_DELROUTE { return self.del_route(&dst, plen, gw, oif, metric); }
                let index = match oif { Some(i) => i, None => self.iface_for_gateway(&gw.ok_or(EINVAL)?).ok_or(ENETUNREACH)? };
                let default_metric = if fam as u16 == AF_INET6 { 1024 } else { 0 };
                let mut r = Route::new(dst, plen, gw, index, metric.unwrap_or(default_metric), if proto == 0 { RTPROT_BOOT } else { proto },
                    if gw.is_none() && scope == 0 { RT_SCOPE_LINK } else { scope });
                r.prefsrc = src;
                if self.routes.iter().any(|x| x.dst == r.dst && x.plen == r.plen && x.metric == r.metric) && flags & NLM_F_EXCL != 0 && flags & NLM_F_REPLACE == 0 {
                    return Err(EEXIST);
                }
                self.add_route(r, flags & NLM_F_REPLACE != 0 || flags & NLM_F_EXCL == 0)
            }
            RTM_GETNEIGH => {
                let fam = b.first().copied().unwrap_or(0) as u16;
                for ((index, ip), e) in self.neigh.iter() {
                    if (fam == AF_INET && !is_v4(ip)) || (fam == AF_INET6 && is_v4(ip)) { continue; }
                    let mut m = Msg::new(RTM_NEWNEIGH, NLM_F_MULTI, seq, pid);
                    m.put(&[if is_v4(ip) { AF_INET as u8 } else { AF_INET6 as u8 }, 0, 0, 0]);
                    m.put(&(*index as i32).to_ne_bytes());
                    let st = if e.probes >= 3 && e.mac.is_none() { NUD_FAILED } else { e.state() };
                    m.put(&st.to_ne_bytes());
                    m.put(&[if e.router { 0x80 } else { 0 }, RTN_UNICAST]);
                    m.attr(NDA_DST, &addr_bytes(ip));
                    if let Some(mac) = e.mac { m.attr(NDA_LLADDR, &mac); }
                    out.push(m.done());
                }
                out.push(done_msg(seq, pid));
                Ok(())
            }
            RTM_NEWNEIGH | RTM_DELNEIGH => {
                if b.len() < 12 { return Err(EINVAL); }
                let fam = b[0];
                let index = i32::from_ne_bytes(b[4..8].try_into().unwrap()) as u32;
                let state = u16::from_ne_bytes([b[8], b[9]]);
                let a = attrs(&b[12..]);
                let ip = get(&a, NDA_DST).and_then(|v| ip_attr(fam, v)).ok_or(EINVAL)?;
                if ty == RTM_DELNEIGH { return self.neigh.remove(&(index, ip)).map(|_| ()).ok_or(ENOENT); }
                let mac: [u8; 6] = get(&a, NDA_LLADDR).filter(|v| v.len() >= 6).ok_or(EINVAL)?[..6].try_into().unwrap();
                if self.iface(index).is_none() { return Err(ENODEV); }
                if state & (NUD_PERMANENT | NUD_NOARP) != 0 { self.neigh_set_static(index, ip, mac); } else { self.neigh_update(index, ip, mac, true, None); }
                let _ = NUD_INCOMPLETE;
                Ok(())
            }
            _ => Err(EOPNOTSUPP),
        }
    }
}

impl Net {
    /// Change interface `index` as a struct ifinfomsg and its attributes say.
    fn change_link(&mut self, index: u32, name: Option<&str>, fl: u32, change: u32, a: &[(u16, &[u8])]) -> Result<(), i64> {
        use super::iface::{IFF_NOARP, IFF_PROMISC, IFF_UP};
        if let Some(name) = name { self.rename_if(index, name)?; }
        if let Some(mtu) = get_u32(a, IFLA_MTU) { self.set_mtu(index, mtu as usize)?; }
        if let Some(mac) = get(a, IFLA_ADDRESS) { self.set_mac(index, mac.try_into().map_err(|_| EINVAL)?)?; }
        if change & IFF_UP != 0 { self.set_up(index, fl & IFF_UP != 0)?; }
        let i = self.iface_mut(index).ok_or(ENODEV)?;
        let mask = change & (IFF_NOARP | IFF_PROMISC);
        let was = i.flags;
        i.flags = i.flags & !mask | fl & mask;
        if (was ^ i.flags) & IFF_PROMISC != 0 { self.set_promisc(index, fl & IFF_PROMISC != 0); }
        Ok(())
    }

    /// RTM_DELLINK: only what `create_link` makes can be deleted.
    fn del_link(&mut self, b: &[u8]) -> Result<(), i64> {
        let (index, _, _, a) = link_args(b)?;
        let name = get(&a, IFLA_IFNAME).map(cstr);
        let i = self.ifaces.iter().find(|i| if index != 0 { i.index == index } else { name.as_ref() == Some(&i.name) }).ok_or(ENODEV)?;
        if i.dev.as_ref().and_then(|d| d.kind()) != Some("veth") { return Err(EOPNOTSUPP); }
        let index = i.index;
        self.remove_iface(index);
        Ok(())
    }

    fn link_msg(&self, i: &Iface, ty: u16, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
        let mut m = Msg::new(ty, flags, seq, pid);
        m.put(&[AF_UNSPEC as u8, 0]);
        m.put(&i.hatype().to_ne_bytes());
        m.put(&(i.index as i32).to_ne_bytes());
        m.put(&i.report_flags().to_ne_bytes());
        m.put(&0xffff_ffffu32.to_ne_bytes());
        m.attr_str(IFLA_IFNAME, &i.name);
        m.attr_u32(IFLA_TXQLEN, i.txqlen);
        let oper = if i.is_loopback() { IF_OPER_UNKNOWN } else if i.running() { IF_OPER_UP } else { IF_OPER_DOWN };
        m.attr(IFLA_OPERSTATE, &[oper]);
        m.attr(IFLA_LINKMODE, &[0]);
        m.attr_u32(IFLA_MTU, i.mtu as u32);
        m.attr_u32(IFLA_MIN_MTU, 68);
        m.attr_u32(IFLA_MAX_MTU, if i.is_loopback() { 65536 } else { 1500 });
        m.attr_u32(IFLA_GROUP, 0);
        m.attr_u32(IFLA_PROMISCUITY, i.promisc_refs);
        m.attr(IFLA_CARRIER, &[i.link as u8]);
        m.attr_str(IFLA_QDISC, if i.is_loopback() { "noqueue" } else { "pfifo_fast" });
        m.attr(IFLA_ADDRESS, &i.mac);
        m.attr(IFLA_BROADCAST, if i.is_loopback() { &[0; 6] } else { &[0xff; 6] });
        if let Some(kind) = i.dev.as_ref().and_then(|d| d.kind()) {
            if let Some(peer) = i.dev.as_ref().and_then(|d| d.peer_index()) {
                m.attr_u32(IFLA_LINK, peer);
                if self.iface(peer).is_none() { m.attr_u32(IFLA_LINK_NETNSID, 0); } // somewhere else
            }
            let info = m.nest(IFLA_LINKINFO);
            m.attr_str(IFLA_INFO_KIND, kind);
            m.end(info);
        }
        let s = &i.stats;
        let st = [s.rx_packets, s.tx_packets, s.rx_bytes, s.tx_bytes, s.rx_errors, s.tx_errors, s.rx_dropped, s.tx_dropped, s.rx_multicast];
        let mut v32 = Vec::with_capacity(24 * 4);
        let mut v64 = Vec::with_capacity(24 * 8);
        for k in 0..24 {
            let x = st.get(k).copied().unwrap_or(0);
            v32.extend_from_slice(&(x as u32).to_ne_bytes());
            v64.extend_from_slice(&x.to_ne_bytes());
        }
        m.attr(IFLA_STATS, &v32);
        m.attr(IFLA_STATS64, &v64);
        m.done()
    }
}

pub fn cstr(v: &[u8]) -> alloc::string::String {
    let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
    alloc::string::String::from_utf8_lossy(&v[..end]).into_owned()
}

fn addr4_msg(i: &Iface, a: &super::iface::V4Addr, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Msg::new(RTM_NEWADDR, flags, seq, pid);
    let scope = if i.index == LO { RT_SCOPE_HOST } else { RT_SCOPE_UNIVERSE };
    m.put(&[AF_INET as u8, a.plen, IFA_F_PERMANENT as u8, scope]);
    m.put(&i.index.to_ne_bytes());
    m.attr(IFA_ADDRESS, &a.ip);
    m.attr(IFA_LOCAL, &a.ip);
    if a.plen < 31 && a.bcast != [0; 4] && i.index != LO { m.attr(IFA_BROADCAST, &a.bcast); }
    m.attr_str(IFA_LABEL, &i.name);
    m.attr_u32(IFA_FLAGS, if a.dynamic { 0 } else { IFA_F_PERMANENT });
    let mut ci = Vec::new();
    for x in [u32::MAX, u32::MAX, 0, 0] { ci.extend_from_slice(&x.to_ne_bytes()); }
    m.attr(IFA_CACHEINFO, &ci);
    m.done()
}

fn addr6_msg(i: &Iface, a: &super::iface::V6Addr, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Msg::new(RTM_NEWADDR, flags, seq, pid);
    let mut f = 0;
    if a.valid_until.is_none() { f |= IFA_F_PERMANENT; }
    match a.dad { Dad::Tentative { .. } => f |= IFA_F_TENTATIVE, Dad::Failed => f |= IFA_F_DADFAILED | IFA_F_TENTATIVE, Dad::Preferred => {} }
    if a.deprecated() { f |= IFA_F_DEPRECATED; }
    m.put(&[AF_INET6 as u8, a.plen, f as u8, a.scope()]);
    m.put(&i.index.to_ne_bytes());
    m.attr(IFA_ADDRESS, &a.ip);
    m.attr_u32(IFA_FLAGS, f);
    let now = timer::ticks();
    let left = |t: Option<u64>| t.map(|t| (t.saturating_sub(now) / timer::ms_to_ticks(1000).max(1)) as u32).unwrap_or(u32::MAX);
    let mut ci = Vec::new();
    for x in [left(a.pref_until), left(a.valid_until), 0, 0] { ci.extend_from_slice(&x.to_ne_bytes()); }
    m.attr(IFA_CACHEINFO, &ci);
    m.done()
}

fn route_msg(r: &Route, ty: u16, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut m = Msg::new(ty, flags, seq, pid);
    let fam = if r.is_v4() { AF_INET } else { AF_INET6 } as u8;
    let scope = if r.gw.is_some() { RT_SCOPE_UNIVERSE } else if r.scope == RT_SCOPE_HOST { RT_SCOPE_HOST } else if r.is_v4() { RT_SCOPE_LINK } else { RT_SCOPE_UNIVERSE };
    m.put(&[fam, r.family_plen(), 0, 0, RT_TABLE_MAIN, r.proto, scope, RTN_UNICAST]);
    m.put(&0u32.to_ne_bytes());
    m.attr_u32(RTA_TABLE, RT_TABLE_MAIN as u32);
    if r.family_plen() > 0 { m.attr(RTA_DST, &addr_bytes(&r.dst)); }
    if let Some(g) = r.gw { m.attr(RTA_GATEWAY, &addr_bytes(&g)); }
    if let Some(s) = r.prefsrc { m.attr(RTA_PREFSRC, &addr_bytes(&s)); }
    if r.metric != 0 || !r.is_v4() { m.attr_u32(RTA_PRIORITY, r.metric); }
    m.attr_u32(RTA_OIF, r.ifindex);
    let _ = RTPROT_KERNEL;
    m.done()
}
