//! AF_VSOCK stream sockets: connections between programs here and on the host, by context
//! id and port, without any network set up (Linux's net/vmw_vsock; vsock(7)). The
//! packets go through virtio-vsock (drivers/virtio/vsock.rs).
//!
//! Flow control is by credit: each side says how large its receive buffer is and how much
//! has been taken out of it, and the other never sends more than fits.
//!
//! Locking: `TABLE` (who gets a packet), then one socket's state at a time, then the
//! device's lock (in `vsock::send`). Packets arrive in a tasklet.
//!
//! Not done: SOCK_SEQPACKET and SOCK_DGRAM, connections within this machine
//! (VMADDR_CID_LOCAL).
use super::unix::{install, read_msghdr, send_iov, sigpipe, wait, MSG_DONTWAIT, MSG_PEEK, SOCK_CLOEXEC, SOCK_NONBLOCK};
use crate::drivers::virtio::vsock::{self as dev, Hdr, MAX_DATA};
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{copy_to_user, read_user, write_user, SysResult};
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::FileRef;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

pub const AF_VSOCK: u64 = 40;
pub const DEV_MINOR: u32 = 121;
const CID_ANY: u32 = u32::MAX;
const PORT_ANY: u32 = u32::MAX;
const SOCK_STREAM: u64 = 1;

const TYPE_STREAM: u16 = 1;
const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;
/// Flags of OP_SHUTDOWN: the sender won't receive, won't send.
const NO_RCV: u32 = 1;
const NO_SND: u32 = 2;

const DEFAULT_BUF: u32 = 256 * 1024;
const CONNECT_MS: u64 = 2000;
/// How long a closed connection waits for the other end to agree.
const CLOSE_NS: u64 = 8_000_000_000;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Conn { Unconnected, Listening, Connecting, Connected, Gone }

struct State {
    conn: Conn,
    /// Port 0: not bound.
    port: u32,
    bound_cid: u32,
    peer: (u64, u32),
    rx: VecDeque<Vec<u8>>,
    /// Bytes of the first of `rx` that were read.
    rx_off: usize,
    rx_bytes: u32,
    buf_alloc: u32,
    /// Bytes read by the program, and as last told to the other end.
    fwd: u32,
    fwd_told: u32,
    /// Bytes sent, and the other end's buffer and bytes read.
    sent: u32,
    peer_alloc: u32,
    peer_fwd: u32,
    /// NO_RCV and NO_SND: of this end, and of the other.
    shut: u32,
    peer_shut: u32,
    backlog: usize,
    accept_q: VecDeque<Arc<Sock>>,
    err: i64,
    rcvtimeo_ms: u64,
    sndtimeo_ms: u64,
    connect_ms: u64,
    /// The program closed it, then.
    closed: Option<u64>,
}

pub struct Sock { st: SpinLockNoIrq<State>, wq: Arc<WaitQueue> }

/// Listeners, and sockets with a connection (or making one, or ending one).
static TABLE: SpinLockNoIrq<Vec<Arc<Sock>>> = SpinLockNoIrq::new(Vec::new());
static NEXT_PORT: AtomicU32 = AtomicU32::new(0);

pub fn init() {
    let _ = crate::vfs::devfs::add_char_node("vsock", 0o666, crate::drivers::net::tun::MISC_MAJOR, DEV_MINOR);
}

impl State {
    fn hdr(&mut self, op: u16, len: usize, flags: u32) -> Hdr {
        self.fwd_told = self.fwd;
        Hdr {
            src_cid: dev::cid(), dst_cid: self.peer.0, src_port: self.port, dst_port: self.peer.1, len: len as u32, ty: TYPE_STREAM, op, flags,
            buf_alloc: self.buf_alloc, fwd_cnt: self.fwd,
        }
    }
    /// What may be sent now.
    fn credit(&self) -> u32 { self.peer_alloc.saturating_sub(self.sent.wrapping_sub(self.peer_fwd)) }
    fn can_read(&self) -> bool { self.rx_bytes > 0 || self.conn != Conn::Connected || self.shut & NO_RCV != 0 || self.peer_shut & NO_SND != 0 }
    fn can_write(&self) -> bool { self.conn != Conn::Connected || self.shut & NO_SND != 0 || self.peer_shut & NO_RCV != 0 || self.credit() > 0 }
    fn end(&mut self, err: i64) {
        self.conn = Conn::Gone;
        self.err = err;
    }
}

impl Sock {
    fn new() -> Arc<Sock> {
        Arc::new(Sock {
            st: SpinLockNoIrq::new(State {
                conn: Conn::Unconnected, port: 0, bound_cid: CID_ANY, peer: (0, 0), rx: VecDeque::new(), rx_off: 0, rx_bytes: 0,
                buf_alloc: DEFAULT_BUF, fwd: 0, fwd_told: 0, sent: 0, peer_alloc: 0, peer_fwd: 0, shut: 0, peer_shut: 0, backlog: 0,
                accept_q: VecDeque::new(), err: 0, rcvtimeo_ms: 0, sndtimeo_ms: 0, connect_ms: CONNECT_MS, closed: None,
            }),
            wq: WaitQueue::new_arc(),
        })
    }
    fn wake(&self) { self.wq.wake_all(); }
}

fn forget(s: &Arc<Sock>) {
    let gone: Vec<Arc<Sock>> = TABLE.lock().extract_if(.., |x| Arc::ptr_eq(x, s)).collect();
    drop(gone);
}

fn port_taken(t: &[Arc<Sock>], port: u32) -> bool { t.iter().any(|s| s.st.lock().port == port) }

/// A free port of those given out (1024 and up), and `s` in the table with it.
fn bind_port(s: &Arc<Sock>, port: u32) -> Result<(), i64> {
    let mut t = TABLE.lock();
    let port = if port != PORT_ANY {
        if port_taken(&t, port) { return Err(EADDRINUSE); }
        port
    } else {
        if NEXT_PORT.load(Ordering::Relaxed) == 0 {
            let mut b = [0u8; 4];
            crate::random::fill(&mut b);
            NEXT_PORT.store(u32::from_le_bytes(b) >> 2, Ordering::Relaxed);
        }
        loop {
            let p = 1024 + NEXT_PORT.fetch_add(1, Ordering::Relaxed) % 0x7FFF_0000;
            if !port_taken(&t, p) { break p; }
        }
    };
    s.st.lock().port = port;
    t.push(s.clone());
    Ok(())
}

// ---------------- packets from the host ----------------

/// Answer a packet nobody is there for.
fn refuse(h: &Hdr) {
    if h.op == OP_RST { return; }
    dev::send(Hdr { src_cid: h.dst_cid, dst_cid: h.src_cid, src_port: h.dst_port, dst_port: h.src_port, ty: h.ty, op: OP_RST, ..Default::default() }, &[]);
}

pub fn receive(h: Hdr, data: Vec<u8>) {
    if h.dst_cid != dev::cid() { return; }
    if h.ty != TYPE_STREAM { return refuse(&h); }
    let from = (h.src_cid, h.src_port);
    let (s, listener) = {
        let t = TABLE.lock();
        let find = |f: &dyn Fn(&State) -> bool| t.iter().find(|s| f(&s.st.lock())).cloned();
        (find(&|st| st.port == h.dst_port && st.peer == from && matches!(st.conn, Conn::Connecting | Conn::Connected)),
         find(&|st| st.port == h.dst_port && st.conn == Conn::Listening))
    };
    let Some(s) = s else {
        match listener { Some(l) if h.op == OP_REQUEST => incoming(&l, &h), _ => refuse(&h) }
        return;
    };
    let mut done = false;
    {
        let mut st = s.st.lock();
        (st.peer_alloc, st.peer_fwd) = (h.buf_alloc, h.fwd_cnt);
        match (h.op, st.conn) {
            (OP_RESPONSE, Conn::Connecting) => st.conn = Conn::Connected,
            (OP_RST, Conn::Connecting) => { st.end(ECONNRESET); done = true; }
            // After both ends said they are finished it only confirms that.
            (OP_RST, _) => { let e = if st.peer_shut == NO_RCV | NO_SND || st.closed.is_some() { 0 } else { ECONNRESET }; st.end(e); done = true; }
            (OP_RW, Conn::Connected) => {
                if st.closed.is_none() && st.shut & NO_RCV == 0 && !data.is_empty() {
                    if data.len() as u32 > st.buf_alloc.saturating_sub(st.rx_bytes) {
                        // More than it was allowed.
                        let r = st.hdr(OP_RST, 0, 0);
                        dev::send(r, &[]);
                        st.end(ECONNRESET);
                        done = true;
                    } else {
                        st.rx_bytes += data.len() as u32;
                        st.rx.push_back(data);
                    }
                }
            }
            (OP_SHUTDOWN, Conn::Connected) => {
                st.peer_shut |= h.flags & (NO_RCV | NO_SND);
                if st.peer_shut == NO_RCV | NO_SND {
                    let r = st.hdr(OP_RST, 0, 0);
                    dev::send(r, &[]);
                    st.end(0);
                    done = true;
                }
            }
            (OP_CREDIT_REQUEST, Conn::Connected) => { let r = st.hdr(OP_CREDIT_UPDATE, 0, 0); dev::send(r, &[]); }
            (OP_CREDIT_UPDATE, _) => {}
            _ => { let r = st.hdr(OP_RST, 0, 0); dev::send(r, &[]); st.end(ECONNRESET); done = true; }
        }
    }
    if done { forget(&s); }
    s.wake();
}

/// A connection for listener `l`.
fn incoming(l: &Arc<Sock>, h: &Hdr) {
    let s = Sock::new();
    let reply = {
        let mut ls = l.st.lock();
        if ls.conn != Conn::Listening || ls.accept_q.len() > ls.backlog { drop(ls); return refuse(h); }
        let mut st = s.st.lock();
        (st.conn, st.port, st.peer) = (Conn::Connected, h.dst_port, (h.src_cid, h.src_port));
        (st.buf_alloc, st.peer_alloc, st.peer_fwd) = (ls.buf_alloc, h.buf_alloc, h.fwd_cnt);
        ls.accept_q.push_back(s.clone());
        st.hdr(OP_RESPONSE, 0, 0)
    };
    TABLE.lock().push(s);
    dev::send(reply, &[]);
    l.wake();
}

/// The machine is on another host: every connection is gone.
pub fn reset_all() {
    let all: Vec<Arc<Sock>> = TABLE.lock().extract_if(.., |s| s.st.lock().conn != Conn::Listening).collect();
    for s in all {
        { let mut st = s.st.lock(); if st.conn != Conn::Unconnected { st.end(ECONNRESET); } }
        s.wake();
    }
}

// ---------------- operations ----------------

fn connect(s: &Arc<Sock>, cid: u32, port: u32, nonblock: bool) -> Result<(), i64> {
    if dev::cid() == 0 { return Err(ENODEV); }
    let bind = {
        let st = s.st.lock();
        match st.conn {
            Conn::Connected => return Err(EISCONN),
            Conn::Connecting => return Err(EALREADY),
            Conn::Listening | Conn::Gone => return Err(EINVAL),
            Conn::Unconnected => st.port == 0,
        }
    };
    // Only the host is there to talk to.
    if cid < 2 || cid as u64 == dev::cid() || cid == CID_ANY { return Err(ENETUNREACH); }
    if bind { bind_port(s, PORT_ANY)?; }
    let (q, ms) = {
        let mut st = s.st.lock();
        st.peer = (cid as u64, port);
        st.conn = Conn::Connecting;
        (st.hdr(OP_REQUEST, 0, 0), st.connect_ms)
    };
    dev::send(q, &[]);
    if nonblock { return Err(EINPROGRESS); }
    let r = wait(&s.wq, ms, || s.st.lock().conn != Conn::Connecting);
    let mut st = s.st.lock();
    match (st.conn, r) {
        (Conn::Connected, _) => Ok(()),
        (Conn::Gone, _) => { let e = core::mem::take(&mut st.err); Err(if e != 0 { e } else { ECONNRESET }) }
        (_, r) => {
            // Given up: an answer that still comes is refused.
            let h = st.hdr(OP_RST, 0, 0);
            st.end(0);
            drop(st);
            dev::send(h, &[]);
            forget(s);
            Err(match r { Err(EAGAIN) | Ok(()) => ETIMEDOUT, Err(e) => e })
        }
    }
}

fn accept(s: &Arc<Sock>, nonblock: bool) -> Result<Arc<Sock>, i64> {
    let timeo = s.st.lock().rcvtimeo_ms;
    loop {
        {
            let mut st = s.st.lock();
            if st.conn != Conn::Listening { return Err(EINVAL); }
            if let Some(c) = st.accept_q.pop_front() { return Ok(c); }
        }
        if nonblock { return Err(EAGAIN); }
        wait(&s.wq, timeo, || { let st = s.st.lock(); st.conn != Conn::Listening || !st.accept_q.is_empty() })?;
    }
}

fn recv(s: &Arc<Sock>, max: usize, flags: u64, nonblock: bool) -> Result<Vec<u8>, i64> {
    let peek = flags & MSG_PEEK != 0;
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let timeo = s.st.lock().rcvtimeo_ms;
    loop {
        {
            let mut st = s.st.lock();
            if matches!(st.conn, Conn::Unconnected | Conn::Listening | Conn::Connecting) { return Err(ENOTCONN); }
            if st.rx_bytes > 0 && st.shut & NO_RCV == 0 {
                let mut out = Vec::with_capacity(max.min(st.rx_bytes as usize));
                let mut skip = st.rx_off;
                let mut whole = 0;
                for m in &st.rx {
                    let n = (m.len() - skip).min(max - out.len());
                    out.extend_from_slice(&m[skip..skip + n]);
                    if skip + n < m.len() { skip += n; break; }
                    whole += 1;
                    skip = 0;
                }
                if peek { return Ok(out); }
                st.rx.drain(..whole);
                st.rx_off = skip;
                st.rx_bytes -= out.len() as u32;
                st.fwd = st.fwd.wrapping_add(out.len() as u32);
                // Say so before the other end runs out of credit.
                if st.conn == Conn::Connected && st.fwd.wrapping_sub(st.fwd_told) >= st.buf_alloc / 4 {
                    let h = st.hdr(OP_CREDIT_UPDATE, 0, 0);
                    dev::send(h, &[]);
                }
                return Ok(out);
            }
            if st.err != 0 { return Err(core::mem::take(&mut st.err)); }
            if max == 0 || st.can_read() { return Ok(Vec::new()); }
        }
        if nonblock { return Err(EAGAIN); }
        wait(&s.wq, timeo, || s.st.lock().can_read())?;
    }
}

/// Send all of `data`, or what goes without waiting.
fn send(s: &Arc<Sock>, data: &[u8], flags: u64, nonblock: bool) -> Result<usize, i64> {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let timeo = s.st.lock().sndtimeo_ms;
    let mut done = 0;
    while done < data.len() {
        let full = {
            let mut st = s.st.lock();
            if matches!(st.conn, Conn::Unconnected | Conn::Listening | Conn::Connecting) { return Err(ENOTCONN); }
            if st.conn == Conn::Gone || st.shut & NO_SND != 0 || st.peer_shut & NO_RCV != 0 {
                if done > 0 { return Ok(done); }
                let e = core::mem::take(&mut st.err);
                drop(st);
                if e != 0 { return Err(e); }
                sigpipe(flags);
                return Err(EPIPE);
            }
            let n = (data.len() - done).min(MAX_DATA).min(st.credit() as usize);
            if n > 0 {
                let h = st.hdr(OP_RW, n, 0);
                // (Under the socket's lock, so that packets leave in order.)
                if dev::send(h, &data[done..done + n]) {
                    st.sent = st.sent.wrapping_add(n as u32);
                    done += n;
                    continue;
                }
            }
            n > 0
        };
        if nonblock { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
        let r = if full { wait(&dev::ROOM, timeo, dev::has_room) } else { wait(&s.wq, timeo, || s.st.lock().can_write()) };
        if let Err(e) = r { return if done > 0 { Ok(done) } else { Err(e) }; }
    }
    Ok(done)
}

fn shutdown(s: &Arc<Sock>, how: u64) -> Result<(), i64> {
    if how > 2 { return Err(EINVAL); }
    {
        let mut st = s.st.lock();
        if st.conn != Conn::Connected { return Err(ENOTCONN); }
        st.shut |= [NO_RCV, NO_SND, NO_RCV | NO_SND][how as usize];
        let f = st.shut;
        let h = st.hdr(OP_SHUTDOWN, 0, f);
        dev::send(h, &[]);
    }
    s.wake();
    Ok(())
}

/// The last file reference went away.
fn release(s: &Arc<Sock>) {
    let now = crate::time::monotonic_ns();
    let queued = {
        let mut st = s.st.lock();
        st.rx.clear();
        st.rx_bytes = 0;
        match st.conn {
            // It stays in the table until the other end has read everything and agrees.
            Conn::Connected => {
                st.closed = Some(now);
                let h = st.hdr(OP_SHUTDOWN, 0, NO_RCV | NO_SND);
                dev::send(h, &[]);
            }
            Conn::Connecting => { let h = st.hdr(OP_RST, 0, 0); dev::send(h, &[]); st.end(0); }
            _ => st.conn = Conn::Gone,
        }
        core::mem::take(&mut st.accept_q)
    };
    for c in queued { release(&c); }
    if s.st.lock().closed.is_none() { forget(s); }
    // Those that were closed long ago without an answer.
    let old: Vec<Arc<Sock>> = TABLE.lock().extract_if(.., |x| x.st.lock().closed.is_some_and(|t| now.saturating_sub(t) > CLOSE_NS)).collect();
    for c in old { let mut st = c.st.lock(); let h = st.hdr(OP_RST, 0, 0); dev::send(h, &[]); st.end(0); }
}

// ---------------- files and system calls ----------------

pub struct VsockFile { sock: Arc<Sock> }

impl FileOps for VsockFile {
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> crate::vfs::Result<usize> {
        let d = recv(&self.sock, out.len(), 0, f.nonblock())?;
        out[..d.len()].copy_from_slice(&d);
        Ok(d.len())
    }
    fn write(&self, f: &File, data: &[u8], _pos: &mut u64) -> crate::vfs::Result<usize> {
        // A copy: `data` is the program's memory, which mustn't be touched under locks.
        let mut done = 0;
        while done < data.len() {
            let chunk = data[done..data.len().min(done + 64 * 1024)].to_vec();
            match send(&self.sock, &chunk, 0, f.nonblock()) {
                Ok(n) => { done += n; if n < chunk.len() { break; } }
                Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
            }
        }
        Ok(done)
    }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> crate::vfs::Result<u64> {
        const SIOCINQ: u64 = 0x541B;
        if cmd != SIOCINQ { return Err(ENOTTY); }
        let n = self.sock.st.lock().rx_bytes;
        write_user(arg, n)?;
        Ok(0)
    }
    fn poll(&self, _f: &File) -> PollState {
        let st = self.sock.st.lock();
        match st.conn {
            Conn::Listening => (!st.accept_q.is_empty(), false, false),
            Conn::Connecting => (false, false, false),
            Conn::Unconnected => (false, true, true),
            _ => (st.can_read(), st.can_write(), st.conn == Conn::Gone || st.peer_shut == NO_RCV | NO_SND),
        }
    }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.sock.wq.clone())] }
    fn release(&self, _f: &File) { release(&self.sock) }
    fn seekable(&self) -> bool { false }
    fn as_any(&self) -> Option<&dyn core::any::Any> { Some(self) }
}

fn new_file(s: Arc<Sock>, ty: u64) -> FileRef {
    crate::vfs::sockfs::new_socket_file(Arc::new(VsockFile { sock: s }), if ty & SOCK_NONBLOCK != 0 { crate::vfs::O_NONBLOCK } else { 0 })
}

/// The AF_VSOCK socket behind `fd`, if it is one.
pub fn of(fd: u64) -> Result<Option<(FileRef, Arc<Sock>)>, i64> {
    let f = crate::vfs::syscalls::get_file(fd)?;
    let s = f.fops.as_any().and_then(|a| a.downcast_ref::<VsockFile>()).map(|u| u.sock.clone());
    Ok(s.map(|s| (f, s)))
}

/// struct sockaddr_vm: (cid, port).
fn read_addr(addr: u64, len: u64) -> Result<(u32, u32), i64> {
    if len < 16 { return Err(EINVAL); }
    let b: [u32; 4] = read_user(addr)?;
    if b[0] & 0xFFFF != AF_VSOCK as u32 { return Err(EAFNOSUPPORT); }
    Ok((b[2], b[1]))
}

fn write_addr(addr: u64, lenp: u64, (cid, port): (u32, u32)) -> Result<(), i64> {
    if addr == 0 || lenp == 0 { return Ok(()); }
    let avail: i32 = read_user(lenp)?;
    if avail < 0 { return Err(EINVAL); }
    let mut b = [0u8; 16];
    b[..2].copy_from_slice(&(AF_VSOCK as u16).to_le_bytes());
    b[4..8].copy_from_slice(&port.to_le_bytes());
    b[8..12].copy_from_slice(&cid.to_le_bytes());
    copy_to_user(addr, &b[..(avail as usize).min(16)])?;
    write_user(lenp, 16u32)
}

pub fn sys_socket(ty: u64, proto: u64) -> SysResult {
    if dev::cid() == 0 { return Err(EAFNOSUPPORT); }
    if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return Err(EINVAL); }
    if proto != 0 && proto != AF_VSOCK { return Err(EPROTONOSUPPORT); }
    if ty & 0xf != SOCK_STREAM { return Err(ESOCKTNOSUPPORT); }
    install(new_file(Sock::new(), ty), ty)
}

fn sys_bind(s: &Arc<Sock>, addr: u64, len: u64) -> SysResult {
    let (cid, port) = read_addr(addr, len)?;
    if cid != CID_ANY && cid as u64 != dev::cid() { return Err(EADDRNOTAVAIL); }
    if s.st.lock().port != 0 { return Err(EINVAL); }
    if port < 1024 && !crate::cred::capable(crate::cred::CAP_NET_BIND_SERVICE) { return Err(EACCES); }
    bind_port(s, port)?;
    s.st.lock().bound_cid = cid;
    Ok(0)
}

fn sys_listen(s: &Arc<Sock>, backlog: u64) -> SysResult {
    let mut st = s.st.lock();
    if st.port == 0 || !matches!(st.conn, Conn::Unconnected | Conn::Listening) { return Err(EINVAL); }
    st.conn = Conn::Listening;
    st.backlog = (backlog as i32).clamp(0, 4096) as usize;
    Ok(0)
}

fn sys_accept(f: &FileRef, s: &Arc<Sock>, addr: u64, lenp: u64, flags: u64) -> SysResult {
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 { return Err(EINVAL); }
    let c = accept(s, f.nonblock())?;
    let peer = c.st.lock().peer;
    let file = new_file(c, flags); // dropping it on error closes the connection
    write_addr(addr, lenp, (peer.0 as u32, peer.1))?;
    install(file, flags)
}

fn sys_getname(s: &Arc<Sock>, addr: u64, lenp: u64, peer: bool) -> SysResult {
    let a = {
        let st = s.st.lock();
        if peer {
            if st.conn != Conn::Connected { return Err(ENOTCONN); }
            (st.peer.0 as u32, st.peer.1)
        } else if st.conn == Conn::Connected { (dev::cid() as u32, st.port) }
        else { (st.bound_cid, if st.port == 0 { PORT_ANY } else { st.port }) }
    };
    write_addr(addr, lenp, a).map(|_| 0)
}

fn sys_recv(f: &FileRef, s: &Arc<Sock>, iov: &[(u64, u64)], flags: u64) -> SysResult {
    let total = iov.iter().fold(0u64, |a, v| a.saturating_add(v.1));
    for &(base, len) in iov { crate::syscall::check_user(base, len, true)?; }
    let d = recv(s, total.min(1 << 20) as usize, flags, f.nonblock())?;
    let mut off = 0;
    for &(base, len) in iov {
        let k = (len as usize).min(d.len() - off);
        copy_to_user(base, &d[off..off + k])?;
        off += k;
    }
    Ok(d.len() as u64)
}

fn sys_send(f: &FileRef, s: &Arc<Sock>, iov: &[(u64, u64)], flags: u64) -> SysResult {
    send_iov(iov, |chunk| send(s, chunk, flags, f.nonblock()))
}

const SOL_SOCKET: u64 = 1;
/// At level AF_VSOCK: the receive buffer's size, its limits, and the time to connect.
const SO_VM_BUFFER_SIZE: u64 = 0;
const SO_VM_CONNECT_TIMEOUT: u64 = 6;
const SO_VM_CONNECT_TIMEOUT_NEW: u64 = 8;

fn sys_setsockopt(s: &Arc<Sock>, level: u64, opt: u64, val: u64, len: u64) -> SysResult {
    let tv = || -> Result<u64, i64> {
        if len < 16 { return Err(EINVAL); }
        let [sec, usec]: [i64; 2] = read_user(val)?;
        if !(0..1_000_000).contains(&usec) { return Err(EDOM); }
        Ok((sec.max(0) as u64).saturating_mul(1000).saturating_add((usec as u64).div_ceil(1000)))
    };
    match (level, opt) {
        (SOL_SOCKET, 20 | 66) => { let v = tv()?; s.st.lock().rcvtimeo_ms = v; }
        (SOL_SOCKET, 21 | 67) => { let v = tv()?; s.st.lock().sndtimeo_ms = v; }
        (SOL_SOCKET, _) => {} // accepted and ignored
        (AF_VSOCK, SO_VM_CONNECT_TIMEOUT | SO_VM_CONNECT_TIMEOUT_NEW) => { let v = tv()?; s.st.lock().connect_ms = v.max(1); }
        (AF_VSOCK, SO_VM_BUFFER_SIZE) => {
            if len < 8 { return Err(EINVAL); }
            let v: u64 = read_user(val)?;
            let mut st = s.st.lock();
            // Never less than what was promised to the other end.
            let v = v.clamp(4096, 4 << 20) as u32;
            if st.conn != Conn::Connected || v > st.buf_alloc { st.buf_alloc = v; }
        }
        (AF_VSOCK, 1 | 2) => {}
        _ => return Err(ENOPROTOOPT),
    }
    Ok(0)
}

fn sys_getsockopt(s: &Arc<Sock>, level: u64, opt: u64, val: u64, lenp: u64) -> SysResult {
    let avail: i32 = read_user(lenp)?;
    if avail < 0 { return Err(EINVAL); }
    let b: Vec<u8> = {
        let mut st = s.st.lock();
        let int = |v: i32| v.to_le_bytes().to_vec();
        let tv = |ms: u64| [(ms / 1000).to_le_bytes(), (ms % 1000 * 1000).to_le_bytes()].concat();
        match (level, opt) {
            (SOL_SOCKET, 3) => int(SOCK_STREAM as i32),
            (SOL_SOCKET, 4) => int(core::mem::take(&mut st.err) as i32),
            (SOL_SOCKET, 7 | 8) => int(st.buf_alloc as i32),
            (SOL_SOCKET, 20) => tv(st.rcvtimeo_ms),
            (SOL_SOCKET, 21) => tv(st.sndtimeo_ms),
            (SOL_SOCKET, 30) => int((st.conn == Conn::Listening) as i32),
            (SOL_SOCKET, 38) => int(0),
            (SOL_SOCKET, 39) => int(AF_VSOCK as i32),
            (AF_VSOCK, SO_VM_BUFFER_SIZE) => (st.buf_alloc as u64).to_le_bytes().to_vec(),
            (AF_VSOCK, SO_VM_CONNECT_TIMEOUT) => tv(st.connect_ms),
            _ => return Err(ENOPROTOOPT),
        }
    };
    let n = (avail as usize).min(b.len());
    copy_to_user(val, &b[..n])?;
    write_user(lenp, n as u32)?;
    Ok(0)
}

/// A system call `n` on socket `s` (src/syscall.rs).
pub fn call(n: u64, f: &FileRef, s: &Arc<Sock>, [a1, a2, a3, a4, _a5]: [u64; 5]) -> SysResult {
    use crate::syscall::nr;
    match n {
        nr::BIND => sys_bind(s, a1, a2),
        nr::CONNECT => { let (cid, port) = read_addr(a1, a2)?; connect(s, cid, port, f.nonblock()).map(|_| 0) }
        nr::LISTEN => sys_listen(s, a1),
        nr::ACCEPT => sys_accept(f, s, a1, a2, 0),
        nr::ACCEPT4 => sys_accept(f, s, a1, a2, a3),
        nr::SENDTO if a4 != 0 => Err(if s.st.lock().conn == Conn::Connected { EISCONN } else { EOPNOTSUPP }),
        nr::SENDTO => sys_send(f, s, &[(a1, a2)], a3),
        nr::RECVFROM => { let r = sys_recv(f, s, &[(a1, a2)], a3)?; Ok(r) }
        nr::SENDMSG => { let m = read_msghdr(a1)?; sys_send(f, s, &m.2, a2) }
        nr::RECVMSG => {
            let m = read_msghdr(a1)?;
            let r = sys_recv(f, s, &m.2, a2)?;
            write_user(a1 + 8, 0u32)?; // no address,
            write_user(a1 + 40, 0u64)?; // no control messages,
            write_user(a1 + 48, 0u32)?; // no flags
            Ok(r)
        }
        nr::GETSOCKNAME => sys_getname(s, a1, a2, false),
        nr::GETPEERNAME => sys_getname(s, a1, a2, true),
        nr::SETSOCKOPT => sys_setsockopt(s, a1, a2, a3, a4),
        nr::GETSOCKOPT => sys_getsockopt(s, a1, a2, a3, a4),
        nr::SHUTDOWN => shutdown(s, a1).map(|_| 0),
        _ => Err(EOPNOTSUPP),
    }
}

// ---------------- /dev/vsock ----------------

struct VsockDev;

impl FileOps for VsockDev {
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> crate::vfs::Result<u64> {
        const IOCTL_VM_SOCKETS_GET_LOCAL_CID: u64 = 0x7b9;
        if cmd != IOCTL_VM_SOCKETS_GET_LOCAL_CID { return Err(ENOTTY); }
        write_user(arg, dev::cid() as u32)?;
        Ok(0)
    }
    fn seekable(&self) -> bool { false }
}

/// Open /dev/vsock (the misc major).
pub fn open() -> crate::vfs::Result<Arc<dyn FileOps>> { if dev::cid() != 0 { Ok(Arc::new(VsockDev)) } else { Err(ENODEV) } }
