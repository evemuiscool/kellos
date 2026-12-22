//! The socket system calls for the IP stack's sockets (AF_INET, AF_INET6, AF_PACKET,
//! AF_NETLINK; AF_UNIX ones go to unix.rs): sockaddr conversion, blocking (with
//! O_NONBLOCK / MSG_DONTWAIT, SO_RCVTIMEO / SO_SNDTIMEO, and signals), msghdr with
//! control messages, and socket options.
use super::addr::*;
use super::socket::{self as so, Recv, SockAddr, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK, MSG_TRUNC, MSG_WAITALL, MSG_CTRUNC};
use super::{ns, tcp, SockRef};
use crate::process;
use crate::syscall::errno::*;
use crate::syscall::{check_user, copy_to_user, read_user, user_bytes, write_user, SysResult};
use crate::vfs::sockfs::socket_file;
use crate::vfs::syscalls::{get_file, install_fd, socket_of};
use crate::vfs::O_NONBLOCK;
use alloc::vec::Vec;

const SOCK_CLOEXEC: u64 = 0o2000000;
const SOCK_NONBLOCK: u64 = 0o4000;

const SOL_SOCKET: u64 = 1;
const SOL_IP: u64 = 0;
const SOL_TCP: u64 = 6;
const SOL_UDP: u64 = 17;
const SOL_IPV6: u64 = 41;
const SOL_ICMPV6: u64 = 58;
const SOL_RAW: u64 = 255;
const SOL_PACKET: u64 = 263;
const SOL_NETLINK: u64 = 270;

// ---------------- addresses ----------------

/// Read a socket address from user memory.
pub fn read_addr(addr: u64, len: u64) -> Result<SockAddr, i64> {
    if len < 2 { return Err(EINVAL); }
    let len = len.min(128);
    let b = user_bytes(addr, len)?;
    let family = u16::from_ne_bytes([b[0], b[1]]);
    match family {
        AF_UNSPEC => Ok(SockAddr::Unspec),
        AF_INET => {
            if b.len() < 16 { return Err(EINVAL); }
            Ok(SockAddr::Inet { addr: mapped(b[4..8].try_into().unwrap()), port: u16::from_be_bytes([b[2], b[3]]), scope: 0, v6: false })
        }
        AF_INET6 => {
            if b.len() < 24 { return Err(EINVAL); }
            let scope = if b.len() >= 28 { u32::from_ne_bytes(b[24..28].try_into().unwrap()) } else { 0 };
            Ok(SockAddr::Inet { addr: b[8..24].try_into().unwrap(), port: u16::from_be_bytes([b[2], b[3]]), scope, v6: true })
        }
        AF_PACKET => {
            if b.len() < 12 { return Err(EINVAL); }
            let mut mac = [0u8; 6];
            let halen = b.get(11).copied().unwrap_or(0) as usize;
            if b.len() >= 20 { mac[..halen.min(6)].copy_from_slice(&b[12..12 + halen.min(6)]); }
            Ok(SockAddr::Packet {
                proto: u16::from_be_bytes([b[2], b[3]]), ifindex: u32::from_ne_bytes(b[4..8].try_into().unwrap()),
                hatype: u16::from_ne_bytes([b[8], b[9]]), pkttype: b[10], mac,
            })
        }
        AF_NETLINK => {
            if b.len() < 12 { return Err(EINVAL); }
            Ok(SockAddr::Netlink { pid: u32::from_ne_bytes(b[4..8].try_into().unwrap()), groups: u32::from_ne_bytes(b[8..12].try_into().unwrap()) })
        }
        _ => Err(EAFNOSUPPORT),
    }
}

/// The bytes of a sockaddr for `a`.
pub fn addr_bytes(a: &SockAddr) -> Vec<u8> {
    match *a {
        SockAddr::Unspec => alloc::vec![0, 0],
        SockAddr::Inet { addr, port, scope, v6 } => {
            if !v6 {
                let mut b = alloc::vec![0u8; 16];
                b[..2].copy_from_slice(&AF_INET.to_ne_bytes());
                b[2..4].copy_from_slice(&port.to_be_bytes());
                b[4..8].copy_from_slice(&v4(&addr).unwrap_or([0; 4]));
                b
            } else {
                let mut b = alloc::vec![0u8; 28];
                b[..2].copy_from_slice(&AF_INET6.to_ne_bytes());
                b[2..4].copy_from_slice(&port.to_be_bytes());
                // An AF_INET6 socket shows IPv4 peers as ::ffff:a.b.c.d (and 0.0.0.0 bound as ::).
                let a = if addr == ANY4 { ANY6 } else { addr };
                b[8..24].copy_from_slice(&a);
                b[24..28].copy_from_slice(&scope.to_ne_bytes());
                b
            }
        }
        SockAddr::Packet { proto, ifindex, hatype, pkttype, mac } => {
            let mut b = alloc::vec![0u8; 20];
            b[..2].copy_from_slice(&AF_PACKET.to_ne_bytes());
            b[2..4].copy_from_slice(&proto.to_be_bytes());
            b[4..8].copy_from_slice(&ifindex.to_ne_bytes());
            b[8..10].copy_from_slice(&hatype.to_ne_bytes());
            b[10] = pkttype;
            b[11] = 6;
            b[12..18].copy_from_slice(&mac);
            b
        }
        SockAddr::Netlink { pid, groups } => {
            let mut b = alloc::vec![0u8; 12];
            b[..2].copy_from_slice(&AF_NETLINK.to_ne_bytes());
            b[4..8].copy_from_slice(&pid.to_ne_bytes());
            b[8..12].copy_from_slice(&groups.to_ne_bytes());
            b
        }
    }
}

/// Write `a` to user `addr`, its length to `*lenp` (truncated to the space given, the
/// full length reported, like Linux).
pub fn write_addr(addr: u64, lenp: u64, a: &SockAddr) -> Result<(), i64> {
    if addr == 0 || lenp == 0 { return Ok(()); }
    let b = addr_bytes(a);
    let avail: u32 = read_user(lenp)?;
    if (avail as i32) < 0 { return Err(EINVAL); }
    let n = (avail as usize).min(b.len());
    copy_to_user(addr, &b[..n])?;
    write_user(lenp, b.len() as u32)?;
    Ok(())
}

// ---------------- blocking ----------------

/// Is the socket file non-blocking (or the call MSG_DONTWAIT)?
fn nonblock(fd: u64, flags: u32) -> bool {
    flags & MSG_DONTWAIT != 0 || get_file(fd).map(|f| f.flags() & O_NONBLOCK != 0).unwrap_or(false)
}

/// Block until `f` produces a value, `timeout_ms` passes (EAGAIN), or a signal with a
/// handler arrives (restarted under SA_RESTART unless there is a timeout, like Linux).
/// Sleeps on the network wait queue, running the stack before each check.
pub fn wait<T>(h: &SockRef, timeout_ms: u64, mut f: impl FnMut() -> Result<Option<T>, i64>) -> Result<T, i64> {
    let deadline = (timeout_ms != 0).then(|| crate::time::monotonic_ns().saturating_add(timeout_ms.saturating_mul(1_000_000)));
    let intr = if timeout_ms == 0 { ERESTARTSYS } else { EINTR };
    let mut out = None;
    let done = process::wait_interruptible(&[&super::NET_WQ], deadline, intr, || {
        h.poll();
        match f() {
            Ok(None) => false,
            r => { out = Some(r); true }
        }
    })?;
    match out {
        Some(r) if done => r.map(|v| v.unwrap()),
        _ => Err(EAGAIN),
    }
}

fn once_or_wait<T>(h: &SockRef, nb: bool, timeout: u64, mut f: impl FnMut() -> Result<Option<T>, i64>) -> Result<T, i64> {
    if nb {
        h.poll();
        return f()?.ok_or(EAGAIN);
    }
    wait(h, timeout, f)
}

/// Send all of `data` (stream sockets may take it in pieces), raising SIGPIPE on a
/// broken connection unless MSG_NOSIGNAL.
pub fn sock_send(h: &SockRef, data: &[u8], to: Option<SockAddr>, flags: u32, nb: bool, src: Option<(Addr, u32)>) -> SysResult {
    let (_, sndtimeo) = so::timeouts(h);
    let mut sent = 0;
    loop {
        let r = once_or_wait(h, nb, sndtimeo, || so::send(h, &data[sent..], to, flags, src));
        match r {
            Ok(n) => {
                sent += n;
                if sent >= data.len() || n == 0 { break; }
            }
            Err(e) if sent > 0 && (e == EAGAIN || e == EINTR || e == ERESTARTSYS) => break, // partial send
            Err(EPIPE) => {
                if flags & MSG_NOSIGNAL == 0 { process::kill_thread(process::current_pid(), process::SIGPIPE); }
                return Err(EPIPE);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(sent as u64)
}

/// Receive (MSG_WAITALL on streams waits for the whole buffer).
pub fn sock_recv(h: &SockRef, out: &mut [u8], flags: u32, nb: bool) -> Result<Recv, i64> {
    let (rcvtimeo, _) = so::timeouts(h);
    let (_, ty) = so::family_of(h);
    let mut r = once_or_wait(h, nb, rcvtimeo, || so::recv(h, out, flags))?;
    if flags & MSG_WAITALL != 0 && ty == so::SOCK_STREAM && flags & MSG_PEEK == 0 {
        while r.n > 0 && r.n < out.len() {
            match once_or_wait(h, nb, rcvtimeo, || so::recv(h, &mut out[r.n..], flags)) {
                Ok(m) if m.n > 0 => { r.n += m.n; r.full = r.n; }
                _ => break,
            }
        }
    }
    Ok(r)
}

// ---------------- the calls ----------------

pub fn sys_socket(domain: u64, ty: u64, proto: u64) -> SysResult {
    let h = so::socket(&ns::current(), domain as u16, (ty & !(SOCK_CLOEXEC | SOCK_NONBLOCK)) as u32, proto as u32)?;
    let f = socket_file(h.clone(), (ty & SOCK_NONBLOCK) as u32);
    so::set_ino(&h, f.inode.ino);
    install_fd(f, ty & SOCK_CLOEXEC != 0, 0)
}

pub fn sys_connect(fd: u64, addr: u64, len: u64) -> SysResult {
    let h = socket_of(fd)?;
    let a = read_addr(addr, len)?;
    if so::connect(&h, a)? { return Ok(0); }
    if nonblock(fd, 0) { return Err(EINPROGRESS); }
    // TCP: wait for the handshake (timeouts come from the retransmission limit).
    let (_, sndtimeo) = so::timeouts(&h);
    wait(&h, sndtimeo, || so::connect_result(&h)).map(|_| 0).map_err(|e| match e {
        ERESTARTSYS => EINTR, // connect() is never restarted (the attempt continues)
        EAGAIN if sndtimeo != 0 => EINPROGRESS,
        e => e,
    })
}

pub fn sys_bind(fd: u64, addr: u64, len: u64) -> SysResult {
    let h = socket_of(fd)?;
    so::bind(&h, read_addr(addr, len)?).map(|_| 0)
}

pub fn sys_listen(fd: u64, backlog: u64) -> SysResult {
    so::listen(&socket_of(fd)?, backlog as i32 as i64).map(|_| 0)
}

pub fn sys_accept4(fd: u64, addr: u64, lenp: u64, flags: u64) -> SysResult {
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 { return Err(EINVAL); }
    let h = socket_of(fd)?;
    let (rcvtimeo, _) = so::timeouts(&h);
    let c = once_or_wait(&h, nonblock(fd, 0), rcvtimeo, || so::accept(&h))?;
    let file = socket_file(c.clone(), (flags & SOCK_NONBLOCK) as u32); // dropping it on error closes the connection
    so::set_ino(&c, file.inode.ino);
    if addr != 0 { write_addr(addr, lenp, &so::getname(&c, true).unwrap_or(SockAddr::Unspec))?; }
    install_fd(file, flags & SOCK_CLOEXEC != 0, 0)
}

pub fn sys_sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    let h = socket_of(fd)?;
    let to = if addr != 0 { Some(read_addr(addr, alen)?) } else { None };
    let nb = nonblock(fd, flags as u32);
    if len > 64 << 20 { return Err(EMSGSIZE); }
    let data = user_bytes(buf, len)?;
    sock_send(&h, &data, to, flags as u32, nb, None)
}

pub fn sys_recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    let h = socket_of(fd)?;
    check_user(buf, len, true)?;
    let mut out = alloc::vec![0u8; len.min(1 << 20) as usize];
    let r = sock_recv(&h, &mut out, flags as u32, nonblock(fd, flags as u32))?;
    copy_to_user(buf, &out[..r.n])?;
    if addr != 0 && r.from != SockAddr::Unspec { write_addr(addr, alen, &r.from)?; } else if alen != 0 && addr != 0 { write_user(alen, 0u32)?; }
    Ok(if flags as u32 & MSG_TRUNC != 0 { r.full } else { r.n } as u64)
}

/// (name ptr, name len, iovecs, control ptr, control len) from a user `struct msghdr`.
fn read_msghdr(msg: u64) -> Result<(u64, u64, Vec<(u64, u64)>, u64, u64), i64> {
    let h: [u64; 7] = read_user(msg)?;
    let (name, namelen, iov, iovlen, ctl, ctllen) = (h[0], h[1] & 0xffff_ffff, h[2], h[3], h[4], h[5]);
    if iovlen > 1024 { return Err(EMSGSIZE); }
    let mut v = Vec::new();
    for i in 0..iovlen {
        let [base, len]: [u64; 2] = read_user(iov + i * 16)?;
        v.push((base, len));
    }
    Ok((name, namelen, v, ctl, ctllen))
}

pub fn sys_sendmsg(fd: u64, msg: u64, flags: u64) -> SysResult {
    let h = socket_of(fd)?;
    let (name, namelen, iov, ctl, ctllen) = read_msghdr(msg)?;
    let to = if name != 0 && namelen > 0 { Some(read_addr(name, namelen)?) } else { None };
    if iov.iter().fold(0u64, |a, v| a.saturating_add(v.1)) > 64 << 20 { return Err(EMSGSIZE); }
    let mut data = Vec::new();
    for (base, len) in iov { data.extend_from_slice(&user_bytes(base, len)?); }
    // Control messages: IP_PKTINFO / IPV6_PKTINFO choose the source address.
    let mut src = None;
    if ctl != 0 && ctllen >= 16 {
        let c = user_bytes(ctl, ctllen.min(4096))?;
        let mut off = 0;
        while off + 16 <= c.len() {
            let len = u64::from_ne_bytes(c[off..off + 8].try_into().unwrap()) as usize;
            let level = i32::from_ne_bytes(c[off + 8..off + 12].try_into().unwrap()) as u64;
            let ty = i32::from_ne_bytes(c[off + 12..off + 16].try_into().unwrap());
            if len < 16 || len > c.len() - off { break; }
            let d = &c[off + 16..off + len];
            match (level, ty) {
                (SOL_IP, 8) if d.len() >= 12 => {
                    // struct in_pktinfo { int ifindex; in_addr spec_dst; in_addr addr; }
                    let ifindex = u32::from_ne_bytes(d[..4].try_into().unwrap());
                    let spec: Ip = d[4..8].try_into().unwrap();
                    src = Some((mapped(spec), ifindex));
                }
                (SOL_IPV6, 50) if d.len() >= 20 => {
                    let a: Ip6 = d[..16].try_into().unwrap();
                    src = Some((a, u32::from_ne_bytes(d[16..20].try_into().unwrap())));
                }
                _ => {}
            }
            off += len.next_multiple_of(8); // len <= c.len() - off: no overflow
        }
    }
    sock_send(&h, &data, to, flags as u32, nonblock(fd, flags as u32), src)
}

pub fn sys_recvmsg(fd: u64, msg: u64, flags: u64) -> SysResult {
    let h = socket_of(fd)?;
    let (name, _, iov, ctl, ctllen) = read_msghdr(msg)?;
    let total: u64 = iov.iter().fold(0u64, |a, v| a.saturating_add(v.1));
    let mut buf = alloc::vec![0u8; total.min(1 << 20) as usize];
    let r = sock_recv(&h, &mut buf, flags as u32, nonblock(fd, flags as u32))?;
    let mut off = 0;
    for (base, len) in iov {
        if off >= r.n { break; }
        let k = (len as usize).min(r.n - off);
        copy_to_user(base, &buf[off..off + k])?;
        off += k;
    }
    if name != 0 {
        if r.from != SockAddr::Unspec { write_addr(name, msg + 8, &r.from)?; } else { write_user(msg + 8, 0u32)?; }
    }
    let mut mflags = 0u32;
    if r.full > r.n { mflags |= MSG_TRUNC; }
    // Control messages the socket asked for.
    let cmsgs = control(&h, &r);
    let mut used = 0usize;
    for (level, ty, data) in cmsgs {
        let len = 16 + data.len();
        let space = (len + 7) & !7;
        if ctl == 0 || used + len > ctllen as usize { mflags |= MSG_CTRUNC; break; }
        let mut c = Vec::with_capacity(space);
        c.extend_from_slice(&(len as u64).to_ne_bytes());
        c.extend_from_slice(&level.to_ne_bytes());
        c.extend_from_slice(&ty.to_ne_bytes());
        c.extend_from_slice(&data);
        c.resize(space.min(ctllen as usize - used), 0);
        copy_to_user(ctl + used as u64, &c)?;
        used += c.len();
    }
    write_user(msg + 40, used as u64)?; // msg_controllen
    write_user(msg + 48, mflags)?; // msg_flags
    let _ = MSG_CTRUNC;
    Ok(if flags as u32 & MSG_TRUNC != 0 { r.full } else { r.n } as u64)
}

/// The ancillary data recvmsg() returns, per the socket's options.
fn control(h: &SockRef, r: &Recv) -> Vec<(i32, i32, Vec<u8>)> {
    let opts = h.with(|n| Ok(n.sock(h.id)?.opts.clone())).ok();
    let Some(o) = opts else { return Vec::new() };
    let mut v = Vec::new();
    if o.timestamp {
        let ns = crate::time::realtime_ns();
        let mut t = Vec::new();
        t.extend_from_slice(&((ns / 1_000_000_000) as i64).to_ne_bytes());
        t.extend_from_slice(&(((ns % 1_000_000_000) / 1000) as i64).to_ne_bytes());
        v.push((SOL_SOCKET as i32, 29, t)); // SO_TIMESTAMP
    }
    if is_v4(&r.dst) || r.ll.is_some() {
        if o.pktinfo && r.ll.is_none() {
            let mut d = Vec::new();
            d.extend_from_slice(&r.ifindex.to_ne_bytes());
            d.extend_from_slice(&v4(&r.dst).unwrap_or([0; 4]));
            d.extend_from_slice(&v4(&r.dst).unwrap_or([0; 4]));
            v.push((SOL_IP as i32, 8, d));
        }
        if o.recv_ttl && r.ll.is_none() { v.push((SOL_IP as i32, 2, (r.ttl as i32).to_ne_bytes().to_vec())); }
        if o.recv_tos && r.ll.is_none() { v.push((SOL_IP as i32, 1, alloc::vec![r.tos])); }
    } else {
        if o.recv_pktinfo6 {
            let mut d = r.dst.to_vec();
            d.extend_from_slice(&r.ifindex.to_ne_bytes());
            v.push((SOL_IPV6 as i32, o.pktinfo6_cmsg, d));
        }
        if o.recv_hoplimit { v.push((SOL_IPV6 as i32, o.hoplimit_cmsg, (r.ttl as i32).to_ne_bytes().to_vec())); }
        if o.recv_tclass { v.push((SOL_IPV6 as i32, 67, (r.tos as i32).to_ne_bytes().to_vec())); }
    }
    if let (true, Some(ll)) = (o.auxdata, r.ll) {
        // struct tpacket_auxdata { status, len, snaplen; u16 mac, net; u16 vlan_tci, vlan_tpid }
        let mut d = Vec::new();
        d.extend_from_slice(&0u32.to_ne_bytes()); // TP_STATUS: checksums verified/none to do
        d.extend_from_slice(&(ll.len as u32).to_ne_bytes());
        d.extend_from_slice(&(r.n as u32).to_ne_bytes());
        d.extend_from_slice(&0u16.to_ne_bytes());
        d.extend_from_slice(&14u16.to_ne_bytes());
        d.extend_from_slice(&[0; 4]);
        v.push((SOL_PACKET as i32, 8, d));
    }
    v
}

pub fn sys_getname(fd: u64, addr: u64, lenp: u64, peer: bool) -> SysResult {
    let a = so::getname(&socket_of(fd)?, peer)?;
    write_addr(addr, lenp, &a).map(|_| 0)
}

pub fn sys_shutdown(fd: u64, how: u64) -> SysResult { so::shutdown(&socket_of(fd)?, how).map(|_| 0) }

// ---------------- options ----------------

fn opt_int(v: &[u8]) -> Result<i32, i64> {
    match v.len() {
        0 => Err(EINVAL),
        1..=3 => Ok(v[0] as i32),
        _ => Ok(i32::from_ne_bytes(v[..4].try_into().unwrap())),
    }
}

fn timeval_ms(v: &[u8]) -> Result<u64, i64> {
    if v.len() < 16 { return Err(EINVAL); }
    let sec = i64::from_ne_bytes(v[..8].try_into().unwrap());
    let usec = i64::from_ne_bytes(v[8..16].try_into().unwrap());
    if !(0..1_000_000).contains(&usec) { return Err(EDOM); }
    if sec < 0 { return Ok(0); }
    Ok((sec as u64).saturating_mul(1000).saturating_add((usec as u64).div_ceil(1000)))
}

pub fn sys_setsockopt(fd: u64, level: u64, opt: u64, val: u64, len: u64) -> SysResult {
    let h = socket_of(fd)?;
    let v = user_bytes(val, len.min(256))?;
    let int = || opt_int(&v);
    let id = h.id;
    h.with(|n| {
        let s = n.sock(id)?;
        let fam = s.family;
        let is_tcp = s.is_tcp();
        let o = &mut s.opts;
        match (level, opt) {
            (SOL_SOCKET, 2) => o.reuseaddr = int()? != 0,
            (SOL_SOCKET, 15) => o.reuseport = int()? != 0,
            (SOL_SOCKET, 6) => o.broadcast = int()? != 0,
            (SOL_SOCKET, 32 | 33) if !ns::capable(&h.ns, crate::cred::CAP_NET_ADMIN) => return Err(EPERM),
            (SOL_SOCKET, 7) | (SOL_SOCKET, 32) => o.sndbuf = (int()?.max(0) as usize * 2).clamp(4608, tcp::MAX_BUF),
            (SOL_SOCKET, 8) | (SOL_SOCKET, 33) => o.rcvbuf = (int()?.max(0) as usize * 2).clamp(2304, tcp::MAX_BUF),
            (SOL_SOCKET, 9) => o.ka.on = int()? != 0,
            (SOL_SOCKET, 13) => {
                if v.len() < 8 { return Err(EINVAL); }
                let on = i32::from_ne_bytes(v[..4].try_into().unwrap());
                let secs = i32::from_ne_bytes(v[4..8].try_into().unwrap());
                o.linger = (on != 0).then_some(secs.max(0) as u32);
            }
            (SOL_SOCKET, 20) => o.rcvtimeo_ms = timeval_ms(&v)?,
            (SOL_SOCKET, 21) => o.sndtimeo_ms = timeval_ms(&v)?,
            (SOL_SOCKET, 25) => {
                let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
                let name = core::str::from_utf8(&v[..end]).map_err(|_| EINVAL)?;
                let idx = if name.is_empty() { None } else { Some(n.iface_by_name(name).ok_or(ENODEV)?.index) };
                n.sock(id)?.opts.bind_dev = idx;
                return apply_tcp(n, id);
            }
            (SOL_SOCKET, 62) => {
                let i = int()? as u32;
                if i != 0 && n.iface(i).is_none() { return Err(ENODEV); }
                n.sock(id)?.opts.bind_dev = (i != 0).then_some(i);
            }
            (SOL_SOCKET, 29) | (SOL_SOCKET, 63) => o.timestamp = int()? != 0,
            (SOL_SOCKET, 12) => o.priority = int()? as u32,
            (SOL_SOCKET, 1 | 5 | 10 | 11 | 16 | 18 | 19 | 26 | 27 | 35 | 36 | 40 | 41 | 44 | 46 | 47 | 50 | 51 | 58) => {} // accepted
            (SOL_SOCKET, _) => return Err(ENOPROTOOPT),
            (SOL_IP, 1) => o.tos = int()? as u8,
            (SOL_IP, 2) => { let t = int()?; if !(-1..=255).contains(&t) || t == 0 { return Err(EINVAL); } o.ttl = (t > 0).then_some(t as u8); }
            (SOL_IP, 3) => o.hdrincl = int()? != 0,
            (SOL_IP, 8) => o.pktinfo = int()? != 0,
            (SOL_IP, 10) => o.mtu_discover = int()? as u32,
            (SOL_IP, 12) => o.recv_ttl = int()? != 0,
            (SOL_IP, 13) => o.recv_tos = int()? != 0,
            (SOL_IP, 33) => o.mcast_ttl = int()?.clamp(0, 255) as u8,
            (SOL_IP, 34) => o.mcast_loop = int()? != 0,
            (SOL_IP, 32) => {
                // struct ip_mreqn { maddr, address, ifindex } or in_addr.
                let idx = if v.len() >= 12 { i32::from_ne_bytes(v[8..12].try_into().unwrap()) as u32 } else { 0 };
                let addr: Ip = if v.len() >= 8 { v[4..8].try_into().unwrap() } else if v.len() >= 4 { v[..4].try_into().unwrap() } else { [0; 4] };
                let idx = if idx != 0 { idx } else if addr != [0; 4] { n.local_iface(&mapped(addr)).ok_or(EADDRNOTAVAIL)? } else { 0 };
                n.sock(id)?.opts.mcast_if = (idx != 0).then_some(idx);
            }
            (SOL_IP, 35) | (SOL_IP, 36) => {
                if v.len() < 8 { return Err(EINVAL); }
                let g: Ip = v[..4].try_into().unwrap();
                if !is_multicast(&mapped(g)) { return Err(EINVAL); }
                let ifaddr: Ip = v[4..8].try_into().unwrap();
                let idx = if v.len() >= 12 && i32::from_ne_bytes(v[8..12].try_into().unwrap()) != 0 { i32::from_ne_bytes(v[8..12].try_into().unwrap()) as u32 }
                    else if ifaddr != [0; 4] { n.local_iface(&mapped(ifaddr)).ok_or(ENODEV)? } else { n.default_mcast_iface() };
                let key = (idx, mapped(g));
                let s = n.sock(id)?;
                if opt == 35 {
                    if s.groups.contains(&key) { return Err(EADDRINUSE); }
                    s.groups.push(key);
                    n.join_group(idx, &mapped(g));
                } else {
                    let pos = s.groups.iter().position(|x| *x == key).ok_or(EADDRNOTAVAIL)?;
                    s.groups.remove(pos);
                    n.leave_group(idx, &mapped(g));
                }
            }
            (SOL_IP, 4 | 6 | 7 | 11 | 14 | 15 | 19 | 20 | 21 | 49 | 50) => {} // accepted
            (SOL_IP, _) => return Err(ENOPROTOOPT),
            (SOL_IPV6, _) if fam != AF_INET6 => return Err(ENOPROTOOPT),
            (SOL_IPV6, 26) => {
                if s.local_port != 0 { return Err(EINVAL); }
                o.v6only = int()? != 0;
            }
            (SOL_IPV6, 16) => { let t = int()?; o.ttl = (t >= 0).then_some(t.min(255) as u8); }
            (SOL_IPV6, 18) => { let t = int()?; o.mcast_ttl = if t < 0 { 1 } else { t.min(255) as u8 }; }
            (SOL_IPV6, 17) => { let i = int()? as u32; o.mcast_if = (i != 0).then_some(i); }
            (SOL_IPV6, 19) => o.mcast_loop = int()? != 0,
            (SOL_IPV6, 7) => { let off = int()?; o.csum_off = (off >= 0).then_some(off as usize); }
            (SOL_IPV6, 49) | (SOL_IPV6, 2) => { o.recv_pktinfo6 = int()? != 0; o.pktinfo6_cmsg = if opt == 2 { 2 } else { 50 }; }
            (SOL_IPV6, 51) | (SOL_IPV6, 8) | (SOL_IPV6, 52) => { o.recv_hoplimit = int()? != 0; o.hoplimit_cmsg = if opt == 8 { 8 } else { 52 }; }
            (SOL_IPV6, 66) => o.recv_tclass = int()? != 0,
            (SOL_IPV6, 67) => o.tos = int()?.clamp(0, 255) as u8,
            (SOL_IPV6, 23) => o.mtu_discover = int()? as u32,
            (SOL_IPV6, 20) | (SOL_IPV6, 21) => {
                if v.len() < 20 { return Err(EINVAL); }
                let g: Ip6 = v[..16].try_into().unwrap();
                if !is_multicast(&g) || is_v4(&g) { return Err(EINVAL); }
                let idx = u32::from_ne_bytes(v[16..20].try_into().unwrap());
                let idx = if idx != 0 { idx } else { n.default_mcast_iface() };
                let key = (idx, g);
                let s = n.sock(id)?;
                if opt == 20 {
                    if s.groups.contains(&key) { return Err(EADDRINUSE); }
                    s.groups.push(key);
                    n.join_group(idx, &g);
                } else {
                    let pos = s.groups.iter().position(|x| *x == key).ok_or(EADDRNOTAVAIL)?;
                    s.groups.remove(pos);
                    n.leave_group(idx, &g);
                }
            }
            (SOL_IPV6, 25 | 24 | 1 | 72 | 73 | 74 | 75 | 76) => {} // accepted
            (SOL_IPV6, _) => return Err(ENOPROTOOPT),
            (SOL_TCP, _) if !is_tcp => return Err(EOPNOTSUPP),
            (SOL_TCP, 1) => o.nodelay = int()? != 0,
            (SOL_TCP, 2) => { let m = int()?; if m != 0 && !(88..=65535).contains(&m) { return Err(EINVAL); } o.maxseg = (m != 0).then_some(m as usize); }
            (SOL_TCP, 4) => { let t = int()?; if !(1..=32767).contains(&t) { return Err(EINVAL); } o.ka.idle_s = t as u32; }
            (SOL_TCP, 5) => { let t = int()?; if !(1..=32767).contains(&t) { return Err(EINVAL); } o.ka.intvl_s = t as u32; }
            (SOL_TCP, 6) => { let t = int()?; if !(1..=127).contains(&t) { return Err(EINVAL); } o.ka.cnt = t as u32; }
            (SOL_TCP, 13) => {
                let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
                if !matches!(&v[..end], b"reno" | b"newreno") { return Err(ENOENT); }
            }
            (SOL_TCP, 3 | 7 | 8 | 9 | 10 | 12 | 18 | 23 | 30 | 33) => {} // accepted
            (SOL_TCP, _) => return Err(ENOPROTOOPT),
            (SOL_UDP, _) => {}
            (SOL_RAW, 7) => { let off = int()?; if off > 0 && off % 2 != 0 { return Err(EINVAL); } o.csum_off = (off >= 0).then_some(off as usize); }
            (SOL_RAW, 1) => {
                if v.len() < 4 { return Err(EINVAL); }
                o.icmp_filter = u32::from_ne_bytes(v[..4].try_into().unwrap());
            }
            (SOL_ICMPV6, 1) => {
                if v.len() < 32 { return Err(EINVAL); }
                for (k, w) in v[..32].chunks_exact(4).enumerate() { o.icmp6_filter[k] = u32::from_ne_bytes(w.try_into().unwrap()); }
            }
            (SOL_PACKET, 1) | (SOL_PACKET, 2) => {
                // struct packet_mreq { int ifindex; u16 type; u16 alen; u8 address[8] }
                if v.len() < 8 { return Err(EINVAL); }
                let idx = i32::from_ne_bytes(v[..4].try_into().unwrap()) as u32;
                let ty = u16::from_ne_bytes([v[4], v[5]]);
                if ty == 1 {
                    // PACKET_MR_PROMISC
                    let super::socket::Kind::Packet { promisc, .. } = &mut s.kind else { return Err(EINVAL) };
                    if opt == 1 { promisc.push(idx); } else if let Some(p) = promisc.iter().position(|&x| x == idx) { promisc.remove(p); } else { return Err(EADDRNOTAVAIL); }
                    n.set_promisc(idx, opt == 1);
                }
            }
            (SOL_PACKET, 8) => o.auxdata = int()? != 0,
            (SOL_PACKET, 23) => o.ignore_outgoing = int()? != 0,
            (SOL_PACKET, 10) => { if int()? != 0 { return Err(EINVAL); } } // TPACKET_V1 only
            (SOL_PACKET, _) => {}
            (SOL_NETLINK, 1) | (SOL_NETLINK, 2) => {
                let g = int()? as u32;
                if let super::socket::Kind::Netlink { groups, .. } = &mut s.kind {
                    if g >= 1 && g <= 32 { if opt == 1 { *groups |= 1 << (g - 1) } else { *groups &= !(1 << (g - 1)) } }
                }
            }
            (SOL_NETLINK, _) => {}
            _ => return Err(ENOPROTOOPT),
        }
        if level == SOL_SOCKET && (opt == 9 || opt == 7 || opt == 8) || level == SOL_TCP { apply_tcp(n, id)?; }
        Ok(())
    })?;
    Ok(0)
}

/// Push changed options into a TCP connection.
fn apply_tcp(n: &mut super::Net, id: u32) -> Result<(), i64> {
    let s = n.sock(id)?;
    let o = s.opts.clone();
    if let super::socket::Kind::Tcp(t) = &mut s.kind {
        t.ka = o.ka;
        if !t.synchronized() { t.rcvbuf = o.rcvbuf; t.sndbuf = o.sndbuf; } else { t.sndbuf = o.sndbuf.max(t.sndbuf.min(o.sndbuf)); }
    }
    Ok(())
}

pub fn sys_getsockopt(fd: u64, level: u64, opt: u64, val: u64, lenp: u64) -> SysResult {
    let h = socket_of(fd)?;
    let avail: i32 = read_user(lenp)?;
    if avail < 0 { return Err(EINVAL); }
    let id = h.id;
    let out: Vec<u8> = h.with(|n| {
        let s = n.sock(id)?;
        let o = &s.opts;
        let i = |x: i64| (x as i32).to_ne_bytes().to_vec();
        let tv = |ms: u64| { let mut b = ((ms / 1000) as i64).to_ne_bytes().to_vec(); b.extend_from_slice(&(((ms % 1000) * 1000) as i64).to_ne_bytes()); b };
        Ok(match (level, opt) {
            (SOL_SOCKET, 2) => i(o.reuseaddr as i64),
            (SOL_SOCKET, 3) => i(s.ty as i64),
            (SOL_SOCKET, 4) => {
                let e = s.err.take().or_else(|| match &mut s.kind {
                    super::socket::Kind::Tcp(t) if t.state == tcp::State::Closed => t.err.take(),
                    _ => None,
                });
                i(e.map(|e| -e).unwrap_or(0).abs())
            }
            (SOL_SOCKET, 6) => i(o.broadcast as i64),
            (SOL_SOCKET, 7) => i(o.sndbuf as i64),
            (SOL_SOCKET, 8) => i(o.rcvbuf as i64),
            (SOL_SOCKET, 9) => i(o.ka.on as i64),
            (SOL_SOCKET, 12) => i(o.priority as i64),
            (SOL_SOCKET, 13) => { let mut b = i(o.linger.is_some() as i64); b.extend_from_slice(&i(o.linger.unwrap_or(0) as i64)); b }
            (SOL_SOCKET, 15) => i(o.reuseport as i64),
            (SOL_SOCKET, 18) | (SOL_SOCKET, 19) => i(1),
            (SOL_SOCKET, 20) => tv(o.rcvtimeo_ms),
            (SOL_SOCKET, 21) => tv(o.sndtimeo_ms),
            (SOL_SOCKET, 25) => {
                let name = o.bind_dev.and_then(|d| n.iface(d)).map(|i| i.name.clone()).unwrap_or_default();
                let mut b = Vec::from(name.as_bytes());
                if !b.is_empty() { b.push(0); }
                b
            }
            (SOL_SOCKET, 29) => i(o.timestamp as i64),
            (SOL_SOCKET, 30) => i(s.listening.is_some() as i64),
            (SOL_SOCKET, 38) => i(s.protocol as i64),
            (SOL_SOCKET, 39) => i(s.family as i64),
            (SOL_SOCKET, 62) => i(o.bind_dev.unwrap_or(0) as i64),
            (SOL_SOCKET, 10 | 11 | 16 | 1 | 5) => i(0),
            (SOL_SOCKET, _) => return Err(ENOPROTOOPT),
            (SOL_IP, 1) => i(o.tos as i64),
            (SOL_IP, 2) => i(o.ttl.unwrap_or(64) as i64),
            (SOL_IP, 3) => i(o.hdrincl as i64),
            (SOL_IP, 8) => i(o.pktinfo as i64),
            (SOL_IP, 10) => i(o.mtu_discover as i64),
            (SOL_IP, 12) => i(o.recv_ttl as i64),
            (SOL_IP, 14) => {
                let (a, _) = s.remote.ok_or(ENOTCONN)?;
                i(n.route(&a, None)?.mtu as i64)
            }
            (SOL_IP, 33) => i(o.mcast_ttl as i64),
            (SOL_IP, 34) => i(o.mcast_loop as i64),
            (SOL_IP, _) => return Err(ENOPROTOOPT),
            (SOL_IPV6, 26) => i(o.v6only as i64),
            (SOL_IPV6, 16) => i(o.ttl.map(|t| t as i64).unwrap_or(64)),
            (SOL_IPV6, 18) => i(o.mcast_ttl as i64),
            (SOL_IPV6, 19) => i(o.mcast_loop as i64),
            (SOL_IPV6, 7) => i(o.csum_off.map(|x| x as i64).unwrap_or(-1)),
            (SOL_IPV6, 49) => i(o.recv_pktinfo6 as i64),
            (SOL_IPV6, 51) => i(o.recv_hoplimit as i64),
            (SOL_IPV6, 24) => { let (a, _) = s.remote.ok_or(ENOTCONN)?; i(n.route(&a, None)?.mtu as i64) }
            (SOL_IPV6, _) => return Err(ENOPROTOOPT),
            (SOL_TCP, _) if !s.is_tcp() => return Err(EOPNOTSUPP),
            (SOL_TCP, 1) => i(o.nodelay as i64),
            (SOL_TCP, 2) => i(s.tcb().map(|t| t.mss).filter(|_| s.tcb().is_some_and(|t| t.synchronized())).or(o.maxseg).unwrap_or(536) as i64),
            (SOL_TCP, 4) => i(o.ka.idle_s as i64),
            (SOL_TCP, 5) => i(o.ka.intvl_s as i64),
            (SOL_TCP, 6) => i(o.ka.cnt as i64),
            (SOL_TCP, 11) => s.tcb().map(|t| t.tcp_info()).unwrap_or_default(),
            (SOL_TCP, 13) => b"reno\0".to_vec(),
            (SOL_TCP, _) => i(0),
            (SOL_RAW, 1) => o.icmp_filter.to_ne_bytes().to_vec(),
            (SOL_RAW, 7) => i(o.csum_off.map(|x| x as i64).unwrap_or(-1)),
            (SOL_ICMPV6, 1) => o.icmp6_filter.iter().flat_map(|w| w.to_ne_bytes()).collect(),
            (SOL_PACKET, 8) => i(o.auxdata as i64),
            (SOL_PACKET, 10) => i(0),
            (SOL_NETLINK, _) => i(0),
            _ => return Err(ENOPROTOOPT),
        })
    })?;
    let k = (avail as usize).min(out.len());
    copy_to_user(val, &out[..k])?;
    write_user(lenp, k as u32)?;
    Ok(0)
}

// ---------------- sendmmsg / recvmmsg ----------------

/// sendmmsg: struct mmsghdr is a msghdr (56 bytes) and the byte count (u32), 64 in all.
pub fn sys_sendmmsg(fd: u64, vec: u64, vlen: u64, flags: u64) -> SysResult {
    let vlen = vlen.min(1024);
    let mut done = 0;
    while done < vlen {
        let h = vec + done * 64;
        match sys_sendmsg(fd, h, flags) {
            Ok(n) => write_user(h + 56, n as u32)?,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
        done += 1;
    }
    Ok(done)
}

/// recvmmsg: up to `vlen` messages; after the first, only what is already queued
/// (MSG_WAITFORONE behaviour; the timeout is not supported beyond that).
pub fn sys_recvmmsg(fd: u64, vec: u64, vlen: u64, flags: u64, _timeout: u64) -> SysResult {
    const MSG_WAITFORONE: u64 = 0x10000;
    let vlen = vlen.min(1024);
    let mut done = 0;
    while done < vlen {
        let h = vec + done * 64;
        let f = if done > 0 { (flags & !MSG_WAITFORONE) | MSG_DONTWAIT as u64 } else { flags & !MSG_WAITFORONE };
        match sys_recvmsg(fd, h, f) {
            Ok(n) => write_user(h + 56, n as u32)?,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
        done += 1;
    }
    Ok(done)
}
