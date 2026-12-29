//! Network namespaces: each has a stack of its own (`Net`: interfaces, addresses, routes,
//! neighbours, sockets, ports), and abstract AF_UNIX names of its own (Linux's
//! network_namespaces(7)). `None` as a namespace (`Ns`) is the initial one, which has the
//! network cards.
//!
//! A new namespace has only `lo`, down. Interfaces can be moved into it, and a veth pair
//! (veth.rs) joins two namespaces. A socket stays in the namespace it was made in,
//! wherever its descriptor goes (`SockRef`).
//!
//! A namespace lives as long as a process, a socket or an open /proc/<pid>/ns/net file
//! has it. Then its cards go back to the initial namespace, down, and the rest is gone,
//! simulated WiFi radios (wifi/hwsim.rs) too.
//!
//! Locks: each stack has its own, and nothing takes two at once. The last reference must
//! not be dropped under one, nor under SCHED (`Drop` locks the initial namespace's).
use super::iface::{Iface, LO};
use super::{Net, NET};
use crate::process;
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use crate::userns;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub type Ns = Option<Arc<NetNs>>;

/// Inode number of the initial namespace (/proc/<pid>/ns, Linux's).
pub const INIT_INO: u64 = 0xF000_0000;

pub struct NetNs {
    pub ino: u64,
    /// The user namespace whose capabilities count here.
    pub owner: userns::Ns,
    stack: SpinLockNoIrq<Net>,
}

static ALL: SpinLockNoIrq<Vec<Weak<NetNs>>> = SpinLockNoIrq::new(Vec::new());
/// How many there are besides the initial one (so that polling needn't look).
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// Something went into a veth pair: the namespace of the other end has work.
static CROSSED: AtomicBool = AtomicBool::new(false);

pub fn ino(ns: &Ns) -> u64 { ns.as_ref().map_or(INIT_INO, |n| n.ino) }
pub fn same(a: &Ns, b: &Ns) -> bool { ino(a) == ino(b) }
pub fn owner(ns: &Ns) -> userns::Ns { ns.as_ref().and_then(|n| n.owner.clone()) }

/// The current process's namespace (the initial one before there are processes).
pub fn current() -> Ns { process::try_with_current(|p| p.net_ns.clone()).flatten() }

/// Does the current process have `cap` over the network of `ns`?
pub fn capable(ns: &Ns, cap: u32) -> bool { userns::current_capable(&owner(ns), cap) }

pub fn create(owner: userns::Ns) -> Arc<NetNs> {
    let mut net = Net::new(false);
    net.ifaces.push(Iface::new(LO, String::from("lo"), None));
    let ns = Arc::new(NetNs { ino: userns::new_ino(), owner, stack: SpinLockNoIrq::new(net) });
    ALL.lock().push(Arc::downgrade(&ns));
    COUNT.fetch_add(1, Ordering::Relaxed);
    ns
}

/// Run `f` on the stack of `ns`.
pub fn with<R>(ns: &Ns, f: impl FnOnce(&mut Net) -> Result<R, i64>) -> Result<R, i64> {
    match ns { None => super::with(f), Some(n) => f(&mut n.stack.lock()) }
}

/// Every namespace but the initial one. (Drop the result with no stack locked.)
fn others() -> Vec<Arc<NetNs>> {
    if COUNT.load(Ordering::Relaxed) == 0 { return Vec::new(); }
    ALL.lock().iter().filter_map(|w| w.upgrade()).collect()
}

/// `f` on every stack in turn; what the last one it gave Some for gave.
pub fn each<R>(mut f: impl FnMut(&mut Net) -> Option<R>) -> Option<R> {
    let mut r = NET.lock().as_mut().and_then(&mut f);
    for n in others() { r = f(&mut n.stack.lock()).or(r); }
    r
}

pub fn crossed() { CROSSED.store(true, Ordering::Relaxed); }

fn step(ns: &Ns) { if with(ns, |n| Ok(n.poll())).unwrap_or(false) { super::bump(); } }

/// Run the stack of `ns`, and of the namespaces it sends to.
pub fn poll(ns: &Ns) {
    step(ns);
    settle();
}

/// Run every stack.
pub fn poll_all() {
    step(&None);
    for n in others() { step(&Some(n)); }
    settle();
}

/// While packets go between namespaces, run them all; bounded, so that two that never
/// stop answering each other can't wedge us (the timer goes on).
fn settle() {
    for _ in 0..64 {
        if !CROSSED.swap(false, Ordering::Relaxed) { return; }
        step(&None);
        for n in others() { step(&Some(n)); }
    }
    crossed();
}

/// Does any stack want polling every 10 ms?
pub fn busy() -> bool { CROSSED.load(Ordering::Relaxed) || each(|n| n.busy().then_some(())).is_some() }

/// From the network cards' tasklet: run the namespaces cards may have been moved to
/// (one that is busy is being run already).
pub fn poll_moved() -> bool {
    let mut did = false;
    for n in others() { if let Some(mut net) = n.stack.try_lock() { did |= net.poll(); } }
    if CROSSED.load(Ordering::Relaxed) { settle(); }
    did
}

/// Give `n` an interface from another namespace: down, without addresses. If its name
/// is taken it becomes devN, as on Linux.
fn adopt(n: &mut Net, mut i: Iface) {
    if n.iface_by_name(&i.name).is_some() {
        i.name = (0..).map(|k| format!("dev{k}")).find(|c| n.iface_by_name(c).is_none()).unwrap();
    }
    n.ifaces.push(i);
    n.changed();
}

/// Move interface `index` from `from` to `to`, there called `name` if given. It loses
/// its addresses and goes down.
pub fn move_iface(from: &Ns, index: u32, to: &Ns, name: Option<&str>) -> Result<(), i64> {
    let new = with(from, |n| {
        let i = n.iface(index).ok_or(ENODEV)?;
        if !i.dev.as_ref().is_some_and(|d| d.movable()) { return Err(EINVAL); }
        // A fuzzed program must not cut the VM off from syzkaller.
        #[cfg(kellos_kcov)]
        if n.initial && n.primary().is_some_and(|p| p.index == index) { return Err(EPERM); }
        Ok(name.map_or_else(|| i.name.clone(), String::from))
    })?;
    if same(from, to) { return with(from, |n| n.rename_if(index, &new)); }
    with(to, |n| if n.iface_by_name(&new).is_some() { Err(EEXIST) } else { Ok(()) })?;
    let mut i = with(from, |n| n.detach(index).ok_or(ENODEV))?;
    i.name = new;
    with(to, |n| { adopt(n, i); Ok(()) })
}

impl Drop for NetNs {
    fn drop(&mut self) {
        ALL.lock().retain(|w| w.strong_count() > 0);
        COUNT.fetch_sub(1, Ordering::Relaxed);
        super::wifi::hwsim::ns_gone(self.ino);
        let net = self.stack.get_mut();
        let cards: Vec<u32> = net.ifaces.iter().filter(|i| i.dev.as_ref().is_some_and(|d| d.kind().is_none() && d.movable())).map(|i| i.index).collect();
        for i in cards.into_iter().filter_map(|c| net.detach(c)) {
            crate::serial_println!("[net] {}: back in the initial namespace", i.name);
            let _ = super::with(|n| { adopt(n, i); Ok(()) });
        }
    }
}

/// A socket of the stack: its namespace, and its number there.
#[derive(Clone)]
pub struct SockRef { pub ns: Ns, pub id: u32 }

impl SockRef {
    pub fn with<R>(&self, f: impl FnOnce(&mut Net) -> Result<R, i64>) -> Result<R, i64> { with(&self.ns, f) }
    pub fn poll(&self) { poll(&self.ns); }
}

#[test_case]
fn a_veth_pair_joins_two_namespaces() {
    use super::addr::*;
    use super::socket as so;
    let (a, b) = (Some(create(None)), Some(create(None)));
    let (ia, ib) = super::veth::create(&a, Some("v0"), &b, Some("v0")).unwrap();
    for (ns, i, last) in [(&a, ia, 1), (&b, ib, 2)] {
        with(ns, |n| { n.add_addr4(i, [10, 9, 0, last], 24, None, false)?; n.set_up(i, true) }).unwrap();
    }
    poll_all();
    // The same port in both, and nothing of it in the initial namespace.
    let [sa, sb] = [&a, &b].map(|ns| so::socket(ns, AF_INET, so::SOCK_DGRAM, 0).unwrap());
    let to = |last| so::SockAddr::Inet { addr: mapped([10, 9, 0, last]), port: 700, scope: 0, v6: false };
    so::bind(&sa, to(1)).unwrap();
    so::bind(&sb, to(2)).unwrap();
    so::send(&sa, b"hello", Some(to(2)), 0, None).unwrap();
    let mut buf = [0; 16];
    assert_eq!(so::recv(&sb, &mut buf, 0).unwrap().map(|r| (r.n, r.from == to(1))), Some((5, true)));
    assert!(super::with(|n| Ok(n.iface(ia).is_some() || n.iface(ib).is_some())).unwrap_or(false) == false);
    // One end goes with its namespace, and takes the other with it.
    so::close(&sb);
    drop((b, sb));
    poll_all();
    assert_eq!(with(&a, |n| Ok(n.ifaces.len())), Ok(1));
}
