//! virtio-rng (virtio 1.2 section 5.4): random bytes from the host.
//!
//! 64 bytes go into the kernel's generator (random.rs) at boot, so that it is ready for
//! keys at once whatever the CPU, and more every minute. Programs can read the device
//! itself as /dev/hwrng, as on Linux.
use super::pci::{self, Transport};
use super::queue::{self, Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::sync::Mutex;
use crate::syscall::errno::*;
use crate::vfs::file::{File, FileOps};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

const PAGE: usize = 4096;
/// /dev/hwrng is (10, 183).
pub const HWRNG_MINOR: u32 = 183;

struct Rng { t: Transport, q: Queue, page: (u64, BusAddr) }

static RNG: Mutex<Option<Rng>> = Mutex::new(None);
/// There is a device (asked where nothing may sleep).
static PRESENT: AtomicBool = AtomicBool::new(false);

pub fn init() {
    // One is enough: they all lead to the host.
    let Some(d) = pci::find_all(super::ENTROPY).into_iter().next() else { return };
    match attach(d) {
        Ok(r) => {
            crate::serial_println!("[virtio] rng ({})", r.t.describe());
            *RNG.lock() = Some(r);
            PRESENT.store(true, Ordering::Release);
            seed();
        }
        Err(e) => pci::failed("rng", &d, e),
    }
}

fn attach(d: crate::pci::Device) -> Result<Rng, &'static str> {
    let mut t = Transport::open(d, "virtio-rng", 0)?;
    t.enable_irq(queue::irq);
    let q = t.queue(0, 8)?;
    let page = dma::dma_alloc_coherent(&t.dma, PAGE, false).map_err(|_| "no DMA memory")?;
    t.driver_ok();
    Ok(Rng { t, q, page })
}

pub fn present() -> bool { PRESENT.load(Ordering::Acquire) }

/// Random bytes straight from the host: how many came (at most a page; the host may give
/// fewer than asked for).
pub fn read(out: &mut [u8]) -> Result<usize, &'static str> {
    let mut g = RNG.lock();
    let r = g.as_mut().ok_or("no virtio-rng")?;
    let want = out.len().min(PAGE);
    if want == 0 { return Ok(0); }
    let got = r.q.exec(&[Buf::from_device(r.page.1, want)], r.t.has_irq, 5000)? as usize;
    let n = got.min(want);
    let p = r.page.0 as *mut u8;
    unsafe {
        core::ptr::copy_nonoverlapping(p, out.as_mut_ptr(), n);
        // Nobody else should see them.
        for i in 0..n { core::ptr::write_volatile(p.add(i), 0); }
    }
    Ok(n)
}

fn seed() {
    let mut b = [0u8; 64];
    match read(&mut b) {
        Ok(n) if n >= 32 => crate::random::seed(&b[..n]),
        Ok(n) => crate::random::mix(&b[..n]),
        Err(e) => crate::serial_println!("[virtio] rng: {}", e),
    }
}

pub fn start_background() {
    if !present() { return; }
    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    WORK.call_once(|| crate::workqueue::DelayedWork::new("virtio-rng", || {
        seed();
        WORK.get().unwrap().queue(60_000);
    })).queue(60_000);
    let _ = crate::vfs::devfs::add_char_node("hwrng", 0o600, crate::drivers::net::tun::MISC_MAJOR, HWRNG_MINOR);
}

struct HwRng;

impl FileOps for HwRng {
    fn read(&self, _f: &File, out: &mut [u8], _pos: &mut u64) -> crate::vfs::Result<usize> {
        // Through the kernel: `out` may be user memory that isn't there yet.
        let mut b = alloc::vec![0u8; out.len().min(PAGE)];
        let n = read(&mut b).map_err(|_| EIO)?;
        out[..n].copy_from_slice(&b[..n]);
        Ok(n)
    }
    fn seekable(&self) -> bool { false }
}

/// Open /dev/hwrng (the misc major).
pub fn open() -> crate::vfs::Result<Arc<dyn FileOps>> {
    if present() { Ok(Arc::new(HwRng)) } else { Err(ENODEV) }
}
