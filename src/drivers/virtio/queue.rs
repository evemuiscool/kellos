//! Split virtqueues (virtio 1.2 section 2.7).
//!
//! A queue is three arrays shared with the device. The driver describes buffers in the
//! descriptor table (chained through `next`), and puts a chain's first index (its head)
//! in the available ring; the device answers with the head and the bytes it wrote in the
//! used ring. All three are in one DMA-coherent block, in the legacy layout (which a
//! modern device doesn't mind): descriptors, available ring, then the used ring on the
//! next page.
//!
//! What the device writes is not taken on trust: an impossible used index, or a head
//! that isn't outstanding, marks the queue broken (`broken`), and it returns nothing
//! more. The chain's bookkeeping is kept in memory the device can't write.
//!
//! The memory is never freed: drivers keep their queues as long as the kernel runs, and
//! after a failure the device might still be writing there.
use super::pci::Doorbell;
use crate::dma::{dma_alloc_coherent, BusAddr, DmaDevice, SgEntry};
use crate::sync::WaitQueue;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const USED_NO_NOTIFY: u16 = 1;
const AVAIL_NO_INTERRUPT: u16 = 1;

/// A piece of memory for the device: to read, or to write into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Buf { pub bus: BusAddr, pub len: u32, pub write: bool }

impl Buf {
    pub fn to_device(bus: BusAddr, len: usize) -> Buf { Buf { bus, len: len as u32, write: false } }
    pub fn from_device(bus: BusAddr, len: usize) -> Buf { Buf { bus, len: len as u32, write: true } }
    pub fn sg(e: &SgEntry, write: bool) -> Buf { Buf { bus: e.bus, len: e.len, write } }
}

pub struct Queue {
    pub index: u16,
    size: u16,
    virt: u64,
    bus: BusAddr,
    avail_off: u64,
    used_off: u64,
    /// Free descriptors, linked through `next`.
    free_head: u16,
    num_free: u16,
    /// Our copy of every descriptor's `next`.
    next: Vec<u16>,
    /// Descriptors in the chain starting here; 0: not the head of an outstanding chain.
    chain: Vec<u16>,
    avail_idx: u16,
    used_idx: u16,
    broken: bool,
    bell: Doorbell,
}

/// (offset of the available ring, of the used ring, total bytes) for `size` entries.
fn layout(size: u16) -> (u64, u64, usize) {
    let n = size as u64;
    let avail = 16 * n;
    let used = (avail + 6 + 2 * n).next_multiple_of(4096);
    (avail, used, (used + 6 + 8 * n) as usize)
}

impl Queue {
    pub fn new(index: u16, size: u16, dma: &DmaDevice, bell: Doorbell) -> Result<Queue, &'static str> {
        let (avail_off, used_off, len) = layout(size);
        let (virt, bus) = dma_alloc_coherent(dma, len, false).map_err(|_| "no memory for the queue")?;
        Ok(Queue {
            index, size, virt, bus, avail_off, used_off, free_head: 0, num_free: size,
            next: (1..=size).collect(), chain: alloc::vec![0; size as usize],
            avail_idx: 0, used_idx: 0, broken: false, bell,
        })
    }

    /// Bus addresses of the descriptors, the available ring and the used ring.
    pub fn addresses(&self) -> (BusAddr, BusAddr, BusAddr) { (self.bus, self.bus + self.avail_off, self.bus + self.used_off) }
    pub fn size(&self) -> u16 { self.size }
    pub fn num_free(&self) -> u16 { self.num_free }
    pub fn is_broken(&self) -> bool { self.broken }
    /// Stop using the queue (a request was lost).
    pub fn set_broken(&mut self) { self.broken = true; }

    fn avail(&self, off: u64) -> *mut u16 { (self.virt + self.avail_off + off) as *mut u16 }
    fn used(&self, off: u64) -> u64 { self.virt + self.used_off + off }

    /// Ask the device not to interrupt for completions here (a hint).
    pub fn disable_interrupts(&mut self) { unsafe { write_volatile(self.avail(0), AVAIL_NO_INTERRUPT) } }

    /// Queue a request: `bufs` as one chain, those the device reads first. Returns its
    /// head, which `pop` will give back. None if there is no room. The device isn't told
    /// until `kick`.
    pub fn add(&mut self, bufs: &[Buf]) -> Option<u16> {
        if self.broken || bufs.is_empty() || bufs.len() > self.num_free as usize { return None; }
        let head = self.free_head;
        let mut i = head;
        for (k, b) in bufs.iter().enumerate() {
            let next = self.next[i as usize];
            let more = k + 1 < bufs.len();
            let d = (self.virt + 16 * i as u64) as *mut u64;
            let flags = if more { DESC_NEXT } else { 0 } | if b.write { DESC_WRITE } else { 0 };
            unsafe {
                write_volatile(d, b.bus);
                write_volatile(d.add(1), b.len as u64 | (flags as u64) << 32 | (if more { next } else { 0 } as u64) << 48);
            }
            if more { i = next; } else { self.free_head = next; }
        }
        self.num_free -= bufs.len() as u16;
        self.chain[head as usize] = bufs.len() as u16;
        unsafe { write_volatile(self.avail(4 + 2 * (self.avail_idx % self.size) as u64), head) };
        self.avail_idx = self.avail_idx.wrapping_add(1);
        // The descriptors and the ring entry before the index that makes them visible.
        fence(Ordering::Release);
        unsafe { write_volatile(self.avail(2), self.avail_idx) };
        Some(head)
    }

    /// Tell the device about the requests added, unless it is looking already.
    pub fn kick(&self) {
        // The index must be visible before the flag is read, or both sides could wait.
        fence(Ordering::SeqCst);
        if unsafe { read_volatile(self.used(0) as *const u16) } & USED_NO_NOTIFY == 0 { self.bell.ring(self.index); }
    }

    /// Has the device finished something `pop` hasn't returned?
    pub fn has_used(&self) -> bool { !self.broken && unsafe { read_volatile(self.used(2) as *const u16) } != self.used_idx }

    /// The next finished request: its head, and how many bytes the device says it wrote
    /// (check it against the buffer's size).
    pub fn pop(&mut self) -> Option<(u16, u32)> {
        if !self.has_used() { return None; }
        fence(Ordering::Acquire); // the entry after the index
        let idx = unsafe { read_volatile(self.used(2) as *const u16) };
        if idx.wrapping_sub(self.used_idx) > self.size { self.fail("impossible used index"); return None; }
        let e = self.used(4 + 8 * (self.used_idx % self.size) as u64) as *const u32;
        let (id, len) = unsafe { (read_volatile(e), read_volatile(e.add(1))) };
        let n = if id < self.size as u32 { self.chain[id as usize] } else { 0 };
        if n == 0 { self.fail("completion for a request that isn't outstanding"); return None; }
        self.used_idx = self.used_idx.wrapping_add(1);
        // Back on the free list.
        let id = id as u16;
        let mut last = id;
        for _ in 1..n { last = self.next[last as usize]; }
        self.next[last as usize] = self.free_head;
        self.free_head = id;
        self.num_free += n;
        self.chain[id as usize] = 0;
        Some((id, len))
    }

    fn fail(&mut self, why: &str) {
        crate::serial_println!("[virtio] queue {}: {}: giving up on it", self.index, why);
        self.broken = true;
    }

    /// Do one request and wait for it; nothing else may be outstanding on the queue.
    /// Returns the bytes the device wrote. After a timeout the queue is broken: the
    /// device still has the buffers. `irq`: the queue's completions call `wake`.
    pub fn exec(&mut self, bufs: &[Buf], irq: bool, timeout_ms: u64) -> Result<u32, &'static str> {
        if self.broken { return Err("the device stopped working"); }
        let head = self.add(bufs).ok_or("request too long for the queue")?;
        self.kick();
        if !self.wait_used(irq, timeout_ms) {
            crate::serial_println!("[virtio] queue {}: no answer in {} ms: giving up on it", self.index, timeout_ms);
            self.broken = true;
            return Err("the device doesn't answer");
        }
        match self.pop() {
            Some((h, len)) if h == head => Ok(len),
            _ => { self.broken = true; Err("the device answered something else") }
        }
    }

    /// Wait until the device has finished something: asleep if this is a task that may
    /// sleep, halted between interrupts if they come to this CPU, else polling.
    fn wait_used(&self, irq: bool, timeout_ms: u64) -> bool {
        use x86_64::instructions::interrupts;
        let end = crate::time::tsc_deadline_ms(timeout_ms);
        let sleep = irq && crate::process::can_sleep();
        let halt = irq && interrupts::are_enabled() && crate::msi::targets_this_cpu();
        // Most requests are done within microseconds: cheaper than a sleep and a wakeup.
        let spin = crate::time::tsc_deadline_us(20);
        loop {
            if self.has_used() { return true; }
            if crate::time::tsc_passed(end) { return false; }
            if !crate::time::tsc_passed(spin) {
                crate::sync::cpu_relax();
            } else if sleep {
                DONE_WQ.wait_event_timeout(|| self.has_used(), 10_000_000);
            } else if halt {
                interrupts::disable();
                if !self.has_used() { interrupts::enable_and_hlt(); } else { interrupts::enable(); }
            } else {
                crate::sync::cpu_relax();
            }
        }
    }
}

/// Tasks in `exec` sleep here.
static DONE_WQ: WaitQueue = WaitQueue::new();
static DONE_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio", || { DONE_WQ.wake_all(); });

/// The interrupt handler of drivers that only use `exec`.
pub fn irq() -> u8 {
    super::pci::IRQS.fetch_add(1, Ordering::Relaxed);
    DONE_TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

#[cfg(test)]
impl Queue {
    /// Play the device: finish `id`, having written `len` bytes.
    fn device_finishes(&self, id: u32, len: u32) {
        unsafe {
            let idx = read_volatile(self.used(2) as *const u16);
            let e = self.used(4 + 8 * (idx % self.size) as u64) as *mut u32;
            write_volatile(e, id);
            write_volatile(e.add(1), len);
            write_volatile(self.used(2) as *mut u16, idx.wrapping_add(1));
        }
    }
    fn desc(&self, i: u16) -> (u64, u32, u16, u16) {
        let d = (self.virt + 16 * i as u64) as *const u64;
        let (a, b) = unsafe { (read_volatile(d), read_volatile(d.add(1))) };
        (a, b as u32, (b >> 32) as u16, (b >> 48) as u16)
    }
}

#[cfg(test)]
fn test_queue(size: u16) -> Queue { Queue::new(0, size, &DmaDevice::new("test", None), Doorbell::None).unwrap() }

#[test_case]
fn queue_layout() {
    // The legacy layout: the used ring starts on a page of its own.
    assert_eq!(layout(128), (2048, 4096, 4096 + 6 + 1024));
    assert_eq!(layout(256), (4096, 8192, 8192 + 6 + 2048));
}

#[test_case]
fn queue_chains_come_back_whole() {
    let mut q = test_queue(4);
    let h = q.add(&[Buf::to_device(0x1000, 16), Buf::from_device(0x2000, 512), Buf::from_device(0x3000, 1)]).unwrap();
    assert_eq!(q.num_free(), 1);
    let (a, len, flags, next) = q.desc(h);
    assert_eq!((a, len, flags), (0x1000, 16, DESC_NEXT));
    let (a, len, flags, next) = q.desc(next);
    assert_eq!((a, len, flags), (0x2000, 512, DESC_NEXT | DESC_WRITE));
    assert_eq!(q.desc(next), (0x3000, 1, DESC_WRITE, 0));
    assert!(q.add(&[Buf::to_device(0, 1), Buf::to_device(0, 1)]).is_none(), "no room for two");
    assert!(q.pop().is_none());
    q.device_finishes(h as u32, 513);
    assert_eq!(q.pop(), Some((h, 513)));
    assert_eq!(q.num_free(), 4);
    // Out of order, many times round the ring (and past the 16-bit index).
    for i in 0..70_000u32 {
        let a = q.add(&[Buf::to_device(1, 1)]).unwrap();
        let b = q.add(&[Buf::to_device(2, 1), Buf::from_device(3, 1)]).unwrap();
        q.device_finishes(b as u32, i);
        q.device_finishes(a as u32, 0);
        assert_eq!(q.pop(), Some((b, i)));
        assert_eq!(q.pop(), Some((a, 0)));
        assert!(q.pop().is_none() && q.num_free() == 4);
    }
}

#[test_case]
fn queue_survives_a_bad_device() {
    // An id past the table, one that isn't outstanding, one finished twice, a middle of
    // a chain, and an index that ran away.
    for (bad, twice) in [(4u32, false), (u32::MAX, false), (3, false), (0, true), (1, false)] {
        let mut q = test_queue(4);
        let h = q.add(&[Buf::to_device(1, 1), Buf::to_device(2, 1)]).unwrap();
        if twice { q.device_finishes(h as u32, 0); assert!(q.pop().is_some()); }
        q.device_finishes(bad, 0);
        assert!(q.pop().is_none() && q.is_broken());
        assert!(q.add(&[Buf::to_device(1, 1)]).is_none());
    }
    let mut q = test_queue(4);
    unsafe { write_volatile(q.used(2) as *mut u16, 5) };
    assert!(q.pop().is_none() && q.is_broken());
}
