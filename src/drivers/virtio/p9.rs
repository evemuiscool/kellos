//! virtio-9p (virtio 1.2 section 5.9): the channel to a directory the host shares, by its
//! mount tag. The filesystem on it is p9fs.rs.
//!
//! One request at a time, in two buffers made once: replies come within microseconds,
//! and writeback never has to allocate to make progress.
use super::pci::{self, Transport};
use super::queue::{self, Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::sync::{Mutex, MutexGuard, SpinLockNoIrq};
use crate::syscall::errno::*;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

const F_MOUNT_TAG: u64 = 1;
/// The most file data in one message.
pub const IO_MAX: usize = 128 * 1024;
/// Room for the rest of a message (Twrite's header is the longest: 23 bytes).
const HDR: usize = 4096;
const TIMEOUT_MS: u64 = 60_000;

const RLERROR: u8 = 7;
const TVERSION: u8 = 100;
const NOTAG: u16 = 0xFFFF;

struct Inner { t: Transport, q: Queue, tx: (u64, BusAddr), rx: (u64, BusAddr) }

pub struct Channel {
    pub tag: String,
    inner: Mutex<Inner>,
    /// Most data in one Tread, Twrite or Treaddir (what the host agreed to).
    pub io: usize,
    next_fid: AtomicU32,
}

static CHANNELS: SpinLockNoIrq<Vec<Arc<Channel>>> = SpinLockNoIrq::new(Vec::new());

pub fn init() {
    for d in pci::find_all(super::P9) {
        match attach(d) {
            Ok((c, desc)) => {
                crate::serial_println!("[virtio] 9p \"{}\" ({})", c.tag, desc);
                CHANNELS.lock().push(Arc::new(c));
            }
            Err(e) => pci::failed("9p", &d, e),
        }
    }
}

pub fn find(tag: &str) -> Option<Arc<Channel>> { CHANNELS.lock().iter().find(|c| c.tag == tag).cloned() }

fn attach(d: crate::pci::Device) -> Result<(Channel, String), &'static str> {
    let mut t = Transport::open(d, "virtio-9p", F_MOUNT_TAG)?;
    if !t.has(F_MOUNT_TAG) { return Err("no mount tag"); }
    t.enable_irq(queue::irq);
    let q = t.queue(0, 16)?;
    let len = t.cfg16(0) as u32;
    let tag: Vec<u8> = (0..len.min(256)).map(|i| t.cfg8(2 + i)).collect();
    let tag = String::from_utf8(tag).map_err(|_| "bad mount tag")?;
    let mem = || dma::dma_alloc_coherent(&t.dma, HDR + IO_MAX, false).map_err(|_| "no DMA memory");
    let (tx, rx) = (mem()?, mem()?);
    t.driver_ok();
    let desc = t.describe();
    let mut inner = Inner { t, q, tx, rx };
    let mut b = Vec::new();
    b.extend_from_slice(&((HDR + IO_MAX) as u32).to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(b"9P2000.L");
    let r = inner.rpc(TVERSION, NOTAG, &[&b]).map_err(|_| "no answer to Tversion")?;
    if r.len() < 6 || &r[6..] != b"9P2000.L" { return Err("the host doesn't speak 9P2000.L"); }
    let msize = u32::from_le_bytes(r[..4].try_into().unwrap()) as usize;
    if msize < 8192 { return Err("messages too small"); }
    let io = (msize.min(HDR + IO_MAX) - HDR) & !4095;
    Ok((Channel { tag, inner: Mutex::new(inner), io: io.max(4096), next_fid: AtomicU32::new(1) }, desc))
}

impl Inner {
    fn rpc(&mut self, ty: u8, tag: u16, parts: &[&[u8]]) -> Result<Vec<u8>, i64> {
        let len = 7 + parts.iter().map(|p| p.len()).sum::<usize>();
        if len > HDR + IO_MAX { return Err(EMSGSIZE); }
        let tx = unsafe { core::slice::from_raw_parts_mut(self.tx.0 as *mut u8, len) };
        tx[..4].copy_from_slice(&(len as u32).to_le_bytes());
        tx[4] = ty;
        tx[5..7].copy_from_slice(&tag.to_le_bytes());
        let mut o = 7;
        for p in parts { tx[o..o + p.len()].copy_from_slice(p); o += p.len(); }
        let bufs = [Buf::to_device(self.tx.1, len), Buf::from_device(self.rx.1, HDR + IO_MAX)];
        self.q.exec(&bufs, self.t.has_irq, TIMEOUT_MS).map_err(|_| EIO)?;
        // (The reply's own length: some hosts report none in the ring.)
        let rx = unsafe { core::slice::from_raw_parts(self.rx.0 as *const u8, HDR + IO_MAX) };
        let n = u32::from_le_bytes(rx[..4].try_into().unwrap()) as usize;
        if !(7..=rx.len()).contains(&n) { return Err(EIO); }
        let body = &rx[7..n];
        if rx[4] == RLERROR && body.len() >= 4 {
            let e = u32::from_le_bytes(body[..4].try_into().unwrap()) as i64;
            return Err(if (1..4096).contains(&e) { e } else { EIO });
        }
        if rx[4] != ty + 1 { return Err(EIO); }
        Ok(body.to_vec())
    }
}

impl Channel {
    /// One request (its body in `parts`) and the body of its reply, or the host's errno.
    pub fn rpc(&self, ty: u8, parts: &[&[u8]]) -> Result<Vec<u8>, i64> { self.inner.lock().rpc(ty, 0, parts) }

    /// `rpc`, unless another request is under way (EAGAIN).
    pub fn try_rpc(&self, ty: u8, parts: &[&[u8]]) -> Result<Vec<u8>, i64> {
        let g: Option<MutexGuard<'_, Inner>> = self.inner.try_lock();
        g.ok_or(EAGAIN)?.rpc(ty, 0, parts)
    }

    pub fn new_fid(&self) -> u32 {
        loop {
            let n = self.next_fid.fetch_add(1, Ordering::Relaxed);
            if n != 0 && n != u32::MAX { return n; }
        }
    }
}
