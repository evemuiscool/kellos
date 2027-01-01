//! virtio-net (virtio 1.2 section 5.1): a network card, `ethN` like the others.
//!
//! One receive and one transmit queue, and the control queue for promiscuous mode and
//! the address. No offloads are negotiated, so every frame is an ordinary one of at most
//! 1514 bytes (plus a VLAN tag) behind a header of zeros.
use super::pci::{self, Transport};
use super::queue::{Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::net::NetDevice;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
const F_CTRL_VQ: u64 = 1 << 17;
const F_CTRL_RX: u64 = 1 << 18;
const F_CTRL_MAC_ADDR: u64 = 1 << 23;

const CTRL_RX: u8 = 0;
const CTRL_RX_PROMISC: u8 = 0;
const CTRL_RX_ALLMULTI: u8 = 1;
const CTRL_MAC: u8 = 1;
const CTRL_MAC_ADDR_SET: u8 = 1;
const ACK_OK: u8 = 0;

const BUF: usize = 2048;
const RX_BUFS: u16 = 128;
const TX_BUFS: u16 = 128;
const MAX_FRAME: usize = 1518;

/// Packet buffers, and which one each outstanding chain (by head) uses.
struct Ring { q: Queue, mem: (u64, BusAddr), owner: Vec<u16>, free: Vec<u16> }

impl Ring {
    fn new(t: &Transport, index: u16, max: u16) -> Result<Ring, &'static str> {
        let q = t.queue(index, max)?;
        // Two descriptors a packet at most (see `hdr`).
        let n = max.min(q.size() / 2).max(1);
        let mem = dma::dma_alloc_coherent(&t.dma, n as usize * BUF, false).map_err(|_| "no DMA memory")?;
        Ok(Ring { owner: alloc::vec![0; q.size() as usize], q, mem, free: (0..n).collect() })
    }
    fn virt(&self, b: u16) -> u64 { self.mem.0 + b as u64 * BUF as u64 }

    /// Queue buffer `b`: the header and `len` bytes of packet, a descriptor each (legacy
    /// devices may insist).
    fn add(&mut self, b: u16, hdr: usize, len: usize, write: bool) -> bool {
        let bus = self.mem.1 + b as u64 * BUF as u64;
        let bufs = [Buf { bus, len: hdr as u32, write }, Buf { bus: bus + hdr as u64, len: len as u32, write }];
        match self.q.add(&bufs) { Some(h) => { self.owner[h as usize] = b; true } None => false }
    }
}

pub struct VirtioNet {
    t: Transport,
    rx: Ring,
    tx: Ring,
    ctrl: Option<(Queue, (u64, BusAddr))>,
    mac: [u8; 6],
    /// Length of the header before each packet: 12 bytes, 10 on a legacy device.
    hdr: usize,
    link: bool,
    /// When to look at the link again (it is a slow read).
    link_check: u64,
}

fn irq() -> u8 {
    pci::IRQS.fetch_add(1, Ordering::Relaxed);
    crate::net::irq_wake();
    crate::interrupts::IRQ_NONE
}

pub fn probe_all() -> Vec<VirtioNet> {
    pci::find_all(super::NET).into_iter().filter_map(|d| match VirtioNet::init(d) {
        Ok(n) => Some(n),
        Err(e) => { pci::failed("net", &d, e); None }
    }).collect()
}

impl VirtioNet {
    fn init(d: crate::pci::Device) -> Result<VirtioNet, &'static str> {
        let mut t = Transport::open(d, "virtio-net", F_MAC | F_STATUS | F_CTRL_VQ | F_CTRL_RX | F_CTRL_MAC_ADDR)?;
        t.enable_irq(irq);
        let mut rx = Ring::new(&t, 0, 2 * RX_BUFS)?;
        let mut tx = Ring::new(&t, 1, 2 * TX_BUFS)?;
        tx.q.disable_interrupts(); // finished buffers are collected when sending
        let ctrl = if t.has(F_CTRL_VQ) {
            Some((t.queue(2, 16)?, dma::dma_alloc_coherent(&t.dma, 64, false).map_err(|_| "no DMA memory")?))
        } else { None };
        let mac = if t.has(F_MAC) { core::array::from_fn(|i| t.cfg8(i as u32)) } else { crate::net::iface::random_mac() };
        let hdr = if t.is_legacy() { 10 } else { 12 };
        for b in core::mem::take(&mut rx.free) { rx.add(b, hdr, BUF - hdr, true); }
        t.driver_ok();
        rx.q.kick();
        let mut n = VirtioNet { t, rx, tx, ctrl, mac, hdr, link: false, link_check: 0 };
        n.link = n.link_up();
        // A device may start out promiscuous. All multicast: the stack filters.
        if n.t.has(F_CTRL_RX) {
            n.control(CTRL_RX, CTRL_RX_ALLMULTI, &[1]);
            n.control(CTRL_RX, CTRL_RX_PROMISC, &[0]);
        }
        Ok(n)
    }

    /// A command on the control queue; whether the device took it. Called with the
    /// network stack's spinlock held: polls (the host answers in microseconds).
    fn control(&mut self, class: u8, cmd: u8, data: &[u8]) -> bool {
        let Some((q, (v, bus))) = self.ctrl.as_mut() else { return false };
        let p = *v as *mut u8;
        unsafe {
            p.write_volatile(class);
            p.add(1).write_volatile(cmd);
            core::ptr::copy_nonoverlapping(data.as_ptr(), p.add(8), data.len());
            p.add(32).write_volatile(0xFF);
        }
        let bufs = [Buf::to_device(*bus, 2), Buf::to_device(*bus + 8, data.len()), Buf::from_device(*bus + 32, 1)];
        q.exec(&bufs, false, 1000).is_ok() && unsafe { p.add(32).read_volatile() } == ACK_OK
    }

    fn reclaim(&mut self) { while let Some((h, _)) = self.tx.q.pop() { self.tx.free.push(self.tx.owner[h as usize]); } }
}

impl NetDevice for VirtioNet {
    fn name(&self) -> String { String::from("virtio-net") }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn link_up(&self) -> bool { !self.t.has(F_STATUS) || self.t.cfg16(6) & 1 != 0 }
    fn poll_link(&mut self) -> Option<bool> {
        let now = crate::time::monotonic_ns();
        if now < self.link_check { return None; }
        self.link_check = now + 500_000_000;
        let up = self.link_up();
        (core::mem::replace(&mut self.link, up) != up).then_some(up)
    }
    fn irq_desc(&self) -> String { self.t.describe() }

    fn send(&mut self, frame: &[u8]) -> bool {
        if frame.len() > MAX_FRAME { return false; }
        self.reclaim();
        let Some(b) = self.tx.free.pop() else { return false };
        let p = self.tx.virt(b) as *mut u8;
        unsafe {
            core::ptr::write_bytes(p, 0, self.hdr);
            core::ptr::copy_nonoverlapping(frame.as_ptr(), p.add(self.hdr), frame.len());
        }
        if !self.tx.add(b, self.hdr, frame.len(), false) { self.tx.free.push(b); return false; }
        self.tx.q.kick();
        true
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            let (h, len) = self.rx.q.pop()?;
            let b = self.rx.owner[h as usize];
            let n = (len as usize).min(BUF);
            let frame = (n > self.hdr).then(|| unsafe {
                core::slice::from_raw_parts((self.rx.virt(b) + self.hdr as u64) as *const u8, n - self.hdr)
            }.to_vec());
            self.rx.add(b, self.hdr, BUF - self.hdr, true);
            self.rx.q.kick();
            if frame.is_some() { return frame; }
        }
    }

    fn set_promisc(&mut self, on: bool) { if self.t.has(F_CTRL_RX) { self.control(CTRL_RX, CTRL_RX_PROMISC, &[on as u8]); } }

    fn set_mac(&mut self, mac: [u8; 6]) -> bool {
        if !self.t.has(F_CTRL_MAC_ADDR) || !self.control(CTRL_MAC, CTRL_MAC_ADDR_SET, &mac) { return false; }
        self.mac = mac;
        true
    }
}
