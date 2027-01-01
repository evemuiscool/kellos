//! virtio-vsock (virtio 1.2 section 5.10): packets between this machine and its host. The
//! sockets on it (AF_VSOCK) are in net/vsock.rs.
use super::pci::{self, Transport};
use super::queue::{Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::sync::{SpinLockNoIrq, WaitQueue};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub const HDR: usize = 44;
/// Data in one packet.
pub const MAX_DATA: usize = BUF - HDR;
const BUF: usize = 4096;
const BUFS: usize = 64;

/// struct virtio_vsock_hdr.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hdr {
    pub src_cid: u64, pub dst_cid: u64, pub src_port: u32, pub dst_port: u32,
    pub len: u32, pub ty: u16, pub op: u16, pub flags: u32,
    /// The sender's receive buffer, and how much its program has taken out of it in all.
    pub buf_alloc: u32, pub fwd_cnt: u32,
}

impl Hdr {
    fn to_bytes(self) -> [u8; HDR] {
        let mut b = [0u8; HDR];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[28..30].copy_from_slice(&self.ty.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        for (o, v) in [(16, self.src_port), (20, self.dst_port), (24, self.len), (32, self.flags), (36, self.buf_alloc), (40, self.fwd_cnt)] {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
    fn from_bytes(b: &[u8; HDR]) -> Hdr {
        let w = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let d = |o: usize| w(o) as u64 | (w(o + 4) as u64) << 32;
        Hdr {
            src_cid: d(0), dst_cid: d(8), src_port: w(16), dst_port: w(20), len: w(24), ty: w(28) as u16, op: (w(28) >> 16) as u16,
            flags: w(32), buf_alloc: w(36), fwd_cnt: w(40),
        }
    }
}

/// A queue and its `BUFS` buffers of a page; which one each chain (by head) is.
struct Ring { q: Queue, mem: (u64, BusAddr), owner: Vec<u8>, free: Vec<u8> }

impl Ring {
    fn new(t: &Transport, index: u16) -> Result<Ring, &'static str> {
        let q = t.queue(index, BUFS as u16)?;
        let n = BUFS.min(q.size() as usize);
        let mem = dma::dma_alloc_coherent(&t.dma, n * BUF, false).map_err(|_| "no DMA memory")?;
        Ok(Ring { owner: alloc::vec![0; q.size() as usize], q, mem, free: (0..n as u8).collect() })
    }
    fn virt(&self, b: u8) -> u64 { self.mem.0 + b as u64 * BUF as u64 }
    fn add(&mut self, b: u8, len: usize, write: bool) {
        let buf = Buf { bus: self.mem.1 + b as u64 * BUF as u64, len: len as u32, write };
        match self.q.add(&[buf]) { Some(h) => self.owner[h as usize] = b, None => self.free.push(b) }
    }
}

struct Dev {
    t: Transport,
    rx: Ring,
    tx: Ring,
    event: Ring,
    /// Packets waiting for a place in the transmit queue (only short ones without data).
    waiting: VecDeque<Hdr>,
}

static DEV: SpinLockNoIrq<Option<Dev>> = SpinLockNoIrq::new(None);
/// This machine's context id (0: no device).
static CID: AtomicU64 = AtomicU64::new(0);
/// Woken when packets have left: there may be room.
pub static ROOM: WaitQueue = WaitQueue::new();
static TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio-vsock", service);

fn irq() -> u8 {
    pci::IRQS.fetch_add(1, Ordering::Relaxed);
    TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

pub fn cid() -> u64 { CID.load(Ordering::Acquire) }

pub fn init() {
    let Some(d) = pci::find_all(super::VSOCK).into_iter().next() else { return };
    match attach(d) {
        Ok(v) => {
            let cid = v.t.cfg64(0);
            crate::serial_println!("[virtio] vsock ({}): context id {}", v.t.describe(), cid);
            *DEV.lock() = Some(v);
            CID.store(cid, Ordering::Release);
            TASKLET.schedule();
            crate::net::vsock::init();
        }
        Err(e) => pci::failed("vsock", &d, e),
    }
}

fn attach(d: crate::pci::Device) -> Result<Dev, &'static str> {
    let mut t = Transport::open(d, "virtio-vsock", 0)?;
    t.enable_irq(irq);
    let (mut rx, tx, mut event) = (Ring::new(&t, 0)?, Ring::new(&t, 1)?, Ring::new(&t, 2)?);
    for r in [&mut rx, &mut event] { for b in core::mem::take(&mut r.free) { r.add(b, BUF, true); } }
    t.driver_ok();
    rx.q.kick();
    event.q.kick();
    Ok(Dev { t, rx, tx, event, waiting: VecDeque::new() })
}

impl Dev {
    fn reclaim(&mut self) -> bool {
        let mut any = false;
        while let Some((h, _)) = self.tx.q.pop() { self.tx.free.push(self.tx.owner[h as usize]); any = true; }
        while !self.tx.free.is_empty() {
            let Some(h) = self.waiting.pop_front() else { break };
            self.put(h, &[]);
        }
        any
    }
    /// There is a free buffer.
    fn put(&mut self, h: Hdr, data: &[u8]) {
        let b = self.tx.free.pop().unwrap();
        let p = unsafe { core::slice::from_raw_parts_mut(self.tx.virt(b) as *mut u8, HDR + data.len()) };
        p[..HDR].copy_from_slice(&h.to_bytes());
        p[HDR..].copy_from_slice(data);
        self.tx.add(b, HDR + data.len(), false);
        self.tx.q.kick();
    }
}

/// Send a packet. One without data always goes (later, if the queue is full); with data,
/// false if there is no room now (`ROOM` is woken when there is).
pub fn send(h: Hdr, data: &[u8]) -> bool {
    let mut g = DEV.lock();
    let Some(d) = g.as_mut() else { return true };
    d.reclaim();
    if d.tx.free.is_empty() || !d.waiting.is_empty() {
        if data.is_empty() { d.waiting.push_back(h); }
        return data.is_empty();
    }
    d.put(h, data);
    true
}

pub fn has_room() -> bool {
    let mut g = DEV.lock();
    g.as_mut().is_none_or(|d| { d.reclaim(); !d.tx.free.is_empty() && d.waiting.is_empty() })
}

fn service() {
    loop {
        let (mut got, mut reset) = (Vec::new(), false);
        let room = {
            let mut g = DEV.lock();
            let Some(d) = g.as_mut() else { return };
            while got.len() < 32 {
                let Some((h, len)) = d.rx.q.pop() else { break };
                let b = d.rx.owner[h as usize];
                let len = (len as usize).min(BUF);
                if len >= HDR {
                    let p = unsafe { core::slice::from_raw_parts(d.rx.virt(b) as *const u8, len) };
                    let h = Hdr::from_bytes(p[..HDR].try_into().unwrap());
                    if h.len as usize <= len - HDR { got.push((h, p[HDR..HDR + h.len as usize].to_vec())); }
                }
                d.rx.add(b, BUF, true);
            }
            if !got.is_empty() { d.rx.q.kick(); }
            // The only event: the machine was moved to another host; no connection survives.
            while let Some((h, _)) = d.event.q.pop() {
                let b = d.event.owner[h as usize];
                d.event.add(b, BUF, true);
                d.event.q.kick();
                reset = true;
            }
            if reset { CID.store(d.t.cfg64(0), Ordering::Release); }
            d.reclaim()
        };
        if room { ROOM.wake_all(); }
        if reset { crate::net::vsock::reset_all(); }
        if got.is_empty() { return; }
        // Without the device's lock: answers are sent from there.
        for (h, data) in got { crate::net::vsock::receive(h, data); }
    }
}

#[test_case]
fn vsock_header() {
    let h = Hdr { src_cid: 3, dst_cid: 1 << 33, src_port: 5, dst_port: 6, len: 7, ty: 1, op: 5, flags: 8, buf_alloc: 9, fwd_cnt: 10 };
    let b = h.to_bytes();
    assert_eq!((b[0], b[12], b[24], b[28], b[30], b[40]), (3, 2, 7, 1, 5, 10));
    assert_eq!(Hdr::from_bytes(&b), h);
}
