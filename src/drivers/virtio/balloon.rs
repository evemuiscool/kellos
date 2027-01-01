//! virtio-balloon (virtio 1.2 section 5.5): gives memory back to the host when it asks.
//!
//! The host says how many pages it wants (`num_pages`); the driver takes that many
//! free frames out of use and tells the host their numbers, and it can then use the
//! memory behind them. When the host wants fewer, frames return to the allocator.
//!
//! The balloon never takes the last of the memory: below `low_water` free frames it stops
//! growing, and below half of that it shrinks, whatever the host asked for.
use super::pci::{self, Transport};
use super::queue::{Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::frame;
use crate::sync::WaitQueue;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use x86_64::PhysAddr;

const F_STATS: u64 = 1 << 1;
/// Page numbers in one message.
const BATCH: usize = 256;
const STAT_LEN: usize = 10;
const STAT_MEMFREE: u16 = 4;
const STAT_MEMTOT: u16 = 5;

static WQ: WaitQueue = WaitQueue::new();
static EVENTS: AtomicU64 = AtomicU64::new(0);
static TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio-balloon", || { WQ.wake_all(); });
/// Frames in the balloon, and what the host asked for (tests, `free`).
pub static PAGES: AtomicU32 = AtomicU32::new(0);
pub static TARGET: AtomicU32 = AtomicU32::new(0);

fn irq() -> u8 {
    EVENTS.fetch_add(1, Ordering::Release);
    TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

struct Balloon {
    t: Transport,
    inflate: Queue,
    deflate: Queue,
    stats: Option<Queue>,
    /// Page numbers at 0, statistics at 2048.
    page: (u64, BusAddr),
    frames: Vec<u64>,
}

/// Free frames the balloon leaves alone: a sixteenth of memory, 32 MiB at least.
fn low_water() -> u64 { (frame::stats().total_frames / 16).max(8192) }

pub fn init() {
    let Some(d) = pci::find_all(super::BALLOON).into_iter().next() else { return };
    match attach(d) {
        Ok(b) => {
            crate::serial_println!("[virtio] balloon ({})", b.t.describe());
            crate::kthread::spawn("virtio-balloon", move || b.run());
        }
        Err(e) => pci::failed("balloon", &d, e),
    }
}

fn attach(d: crate::pci::Device) -> Result<Balloon, &'static str> {
    let mut t = Transport::open(d, "virtio-balloon", F_STATS)?;
    t.enable_irq(irq);
    let (inflate, deflate) = (t.queue(0, 16)?, t.queue(1, 16)?);
    let stats = if t.has(F_STATS) { Some(t.queue(2, 16)?) } else { None };
    let page = dma::dma_alloc_coherent(&t.dma, 4096, false).map_err(|_| "no DMA memory")?;
    t.driver_ok();
    let mut b = Balloon { t, inflate, deflate, stats, page, frames: Vec::new() };
    b.send_stats();
    Ok(b)
}

impl Balloon {
    fn run(mut self) -> i32 {
        let mut seen = u64::MAX;
        loop {
            let now = EVENTS.load(Ordering::Acquire);
            if now == seen {
                // With frames in it, the free memory is checked every second.
                let ns = if self.frames.is_empty() { 30_000_000_000 } else { 1_000_000_000 };
                WQ.wait_event_timeout(|| EVENTS.load(Ordering::Acquire) != seen, ns);
            }
            seen = now;
            if self.stats.as_mut().is_some_and(|q| q.pop().is_some()) { self.send_stats(); }
            let want = self.t.cfg32(0);
            TARGET.store(want, Ordering::Relaxed);
            let free = frame::stats().free_frames;
            let low = low_water();
            let have = self.frames.len();
            let r = if free < low / 2 && have > 0 {
                self.shrink(((low - free) as usize).min(have))
            } else if have > want as usize {
                self.shrink(have - want as usize)
            } else if have < want as usize && free > low {
                self.grow((want as usize - have).min((free - low) as usize))
            } else { Ok(()) };
            let n = self.frames.len() as u32;
            PAGES.store(n, Ordering::Relaxed);
            if n as usize != have { self.t.set_cfg32(4, n); }
            if let Err(e) = r {
                crate::serial_println!("[virtio] balloon: {}; stopping with {} pages", e, n);
                return 1;
            }
        }
    }

    fn write_pfns(&self, frames: &[u64]) -> Buf {
        for (i, f) in frames.iter().enumerate() {
            unsafe { core::ptr::write_volatile((self.page.0 + 4 * i as u64) as *mut u32, (f >> 12) as u32) };
        }
        Buf::to_device(self.page.1, 4 * frames.len())
    }

    fn grow(&mut self, mut n: usize) -> Result<(), &'static str> {
        while n > 0 {
            let start = self.frames.len();
            while self.frames.len() - start < n.min(BATCH) {
                match frame::alloc_frame() {
                    // The protocol's page numbers are 32 bits.
                    Some(f) if f.as_u64() >> 44 == 0 => self.frames.push(f.as_u64()),
                    Some(f) => { frame::free_frame(f); break; }
                    None => break,
                }
            }
            let got = self.frames.len() - start;
            if got == 0 { break; }
            let b = self.write_pfns(&self.frames[start..]);
            // (If this fails the host may have them already: they stay in the balloon.)
            self.inflate.exec(&[b], self.t.has_irq, 30_000)?;
            n -= got;
        }
        Ok(())
    }

    /// The host is told before the frames are used again.
    fn shrink(&mut self, mut n: usize) -> Result<(), &'static str> {
        while n > 0 {
            let k = n.min(BATCH);
            let at = self.frames.len() - k;
            let b = self.write_pfns(&self.frames[at..]);
            self.deflate.exec(&[b], self.t.has_irq, 30_000)?;
            for f in self.frames.drain(at..) { frame::free_frame(PhysAddr::new(f)); }
            n -= k;
        }
        Ok(())
    }

    /// Hand the host a buffer of statistics; it gives it back when it wants new ones.
    fn send_stats(&mut self) {
        let Some(q) = self.stats.as_mut() else { return };
        let s = frame::stats();
        let p = self.page.0 + 2048;
        for (i, (tag, v)) in [(STAT_MEMFREE, s.free_frames * 4096), (STAT_MEMTOT, s.total_frames * 4096)].into_iter().enumerate() {
            let at = p + (i * STAT_LEN) as u64;
            unsafe {
                core::ptr::write_unaligned(at as *mut u16, tag);
                core::ptr::write_unaligned((at + 2) as *mut u64, v);
            }
        }
        if q.add(&[Buf::to_device(self.page.1 + 2048, 2 * STAT_LEN)]).is_some() { q.kick(); }
    }
}
