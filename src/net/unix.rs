//! AF_UNIX (local) sockets: SOCK_STREAM, SOCK_SEQPACKET and SOCK_DGRAM, after Linux's
//! net/unix/af_unix.c.
//!
//! - Addresses are filesystem paths (bind makes an S_IFSOCK node, connect finds the
//!   socket through its inode), abstract names (leading NUL byte, never in the
//!   filesystem), or unnamed. `bind` with only the family autobinds an abstract name.
//! - Connections: `connect` makes the server's end at once (an "embryo" queued on the
//!   listener) so the client may write before `accept`; a full backlog makes the
//!   client wait.
//! - Messages carry data, file references (SCM_RIGHTS), the sender's credentials
//!   (SCM_CREDENTIALS / SO_PEERCRED) and, for datagrams, the sender's address. Stream
//!   reads join messages, but never across a message carrying files.
//! - Each socket has one wait queue, woken whenever its state changes (data arrives or
//!   is read, a connection is queued, the peer goes away). Readers sleep on their own
//!   queue, writers on the receiver's.
//! - Locking: one spinlock per socket, at most two at once (a listener, then the
//!   socket connecting to it); files in messages are
//!   dropped (which may close other sockets) only with no lock held.
//!
//! Not done: garbage collection of in-flight file cycles (a socket sent over itself
//! leaks), SO_PEEK_OFF, sendmmsg/recvmmsg, SCM_SECURITY.
use crate::cred::Which;
use crate::userns;
use crate::process;
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{copy_to_user, read_user, user_bytes, write_user, SysResult};
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::{namei, FileRef, Path};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

pub const AF_UNIX: u64 = 1;
const AF_UNSPEC: u16 = 0;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
const SOCK_RAW: u32 = 3;
pub const SOCK_SEQPACKET: u32 = 5;
pub(super) const SOCK_NONBLOCK: u64 = 0o4000;
pub(super) const SOCK_CLOEXEC: u64 = 0o2000000;

pub(super) const MSG_PEEK: u64 = 0x2;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u64 = 0x20;
pub(super) const MSG_DONTWAIT: u64 = 0x40;
const MSG_WAITALL: u64 = 0x100;
const MSG_NOSIGNAL: u64 = 0x4000;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;

const SOL_SOCKET: u64 = 1;
const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
/// Most files in one message (Linux SCM_MAX_FD).
const SCM_MAX_FD: usize = 253;

/// Default send/receive buffer (Linux net.core.{w,r}mem_default).
const DEFAULT_BUF: usize = 212_992;
/// Most datagrams queued on one socket (Linux net.unix.max_dgram_qlen).
const MAX_DGRAMS: usize = 512;
/// Largest stream piece taken from user memory at once.
const STREAM_CHUNK: usize = 64 * 1024;
/// sizeof(sun_path).
const PATH_LEN: usize = 108;

const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;

/// struct ucred.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Cred { pub pid: u32, pub uid: u32, pub gid: u32 }

/// May the current process send `c` as its credentials (Linux's scm_check_creds)? Its own
/// pid and ids, or any with the capability to become them.
fn may_claim(c: &Cred) -> bool {
    use crate::cred::{CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};
    process::with_current(|p| {
        let (m, cap) = (&p.cred, |n: u32| p.caps[0] & 1 << n != 0);
        (c.pid as u64 == p.tgid || m.ns.is_none() && cap(CAP_SYS_ADMIN))
            && ([m.uid, m.euid, m.suid].contains(&c.uid) || cap(CAP_SETUID))
            && ([m.gid, m.egid, m.sgid].contains(&c.gid) || cap(CAP_SETGID))
    })
}

/// SO_PEERCRED / SCM_CREDENTIALS: the pid and effective ids (the kernel's; translated for
/// whoever reads them).
fn current_cred() -> Cred {
    let (pid, uid, gid) = process::with_current(|p| (p.tgid, p.cred.euid, p.cred.egid));
    Cred { pid: pid as u32, uid, gid }
}

/// A socket address: the bytes of sun_path that matter. Empty: unnamed. Leading 0:
/// abstract (every byte counts). Otherwise a path (up to its NUL).
type Name = Vec<u8>;

/// Where bound sockets are found.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    /// In the network namespace with this inode number.
    Abstract(u64, Vec<u8>),
    Inode(u64, u64),
}

static NAMES: SpinLockNoIrq<BTreeMap<Key, Weak<UnixSock>>> = SpinLockNoIrq::new(BTreeMap::new());

struct Binding { key: Key, _path: Option<Path> }

struct Msg { data: Vec<u8>, off: usize, fds: Vec<FileRef>, from: Name, cred: Cred }

#[derive(Clone, Copy, PartialEq)]
enum Conn { Unconnected, Listening, Connected }

struct State {
    conn: Conn,
    name: Name,
    binding: Option<Binding>,
    /// The other end (stream/seqpacket) or the default destination (datagram).
    peer: Weak<UnixSock>,
    peer_name: Name,
    /// A datagram socket was connected (sending without an address then fails with
    /// ECONNREFUSED rather than ENOTCONN once the destination is gone).
    has_peer: bool,
    rx: VecDeque<Msg>,
    rx_bytes: usize,
    /// RCV_SHUTDOWN / SEND_SHUTDOWN: ours, plus the peer's shutdowns mirrored.
    shut: u8,
    backlog: usize,
    accept_q: VecDeque<Arc<UnixSock>>,
    /// Pending error (SO_ERROR), reported once.
    err: i64,
    peercred: Option<Cred>,
    passcred: bool,
    rcvtimeo_ms: u64,
    sndtimeo_ms: u64,
    rcvbuf: usize,
    sndbuf: usize,
    closed: bool,
}

pub struct UnixSock {
    kind: u32,
    /// Who made it (SO_PEERCRED of the other end for a listener's connections).
    owner: Cred,
    /// Inode number of its network namespace: where abstract names are looked up.
    net: u64,
    st: SpinLockNoIrq<State>,
    wq: Arc<WaitQueue>,
}

impl UnixSock {
    fn new(kind: u32, owner: Cred, net: u64) -> Arc<UnixSock> {
        Arc::new(UnixSock {
            kind,
            owner,
            net,
            st: SpinLockNoIrq::new(State {
                conn: Conn::Unconnected, name: Vec::new(), binding: None, peer: Weak::new(), peer_name: Vec::new(), has_peer: false,
                rx: VecDeque::new(), rx_bytes: 0, shut: 0, backlog: 0, accept_q: VecDeque::new(), err: 0,
                peercred: None, passcred: false, rcvtimeo_ms: 0, sndtimeo_ms: 0,
                rcvbuf: DEFAULT_BUF, sndbuf: DEFAULT_BUF, closed: false,
            }),
            wq: WaitQueue::new_arc(),
        })
    }
    fn connection(&self) -> bool { self.kind != SOCK_DGRAM }
    fn wake(&self) { self.wq.wake_all(); }
}

/// Sleep on `q` until `cond`, a timeout (EAGAIN) or a signal.
pub(super) fn wait(q: &WaitQueue, timeo_ms: u64, cond: impl FnMut() -> bool) -> Result<(), i64> {
    let deadline = (timeo_ms != 0).then(|| crate::time::monotonic_ns().saturating_add(timeo_ms.saturating_mul(1_000_000)));
    let intr = if timeo_ms == 0 { ERESTARTSYS } else { EINTR };
    if process::wait_interruptible(&[q], deadline, intr, cond)? { Ok(()) } else { Err(EAGAIN) }
}

pub(super) fn sigpipe(flags: u64) {
    if flags & MSG_NOSIGNAL == 0 { process::kill_thread(process::current_pid(), process::SIGPIPE); }
}

// ---------------- addresses ----------------

/// Parse a user sockaddr_un. Ok(None): the family alone (autobind / AF_UNSPEC).
fn read_addr(addr: u64, len: u64) -> Result<(u16, Option<Name>), i64> {
    if len < 2 || len > 2 + PATH_LEN as u64 { return Err(EINVAL); }
    let b = user_bytes(addr, len)?;
    let family = u16::from_le_bytes([b[0], b[1]]);
    if family == AF_UNSPEC { return Ok((family, None)); }
    if family as u64 != AF_UNIX { return Err(EINVAL); }
    let path = &b[2..];
    if path.is_empty() { return Ok((family, None)); }
    if path[0] == 0 { return Ok((family, Some(path.to_vec()))); }
    let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    Ok((family, Some(path[..n].to_vec())))
}

/// Write `name` as a sockaddr_un to user `addr` (up to *lenp bytes), setting *lenp to
/// its full length.
fn write_addr(addr: u64, lenp: u64, name: &[u8]) -> Result<(), i64> {
    if addr == 0 || lenp == 0 { return Ok(()); }
    let avail: u32 = read_user(lenp)?;
    if (avail as i32) < 0 { return Err(EINVAL); }
    let mut b = Vec::with_capacity(3 + name.len());
    b.extend_from_slice(&(AF_UNIX as u16).to_le_bytes());
    b.extend_from_slice(name);
    if !name.is_empty() && name[0] != 0 { b.push(0); } // a path: with its NUL
    let n = (avail as usize).min(b.len());
    copy_to_user(addr, &b[..n])?;
    write_user(lenp, b.len() as u32)?;
    Ok(())
}

fn path_str(name: &[u8]) -> Result<alloc::string::String, i64> {
    core::str::from_utf8(name).map(alloc::string::String::from).map_err(|_| EINVAL)
}

fn current_net() -> u64 { super::ns::ino(&super::ns::current()) }

/// The socket bound to `name`, for one in network namespace `net` (paths are the same in
/// all).
fn find(net: u64, name: &[u8]) -> Result<Arc<UnixSock>, i64> {
    let key = if name[0] == 0 {
        Key::Abstract(net, name.to_vec())
    } else {
        let p = namei::lookup_path(&crate::vfs::current_root(), &crate::vfs::current_cwd(), &path_str(name)?, namei::FOLLOW)?;
        let inode = p.inode();
        if inode.meta.lock().mode & crate::vfs::S_IFMT != crate::vfs::S_IFSOCK { return Err(ECONNREFUSED); }
        crate::vfs::permission(&inode, crate::vfs::MAY_WRITE)?; // connecting/sending writes to it
        Key::Inode(inode.sb.dev, inode.ino)
    };
    NAMES.lock().get(&key).and_then(|w| w.upgrade()).ok_or(ECONNREFUSED)
}

static AUTOBIND: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// bind(): give `s` the address `name` (None: an abstract "\0XXXXX" name).
fn bind(s: &Arc<UnixSock>, name: Option<Name>) -> Result<(), i64> {
    if s.st.lock().binding.is_some() { return Err(EINVAL); }
    let (key, path, name) = match name {
        None => loop {
            let n = AUTOBIND.fetch_add(1, core::sync::atomic::Ordering::Relaxed) & 0xfffff;
            let name: Name = alloc::format!("\0{:05x}", n).into_bytes();
            let key = Key::Abstract(s.net, name.clone());
            if !NAMES.lock().get(&key).is_some_and(|w| w.strong_count() > 0) { break (key, None, name); }
        },
        Some(name) if name[0] == 0 => (Key::Abstract(s.net, name.clone()), None, name),
        Some(name) => {
            let (root, cwd, p) = (crate::vfs::current_root(), crate::vfs::current_cwd(), path_str(&name)?);
            namei::mknod(&root, &cwd, &p, crate::vfs::S_IFSOCK | 0o777, 0).map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
            let path = namei::lookup_path(&root, &cwd, &p, 0)?;
            let inode = path.inode();
            (Key::Inode(inode.sb.dev, inode.ino), Some(path), name)
        }
    };
    {
        let mut names = NAMES.lock();
        if names.get(&key).is_some_and(|w| w.strong_count() > 0) { return Err(EADDRINUSE); }
        names.insert(key.clone(), Arc::downgrade(s));
    }
    let mut st = s.st.lock();
    if st.binding.is_some() {
        drop(st);
        unbind(s, &key);
        return Err(EINVAL);
    }
    st.binding = Some(Binding { key, _path: path });
    st.name = name;
    Ok(())
}

/// Drop the registry entry `key` if it is `s`'s.
fn unbind(s: &Arc<UnixSock>, key: &Key) {
    let mut names = NAMES.lock();
    if names.get(key).is_some_and(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(s))) { names.remove(key); }
}

// ---------------- connections ----------------

fn listen(s: &Arc<UnixSock>, backlog: i64) -> Result<(), i64> {
    if !s.connection() { return Err(EOPNOTSUPP); }
    let mut st = s.st.lock();
    if st.binding.is_none() || st.conn == Conn::Connected { return Err(EINVAL); }
    st.conn = Conn::Listening;
    st.backlog = backlog.clamp(0, 4096) as usize;
    drop(st);
    s.wake();
    Ok(())
}

fn connect(s: &Arc<UnixSock>, addr: u64, len: u64, nonblock: bool) -> Result<(), i64> {
    let (family, name) = read_addr(addr, len)?;
    if !s.connection() {
        // Datagram: set (or with AF_UNSPEC clear) the default destination.
        if family == AF_UNSPEC {
            let mut st = s.st.lock();
            st.peer = Weak::new();
            st.peer_name.clear();
            st.has_peer = false;
            return Ok(());
        }
        let name = name.ok_or(EINVAL)?;
        let t = find(s.net, &name)?;
        if t.kind != s.kind { return Err(EPROTOTYPE); }
        let tname = t.st.lock().name.clone();
        let mut st = s.st.lock();
        st.peer = Arc::downgrade(&t);
        st.peer_name = tname;
        st.has_peer = true;
        return Ok(());
    }
    let name = name.ok_or(EINVAL)?;
    match s.st.lock().conn {
        Conn::Connected => return Err(EISCONN),
        Conn::Listening => return Err(EINVAL),
        Conn::Unconnected => {}
    }
    let t = find(s.net, &name)?;
    if t.kind != s.kind { return Err(EPROTOTYPE); }
    // Its own name: it wasn't listening a moment ago (and below, t's lock and then s's
    // would be the same lock).
    if Arc::ptr_eq(&t, s) { return Err(ECONNREFUSED); }
    let me = current_cred();
    let embryo = UnixSock::new(s.kind, t.owner, t.net);
    let my_name = s.st.lock().name.clone();
    let t_name = t.st.lock().name.clone();
    {
        let mut e = embryo.st.lock();
        e.conn = Conn::Connected;
        e.peer = Arc::downgrade(s);
        e.peer_name = my_name;
        e.peercred = Some(me);
        e.name = t_name;
    }
    let timeo = s.st.lock().sndtimeo_ms;
    loop {
        {
            let mut ts = t.st.lock();
            if ts.conn != Conn::Listening || ts.closed { return Err(ECONNREFUSED); }
            if ts.accept_q.len() <= ts.backlog {
                // Connected from here on (a second connect() racing us loses).
                {
                    let mut st = s.st.lock();
                    if st.conn != Conn::Unconnected { return Err(EISCONN); }
                    st.conn = Conn::Connected;
                    st.peer = Arc::downgrade(&embryo);
                    st.peer_name = ts.name.clone();
                    st.peercred = Some(t.owner);
                }
                ts.accept_q.push_back(embryo);
                break;
            }
        }
        if nonblock { return Err(EAGAIN); }
        wait(&t.wq, timeo, || { let ts = t.st.lock(); ts.conn != Conn::Listening || ts.closed || ts.accept_q.len() <= ts.backlog })?;
    }
    t.wake();
    s.wake();
    Ok(())
}

fn accept(s: &Arc<UnixSock>, nonblock: bool) -> Result<Arc<UnixSock>, i64> {
    if !s.connection() { return Err(EOPNOTSUPP); }
    let timeo = s.st.lock().rcvtimeo_ms;
    loop {
        {
            let mut st = s.st.lock();
            if st.conn != Conn::Listening { return Err(EINVAL); }
            if let Some(e) = st.accept_q.pop_front() {
                drop(st);
                s.wake(); // a waiting connect() may now fit
                return Ok(e);
            }
        }
        if nonblock { return Err(EAGAIN); }
        wait(&s.wq, timeo, || { let st = s.st.lock(); st.conn != Conn::Listening || !st.accept_q.is_empty() })?;
    }
}

/// A new connected pair (socketpair).
fn pair(kind: u32) -> (Arc<UnixSock>, Arc<UnixSock>) {
    let (c, net) = (current_cred(), current_net());
    let (a, b) = (UnixSock::new(kind, c, net), UnixSock::new(kind, c, net));
    for (x, y) in [(&a, &b), (&b, &a)] {
        let mut st = x.st.lock();
        st.peer = Arc::downgrade(y);
        st.peercred = Some(c);
        st.has_peer = true;
        if kind != SOCK_DGRAM { st.conn = Conn::Connected; }
    }
    (a, b)
}

fn shutdown(s: &Arc<UnixSock>, how: u64) -> Result<(), i64> {
    if how > 2 { return Err(EINVAL); }
    let mode = (how as u8 + 1) & (RCV_SHUTDOWN | SEND_SHUTDOWN); // SHUT_RD 0, WR 1, RDWR 2
    let peer = {
        let mut st = s.st.lock();
        if s.connection() && st.conn != Conn::Connected { return Err(ENOTCONN); }
        st.shut |= mode;
        st.peer.upgrade()
    };
    s.wake();
    if s.connection() {
        if let Some(p) = peer {
            // Our end not sending means theirs gets no more data, and vice versa.
            let mut m = 0;
            if mode & SEND_SHUTDOWN != 0 { m |= RCV_SHUTDOWN; }
            if mode & RCV_SHUTDOWN != 0 { m |= SEND_SHUTDOWN; }
            p.st.lock().shut |= m;
            p.wake();
        }
    }
    Ok(())
}

/// The last file reference went away.
fn release(s: &Arc<UnixSock>) {
    let (peer, accept_q, rx, binding, unread) = {
        let mut st = s.st.lock();
        st.closed = true;
        st.shut = RCV_SHUTDOWN | SEND_SHUTDOWN;
        let unread = !st.rx.is_empty();
        st.rx_bytes = 0;
        (core::mem::take(&mut st.peer), core::mem::take(&mut st.accept_q), core::mem::take(&mut st.rx), st.binding.take(), unread)
    };
    if let Some(b) = binding { unbind(s, &b.key); }
    s.wake();
    // Connections nobody accepted: their clients see the server end close.
    for e in accept_q { release(&e); }
    if s.connection() {
        if let Some(p) = peer.upgrade() {
            {
                let mut ps = p.st.lock();
                if core::ptr::eq(ps.peer.as_ptr(), Arc::as_ptr(s)) {
                    ps.shut = RCV_SHUTDOWN | SEND_SHUTDOWN;
                    if unread { ps.err = ECONNRESET; }
                }
            }
            p.wake();
        }
    }
    drop(rx); // in-flight files: may close more sockets (no lock held)
}

// ---------------- data ----------------

/// Send `data` (stream: possibly part of it). `fds` go with the first byte.
fn send(s: &Arc<UnixSock>, data: &[u8], to: Option<Name>, fds: Vec<FileRef>, cred: Cred, flags: u64, nonblock: bool) -> Result<usize, i64> {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let (target, timeo, from, had_peer) = {
        let mut st = s.st.lock();
        if s.connection() {
            if to.is_some() { return Err(if st.conn == Conn::Connected { EISCONN } else { EOPNOTSUPP }); }
            if st.err != 0 { return Err(core::mem::take(&mut st.err)); }
            if st.shut & SEND_SHUTDOWN != 0 { drop(st); sigpipe(flags); return Err(EPIPE); }
            if st.conn != Conn::Connected { return Err(ENOTCONN); }
        }
        (st.peer.clone(), st.sndtimeo_ms, st.name.clone(), st.has_peer)
    };
    let target = match &to {
        Some(name) => {
            let t = find(s.net, name)?;
            if t.kind != s.kind { return Err(EPROTOTYPE); }
            // A datagram socket connected elsewhere takes nothing from us.
            if let Some(p) = t.st.lock().peer.upgrade() { if !Arc::ptr_eq(&p, s) { return Err(EPERM); } }
            t
        }
        None => match target.upgrade() {
            Some(t) => t,
            None if s.connection() => { sigpipe(flags); return Err(EPIPE); }
            None => return Err(if had_peer { ECONNREFUSED } else { ENOTCONN }),
        },
    };
    // (No SIGPIPE for datagrams, here and below.)
    if s.kind == SOCK_DGRAM && s.st.lock().shut & SEND_SHUTDOWN != 0 { return Err(EPIPE); }
    if s.kind != SOCK_STREAM && data.len() > target.st.lock().rcvbuf.max(DEFAULT_BUF) { return Err(EMSGSIZE); }
    // An empty write to a stream sends nothing, descriptors included (as on Linux).
    if s.kind == SOCK_STREAM && data.is_empty() { return Ok(0); }
    let mut fds = Some(fds);
    let mut sent = 0;
    loop {
        let left = data.len() - sent;
        // Room for the next piece? (Stream: any; messages: all of it, or an empty queue.)
        let r = {
            let mut ts = target.st.lock();
            // Every reason the wait below ends for must be dealt with here, or this loops
            // forever: a datagram socket that stopped receiving counts too.
            if ts.closed && !s.connection() {
                Err(ECONNREFUSED)
            } else if ts.closed || ts.shut & RCV_SHUTDOWN != 0 {
                Err(EPIPE)
            } else {
                let room = ts.rcvbuf.saturating_sub(ts.rx_bytes);
                let n = if s.kind == SOCK_STREAM { room.min(left) } else { left };
                let fits = if s.kind == SOCK_STREAM { n > 0 }
                           else { (ts.rx.is_empty() || n <= room) && (s.kind != SOCK_DGRAM || ts.rx.len() < MAX_DGRAMS) };
                if fits {
                    let piece = data[sent..sent + n].to_vec();
                    let f = fds.take().unwrap_or_default();
                    // Join a stream's small writes (no files involved, same sender).
                    let joined = s.kind == SOCK_STREAM && f.is_empty() && ts.rx.back_mut()
                        .filter(|m| m.fds.is_empty() && m.cred == cred && m.data.len() < STREAM_CHUNK)
                        .map(|m| m.data.extend_from_slice(&piece)).is_some();
                    if !joined {
                        ts.rx.push_back(Msg { data: piece, off: 0, fds: f, from: from.clone(), cred });
                    }
                    ts.rx_bytes += n;
                    Ok(n)
                } else { Ok(usize::MAX) }
            }
        };
        match r {
            Err(EPIPE) if s.connection() => { if sent > 0 { break; } sigpipe(flags); return Err(EPIPE); }
            Err(e) => return Err(e),
            Ok(usize::MAX) => {
                if nonblock { if sent > 0 { break; } return Err(EAGAIN); }
                let need = if s.kind == SOCK_STREAM { 1 } else { left };
                let w = wait(&target.wq, timeo, || {
                    let ts = target.st.lock();
                    ts.closed || ts.shut & RCV_SHUTDOWN != 0 || ts.rx.is_empty()
                        || (ts.rcvbuf.saturating_sub(ts.rx_bytes) >= need && (s.kind != SOCK_DGRAM || ts.rx.len() < MAX_DGRAMS))
                });
                if let Err(e) = w { if sent > 0 { break; } return Err(e); }
            }
            Ok(n) => {
                sent += n;
                target.wake();
                if sent == data.len() { break; }
            }
        }
    }
    Ok(sent)
}

/// What one receive got.
struct Recv { data: Vec<u8>, full: usize, from: Name, fds: Vec<FileRef>, cred: Option<Cred>, eof: bool }

fn recv(s: &Arc<UnixSock>, max: usize, flags: u64, nonblock: bool) -> Result<Recv, i64> {
    let nonblock = nonblock || flags & MSG_DONTWAIT != 0;
    let peek = flags & MSG_PEEK != 0;
    let timeo = s.st.lock().rcvtimeo_ms;
    let mut out = Recv { data: Vec::new(), full: 0, from: Vec::new(), fds: Vec::new(), cred: None, eof: false };
    loop {
        let mut drop_later: Vec<Msg> = Vec::new();
        let done = {
            let mut st = s.st.lock();
            match st.conn {
                Conn::Listening => return Err(EINVAL),
                Conn::Unconnected if s.connection() && st.shut == 0 => return Err(if s.kind == SOCK_STREAM { EINVAL } else { ENOTCONN }),
                _ => {}
            }
            if st.rx.is_empty() {
                if st.err != 0 && out.data.is_empty() { return Err(core::mem::take(&mut st.err)); }
                if st.shut & RCV_SHUTDOWN != 0 || st.closed { out.eof = true; true } else { false }
            } else if s.kind == SOCK_STREAM {
                let mut i = 0;
                let passcred = st.passcred;
                let mut taken = 0;
                let mut boundary = false; // stopped at another sender's message
                while i < st.rx.len() && out.data.len() < max {
                    let m = &mut st.rx[i];
                    if !out.data.is_empty() && passcred && out.cred != Some(m.cred) { boundary = true; break; }
                    if out.cred.is_none() { out.cred = Some(m.cred); out.from = m.from.clone(); }
                    let n = (m.data.len() - m.off).min(max - out.data.len());
                    out.data.extend_from_slice(&m.data[m.off..m.off + n]);
                    let had_fds = !m.fds.is_empty();
                    if had_fds { out.fds = if peek { m.fds.clone() } else { core::mem::take(&mut m.fds) }; }
                    if !peek { m.off += n; taken += n; }
                    i += 1;
                    if had_fds { break; }
                }
                if !peek {
                    st.rx_bytes -= taken;
                    while st.rx.front().is_some_and(|m| m.off == m.data.len() && m.fds.is_empty()) {
                        drop_later.push(st.rx.pop_front().unwrap());
                    }
                }
                out.full = out.data.len();
                let waitall = flags & MSG_WAITALL != 0 && !nonblock && !peek;
                // Whatever stopped the loop must end a MSG_WAITALL too: with data still
                // queued, the wait below returns at once.
                !waitall || out.data.len() >= max || !out.fds.is_empty() || boundary
            } else {
                let m = if peek {
                    let m = st.rx.front().unwrap();
                    Msg { data: m.data.clone(), off: 0, fds: m.fds.clone(), from: m.from.clone(), cred: m.cred }
                } else {
                    let m = st.rx.pop_front().unwrap();
                    st.rx_bytes -= m.data.len();
                    m
                };
                out.full = m.data.len();
                out.data = m.data;
                out.data.truncate(max);
                out.fds = m.fds;
                out.from = m.from;
                out.cred = Some(m.cred);
                true
            }
        };
        drop(drop_later);
        if !peek { s.wake(); } // senders waiting for room
        if done { return Ok(out); }
        if nonblock {
            if !out.data.is_empty() { return Ok(out); }
            return Err(EAGAIN);
        }
        let r = wait(&s.wq, timeo, || { let st = s.st.lock(); !st.rx.is_empty() || st.shut & RCV_SHUTDOWN != 0 || st.closed || st.err != 0 || st.conn == Conn::Listening });
        if let Err(e) = r { if !out.data.is_empty() { return Ok(out); } return Err(e); }
    }
}

fn poll_state(s: &Arc<UnixSock>) -> PollState {
    let (readable, hup, peer, conn) = {
        let st = s.st.lock();
        let readable = !st.rx.is_empty() || st.shut & RCV_SHUTDOWN != 0 || st.err != 0
            || (st.conn == Conn::Listening && !st.accept_q.is_empty());
        let hup = st.shut == RCV_SHUTDOWN | SEND_SHUTDOWN || (s.connection() && st.conn == Conn::Unconnected);
        (readable, hup, st.peer.upgrade(), st.conn)
    };
    let writable = match peer {
        _ if conn == Conn::Listening => false,
        Some(p) => { let ps = p.st.lock(); ps.closed || ps.rx_bytes < ps.rcvbuf && (s.kind != SOCK_DGRAM || ps.rx.len() < MAX_DGRAMS) }
        None => true,
    };
    (readable, writable, hup)
}

// ---------------- files ----------------

pub struct UnixFile { sock: Arc<UnixSock> }

impl FileOps for UnixFile {
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> crate::vfs::Result<usize> {
        let r = recv(&self.sock, out.len(), 0, f.nonblock())?;
        out[..r.data.len()].copy_from_slice(&r.data);
        Ok(r.data.len())
    }
    fn write(&self, f: &File, data: &[u8], _pos: &mut u64) -> crate::vfs::Result<usize> {
        send(&self.sock, data, None, Vec::new(), current_cred(), 0, f.nonblock())
    }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> crate::vfs::Result<u64> {
        // Interface and routing requests work on any socket (musl's if_nametoindex
        // asks an AF_UNIX one).
        if (0x8900..=0x89ff).contains(&cmd) && cmd != 0x8905 && cmd != 0x8906 {
            return crate::net::ioctl::ioctl(&super::SockRef { ns: super::ns::current(), id: u32::MAX }, cmd, arg);
        }
        const SIOCOUTQ: u64 = 0x5411;
        const SIOCINQ: u64 = 0x541B;
        let v = match cmd {
            SIOCINQ => {
                let st = self.sock.st.lock();
                if st.conn == Conn::Listening { return Err(EINVAL); }
                if self.sock.kind == SOCK_STREAM { st.rx_bytes } else { st.rx.front().map_or(0, |m| m.data.len()) }
            }
            SIOCOUTQ => 0,
            _ => return Err(ENOTTY),
        };
        write_user(arg, v as u32)?;
        Ok(0)
    }
    fn poll(&self, _f: &File) -> PollState { poll_state(&self.sock) }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> {
        let mut v = alloc::vec![PollWait::Shared(self.sock.wq.clone())];
        if let Some(p) = self.sock.st.lock().peer.upgrade() { v.push(PollWait::Shared(p.wq.clone())); }
        v
    }
    fn release(&self, _f: &File) { release(&self.sock) }
    fn seekable(&self) -> bool { false }
    fn as_any(&self) -> Option<&dyn core::any::Any> { Some(self) }
}

fn new_file(s: Arc<UnixSock>, ty: u64) -> FileRef {
    crate::vfs::sockfs::new_socket_file(Arc::new(UnixFile { sock: s }), if ty & SOCK_NONBLOCK != 0 { crate::vfs::O_NONBLOCK } else { 0 })
}

pub(super) fn install(f: FileRef, ty: u64) -> SysResult { crate::vfs::syscalls::install_fd(f, ty & SOCK_CLOEXEC != 0, 0) }

/// The AF_UNIX socket behind `fd`, if it is one.
pub fn of(fd: u64) -> Result<Option<(FileRef, Arc<UnixSock>)>, i64> {
    let f = crate::vfs::syscalls::get_file(fd)?;
    let s = f.fops.as_any().and_then(|a| a.downcast_ref::<UnixFile>()).map(|u| u.sock.clone());
    Ok(s.map(|s| (f, s)))
}

// ---------------- system calls ----------------

fn kind_of(ty: u64, proto: u64) -> Result<u32, i64> {
    if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return Err(EINVAL); }
    if proto != 0 && proto != AF_UNIX { return Err(EPROTONOSUPPORT); }
    match (ty & 0xf) as u32 {
        SOCK_STREAM => Ok(SOCK_STREAM),
        SOCK_DGRAM | SOCK_RAW => Ok(SOCK_DGRAM), // Linux treats SOCK_RAW as SOCK_DGRAM
        SOCK_SEQPACKET => Ok(SOCK_SEQPACKET),
        _ => Err(ESOCKTNOSUPPORT),
    }
}

pub fn sys_socket(ty: u64, proto: u64) -> SysResult {
    let kind = kind_of(ty, proto)?;
    install(new_file(UnixSock::new(kind, current_cred(), current_net()), ty), ty)
}

pub fn sys_socketpair(ty: u64, proto: u64, sv: u64) -> SysResult {
    let kind = kind_of(ty, proto)?;
    let (a, b) = pair(kind);
    let (fa, fb) = (new_file(a, ty), new_file(b, ty));
    let ia = install(fa, ty)?;
    let ib = match install(fb, ty) { Ok(i) => i, Err(e) => { let _ = crate::vfs::syscalls::sys_close(ia); return Err(e); } };
    if let Err(e) = write_user(sv, [ia as i32, ib as i32]) {
        let _ = crate::vfs::syscalls::sys_close(ia);
        let _ = crate::vfs::syscalls::sys_close(ib);
        return Err(e);
    }
    Ok(0)
}

pub fn sys_bind(s: &Arc<UnixSock>, addr: u64, len: u64) -> SysResult {
    let (family, name) = read_addr(addr, len)?;
    if family as u64 != AF_UNIX { return Err(EINVAL); }
    bind(s, name).map(|_| 0)
}

pub fn sys_connect(f: &FileRef, s: &Arc<UnixSock>, addr: u64, len: u64) -> SysResult {
    connect(s, addr, len, f.nonblock()).map(|_| 0)
}

pub fn sys_listen(s: &Arc<UnixSock>, backlog: u64) -> SysResult { listen(s, backlog as i32 as i64).map(|_| 0) }

pub fn sys_accept(f: &FileRef, s: &Arc<UnixSock>, addr: u64, lenp: u64, flags: u64) -> SysResult {
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 { return Err(EINVAL); }
    let e = accept(s, f.nonblock())?;
    let peer = e.st.lock().peer_name.clone();
    let file = new_file(e, flags); // dropping it on error closes the connection
    write_addr(addr, lenp, &peer)?;
    install(file, flags)
}

pub fn sys_getname(s: &Arc<UnixSock>, addr: u64, lenp: u64, peer: bool) -> SysResult {
    let name = {
        let st = s.st.lock();
        if peer {
            let connected = if s.connection() { st.conn == Conn::Connected } else { st.has_peer };
            if !connected { return Err(ENOTCONN); }
            st.peer_name.clone()
        } else { st.name.clone() }
    };
    write_addr(addr, lenp, &name).map(|_| 0)
}

pub fn sys_shutdown(s: &Arc<UnixSock>, how: u64) -> SysResult { shutdown(s, how).map(|_| 0) }

/// Send user (base, len) pieces in stream-sized chunks through `f`, which returns how
/// much it took; stops at a short count, or at an error after some data went.
pub(super) fn send_iov(iov: &[(u64, u64)], mut f: impl FnMut(&[u8]) -> Result<usize, i64>) -> SysResult {
    if iov.iter().all(|v| v.1 == 0) { return f(&[]).map(|n| n as u64); }
    let mut sent = 0u64;
    for &(base, len) in iov {
        let mut off = 0;
        while off < len {
            let n = (len - off).min(STREAM_CHUNK as u64);
            let r = user_bytes(base + off, n).and_then(|chunk| f(&chunk));
            match r {
                Ok(k) => { sent += k as u64; off += k as u64; if (k as u64) < n { return Ok(sent); } }
                Err(_) if sent > 0 => return Ok(sent),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(sent)
}

fn do_send(f: &FileRef, s: &Arc<UnixSock>, iov: &[(u64, u64)], to: Option<Name>, fds: Vec<FileRef>, cred: Cred, flags: u64) -> SysResult {
    let total: u64 = iov.iter().fold(0u64, |a, v| a.saturating_add(v.1));
    if s.kind == SOCK_STREAM {
        let mut fds = Some(fds);
        send_iov(iov, |chunk| send(s, chunk, to.clone(), fds.take().unwrap_or_default(), cred, flags, f.nonblock()))
    } else {
        if total > DEFAULT_BUF as u64 * 4 { return Err(EMSGSIZE); }
        let mut data = Vec::with_capacity(total as usize);
        for &(base, len) in iov { data.extend_from_slice(&user_bytes(base, len)?); }
        send(s, &data, to, fds, cred, flags, f.nonblock()).map(|n| n as u64)
    }
}

pub fn sys_sendto(f: &FileRef, s: &Arc<UnixSock>, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    let to = if addr != 0 { read_addr(addr, alen)?.1 } else { None };
    if addr != 0 && to.is_none() { return Err(EINVAL); }
    do_send(f, s, &[(buf, len)], to, Vec::new(), current_cred(), flags)
}

pub fn sys_recvfrom(f: &FileRef, s: &Arc<UnixSock>, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    crate::syscall::check_user(buf, len, true)?;
    let r = recv(s, len.min(1 << 20) as usize, flags, f.nonblock())?;
    copy_to_user(buf, &r.data)?;
    if addr != 0 {
        if r.from.is_empty() { write_user(alen, 0u32)?; } else { write_addr(addr, alen, &r.from)?; }
    }
    Ok(if flags & MSG_TRUNC != 0 && s.kind != SOCK_STREAM { r.full } else { r.data.len() } as u64)
}

/// struct msghdr: (name, namelen, iovecs, control, controllen).
pub(super) fn read_msghdr(msg: u64) -> Result<(u64, u32, Vec<(u64, u64)>, u64, u64), i64> {
    let h: [u64; 7] = read_user(msg)?;
    let (iov, iovlen) = (h[2], h[3]);
    if iovlen > 1024 { return Err(EMSGSIZE); }
    let mut v = Vec::new();
    for i in 0..iovlen {
        let [base, len]: [u64; 2] = read_user(iov + i * 16)?;
        if (len as i64) < 0 { return Err(EINVAL); }
        v.push((base, len));
    }
    Ok((h[0], h[1] as u32, v, h[4], h[5]))
}

const fn cmsg_align(n: usize) -> usize { (n + 7) & !7 }

pub fn sys_sendmsg(f: &FileRef, s: &Arc<UnixSock>, msg: u64, flags: u64) -> SysResult {
    let (name, namelen, iov, control, controllen) = read_msghdr(msg)?;
    let to = if name != 0 && namelen > 0 { Some(read_addr(name, namelen as u64)?.1.ok_or(EINVAL)?) } else { None };
    let mut fds = Vec::new();
    let mut cred = current_cred();
    if control != 0 && controllen > 0 {
        if controllen > 64 * 1024 { return Err(ENOBUFS); }
        let c = user_bytes(control, controllen)?;
        let mut off = 0;
        while off + 16 <= c.len() {
            let len = u64::from_le_bytes(c[off..off + 8].try_into().unwrap()) as usize;
            let level = i32::from_le_bytes(c[off + 8..off + 12].try_into().unwrap());
            let ty = i32::from_le_bytes(c[off + 12..off + 16].try_into().unwrap());
            if len < 16 || len > c.len() - off { return Err(EINVAL); }
            if level as u64 != SOL_SOCKET { return Err(EINVAL); }
            let data = &c[off + 16..off + len];
            match ty {
                SCM_RIGHTS => {
                    let n = data.len() / 4;
                    if fds.len() + n > SCM_MAX_FD { return Err(ETOOMANYREFS); }
                    for i in 0..n {
                        let fd = i32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap());
                        if fd < 0 { return Err(EBADF); }
                        fds.push(crate::vfs::syscalls::get_file(fd as u64)?);
                    }
                }
                SCM_CREDENTIALS => {
                    if data.len() < 12 { return Err(EINVAL); }
                    let w = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
                    cred = Cred { pid: crate::pidns::arg(w(0) as u64).ok_or(ESRCH)? as u32, uid: userns::arg(Which::User, w(4))?, gid: userns::arg(Which::Group, w(8))? };
                    if !may_claim(&cred) { return Err(EPERM); }
                }
                _ => return Err(EINVAL),
            }
            off += cmsg_align(len);
        }
    }
    do_send(f, s, &iov, to, fds, cred, flags)
}

pub fn sys_recvmsg(f: &FileRef, s: &Arc<UnixSock>, msg: u64, flags: u64) -> SysResult {
    let (name, _, iov, control, controllen) = read_msghdr(msg)?;
    let total: u64 = iov.iter().fold(0u64, |a, v| a.saturating_add(v.1));
    for &(base, len) in &iov { crate::syscall::check_user(base, len, true)?; }
    let r = recv(s, total.min(1 << 20) as usize, flags, f.nonblock())?;
    let mut off = 0;
    for (base, len) in iov {
        if off >= r.data.len() { break; }
        let k = (len as usize).min(r.data.len() - off);
        copy_to_user(base, &r.data[off..off + k])?;
        off += k;
    }
    if name != 0 {
        if r.from.is_empty() { write_user(msg + 8, 0u32)?; } else { write_addr(name, msg + 8, &r.from)?; }
    }
    // Control messages: credentials (SO_PASSCRED), then files.
    let mut mflags = 0u32;
    let mut used = 0usize;
    let room = if control != 0 { controllen as usize } else { 0 };
    let put = |used: &mut usize, level: i32, ty: i32, data: &[u8]| -> Result<bool, i64> {
        let len = 16 + data.len();
        if *used + len > room { return Ok(false); }
        let mut b = Vec::with_capacity(len);
        b.extend_from_slice(&(len as u64).to_le_bytes());
        b.extend_from_slice(&level.to_le_bytes());
        b.extend_from_slice(&ty.to_le_bytes());
        b.extend_from_slice(data);
        copy_to_user(control + *used as u64, &b)?;
        *used = (*used + cmsg_align(len)).min(room);
        Ok(true)
    };
    if s.st.lock().passcred {
        let c = r.cred.unwrap_or(Cred { pid: 0, uid: u32::MAX, gid: u32::MAX });
        let mut d = [0u8; 12];
        d[0..4].copy_from_slice(&(crate::pidns::shown(c.pid as u64) as u32).to_le_bytes());
        d[4..8].copy_from_slice(&userns::shown_uid(c.uid).to_le_bytes());
        d[8..12].copy_from_slice(&userns::shown_gid(c.gid).to_le_bytes());
        if !put(&mut used, SOL_SOCKET as i32, SCM_CREDENTIALS, &d)? { mflags |= MSG_CTRUNC; }
    }
    if !r.fds.is_empty() {
        let fit = (room.saturating_sub(used).saturating_sub(16) / 4).min(r.fds.len());
        if fit < r.fds.len() { mflags |= MSG_CTRUNC; }
        let mut nums = Vec::new();
        let cloexec = flags & MSG_CMSG_CLOEXEC != 0;
        let mut fds = r.fds;
        for file in fds.drain(..fit) {
            match crate::vfs::syscalls::install_fd(file, cloexec, 0) {
                Ok(fd) => nums.extend_from_slice(&(fd as i32).to_le_bytes()),
                Err(_) => { mflags |= MSG_CTRUNC; break; }
            }
        }
        drop(fds); // the ones that didn't fit are closed
        if !nums.is_empty() { put(&mut used, SOL_SOCKET as i32, SCM_RIGHTS, &nums)?; }
    }
    write_user(msg + 40, used as u64)?; // msg_controllen
    if r.full > r.data.len() && s.kind != SOCK_STREAM { mflags |= MSG_TRUNC as u32; }
    write_user(msg + 48, mflags)?;
    Ok(if flags & MSG_TRUNC != 0 && s.kind != SOCK_STREAM { r.full } else { r.data.len() } as u64)
}

const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const SO_PASSCRED: u64 = 16;
const SO_PEERCRED: u64 = 17;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_ACCEPTCONN: u64 = 30;
const SO_PROTOCOL: u64 = 38;
const SO_DOMAIN: u64 = 39;

pub fn sys_setsockopt(s: &Arc<UnixSock>, level: u64, opt: u64, val: u64, len: u64) -> SysResult {
    if level != SOL_SOCKET { return Err(EOPNOTSUPP); }
    let int = || -> Result<i32, i64> { if len < 4 { Err(EINVAL) } else { read_user::<i32>(val) } };
    let tv = || -> Result<u64, i64> {
        if len < 16 { return Err(EINVAL); }
        let [sec, usec]: [i64; 2] = read_user(val)?;
        if !(0..1_000_000).contains(&usec) { return Err(EDOM); }
        if sec < 0 { return Ok(0); }
        Ok((sec as u64).saturating_mul(1000).saturating_add((usec as u64).div_ceil(1000)))
    };
    match opt {
        SO_PASSCRED => { let v = int()?; s.st.lock().passcred = v != 0; }
        SO_RCVTIMEO => { let v = tv()?; s.st.lock().rcvtimeo_ms = v; }
        SO_SNDTIMEO => { let v = tv()?; s.st.lock().sndtimeo_ms = v; }
        SO_SNDBUF => { let v = int()?.max(0) as usize; s.st.lock().sndbuf = (v * 2).clamp(4608, 16 << 20); }
        SO_RCVBUF => { let v = int()?.max(0) as usize; s.st.lock().rcvbuf = (v * 2).clamp(2304, 16 << 20); }
        _ => {} // accepted and ignored
    }
    Ok(0)
}

pub fn sys_getsockopt(s: &Arc<UnixSock>, level: u64, opt: u64, val: u64, lenp: u64) -> SysResult {
    if level != SOL_SOCKET { return Err(EOPNOTSUPP); }
    let avail: i32 = read_user(lenp)?;
    if avail < 0 { return Err(EINVAL); }
    let mut b: Vec<u8> = Vec::new();
    let int = |b: &mut Vec<u8>, v: i32| b.extend_from_slice(&v.to_le_bytes());
    {
        let mut st = s.st.lock();
        match opt {
            SO_TYPE => int(&mut b, s.kind as i32),
            SO_ERROR => int(&mut b, core::mem::take(&mut st.err) as i32),
            SO_SNDBUF => int(&mut b, st.sndbuf as i32),
            SO_RCVBUF => int(&mut b, st.rcvbuf as i32),
            SO_PASSCRED => int(&mut b, st.passcred as i32),
            SO_ACCEPTCONN => int(&mut b, (st.conn == Conn::Listening) as i32),
            SO_PROTOCOL => int(&mut b, 0),
            SO_DOMAIN => int(&mut b, AF_UNIX as i32),
            SO_PEERCRED => {
                let c = st.peercred.unwrap_or(Cred { pid: 0, uid: u32::MAX, gid: u32::MAX });
                b.extend_from_slice(&(crate::pidns::shown(c.pid as u64) as u32).to_le_bytes());
                b.extend_from_slice(&userns::shown_uid(c.uid).to_le_bytes());
                b.extend_from_slice(&userns::shown_gid(c.gid).to_le_bytes());
            }
            SO_RCVTIMEO | SO_SNDTIMEO => {
                let ms = if opt == SO_RCVTIMEO { st.rcvtimeo_ms } else { st.sndtimeo_ms };
                b.extend_from_slice(&(ms / 1000).to_le_bytes());
                b.extend_from_slice(&((ms % 1000) * 1000).to_le_bytes());
            }
            2 | 6 | 9 | 10 | 15 => int(&mut b, 0), // SO_REUSEADDR DONTROUTE KEEPALIVE OOBINLINE REUSEPORT
            13 => b.extend_from_slice(&[0u8; 8]),   // SO_LINGER: off
            _ => return Err(ENOPROTOOPT),
        }
    }
    let n = (avail as usize).min(b.len());
    copy_to_user(val, &b[..n])?;
    write_user(lenp, n as u32)?;
    Ok(0)
}

/// /proc/net/unix: the bound sockets (unnamed ones are not tracked).
pub fn proc_net_unix(net: u64) -> Vec<u8> {
    use core::fmt::Write;
    let mut s = alloc::string::String::from("Num       RefCount Protocol Flags    Type St Inode Path\n");
    let socks: Vec<Arc<UnixSock>> = NAMES.lock().values().filter_map(|w| w.upgrade()).collect();
    for u in socks.iter().filter(|u| u.net == net) {
        let st = u.st.lock();
        let (flags, state) = match st.conn { Conn::Listening => (0x10000, 1), Conn::Connected => (0, 3), Conn::Unconnected => (0, 1) };
        let name = if st.name.first() == Some(&0) {
            let mut n = alloc::string::String::from("@");
            n.push_str(&alloc::string::String::from_utf8_lossy(&st.name[1..]));
            n
        } else {
            alloc::string::String::from_utf8_lossy(&st.name).into_owned()
        };
        let _ = writeln!(s, "0000000000000000: 00000002 00000000 {:08X} {:04X} {:02X} {:>5} {}", flags, u.kind, state, 0, name);
    }
    s.into_bytes()
}
