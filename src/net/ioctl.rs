//! Socket ioctls: the interface and routing requests `ifconfig`, `route`, `arp`,
//! udhcpc and other classic tools make (struct ifreq, rtentry, in6_rtmsg, arpreq),
//! and SIOCINQ / SIOCOUTQ. Setting an IPv4 address by hand stops the kernel DHCP client
//! on that interface.
use super::addr::*;
use super::iface::*;
use super::route::{Route, RTPROT_BOOT, RT_SCOPE_LINK, RT_SCOPE_UNIVERSE};
use super::socket::Kind;
use super::{Net, SockRef};
use crate::syscall::errno::*;
use crate::syscall::{copy_to_user, read_user, user_bytes, write_user};
use alloc::vec::Vec;

const SIOCADDRT: u64 = 0x890B;
const SIOCDELRT: u64 = 0x890C;
const SIOCGIFNAME: u64 = 0x8910;
const SIOCGIFCONF: u64 = 0x8912;
const SIOCGIFFLAGS: u64 = 0x8913;
const SIOCSIFFLAGS: u64 = 0x8914;
const SIOCGIFADDR: u64 = 0x8915;
const SIOCSIFADDR: u64 = 0x8916;
const SIOCGIFDSTADDR: u64 = 0x8917;
const SIOCSIFDSTADDR: u64 = 0x8918;
const SIOCGIFBRDADDR: u64 = 0x8919;
const SIOCSIFBRDADDR: u64 = 0x891a;
const SIOCGIFNETMASK: u64 = 0x891b;
const SIOCSIFNETMASK: u64 = 0x891c;
const SIOCGIFMETRIC: u64 = 0x891d;
const SIOCSIFMETRIC: u64 = 0x891e;
const SIOCGIFMTU: u64 = 0x8921;
const SIOCSIFMTU: u64 = 0x8922;
const SIOCSIFNAME: u64 = 0x8923;
const SIOCSIFHWADDR: u64 = 0x8924;
const SIOCGIFHWADDR: u64 = 0x8927;
const SIOCADDMULTI: u64 = 0x8931;
const SIOCDELMULTI: u64 = 0x8932;
const SIOCGIFINDEX: u64 = 0x8933;
const SIOCDIFADDR: u64 = 0x8936;
const SIOCGIFTXQLEN: u64 = 0x8942;
const SIOCSIFTXQLEN: u64 = 0x8943;
const SIOCETHTOOL: u64 = 0x8946;
const SIOCGMIIPHY: u64 = 0x8947;
const SIOCDARP: u64 = 0x8953;
const SIOCGARP: u64 = 0x8954;
const SIOCSARP: u64 = 0x8955;
const SIOCGIFMAP: u64 = 0x8970;
const SIOCSIFMAP: u64 = 0x8971;
const SIOCATMARK: u64 = 0x8905;
const SIOCGSTAMP: u64 = 0x8906;
const SIOCOUTQ: u64 = 0x5411;
const SIOCINQ: u64 = 0x541B;

const RTF_UP: u16 = 0x1;
const RTF_GATEWAY: u16 = 0x2;
const RTF_HOST: u16 = 0x4;
const ATF_COM: u32 = 0x02;
const ATF_PERM: u32 = 0x04;

fn sin(ip: Ip) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..2].copy_from_slice(&AF_INET.to_ne_bytes());
    b[4..8].copy_from_slice(&ip);
    b
}

fn sin_ip(b: &[u8]) -> Option<Ip> {
    (b.len() >= 8 && u16::from_ne_bytes([b[0], b[1]]) == AF_INET).then(|| b[4..8].try_into().unwrap())
}

fn ifr_name(r: &[u8; 40]) -> alloc::string::String {
    let end = r[..16].iter().position(|&b| b == 0).unwrap_or(16);
    alloc::string::String::from_utf8_lossy(&r[..end]).into_owned()
}

pub fn ioctl(h: &SockRef, cmd: u64, arg: u64) -> Result<u64, i64> {
    let id = h.id;
    let changes = matches!(cmd, SIOCADDRT | SIOCDELRT | SIOCSARP | SIOCDARP | SIOCSIFFLAGS | SIOCSIFADDR | SIOCDIFADDR | SIOCSIFDSTADDR | SIOCSIFBRDADDR
        | SIOCSIFNETMASK | SIOCSIFMETRIC | SIOCSIFMTU | SIOCSIFHWADDR | SIOCSIFTXQLEN | SIOCSIFMAP | SIOCSIFNAME | SIOCADDMULTI | SIOCDELMULTI);
    if changes && !super::ns::capable(&h.ns, crate::cred::CAP_NET_ADMIN) { return Err(EPERM); }
    let r = run(h, id, cmd, arg);
    if changes { h.poll(); }
    r
}

fn run(h: &SockRef, id: u32, cmd: u64, arg: u64) -> Result<u64, i64> {
    match cmd {
        SIOCINQ | SIOCOUTQ => {
            let v = h.with(|n| {
                let s = n.sock(id)?;
                Ok(match &s.kind {
                    Kind::Tcp(t) if s.listening.is_some() => return Err(EINVAL),
                    Kind::Tcp(t) => if cmd == SIOCINQ { t.rx_queued() } else { t.tx_queued() },
                    _ if cmd == SIOCINQ => s.rxq.front().map(|d| d.data.len()).unwrap_or(0),
                    _ => 0,
                })
            })?;
            write_user(arg, v as i32)?;
            Ok(0)
        }
        SIOCATMARK => { write_user(arg, 0i32)?; Ok(0) }
        SIOCGSTAMP => Err(ENOENT),
        SIOCGIFCONF => ifconf(h, arg),
        SIOCADDRT | SIOCDELRT => {
            let (family, _) = super::socket::family_of(h);
            if family == AF_INET6 { route6(h, cmd, arg) } else { route4(h, cmd, arg) }
        }
        SIOCSARP | SIOCDARP | SIOCGARP => arp(h, cmd, arg),
        SIOCETHTOOL | SIOCGMIIPHY => Err(EOPNOTSUPP),
        SIOCSIFADDR | SIOCDIFADDR if super::socket::family_of(h).0 == AF_INET6 => addr6(h, cmd, arg),
        0x8900..=0x89ff => ifreq(h, cmd, arg),
        _ => Err(ENOTTY),
    }
}

/// SIOCGIFCONF: an ifreq (name + IPv4 address) per IPv4 address of each interface
/// that is up. A null buffer asks for the size needed.
fn ifconf(h: &SockRef, arg: u64) -> Result<u64, i64> {
    let [len_word, buf]: [u64; 2] = read_user(arg)?;
    let len = len_word as u32 as i32;
    let entries: Vec<[u8; 40]> = h.with(|n| {
        let mut v = Vec::new();
        for i in n.ifaces.iter().filter(|i| i.up()) {
            for a in &i.v4 {
                let mut r = [0u8; 40];
                r[..i.name.len().min(15)].copy_from_slice(&i.name.as_bytes()[..i.name.len().min(15)]);
                r[16..32].copy_from_slice(&sin(a.ip));
                v.push(r);
            }
        }
        Ok(v)
    })?;
    if buf == 0 {
        write_user(arg, (entries.len() * 40) as i32)?;
        return Ok(0);
    }
    let fit = (len.max(0) as usize / 40).min(entries.len());
    for (k, e) in entries.iter().take(fit).enumerate() { copy_to_user(buf + 40 * k as u64, e)?; }
    write_user(arg, (fit * 40) as i32)?;
    Ok(0)
}

fn ifreq(h: &SockRef, cmd: u64, arg: u64) -> Result<u64, i64> {
    let mut r: [u8; 40] = read_user(arg)?;
    let name = ifr_name(&r);
    let ret = h.with(|n| {
        if cmd == SIOCGIFNAME {
            let index = i32::from_ne_bytes(r[16..20].try_into().unwrap()) as u32;
            let i = n.iface(index).ok_or(ENODEV)?;
            r[..16].fill(0);
            r[..i.name.len().min(15)].copy_from_slice(&i.name.as_bytes()[..i.name.len().min(15)]);
            return Ok(true);
        }
        let index = n.iface_by_name(&name).ok_or(ENODEV)?.index;
        let data = &mut r[16..];
        let set_ip = |b: &[u8]| sin_ip(b).ok_or(EINVAL);
        match cmd {
            SIOCGIFINDEX => { data[..4].copy_from_slice(&(index as i32).to_ne_bytes()); }
            SIOCGIFFLAGS => { let f = n.iface(index).unwrap().report_flags() as u16; data[..2].copy_from_slice(&f.to_ne_bytes()); }
            SIOCSIFFLAGS => {
                let f = u16::from_ne_bytes([data[0], data[1]]) as u32;
                n.set_up(index, f & IFF_UP != 0)?;
                let i = n.iface_mut(index).unwrap();
                let was_p = i.flags & IFF_PROMISC != 0;
                i.flags = (i.flags & !(IFF_NOARP | IFF_ALLMULTI | IFF_PROMISC)) | (f & (IFF_NOARP | IFF_ALLMULTI | IFF_PROMISC));
                let now_p = f & IFF_PROMISC != 0;
                if was_p != now_p { n.set_promisc(index, now_p); }
            }
            SIOCGIFADDR | SIOCGIFDSTADDR => {
                let a = n.iface(index).unwrap().v4.first().ok_or(EADDRNOTAVAIL)?.ip;
                data[..16].copy_from_slice(&sin(a));
            }
            SIOCGIFNETMASK => {
                let a = n.iface(index).unwrap().v4.first().ok_or(EADDRNOTAVAIL)?;
                data[..16].copy_from_slice(&sin(v4_mask(a.plen)));
            }
            SIOCGIFBRDADDR => {
                let a = n.iface(index).unwrap().v4.first().ok_or(EADDRNOTAVAIL)?;
                data[..16].copy_from_slice(&sin(a.bcast));
            }
            SIOCSIFADDR => {
                // Replace the primary address (ifconfig eth0 A.B.C.D); 0.0.0.0 removes it.
                let ip = set_ip(data)?;
                n.manual_config(index);
                let old = n.iface(index).unwrap().v4.first().cloned();
                if let Some(o) = &old { n.del_addr4(index, o.ip)?; }
                if ip != [0; 4] {
                    // Classful default netmask, as Linux uses before SIOCSIFNETMASK.
                    let plen = old.as_ref().map(|o| o.plen).unwrap_or(match ip[0] { 0..=127 => 8, 128..=191 => 16, _ => 24 });
                    n.add_addr4(index, ip, plen, None, false)?;
                    if !n.iface(index).unwrap().up() { n.set_up(index, true)?; }
                }
            }
            SIOCSIFNETMASK => {
                let m = set_ip(data)?;
                let a = n.iface(index).unwrap().v4.first().cloned().ok_or(EADDRNOTAVAIL)?;
                n.manual_config(index);
                n.del_addr4(index, a.ip)?;
                n.add_addr4(index, a.ip, v4_plen(m), None, false)?;
            }
            SIOCSIFBRDADDR => {
                let b = set_ip(data)?;
                let a = n.iface(index).unwrap().v4.first().cloned().ok_or(EADDRNOTAVAIL)?;
                n.add_addr4(index, a.ip, a.plen, Some(b), a.dynamic)?;
            }
            SIOCSIFDSTADDR => return Err(EOPNOTSUPP),
            SIOCGIFMTU => { data[..4].copy_from_slice(&(n.iface(index).unwrap().mtu as i32).to_ne_bytes()); }
            SIOCSIFMTU => { let m = i32::from_ne_bytes(data[..4].try_into().unwrap()); n.set_mtu(index, m.max(0) as usize)?; }
            SIOCGIFMETRIC => { data[..4].fill(0); }
            SIOCSIFMETRIC => {}
            SIOCGIFHWADDR => {
                let i = n.iface(index).unwrap();
                data[..16].fill(0);
                data[..2].copy_from_slice(&i.hatype().to_ne_bytes());
                data[2..8].copy_from_slice(&i.mac);
            }
            SIOCSIFHWADDR => {
                if u16::from_ne_bytes([data[0], data[1]]) != super::iface::ARPHRD_ETHER { return Err(EINVAL); }
                n.set_mac(index, data[2..8].try_into().unwrap())?;
            }
            SIOCGIFTXQLEN => { data[..4].copy_from_slice(&(n.iface(index).unwrap().txqlen as i32).to_ne_bytes()); }
            SIOCSIFTXQLEN => { let q = i32::from_ne_bytes(data[..4].try_into().unwrap()); n.iface_mut(index).unwrap().txqlen = q.max(0) as u32; }
            SIOCGIFMAP => { data.fill(0); }
            SIOCSIFMAP => return Err(EOPNOTSUPP),
            SIOCSIFNAME => {
                let end = data[..16].iter().position(|&b| b == 0).unwrap_or(16);
                let new = alloc::string::String::from_utf8_lossy(&data[..end]).into_owned();
                n.rename(index, &new)?;
            }
            SIOCADDMULTI | SIOCDELMULTI => {}
            _ => return Err(ENOTTY),
        }
        Ok(matches!(cmd, SIOCGIFINDEX | SIOCGIFFLAGS | SIOCGIFADDR | SIOCGIFDSTADDR | SIOCGIFNETMASK | SIOCGIFBRDADDR
            | SIOCGIFMTU | SIOCGIFMETRIC | SIOCGIFHWADDR | SIOCGIFTXQLEN | SIOCGIFMAP))
    })?;
    if ret { copy_to_user(arg, &r)?; }
    Ok(0)
}

/// SIOCSIFADDR / SIOCDIFADDR on an AF_INET6 socket: struct in6_ifreq.
fn addr6(h: &SockRef, cmd: u64, arg: u64) -> Result<u64, i64> {
    let b = user_bytes(arg, 24)?;
    let ip: Ip6 = b[..16].try_into().unwrap();
    let plen = u32::from_ne_bytes(b[16..20].try_into().unwrap()).min(128) as u8;
    let index = i32::from_ne_bytes(b[20..24].try_into().unwrap()) as u32;
    h.with(|n| if cmd == SIOCSIFADDR { n.add_addr6(index, ip, plen, false, false, None, None) } else { n.del_addr6(index, &ip) })?;
    Ok(0)
}

/// SIOCADDRT / SIOCDELRT with struct rtentry (IPv4).
fn route4(h: &SockRef, cmd: u64, arg: u64) -> Result<u64, i64> {
    let b = user_bytes(arg, 120)?;
    let dst = sin_ip(&b[8..24]).ok_or(EAFNOSUPPORT)?;
    let gw = sin_ip(&b[24..40]).unwrap_or([0; 4]);
    let mask = sin_ip(&b[40..56]).unwrap_or([0; 4]);
    let flags = u16::from_ne_bytes([b[56], b[57]]);
    let metric = i16::from_ne_bytes([b[80], b[81]]).max(1) as u32 - 1; // route(8) passes metric + 1
    let devp = u64::from_ne_bytes(b[88..96].try_into().unwrap());
    let dev = if devp != 0 { Some(crate::syscall::read_cstr(devp, 16)?) } else { None };
    let plen = if flags & RTF_HOST != 0 { 32 } else { v4_plen(mask) };
    let gw = (flags & RTF_GATEWAY != 0 && gw != [0; 4]).then(|| mapped(gw));
    h.with(|n| {
        let index = match &dev {
            Some(d) => Some(n.iface_by_name(d).ok_or(ENODEV)?.index),
            None => None,
        };
        if cmd == SIOCDELRT { return n.del_route(&mapped(dst), 96 + plen, gw, index, None); }
        let index = match index { Some(i) => i, None => n.iface_for_gateway(&gw.ok_or(EINVAL)?).ok_or(ENETUNREACH)? };
        let r = Route::new(mapped(dst), 96 + plen, gw, index, metric, RTPROT_BOOT, if gw.is_some() { RT_SCOPE_UNIVERSE } else { RT_SCOPE_LINK });
        let _ = RTF_UP;
        n.add_route(r, false)
    })?;
    Ok(0)
}

/// SIOCADDRT / SIOCDELRT on an AF_INET6 socket: struct in6_rtmsg.
fn route6(h: &SockRef, cmd: u64, arg: u64) -> Result<u64, i64> {
    let b = user_bytes(arg, 80)?;
    let dst: Ip6 = b[..16].try_into().unwrap();
    let gw: Ip6 = b[32..48].try_into().unwrap();
    let plen = u16::from_ne_bytes([b[52], b[53]]).min(128) as u8;
    let metric = u32::from_ne_bytes(b[56..60].try_into().unwrap());
    let flags = u32::from_ne_bytes(b[72..76].try_into().unwrap());
    let index = i32::from_ne_bytes(b[76..80].try_into().unwrap()) as u32;
    let gw = (flags & RTF_GATEWAY as u32 != 0 && gw != ANY6).then_some(gw);
    h.with(|n: &mut Net| {
        let index = if index != 0 { Some(index) } else { None };
        if cmd == SIOCDELRT { return n.del_route(&dst, plen, gw, index, None); }
        let index = match index { Some(i) => i, None => n.iface_for_gateway(&gw.ok_or(EINVAL)?).ok_or(ENETUNREACH)? };
        let r = Route::new(dst, plen, gw, index, if metric == 0 { 1024 } else { metric }, RTPROT_BOOT, RT_SCOPE_UNIVERSE);
        n.add_route(r, false)
    })?;
    Ok(0)
}

/// SIOCSARP / SIOCDARP / SIOCGARP with struct arpreq.
fn arp(h: &SockRef, cmd: u64, arg: u64) -> Result<u64, i64> {
    let mut b: [u8; 68] = read_user(arg)?;
    let ip = sin_ip(&b[..16]).ok_or(EAFNOSUPPORT)?;
    let end = b[52..68].iter().position(|&c| c == 0).unwrap_or(16);
    let dev = alloc::string::String::from_utf8_lossy(&b[52..52 + end]).into_owned();
    let found = h.with(|n| {
        let index = if dev.is_empty() {
            n.iface_for_gateway(&mapped(ip)).ok_or(ENXIO)?
        } else { n.iface_by_name(&dev).ok_or(ENODEV)?.index };
        match cmd {
            SIOCSARP => {
                let mac: [u8; 6] = b[18..24].try_into().unwrap();
                n.neigh_set_static(index, mapped(ip), mac);
                Ok(None)
            }
            SIOCDARP => n.neigh.remove(&(index, mapped(ip))).map(|_| None).ok_or(ENXIO),
            _ => {
                let e = n.neigh.get(&(index, mapped(ip))).ok_or(ENXIO)?;
                let mac = e.mac.ok_or(ENXIO)?;
                Ok(Some((mac, if e.permanent { ATF_PERM | ATF_COM } else { ATF_COM })))
            }
        }
    })?;
    if let Some((mac, flags)) = found {
        b[16..18].copy_from_slice(&ARPHRD_ETHER.to_ne_bytes());
        b[18..24].copy_from_slice(&mac);
        b[32..36].copy_from_slice(&flags.to_ne_bytes());
        copy_to_user(arg, &b)?;
    }
    Ok(0)
}
