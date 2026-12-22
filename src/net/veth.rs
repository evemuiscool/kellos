//! veth pairs: two Ethernet interfaces with a cable between them, each in a network
//! namespace of its own choosing. What one sends the other receives. There is a link
//! while both are up; deleting one, or its namespace, deletes the other.
//!
//! A frame waits in the receiving end's queue (a leaf lock), so sending never takes the
//! other namespace's stack lock: `ns::poll` runs that stack afterwards.
use super::iface::Iface;
use super::ns::{self, Ns};
use super::{Net, NetDevice};
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Frames waiting at one end, at most.
const QUEUE_MAX: usize = 1000;

#[derive(Default)]
struct End { rx: VecDeque<Vec<u8>>, up: bool, gone: bool }

struct Veth { ends: Arc<[SpinLockNoIrq<End>; 2]>, me: usize, mac: [u8; 6], link: bool, peer_index: u32 }

impl Veth {
    fn mine(&self) -> &SpinLockNoIrq<End> { &self.ends[self.me] }
    fn other(&self) -> &SpinLockNoIrq<End> { &self.ends[1 - self.me] }
}

impl NetDevice for Veth {
    fn name(&self) -> String { String::from("veth") }
    fn kind(&self) -> Option<&'static str> { Some("veth") }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn link_up(&self) -> bool { self.link }
    fn irq_desc(&self) -> String { String::from("no IRQ (veth)") }
    fn send(&mut self, frame: &[u8]) -> bool {
        {
            let mut o = self.other().lock();
            if !o.up || o.rx.len() >= QUEUE_MAX { return false; }
            o.rx.push_back(frame.to_vec());
        }
        ns::crossed();
        true
    }
    fn recv(&mut self) -> Option<Vec<u8>> { self.mine().lock().rx.pop_front() }
    fn poll_link(&mut self) -> Option<bool> {
        let mine = self.mine().lock().up; // (one lock at a time)
        let link = mine && self.other().lock().up;
        (link != core::mem::replace(&mut self.link, link)).then_some(link)
    }
    fn set_up(&mut self, up: bool) {
        let mut m = self.mine().lock();
        m.up = up;
        m.rx.clear();
        drop(m);
        ns::crossed(); // the other end's link changes too
    }
    fn set_mac(&mut self, mac: [u8; 6]) -> bool { self.mac = mac; true }
    fn gone(&self) -> bool { self.other().lock().gone }
    fn peer_index(&self) -> Option<u32> { Some(self.peer_index) }
}

impl Drop for Veth {
    fn drop(&mut self) {
        let mut m = self.mine().lock();
        m.gone = true;
        m.up = false;
        drop(m);
        ns::crossed();
    }
}

/// Add `dev` to `n`, called `name` or else vethN.
fn add(n: &mut Net, index: u32, name: Option<&str>, dev: Veth) -> Result<(), i64> {
    let name = match name {
        Some(s) if !super::iface::valid_name(s) => return Err(EINVAL),
        Some(s) if n.iface_by_name(s).is_some() => return Err(EEXIST),
        Some(s) => String::from(s),
        None => (0..).map(|k| format!("veth{k}")).find(|c| n.iface_by_name(c).is_none()).unwrap(),
    };
    n.ifaces.push(Iface::new(index, name, Some(Box::new(dev))));
    n.changed();
    Ok(())
}

/// Make a pair, one end in each namespace (which may be the same); their indexes.
pub fn create(a: &Ns, a_name: Option<&str>, b: &Ns, b_name: Option<&str>) -> Result<(u32, u32), i64> {
    let ends = Arc::new([SpinLockNoIrq::new(End::default()), SpinLockNoIrq::new(End::default())]);
    let (ia, ib) = (super::iface::next_index(), super::iface::next_index());
    let end = |me, peer_index| Veth { ends: ends.clone(), me, mac: super::iface::random_mac(), link: false, peer_index };
    let (da, db) = (end(0, ib), end(1, ia));
    ns::with(a, |n| add(n, ia, a_name, da))?;
    if let Err(e) = ns::with(b, |n| add(n, ib, b_name, db)) {
        ns::with(a, |n| { n.remove_iface(ia); Ok(()) })?;
        return Err(e);
    }
    Ok((ia, ib))
}
