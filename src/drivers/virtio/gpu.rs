//! virtio-gpu (virtio 1.2 section 5.7), as a 2D display: a framebuffer in the guest's
//! memory that the host shows.
//!
//! The screen takes the size the host's window has at boot, and becomes the console
//! and /dev/fb0. What is drawn there appears when the host is told to copy it: a thread
//! does that after something was drawn, at most 60 times a second. Programs that map
//! /dev/fb0 draw unseen, so from the first mapping on every frame is copied.
//!
//! Not here: 3D (virgl, Venus), the hardware cursor, and changing the size later.
use super::pci::{self, Transport};
use super::queue::{self, Buf, Queue};
use crate::dma::{self, BusAddr, Direction};
use crate::sync::{Mutex, WaitQueue};
use crate::{fbcon, frame, memory};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const GET_DISPLAY_INFO: u32 = 0x100;
const RESOURCE_CREATE_2D: u32 = 0x101;
const SET_SCANOUT: u32 = 0x103;
const RESOURCE_FLUSH: u32 = 0x104;
const TRANSFER_TO_HOST_2D: u32 = 0x105;
const ATTACH_BACKING: u32 = 0x106;
const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
/// Blue in the lowest byte, the highest unused.
const FORMAT_B8G8R8X8: u32 = 2;
const HDR: usize = 24;
const RESOURCE: u32 = 1;
const SCANOUTS: usize = 16;
// The command page: the request, then the response.
const REQ_MAX: usize = 4096;
const RESP_MAX: usize = HDR + SCANOUTS * 24;

static WQ: WaitQueue = WaitQueue::new();
static TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio-gpu", || { WQ.wake_all(); });
/// Something was drawn since the last copy.
static DIRTY: AtomicBool = AtomicBool::new(false);
/// A program has mapped the framebuffer.
static MAPPED: AtomicBool = AtomicBool::new(false);
/// Frames copied to the host (tests).
pub static FRAMES: AtomicU64 = AtomicU64::new(0);

struct Gpu { t: Transport, q: Queue, mem: (u64, BusAddr), w: u32, h: u32 }

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);

/// The framebuffer was drawn on. Any context.
pub fn dirty() { if !DIRTY.swap(true, Ordering::AcqRel) { TASKLET.schedule(); } }

pub fn mapped() { MAPPED.store(true, Ordering::Release); dirty(); }

pub fn init() {
    for d in pci::find_all(super::GPU) {
        // The console moves here only from the card's own VGA framebuffer, or if there
        // is no screen at all: another display card stays the screen.
        let own = fbcon::info().is_none_or(|i| (0..6).any(|n| {
            matches!(d.bar_info(n), Some(crate::pci::Bar::Memory { addr, size, .. }) if i.phys >= addr && i.phys - addr < size)
        }));
        if !own { crate::serial_println!("[virtio] gpu {:02x}:{:02x}.{}: not used, another display has the console", d.bus, d.dev, d.func); continue; }
        match attach(d) {
            Ok((g, virt, phys)) => {
                let (w, h) = (g.w, g.h);
                crate::serial_println!("[virtio] gpu ({}): {}x{}", g.t.describe(), w, h);
                *GPU.lock() = Some(g);
                fbcon::attach_ram(virt, phys, w as usize, h as usize);
                crate::kthread::spawn("virtio-gpu", flusher);
                return;
            }
            Err(e) => pci::failed("gpu", &d, e),
        }
    }
}

fn attach(d: crate::pci::Device) -> Result<(Gpu, u64, u64), &'static str> {
    let mut t = Transport::open(d, "virtio-gpu", 0)?;
    t.dma = t.dma.with_max_segment(1 << 20);
    t.enable_irq(queue::irq);
    let q = t.queue(0, 64)?;
    let mem = dma::dma_alloc_coherent(&t.dma, REQ_MAX + RESP_MAX, false).map_err(|_| "no DMA memory")?;
    t.driver_ok();
    let mut g = Gpu { t, q, mem, w: 0, h: 0 };
    let info = g.command(GET_DISPLAY_INFO, &[], OK_DISPLAY_INFO)?;
    let field = |i: usize| u32::from_le_bytes(info[HDR + 4 * i..HDR + 4 * i + 4].try_into().unwrap());
    // Scanout 0: x, y, width, height, enabled.
    let (w, h) = if field(4) != 0 { (field(2), field(3)) } else { (0, 0) };
    (g.w, g.h) = if (320..=7680).contains(&w) && (200..=4320).contains(&h) { (w, h) } else { (1024, 768) };
    let bytes = (g.w * g.h * 4) as u64;
    let phys = alloc_contiguous(bytes.div_ceil(4096)).ok_or("no memory for the framebuffer")?;
    let virt = memory::phys_offset() + phys;
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, bytes as usize) };
    g.command(RESOURCE_CREATE_2D, &[RESOURCE, FORMAT_B8G8R8X8, g.w, g.h], OK_NODATA)?;
    // (Mapped as long as the kernel runs.)
    let sg = dma::dma_map_sg(&g.t.dma, virt, bytes as usize, Direction::ToDevice).map_err(|_| "can't map the framebuffer")?;
    let mut a = alloc::vec![RESOURCE, sg.entries.len() as u32];
    for e in &sg.entries { a.extend([e.bus as u32, (e.bus >> 32) as u32, e.len, 0]); }
    core::mem::forget(sg);
    g.command(ATTACH_BACKING, &a, OK_NODATA)?;
    g.command(SET_SCANOUT, &[0, 0, g.w, g.h, 0, RESOURCE], OK_NODATA)?;
    Ok((g, virt, phys))
}

/// Physically contiguous memory of any size (the frame allocator's blocks end at 4 MiB):
/// take large blocks until enough of them lie side by side, and give the others back.
fn alloc_contiguous(pages: u64) -> Option<u64> {
    const BLOCK: u64 = 1 << frame::MAX_ORDER;
    if pages <= BLOCK { return frame::alloc_contiguous(pages, frame::Zone::Any).map(|a| a.as_u64()); }
    let need = pages.div_ceil(BLOCK) as usize;
    let mut got: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    let mut run = None;
    while run.is_none() && got.len() < 4 * need + 16 {
        let Some(b) = frame::alloc_pages(frame::MAX_ORDER, frame::Zone::Any) else { break };
        let at = got.partition_point(|&x| x < b.as_u64());
        got.insert(at, b.as_u64());
        run = find_run(&got, need, BLOCK * 4096);
    }
    let keep = run.map(|i| i..i + need).unwrap_or(0..0);
    let start = run.map(|i| got[i]);
    for (i, b) in got.into_iter().enumerate() {
        if !keep.contains(&i) { frame::free_range(x86_64::PhysAddr::new(b), BLOCK); }
    }
    if let Some(s) = start { frame::free_range(x86_64::PhysAddr::new(s + pages * 4096), need as u64 * BLOCK - pages); }
    start
}

/// Where in `sorted` `need` blocks of `size` bytes lie side by side.
fn find_run(sorted: &[u64], need: usize, size: u64) -> Option<usize> {
    sorted.windows(need).position(|w| w[need - 1] - w[0] == (need as u64 - 1) * size)
}

impl Gpu {
    /// Send a command (its words after the header) and check the kind of answer.
    fn command(&mut self, ty: u32, args: &[u32], want: u32) -> Result<[u8; RESP_MAX], &'static str> { self.command_irq(ty, args, want, self.t.has_irq) }

    fn command_irq(&mut self, ty: u32, args: &[u32], want: u32, irq: bool) -> Result<[u8; RESP_MAX], &'static str> {
        let len = HDR + 4 * args.len();
        if len > REQ_MAX { return Err("command too long"); }
        let (v, bus) = self.mem;
        unsafe {
            core::ptr::write_bytes(v as *mut u8, 0, HDR);
            core::ptr::write_volatile(v as *mut u32, ty);
            core::ptr::copy_nonoverlapping(args.as_ptr() as *const u8, (v + HDR as u64) as *mut u8, 4 * args.len());
            core::ptr::write_bytes((v + REQ_MAX as u64) as *mut u8, 0, RESP_MAX);
        }
        self.q.exec(&[Buf::to_device(bus, len), Buf::from_device(bus + REQ_MAX as u64, RESP_MAX)], irq, 5000)?;
        let r = unsafe { core::ptr::read_volatile((v + REQ_MAX as u64) as *const [u8; RESP_MAX]) };
        let got = u32::from_le_bytes(r[..4].try_into().unwrap());
        if got != want {
            crate::serial_println!("[virtio] gpu: command {:#x} answered {:#x}", ty, got);
            return Err("the device refused a command");
        }
        Ok(r)
    }

    /// Show what is in the framebuffer.
    fn flush(&mut self, irq: bool) -> Result<(), &'static str> {
        let (w, h) = (self.w, self.h);
        self.command_irq(TRANSFER_TO_HOST_2D, &[0, 0, w, h, 0, 0, RESOURCE, 0], OK_NODATA, irq)?;
        self.command_irq(RESOURCE_FLUSH, &[0, 0, w, h, RESOURCE, 0], OK_NODATA, irq)?;
        FRAMES.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn flusher() -> i32 {
    loop {
        WQ.wait_event(|| DIRTY.load(Ordering::Acquire) || MAPPED.load(Ordering::Acquire));
        // Cleared first: what is drawn during the copy gets another one.
        DIRTY.store(false, Ordering::Release);
        let r = GPU.lock().as_mut().map(|g| g.flush(g.t.has_irq));
        if let Some(Err(e)) = r {
            crate::serial_println!("[virtio] gpu: {}: the screen stays as it is", e);
            return 1;
        }
        crate::timer::msleep(16);
    }
}

/// Show a panic message: no thread will. Interrupts are off and nothing else runs.
pub fn panic_flush() {
    if let Some(mut g) = GPU.try_lock() { if let Some(g) = g.as_mut() { let _ = g.flush(false); } }
}

#[test_case]
fn runs_of_blocks() {
    assert_eq!(find_run(&[0, 4, 12, 16, 20, 28], 3, 4), Some(2));
    assert_eq!(find_run(&[0, 8, 16], 2, 4), None);
    assert_eq!(find_run(&[4], 2, 4), None);
}
