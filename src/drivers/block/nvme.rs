//! NVMe driver (NVM Express 1.4 base spec, PCI class 01:08:02): QEMU's `-device nvme`
//! and the M.2 SSDs of real boards.
//!
//! Bring-up per controller:
//! 1. Map BAR0, enable bus mastering. Disable the controller (CC.EN = 0, wait for
//!    CSTS.RDY = 0, bounded by CAP.TO).
//! 2. Admin queue pair (64 entries) in DMA-coherent memory: AQA/ASQ/ACQ, then CC with
//!    4 KiB pages, 64-byte SQ / 16-byte CQ entries, EN = 1; wait for RDY.
//! 3. MSI-X: entry 0 for the admin CQ, entry 1 for the I/O CQ (polling if the device
//!    has no MSI-X).
//! 4. IDENTIFY controller (model, serial, MDTS, number of namespaces), SET FEATURES
//!    "number of queues" (1 + 1), CREATE I/O COMPLETION QUEUE (interrupts on, vector 1),
//!    CREATE I/O SUBMISSION QUEUE.
//! 5. IDENTIFY the active namespace list, IDENTIFY each namespace (size, LBA format) and
//!    register it as a block device "nvme<c>n<nsid>".
//!
//! I/O: READ/WRITE (and FLUSH when the block layer asks) through the one I/O queue pair, one command
//! at a time (the controller lock serialises them). Data pointers are PRPs built from
//! the DMA API's scatter-gather list: PRP1 is the first segment (any dword-aligned
//! offset), PRP2 the second page or a PRP list page; every segment but the first must
//! start on a page and every one but the last must end on one. A buffer that doesn't
//! fit those rules goes through a bounce buffer, and so do transfers that don't cover
//! whole logical blocks (4 KiB-sector drives: read-modify-write).
//!
//! The waiting CPU sleeps with `sti; hlt` between interrupts (see ahci.rs), checking the
//! completion queue's phase bit each time.
//!
//! Real-hardware namespaces are read-only (block.rs decides; the driver re-checks).
use crate::block::{self, BlockDriver, SECTOR};
use crate::dma::{self, BusAddr, Direction, DmaDevice};
use crate::pci::{self, Device};
use crate::serial_println;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};
use crate::sync::{Mutex, SpinLock};

// Controller registers
const CAP: u64 = 0x00;
const VS: u64 = 0x08;
const INTMS: u64 = 0x0C;
const CC: u64 = 0x14;
const CSTS: u64 = 0x1C;
const AQA: u64 = 0x24;
const ASQ: u64 = 0x28;
const ACQ: u64 = 0x30;
const CC_EN: u32 = 1;
const CSTS_RDY: u32 = 1;
const CSTS_CFS: u32 = 2;

// Admin opcodes
const ADM_CREATE_SQ: u8 = 0x01;
const ADM_CREATE_CQ: u8 = 0x05;
const ADM_IDENTIFY: u8 = 0x06;
const ADM_SET_FEATURES: u8 = 0x09;
// NVM opcodes
const IO_FLUSH: u8 = 0x00;
const IO_WRITE: u8 = 0x01;
const IO_READ: u8 = 0x02;

const PAGE: u64 = 4096;
const ADMIN_DEPTH: u16 = 64;
const IO_DEPTH: u16 = 64;
/// Largest transfer per command (further limited by the controller's MDTS).
const MAX_XFER: usize = 512 * 1024;

/// Interrupts taken, commands completed and bounced transfers (tests check them).
pub static IRQS: AtomicU64 = AtomicU64::new(0);
pub static COMMANDS: AtomicU64 = AtomicU64::new(0);
pub static BOUNCED: AtomicU64 = AtomicU64::new(0);
/// FLUSH commands sent.
pub static FLUSHES: AtomicU64 = AtomicU64::new(0);

/// Top half: MSI-X needs no acknowledgement; the bottom half wakes the waiters.
fn irq_handler() -> u8 { IRQS.fetch_add(1, Ordering::Relaxed); COMPLETION_TASKLET.schedule(); crate::interrupts::IRQ_NONE }

/// Tasks waiting for a command completion sleep here.
static COMPLETION_WQ: crate::sync::WaitQueue = crate::sync::WaitQueue::new();
static COMPLETION_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("nvme", || { COMPLETION_WQ.wake_all(); });

/// A submission/completion queue pair.
struct Queue {
    qid: u16,
    depth: u16,
    sq: (u64, BusAddr),
    cq: (u64, BusAddr),
    sq_tail: u16,
    cq_head: u16,
    phase: bool,
    cid: u16,
}

/// Mutable controller state: the queues and the DMA scratch pages.
struct State {
    admin: Queue,
    io: Option<Queue>,
    /// One page for PRP lists (commands are serialised, so one is enough).
    prp_list: (u64, BusAddr),
    /// Bounce buffer (MAX_XFER bytes), allocated on first use.
    bounce: Option<(u64, BusAddr)>,
}

pub struct Controller {
    pub pci: Device,
    pub index: usize,
    regs: u64,
    dstrd: u32,
    timeout_ms: u64,
    dev: DmaDevice,
    pub msix: bool,
    /// Bytes per command (MDTS and MAX_XFER).
    max_xfer: usize,
    pub model: String,
    pub serial: String,
    st: Mutex<State>,
}

pub struct Namespace {
    ctrl: Arc<Controller>,
    nsid: u32,
    /// Logical blocks and their size (512 or 4096 in practice).
    blocks: u64,
    lba_shift: u32,
    writes_allowed: bool,
    /// When writes aren't allowed: the sectors that may still be written (block.rs).
    windows: block::DriverWindows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeStatus(pub u16);

impl Controller {
    fn r32(&self, off: u64) -> u32 { unsafe { read_volatile((self.regs + off) as *const u32) } }
    fn w32(&self, off: u64, v: u32) { unsafe { write_volatile((self.regs + off) as *mut u32, v) } }
    fn w64(&self, off: u64, v: u64) { self.w32(off, v as u32); self.w32(off + 4, (v >> 32) as u32); }
    fn sq_doorbell(&self, qid: u16, v: u16) { self.w32(0x1000 + (2 * qid as u64) * (4 << self.dstrd), v as u32) }
    fn cq_doorbell(&self, qid: u16, v: u16) { self.w32(0x1000 + (2 * qid as u64 + 1) * (4 << self.dstrd), v as u32) }
    pub fn version(&self) -> u32 { self.r32(VS) }

    /// Submit `cmd` on `q` and wait for its completion: Ok(dword 0) or the status.
    fn submit(&self, q: &mut Queue, mut cmd: [u32; 16], timeout_ms: u64) -> Result<u32, NvmeStatus> {
        q.cid = q.cid.wrapping_add(1);
        let cid = q.cid;
        cmd[0] = (cmd[0] & 0xFFFF) | (cid as u32) << 16;
        let slot = (q.sq.0 + q.sq_tail as u64 * 64) as *mut u32;
        for (i, w) in cmd.iter().enumerate() { unsafe { write_volatile(slot.add(i), *w) }; }
        q.sq_tail = (q.sq_tail + 1) % q.depth;
        core::sync::atomic::fence(Ordering::SeqCst);
        self.sq_doorbell(q.qid, q.sq_tail);
        let entry = |q: &Queue| (q.cq.0 + q.cq_head as u64 * 16) as *const u32;
        let ready = |q: &Queue| unsafe { read_volatile(entry(q).add(3)) } >> 16 & 1 == q.phase as u32;
        let end = crate::time::tsc_deadline_ms(timeout_ms);
        // With interrupts (MSI-X) and a task that may sleep: sleep until the bottom half
        // wakes us (re-checking every 10 ms in case an interrupt is lost). Otherwise halt
        // between interrupts if they're on, or poll.
        let block = self.msix && crate::process::can_sleep();
        // Halting until the completion interrupt only works on the CPU it is sent to.
        let sleep = self.msix && x86_64::instructions::interrupts::are_enabled() && crate::msi::targets_this_cpu();
        loop {
            if ready(q) { break; }
            if crate::time::tsc_passed(end) {
                serial_println!("[nvme] {}: command {:#x} on queue {} timed out (CSTS {:#x})", self.index, cmd[0] & 0xFF, q.qid, self.r32(CSTS));
                return Err(NvmeStatus(0xFFFF));
            }
            if block {
                COMPLETION_WQ.wait_event_timeout(|| ready(q), 10_000_000);
            } else if sleep {
                x86_64::instructions::interrupts::disable();
                if !ready(q) { x86_64::instructions::interrupts::enable_and_hlt(); } else { x86_64::instructions::interrupts::enable(); }
            } else {
                crate::sync::cpu_relax();
            }
        }
        let e = entry(q);
        let (dw0, dw3) = unsafe { (read_volatile(e), read_volatile(e.add(3))) };
        q.cq_head += 1;
        if q.cq_head == q.depth { q.cq_head = 0; q.phase = !q.phase; }
        self.cq_doorbell(q.qid, q.cq_head);
        COMMANDS.fetch_add(1, Ordering::Relaxed);
        let status = (dw3 >> 17) as u16 & 0x7FFF;
        if dw3 & 0xFFFF != cid as u32 { serial_println!("[nvme] completion for cid {} while waiting for {}", dw3 & 0xFFFF, cid); }
        if status != 0 { return Err(NvmeStatus(status)); }
        Ok(dw0)
    }

    fn admin(&self, cmd: [u32; 16]) -> Result<u32, NvmeStatus> {
        let mut st = self.st.lock();
        self.submit(&mut st.admin, cmd, self.timeout_ms.max(5000))
    }

    /// IDENTIFY with CNS `cns` into a fresh 4 KiB buffer.
    fn identify(&self, cns: u32, nsid: u32) -> Result<Vec<u8>, &'static str> {
        let (v, bus) = dma::dma_alloc_coherent(&self.dev, 4096, false).map_err(|_| "out of DMA memory")?;
        let mut c = [0u32; 16];
        c[0] = ADM_IDENTIFY as u32;
        c[1] = nsid;
        c[6] = bus as u32; c[7] = (bus >> 32) as u32;
        c[10] = cns;
        let r = self.admin(c);
        let mut out = alloc::vec![0u8; 4096];
        unsafe { core::ptr::copy_nonoverlapping(v as *const u8, out.as_mut_ptr(), 4096) };
        dma::dma_free_coherent(&self.dev, v, bus, 4096);
        r.map_err(|_| "IDENTIFY failed")?;
        Ok(out)
    }

    /// Disable the controller (CC.EN = 0) and wait for it to stop.
    fn disable(&self) -> Result<(), &'static str> {
        let cc = self.r32(CC);
        if cc & CC_EN != 0 {
            // A controller still coming up must finish first (spec 3.5.2 note).
            wait(|| self.r32(CSTS) & (CSTS_RDY | CSTS_CFS) != 0, self.timeout_ms);
            self.w32(CC, cc & !CC_EN);
        }
        if !wait(|| self.r32(CSTS) & CSTS_RDY == 0, self.timeout_ms) { return Err("controller won't disable"); }
        Ok(())
    }
}

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    loop {
        if f() { return true; }
        if crate::time::tsc_passed(end) { return f(); }
        crate::sync::cpu_relax();
    }
}

fn ascii(b: &[u8]) -> String { String::from_utf8_lossy(b).trim().into() }

/// Every controller found (also ones without namespaces).
static CONTROLLERS: SpinLock<Vec<Arc<Controller>>> = SpinLock::new(Vec::new());

pub fn controllers() -> Vec<Arc<Controller>> {
    x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().clone())
}

/// Find and start every NVMe controller; register its namespaces.
pub fn probe() {
    let ctrls: Vec<Device> = pci::scan().into_iter().filter(|d| d.read(0x08) >> 8 == 0x01_08_02).collect();
    if ctrls.is_empty() { serial_println!("[nvme] no NVMe controller"); }
    for (i, d) in ctrls.into_iter().enumerate() {
        match attach(d, i) {
            Ok(n) => serial_println!("[nvme] controller {} ({:04x}:{:04x}): {} namespace(s)", i, d.vendor, d.device, n.len()),
            Err(e) => serial_println!("[nvme] controller {} ({:04x}:{:04x}) skipped: {}", i, d.vendor, d.device, e),
        }
    }
}

/// Bring up one controller and register its namespaces (returns them). A controller
/// with no namespaces is left disabled.
pub fn attach(pdev: Device, index: usize) -> Result<Vec<Arc<block::BlockDevice>>, &'static str> {
    let (phys, size) = match pdev.bar_info(0).ok_or("no BAR0")? {
        pci::Bar::Memory { addr, size, .. } => (addr, size.max(0x2000)),
        _ => return Err("BAR0 is not MMIO"),
    };
    let regs = crate::vmm::ioremap(phys, size, crate::pat::CacheType::Uncached)?;
    pdev.enable_bus_master();
    let r32 = |o: u64| unsafe { read_volatile((regs + o) as *const u32) };
    let cap = r32(CAP) as u64 | (r32(CAP + 4) as u64) << 32;
    let mqes = (cap & 0xFFFF) as u16 + 1;
    let dstrd = ((cap >> 32) & 0xF) as u32;
    let timeout_ms = ((cap >> 24) & 0xFF).max(1) * 500;
    let mpsmin = (cap >> 48) & 0xF;
    if cap >> 37 & 1 == 0 { return Err("controller does not support the NVM command set"); }
    if mpsmin != 0 { return Err("controller can't use 4 KiB pages"); }
    if 0x1000 + (2 * 2) * (4u64 << dstrd) > size { return Err("BAR0 too small for the doorbells"); }
    // PRP entries: dword-aligned; the controller takes 64-bit addresses.
    let dev = DmaDevice::new("nvme", Some(pdev)).with_mask_bits(64).with_alignment(4).with_max_segment(MAX_XFER as u64);
    let alloc = |n: usize| -> Result<(u64, BusAddr), &'static str> {
        let m = dma::dma_alloc_coherent(&dev, n, false).map_err(|_| "out of DMA memory")?;
        unsafe { core::ptr::write_bytes(m.0 as *mut u8, 0, n) };
        Ok(m)
    };
    let adepth = ADMIN_DEPTH.min(mqes);
    let admin = Queue { qid: 0, depth: adepth, sq: alloc(4096)?, cq: alloc(4096)?, sq_tail: 0, cq_head: 0, phase: true, cid: 0 };
    let st = State { admin, io: None, prp_list: alloc(4096)?, bounce: None };
    let mut c = Controller {
        pci: pdev, index, regs, dstrd, timeout_ms, dev, msix: false, max_xfer: MAX_XFER,
        model: String::new(), serial: String::new(), st: Mutex::new(st),
    };
    c.disable()?;
    {
        let (sq, cq) = { let st = c.st.get_mut(); (st.admin.sq.1, st.admin.cq.1) };
        c.w32(AQA, (adepth as u32 - 1) << 16 | (adepth as u32 - 1));
        c.w64(ASQ, sq);
        c.w64(ACQ, cq);
    }
    c.w32(INTMS, !0); // no pin-based interrupts
    // 4 KiB pages (MPS 0), NVM command set, round robin, 64-byte SQEs, 16-byte CQEs.
    c.w32(CC, 6 << 16 | 4 << 20 | CC_EN);
    if !wait(|| c.r32(CSTS) & (CSTS_RDY | CSTS_CFS) != 0, timeout_ms) || c.r32(CSTS) & CSTS_CFS != 0 {
        return Err("controller did not become ready");
    }
    let msix = crate::msi::enable_msix(&pdev, 2, irq_handler);
    match &msix {
        Ok(x) => { c.msix = true; serial_println!("[nvme] {}: MSI-X vectors {:?}", index, x.vectors); }
        Err(e) => serial_println!("[nvme] {}: no MSI-X ({}), polling", index, e),
    }
    let id = c.identify(1, 0)?;
    c.serial = ascii(&id[4..24]);
    c.model = ascii(&id[24..64]);
    let mdts = id[77];
    if mdts != 0 { c.max_xfer = c.max_xfer.min((PAGE as usize) << mdts); }
    let nn = u32::from_le_bytes(id[516..520].try_into().unwrap());
    let ver = c.version();
    serial_println!("[nvme] {}: \"{}\" serial \"{}\" NVMe {}.{}, {} namespace(s), max transfer {} KiB, queues up to {}",
        index, c.model, c.serial, ver >> 16, (ver >> 8) & 0xFF, nn, c.max_xfer / 1024, mqes);

    // Number of queues: 1 SQ + 1 CQ (zero-based).
    let mut sf = [0u32; 16];
    sf[0] = ADM_SET_FEATURES as u32; sf[10] = 0x07; sf[11] = 0;
    c.admin(sf).map_err(|_| "SET FEATURES (number of queues) failed")?;
    let depth = IO_DEPTH.min(mqes);
    let io = Queue { qid: 1, depth, sq: alloc(4096)?, cq: alloc(4096)?, sq_tail: 0, cq_head: 0, phase: true, cid: 0 };
    let mut cq = [0u32; 16];
    cq[0] = ADM_CREATE_CQ as u32;
    cq[6] = io.cq.1 as u32; cq[7] = (io.cq.1 >> 32) as u32;
    cq[10] = (depth as u32 - 1) << 16 | 1;
    cq[11] = 1 << 16 | if c.msix { 2 } else { 0 } | 1; // vector 1, IEN, physically contiguous
    c.admin(cq).map_err(|_| "CREATE I/O CQ failed")?;
    let mut sq = [0u32; 16];
    sq[0] = ADM_CREATE_SQ as u32;
    sq[6] = io.sq.1 as u32; sq[7] = (io.sq.1 >> 32) as u32;
    sq[10] = (depth as u32 - 1) << 16 | 1;
    sq[11] = 1 << 16 | 1; // CQ 1, physically contiguous
    c.admin(sq).map_err(|_| "CREATE I/O SQ failed")?;
    c.st.get_mut().io = Some(io);

    // Namespaces: the active list (NVMe 1.1+), else 1..=NN.
    let mut nsids: Vec<u32> = match c.identify(2, 0) {
        Ok(l) => l.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).take_while(|&n| n != 0).collect(),
        Err(_) => (1..=nn.min(16)).collect(),
    };
    nsids.truncate(16);
    let ctrl = Arc::new(c);
    x86_64::instructions::interrupts::without_interrupts(|| CONTROLLERS.lock().push(ctrl.clone()));
    let mut out = Vec::new();
    for nsid in nsids {
        let Ok(id) = ctrl.identify(0, nsid) else { continue };
        let nsze = u64::from_le_bytes(id[0..8].try_into().unwrap());
        let flbas = (id[26] & 0xF) as usize;
        let lbaf = u32::from_le_bytes(id[128 + 4 * flbas..132 + 4 * flbas].try_into().unwrap());
        let lba_shift = (lbaf >> 16) & 0xFF;
        if nsze == 0 { continue; }
        if !(9..=12).contains(&lba_shift) || lbaf & 0xFFFF != 0 {
            serial_println!("[nvme] {}: namespace {} has {}-byte blocks with metadata {}: skipped", index, nsid, 1u64 << lba_shift, lbaf & 0xFFFF);
            continue;
        }
        let ns = Namespace { ctrl: ctrl.clone(), nsid, blocks: nsze, lba_shift, writes_allowed: block::real_disk_writes_allowed(), windows: block::DriverWindows::new() };
        out.push(block::register(Arc::new(ns)));
    }
    if out.is_empty() {
        // Leave it as we found it: off, MSI-X disabled.
        let _ = ctrl.disable();
        if let Ok(x) = msix { x.disable(); }
    } else if let Ok(x) = msix {
        core::mem::forget(x); // stays enabled for the controller's lifetime
    }
    Ok(out)
}

impl Namespace {
    pub fn controller(&self) -> &Controller { &self.ctrl }
    pub fn block_size(&self) -> usize { 1 << self.lba_shift }
    pub fn nsid(&self) -> u32 { self.nsid }

    /// One READ/WRITE of whole logical blocks at `blk` into/from `buf` (<= max_xfer).
    fn io(&self, write: bool, blk: u64, buf: *mut u8, len: usize) -> Result<(), &'static str> {
        let c = &*self.ctrl;
        let mut st = c.st.lock();
        let dir = if write { Direction::ToDevice } else { Direction::FromDevice };
        let user = (crate::process::USER_START..crate::process::USER_END).contains(&(buf as u64));
        let sg = if user {
            dma::dma_map_user_sg(&c.dev, x86_64::registers::control::Cr3::read().0, buf as u64, len, dir).ok()
        } else {
            dma::dma_map_sg(&c.dev, buf as u64, len, dir).ok()
        };
        let pages = sg.as_ref().and_then(|s| prp_pages(&s.entries));
        let bounce = pages.is_none();
        let pages = match pages {
            Some(p) => p,
            None => {
                if st.bounce.is_none() {
                    st.bounce = Some(dma::dma_alloc_coherent(&c.dev, MAX_XFER, false).map_err(|_| "no bounce buffer")?);
                }
                let (bv, bb) = st.bounce.unwrap();
                if write { unsafe { core::ptr::copy_nonoverlapping(buf, bv as *mut u8, len) }; }
                BOUNCED.fetch_add(1, Ordering::Relaxed);
                (0..len.div_ceil(PAGE as usize) as u64).map(|i| bb + i * PAGE).collect()
            }
        };
        let (prp1, prp2) = match pages.len() {
            0 => return Err("empty transfer"),
            1 => (pages[0], 0),
            2 => (pages[0], pages[1]),
            n => {
                if n - 1 > 512 { return Err("transfer too long for one PRP list"); }
                let l = st.prp_list.0 as *mut u64;
                for (i, p) in pages[1..].iter().enumerate() { unsafe { write_volatile(l.add(i), *p) }; }
                (pages[0], st.prp_list.1)
            }
        };
        let nlb = (len >> self.lba_shift) as u32;
        let mut cmd = [0u32; 16];
        cmd[0] = if write { IO_WRITE } else { IO_READ } as u32;
        cmd[1] = self.nsid;
        cmd[6] = prp1 as u32; cmd[7] = (prp1 >> 32) as u32;
        cmd[8] = prp2 as u32; cmd[9] = (prp2 >> 32) as u32;
        cmd[10] = blk as u32; cmd[11] = (blk >> 32) as u32;
        cmd[12] = nlb - 1;
        dma::sync_for_device(&c.dev, dir);
        let st = &mut *st;
        let q = st.io.as_mut().ok_or("no I/O queue")?;
        let r = c.submit(q, cmd, 10_000);
        if let Some(sg) = &sg { dma::dma_unmap_sg(&c.dev, sg, dir); }
        dma::sync_for_cpu(&c.dev, dir);
        if let Err(s) = r {
            serial_println!("[nvme] {}n{}: {} of {} blocks at {} failed, status {:#x}", c.index, self.nsid,
                if write { "write" } else { "read" }, nlb, blk, s.0);
            return Err("NVMe command failed");
        }
        if bounce && !write {
            unsafe { core::ptr::copy_nonoverlapping(st.bounce.unwrap().0 as *const u8, buf, len) };
        }
        Ok(())
    }

    fn flush_cmd(&self) -> Result<(), &'static str> {
        let c = &*self.ctrl;
        let mut st = c.st.lock();
        let mut cmd = [0u32; 16];
        cmd[0] = IO_FLUSH as u32;
        cmd[1] = self.nsid;
        let q = st.io.as_mut().ok_or("no I/O queue")?;
        c.submit(q, cmd, 30_000).map(|_| ()).map_err(|_| "NVMe flush failed")
    }

    /// Read or write whole logical blocks, split into commands of at most `max_xfer`.
    fn rw_blocks(&self, write: bool, mut blk: u64, buf: *mut u8, len: usize) -> Result<(), &'static str> {
        let chunk = self.ctrl.max_xfer & !((1usize << self.lba_shift) - 1);
        let mut done = 0;
        while done < len {
            let n = (len - done).min(chunk);
            self.io(write, blk, unsafe { buf.add(done) }, n)?;
            blk += (n >> self.lba_shift) as u64;
            done += n;
        }
        Ok(())
    }

    /// Sector-granular access on top of `rw_blocks`: the unaligned head and tail of a
    /// request on a large-block namespace go through a one-block buffer
    /// (read-modify-write for writes).
    fn rw(&self, write: bool, lba: u64, buf: *mut u8, len: usize) -> Result<(), &'static str> {
        let spb = 1u64 << (self.lba_shift - 9); // 512-byte sectors per block
        if spb == 1 { return self.rw_blocks(write, lba, buf, len); }
        let bs = 1usize << self.lba_shift;
        let (mut sec, end) = (lba, lba + (len / SECTOR) as u64);
        let mut off = 0usize;
        while sec < end {
            let blk = sec / spb;
            let in_blk = (sec % spb) as usize * SECTOR;
            if in_blk == 0 && end - sec >= spb {
                // Aligned middle: as many whole blocks as possible in one go.
                let whole = ((end - sec) / spb) as usize * bs;
                self.rw_blocks(write, blk, unsafe { buf.add(off) }, whole)?;
                sec += (whole / SECTOR) as u64;
                off += whole;
                continue;
            }
            let n = (bs - in_blk).min((end - sec) as usize * SECTOR);
            let mut tmp = alloc::vec![0u8; bs];
            self.rw_blocks(false, blk, tmp.as_mut_ptr(), bs)?;
            if write {
                unsafe { core::ptr::copy_nonoverlapping(buf.add(off), tmp.as_mut_ptr().add(in_blk), n) };
                self.rw_blocks(true, blk, tmp.as_mut_ptr(), bs)?;
            } else {
                unsafe { core::ptr::copy_nonoverlapping(tmp.as_ptr().add(in_blk), buf.add(off), n) };
            }
            sec += (n / SECTOR) as u64;
            off += n;
        }
        Ok(())
    }
}

/// PRP entries (page addresses; the first may carry an offset) for a scatter-gather
/// list, or None if it breaks the PRP rules (then the caller bounces).
pub fn prp_pages(sg: &[dma::SgEntry]) -> Option<Vec<u64>> {
    let mut v = Vec::new();
    let last = sg.len().checked_sub(1)?;
    for (i, e) in sg.iter().enumerate() {
        let (start, end) = (e.bus, e.bus + e.len as u64);
        if e.len == 0 || start & 3 != 0 { return None; }
        if i > 0 && start % PAGE != 0 { return None; }
        if i < last && end % PAGE != 0 { return None; }
        v.push(start);
        let mut p = (start & !(PAGE - 1)) + PAGE;
        while p < end { v.push(p); p += PAGE; }
    }
    Some(v)
}

impl BlockDriver for Namespace {
    fn name(&self) -> String { alloc::format!("nvme{}n{}", self.ctrl.index, self.nsid) }
    fn sectors(&self) -> u64 { self.blocks << (self.lba_shift - 9) }
    fn model(&self) -> String { self.ctrl.model.clone() }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() % SECTOR != 0 { return Err("length is not a multiple of 512"); }
        self.rw(false, lba, buf.as_mut_ptr(), buf.len())
    }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        // Second line of defence: block.rs refuses writes to read-only disks first.
        if data.len() % SECTOR != 0 { return Err("length is not a multiple of 512"); }
        if !self.writes_allowed && !self.windows.allows(lba, (data.len() / SECTOR) as u64) { return Err("device is read-only"); }
        self.rw(true, lba, data.as_ptr() as *mut u8, data.len())
    }
    fn set_write_windows(&self, w: &[(u64, u64)]) { self.windows.set(w) }
    fn flush(&self) -> Result<(), &'static str> {
        if !self.writes_allowed && !self.windows.any() { return Ok(()); }
        FLUSHES.fetch_add(1, Ordering::Relaxed);
        self.flush_cmd()
    }
}

#[test_case]
fn prp_rules() {
    use dma::SgEntry;
    let e = |bus, len| SgEntry { bus, len };
    // One page with an offset: just PRP1.
    assert_eq!(prp_pages(&[e(0x1000_0200, 0x200)]), Some(alloc::vec![0x1000_0200]));
    // Offset start crossing into a second page: PRP1 + PRP2.
    assert_eq!(prp_pages(&[e(0x1000_0e00, 0x400)]), Some(alloc::vec![0x1000_0e00, 0x1000_1000]));
    // Scattered pages: the first may start mid-page, the rest must be page-aligned.
    assert_eq!(prp_pages(&[e(0x2000_0800, 0x800), e(0x5000_0000, 0x2000), e(0x9000_0000, 0x10)]),
        Some(alloc::vec![0x2000_0800, 0x5000_0000, 0x5000_1000, 0x9000_0000]));
    // A middle segment not ending on a page boundary: bounce.
    assert_eq!(prp_pages(&[e(0x2000_0000, 0x800), e(0x5000_0000, 0x1000)]), None);
    // Not dword-aligned: bounce.
    assert_eq!(prp_pages(&[e(0x2000_0002, 0x200)]), None);
}
