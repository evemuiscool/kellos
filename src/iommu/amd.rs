//! AMD-Vi (AMD I/O Virtualization Technology) hardware: one `AmdIommu` per IVHD.
//!
//! What the hardware needs from us:
//! * a device table: 65536 entries of 256 bits, one per PCI requester ID, saying
//!   whether that device's DMA is translated (and by which page table and domain ID),
//!   passed through untranslated, or blocked;
//! * a command buffer (ring) for invalidations: after changing a device table entry or
//!   unmapping a page, the IOMMU's caches are flushed and a COMPLETION_WAIT tells us
//!   when that is done;
//! * an event log (ring) the IOMMU writes faults into, with an MSI when it does;
//! * I/O page tables in AMD's "v1" (host) format: a 3-level tree like x86's, 512
//!   entries per 4 KiB table, giving 39-bit I/O virtual addresses (Linux's default).
//!
//! Interrupt remapping is not used: every device table entry leaves IV=0, so MSIs and
//! I/O APIC messages pass through unchanged.
use super::ivrs::Ivhd;
use crate::frame;
use crate::memory;
use crate::pci;
use crate::sync::SpinLock;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use x86_64::PhysAddr;

// ---- MMIO registers ----
const DEV_TABLE_BASE: u64 = 0x0000;
const CMD_BUF_BASE: u64 = 0x0008;
const EVT_LOG_BASE: u64 = 0x0010;
const CONTROL: u64 = 0x0018;
const EXT_FEATURES: u64 = 0x0030;
const CMD_HEAD: u64 = 0x2000;
const CMD_TAIL: u64 = 0x2008;
const EVT_HEAD: u64 = 0x2010;
const EVT_TAIL: u64 = 0x2018;
const STATUS: u64 = 0x2020;
const MMIO_SIZE: u64 = 0x4000;

const CTL_IOMMU_EN: u64 = 1 << 0;
const CTL_HT_TUN_EN: u64 = 1 << 1;
const CTL_EVT_LOG_EN: u64 = 1 << 2;
const CTL_EVT_INT_EN: u64 = 1 << 3;
const CTL_INV_TIMEOUT_1S: u64 = 4 << 5;
const CTL_PASSPW: u64 = 1 << 8;
const CTL_RESPASSPW: u64 = 1 << 9;
const CTL_COHERENT: u64 = 1 << 10;
const CTL_ISOC: u64 = 1 << 11;
const CTL_CMDBUF_EN: u64 = 1 << 12;

const ST_EVT_OVERFLOW: u64 = 1 << 0;
const ST_EVT_INT: u64 = 1 << 1;
const ST_COMP_WAIT_INT: u64 = 1 << 2;

/// Extended feature: INVALIDATE_IOMMU_ALL supported.
const EFR_IA: u64 = 1 << 6;
/// Capability header bit 26: the IOMMU caches not-present entries, so new mappings
/// need a flush too (emulated/virtual IOMMUs set it).
const CAP_NP_CACHE: u32 = 1 << 26;
const CAP_EFR_SUP: u32 = 1 << 27;

// ---- rings ----
const CMD_ENTRIES: u64 = 256; // log2 = 8, the minimum: 4 KiB
const EVT_ENTRIES: u64 = 256;
const RING_LEN_LOG2: u64 = 8;

const CMD_COMPLETION_WAIT: u32 = 0x1;
const CMD_INV_DEVTAB_ENTRY: u32 = 0x2;
const CMD_INV_IOMMU_PAGES: u32 = 0x3;
const CMD_INV_IOMMU_ALL: u32 = 0x8;
const INV_ALL_PAGES_ADDRESS: u64 = 0x7FFF_FFFF_FFFF_F000;

// ---- device table entries (only the first two qwords are used) ----
pub const DTE_V: u64 = 1 << 0;
pub const DTE_TV: u64 = 1 << 1;
pub const DTE_MODE_SHIFT: u64 = 9;
pub const DTE_IR: u64 = 1 << 61;
pub const DTE_IW: u64 = 1 << 62;
const DEV_TABLE_BYTES: u64 = 65536 * 32;

// ---- I/O page table entries (v1 format) ----
pub const PTE_PR: u64 = 1 << 0;
const PTE_NEXT_LEVEL_SHIFT: u64 = 9;
const PTE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
pub const PTE_FC: u64 = 1 << 60;
pub const PTE_IR: u64 = 1 << 61;
pub const PTE_IW: u64 = 1 << 62;
/// Levels of the I/O page tables we build (DTE Mode): 3 = 39-bit I/O addresses.
pub const LEVELS: u64 = 3;
pub const IOVA_BITS: u64 = 12 + 9 * LEVELS;

/// Fault and error events seen (all IOMMUs), for tests and /proc.
pub static EVENTS: AtomicU64 = AtomicU64::new(0);
pub static IO_PAGE_FAULTS: AtomicU64 = AtomicU64::new(0);

/// One decoded event-log entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event { pub code: u8, pub devid: u16, pub domain: u16, pub flags: u16, pub address: u64 }

impl Event {
    fn decode(e: [u32; 4]) -> Event {
        Event {
            code: (e[1] >> 28) as u8,
            devid: e[0] as u16,
            domain: e[1] as u16,
            flags: ((e[1] >> 16) & 0xFFF) as u16,
            address: e[2] as u64 | (e[3] as u64) << 32,
        }
    }
    pub fn name(&self) -> &'static str {
        match self.code {
            0x1 => "ILLEGAL_DEV_TABLE_ENTRY",
            0x2 => "IO_PAGE_FAULT",
            0x3 => "DEV_TAB_HARDWARE_ERROR",
            0x4 => "PAGE_TAB_HARDWARE_ERROR",
            0x5 => "ILLEGAL_COMMAND_ERROR",
            0x6 => "COMMAND_HARDWARE_ERROR",
            0x7 => "IOTLB_INV_TIMEOUT",
            0x8 => "INVALID_DEVICE_REQUEST",
            _ => "unknown event",
        }
    }
    /// Flags bit 5 (RW): the faulting access was a write.
    pub fn is_write(&self) -> bool { self.flags & (1 << 5) != 0 }
}

/// The last events (a small ring), newest last.
static RECENT: SpinLock<alloc::collections::VecDeque<Event>> = SpinLock::new(alloc::collections::VecDeque::new());
const RECENT_MAX: usize = 32;

pub fn recent_events() -> alloc::vec::Vec<Event> { RECENT.lock().iter().copied().collect() }

struct Ring { virt: u64, phys: u64 }

impl Ring {
    fn new(pages: u64) -> Result<Ring, &'static str> {
        let phys = frame::alloc_contiguous(pages, frame::Zone::Any).ok_or("out of memory for an IOMMU ring")?.as_u64();
        let virt = memory::phys_offset() + phys;
        unsafe { core::ptr::write_bytes(virt as *mut u8, 0, (pages * 4096) as usize) };
        Ok(Ring { virt, phys })
    }
}

struct Cmd {
    buf: Ring,
    tail: u64,
    /// COMPLETION_WAIT stores the next sequence number here.
    sem: Ring,
    seq: u64,
}

pub struct AmdIommu {
    pub devid: u16,
    pub pci: Option<pci::Device>,
    pub base: u64,
    mmio: u64,
    pub efr: u64,
    pub cap: u32,
    dev_table: Ring,
    cmd: SpinLock<Cmd>,
    evt: SpinLock<Ring>,
    /// Interrupt-driven event log (else `poll_events` is the only reader).
    pub msi: AtomicBool,
}

impl AmdIommu {
    fn r(&self, reg: u64) -> u64 { unsafe { read_volatile((self.mmio + reg) as *const u64) } }
    fn w(&self, reg: u64, v: u64) { unsafe { write_volatile((self.mmio + reg) as *mut u64, v) } }

    /// Map the registers, allocate the tables and rings, block every device, and turn
    /// translation on. Devices are then given domains with `set_dte`.
    pub fn new(h: &Ivhd) -> Result<AmdIommu, &'static str> {
        if h.base == 0 || h.base & 0x3FFF != 0 { return Err("IVHD has a bad MMIO base"); }
        let mmio = crate::vmm::ioremap(h.base, MMIO_SIZE, crate::pat::CacheType::Uncached)?;
        let (bus, dev, func) = ((h.devid >> 8) as u8, ((h.devid >> 3) & 0x1F) as u8, (h.devid & 7) as u8);
        let pci = pci::scan().into_iter().find(|d| (d.bus, d.dev, d.func) == (bus, dev, func));
        let cap = pci.map_or(0, |d| d.read(h.cap_offset));
        let dev_table = Ring::new(DEV_TABLE_BYTES / 4096)?;
        let cmd = Cmd { buf: Ring::new(CMD_ENTRIES * 16 / 4096)?, tail: 0, sem: Ring::new(1)?, seq: 0 };
        let evt = Ring::new(EVT_ENTRIES * 16 / 4096)?;
        let mut me = AmdIommu {
            devid: h.devid, pci, base: h.base, mmio, efr: 0, cap,
            dev_table, cmd: SpinLock::new(cmd), evt: SpinLock::new(evt), msi: AtomicBool::new(false),
        };
        me.efr = match h.efr { Some(e) if e != 0 => e, _ if cap & CAP_EFR_SUP != 0 || pci.is_none() => me.r(EXT_FEATURES), _ => 0 };

        // Firmware (or a previous kernel) may have left it on.
        me.w(CONTROL, 0);
        // Every requester blocked: valid, translation valid, mode 0, no read/write.
        for id in 0..65536u64 { me.dte_write(id as u16, [DTE_V | DTE_TV, 0]); }
        me.w(DEV_TABLE_BASE, me.dev_table.phys | (DEV_TABLE_BYTES / 4096 - 1));
        me.w(CMD_BUF_BASE, me.cmd.lock().buf.phys | RING_LEN_LOG2 << 56);
        me.w(CMD_HEAD, 0);
        me.w(CMD_TAIL, 0);
        me.w(EVT_LOG_BASE, me.evt.lock().phys | RING_LEN_LOG2 << 56);
        me.w(EVT_HEAD, 0);
        me.w(EVT_TAIL, 0);
        me.w(STATUS, ST_EVT_OVERFLOW | ST_EVT_INT | ST_COMP_WAIT_INT);
        let f = h.flags as u64;
        let mut ctl = CTL_INV_TIMEOUT_1S | CTL_COHERENT | CTL_CMDBUF_EN | CTL_EVT_LOG_EN;
        if f & 1 != 0 { ctl |= CTL_HT_TUN_EN; }
        if f & 2 != 0 { ctl |= CTL_PASSPW; }
        if f & 4 != 0 { ctl |= CTL_RESPASSPW; }
        if f & 8 != 0 { ctl |= CTL_ISOC; }
        me.w(CONTROL, ctl);
        me.w(CONTROL, ctl | CTL_IOMMU_EN);
        me.flush_all();
        Ok(me)
    }

    /// Take event-log interrupts (MSI on the IOMMU's own PCI function).
    pub fn enable_interrupts(&self, handler: crate::interrupts::IrqHandler) -> Result<(), &'static str> {
        let d = self.pci.ok_or("IOMMU has no PCI function")?;
        // The MSI is a memory write from the IOMMU's function: it must be a bus master.
        d.set_command(d.command() | pci::CMD_BUS_MASTER);
        core::mem::forget(crate::msi::enable_msi(&d, 1, handler)?);
        self.w(CONTROL, self.r(CONTROL) | CTL_EVT_INT_EN);
        self.msi.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn dte_ptr(&self, devid: u16) -> *mut u64 { (self.dev_table.virt + devid as u64 * 32) as *mut u64 }

    /// Write the first two qwords of a device table entry; the upper half (interrupt
    /// remapping) stays zero. Qword 1 first, so the IOMMU never sees a valid qword 0
    /// with a stale domain ID.
    fn dte_write(&self, devid: u16, q: [u64; 2]) {
        let p = self.dte_ptr(devid);
        unsafe {
            write_volatile(p.add(1), q[1]);
            core::sync::atomic::fence(Ordering::SeqCst);
            write_volatile(p, q[0]);
        }
    }

    pub fn dte(&self, devid: u16) -> [u64; 2] {
        let p = self.dte_ptr(devid);
        unsafe { [read_volatile(p), read_volatile(p.add(1))] }
    }

    /// Point `devid` at a new entry and make the IOMMU reload it. Translations it
    /// cached under the old entry's domain ID are flushed too (they are tagged by
    /// domain, not by device: a device leaving pass-through would otherwise keep
    /// reaching the pages it touched through the cached identity entries).
    pub fn set_dte(&self, devid: u16, q: [u64; 2]) {
        let old_domain = self.dte(devid)[1] as u16;
        self.dte_write(devid, q);
        self.submit_and_wait(&[inv_devtab(devid), inv_pages(old_domain, 0, u64::MAX)]);
    }

    /// Flush the IOMMU's cached translations for `pages` pages at `iova` in `domain`.
    pub fn flush_pages(&self, domain: u16, iova: u64, pages: u64) {
        self.submit_and_wait(&[inv_pages(domain, iova, pages)]);
    }

    pub fn flush_domain(&self, domain: u16) {
        self.submit_and_wait(&[inv_pages(domain, 0, u64::MAX)]);
    }

    /// Whether new mappings need a flush (not-present entries may be cached).
    pub fn np_cache(&self) -> bool { self.cap & CAP_NP_CACHE != 0 }

    fn flush_all(&self) {
        if self.efr & EFR_IA != 0 {
            self.submit_and_wait(&[[0, CMD_INV_IOMMU_ALL << 28, 0, 0]]);
        } else {
            // Domain 0 is the only one in use this early; every DTE was rewritten.
            for id in (0..=0xFFFFu32).step_by(64) {
                let cmds: alloc::vec::Vec<[u32; 4]> = (id..id + 64).map(|d| inv_devtab(d as u16)).collect();
                self.submit_and_wait(&cmds);
            }
            self.flush_domain(0);
        }
    }

    /// Queue `cmds` and a COMPLETION_WAIT, and spin until the IOMMU has done them all.
    fn submit_and_wait(&self, cmds: &[[u32; 4]]) {
        let mut c = self.cmd.lock();
        for &cmd in cmds { self.push(&mut c, cmd); }
        c.seq += 1;
        let seq = c.seq;
        let sem = c.sem.phys;
        self.push(&mut c, [sem as u32 | 1, (sem >> 32) as u32 | CMD_COMPLETION_WAIT << 28, seq as u32, (seq >> 32) as u32]);
        let p = c.sem.virt as *const u64;
        let start = unsafe { core::arch::x86_64::_rdtsc() };
        let limit = crate::time::tsc_mhz().max(1000) * 1_000_000; // ~1 s
        while unsafe { read_volatile(p) } != seq {
            core::hint::spin_loop();
            if unsafe { core::arch::x86_64::_rdtsc() }.wrapping_sub(start) > limit {
                crate::serial_println!("[iommu] {:#x}: COMPLETION_WAIT timed out (head {:#x} tail {:#x} status {:#x})",
                    self.base, self.r(CMD_HEAD), self.r(CMD_TAIL), self.r(STATUS));
                self.drain_events();
                break;
            }
        }
    }

    fn push(&self, c: &mut Cmd, cmd: [u32; 4]) {
        let size = CMD_ENTRIES * 16;
        let next = (c.tail + 16) % size;
        while self.r(CMD_HEAD) & (size - 1) == next { core::hint::spin_loop(); } // full
        let p = (c.buf.virt + c.tail) as *mut u32;
        for (i, &d) in cmd.iter().enumerate() { unsafe { write_volatile(p.add(i), d) } }
        c.tail = next;
        core::sync::atomic::fence(Ordering::SeqCst);
        self.w(CMD_TAIL, next);
    }

    /// Read and log new events; returns how many there were.
    pub fn drain_events(&self) -> usize {
        let evt = self.evt.lock();
        let st = self.r(STATUS);
        self.w(STATUS, st & (ST_EVT_INT | ST_COMP_WAIT_INT)); // RW1C
        let size = EVT_ENTRIES * 16;
        let mut head = self.r(EVT_HEAD) & (size - 1);
        let tail = self.r(EVT_TAIL) & (size - 1);
        let mut n = 0;
        while head != tail {
            let p = (evt.virt + head) as *mut u32;
            let raw = unsafe { [read_volatile(p), read_volatile(p.add(1)), read_volatile(p.add(2)), read_volatile(p.add(3))] };
            unsafe { for i in 0..4 { write_volatile(p.add(i), 0) } }
            let e = Event::decode(raw);
            let total = EVENTS.fetch_add(1, Ordering::Relaxed);
            if e.code == 0x2 { IO_PAGE_FAULTS.fetch_add(1, Ordering::Relaxed); }
            if total < 50 {
                crate::serial_println!("[iommu] {} device {:02x}:{:02x}.{} domain {} address {:#x} flags {:#x}{}",
                    e.name(), e.devid >> 8, (e.devid >> 3) & 0x1F, e.devid & 7, e.domain, e.address, e.flags,
                    if e.code == 0x2 { if e.is_write() { " (write)" } else { " (read)" } } else { "" });
            }
            {
                let mut r = RECENT.lock();
                if r.len() == RECENT_MAX { r.pop_front(); }
                r.push_back(e);
            }
            head = (head + 16) % size;
            n += 1;
        }
        self.w(EVT_HEAD, head);
        if st & ST_EVT_OVERFLOW != 0 {
            // The log stops when it overflows: restart it.
            crate::serial_println!("[iommu] {:#x}: event log overflowed", self.base);
            let ctl = self.r(CONTROL);
            self.w(CONTROL, ctl & !CTL_EVT_LOG_EN);
            self.w(STATUS, ST_EVT_OVERFLOW);
            self.w(EVT_HEAD, 0);
            self.w(EVT_TAIL, 0);
            self.w(CONTROL, ctl | CTL_EVT_LOG_EN);
        }
        n
    }

    pub fn control(&self) -> u64 { self.r(CONTROL) }
    pub fn status(&self) -> u64 { self.r(STATUS) }
}

fn inv_devtab(devid: u16) -> [u32; 4] { [devid as u32, CMD_INV_DEVTAB_ENTRY << 28, 0, 0] }

/// INVALIDATE_IOMMU_PAGES for `[iova, iova + pages*4K)` (rounded out to the naturally
/// aligned power-of-two block the command can express), page-directory caches too.
fn inv_pages(domain: u16, iova: u64, pages: u64) -> [u32; 4] {
    let addr = if pages == 1 {
        iova & !0xFFF
    } else if pages == u64::MAX {
        INV_ALL_PAGES_ADDRESS | 1
    } else {
        let end = iova + pages * 4096 - 1;
        let msb = 63 - (end ^ iova).leading_zeros() as u64;
        if msb > 51 { INV_ALL_PAGES_ADDRESS | 1 } else { ((iova | ((1u64 << msb) - 1)) & !0xFFF) | 1 }
    };
    let addr = addr | 2; // PDE: page directory entries too
    [0, domain as u32 | CMD_INV_IOMMU_PAGES << 28, addr as u32, (addr >> 32) as u32]
}

// ---------- I/O page tables (v1 format) ----------

fn table(phys: u64) -> *mut u64 { (memory::phys_offset() + phys) as *mut u64 }

fn new_table() -> Option<u64> {
    let p = frame::alloc_frame()?.as_u64();
    unsafe { core::ptr::write_bytes(table(p) as *mut u8, 0, 4096) };
    Some(p)
}

/// A fresh, empty top-level table.
pub fn pt_new() -> Option<u64> { new_table() }

fn index(iova: u64, level: u64) -> usize { ((iova >> (12 + 9 * (level - 1))) & 0x1FF) as usize }

/// Map the 4 KiB page `iova` -> `phys` with `prot` (PTE_IR/PTE_IW), allocating tables.
/// Returns false if out of memory (or the page was already mapped: a bug).
pub fn pt_map(root: u64, iova: u64, phys: u64, prot: u64) -> bool {
    let mut t = root;
    for level in (2..=LEVELS).rev() {
        let e = unsafe { table(t).add(index(iova, level)) };
        let v = unsafe { read_volatile(e) };
        t = if v & PTE_PR != 0 {
            v & PTE_ADDR_MASK
        } else {
            let Some(n) = new_table() else { return false };
            // Directory entries allow everything; the leaf decides.
            unsafe { write_volatile(e, n | (level - 1) << PTE_NEXT_LEVEL_SHIFT | PTE_IR | PTE_IW | PTE_PR) };
            n
        };
    }
    let e = unsafe { table(t).add(index(iova, 1)) };
    if unsafe { read_volatile(e) } & PTE_PR != 0 {
        crate::serial_println!("[iommu] BUG: I/O address {:#x} mapped twice", iova);
        return false;
    }
    unsafe { write_volatile(e, (phys & PTE_ADDR_MASK) | prot | PTE_FC | PTE_PR) };
    true
}

/// Clear the leaf for `iova`; returns what it mapped. Tables are kept (reused by later
/// mappings) until the domain is freed.
pub fn pt_unmap(root: u64, iova: u64) -> Option<u64> {
    let e = pt_leaf(root, iova)?;
    let v = unsafe { read_volatile(e) };
    if v & PTE_PR == 0 { return None; }
    unsafe { write_volatile(e, 0) };
    Some(v & PTE_ADDR_MASK)
}

/// (physical page, PTE_IR|PTE_IW bits) that `iova` translates to.
pub fn pt_translate(root: u64, iova: u64) -> Option<(u64, u64)> {
    let v = unsafe { read_volatile(pt_leaf(root, iova)?) };
    (v & PTE_PR != 0).then_some((v & PTE_ADDR_MASK, v & (PTE_IR | PTE_IW)))
}

fn pt_leaf(root: u64, iova: u64) -> Option<*mut u64> {
    let mut t = root;
    for level in (2..=LEVELS).rev() {
        let v = unsafe { read_volatile(table(t).add(index(iova, level))) };
        if v & PTE_PR == 0 { return None; }
        t = v & PTE_ADDR_MASK;
    }
    Some(unsafe { table(t).add(index(iova, 1)) })
}

/// Free every table under (and including) `root`. The domain must be detached and
/// flushed first.
pub fn pt_free(root: u64) {
    fn walk(t: u64, level: u64) {
        if level > 1 {
            for i in 0..512 {
                let v = unsafe { read_volatile(table(t).add(i)) };
                if v & PTE_PR != 0 { walk(v & PTE_ADDR_MASK, level - 1); }
            }
        }
        frame::free_frame(PhysAddr::new(t));
    }
    walk(root, LEVELS);
}

/// Device table entry: DMA translated through `root`, tagged with `domain`.
pub fn dte_translated(root: u64, domain: u16) -> [u64; 2] {
    [DTE_V | DTE_TV | LEVELS << DTE_MODE_SHIFT | root | DTE_IR | DTE_IW, domain as u64]
}
/// Device table entry: DMA passes untranslated (identity).
pub fn dte_passthrough() -> [u64; 2] { [DTE_V | DTE_TV | DTE_IR | DTE_IW, 0] }
/// Device table entry: all DMA blocked (and logged).
pub fn dte_blocked() -> [u64; 2] { [DTE_V | DTE_TV, 0] }

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn amd_inv_pages_encoding() {
        let a = |c: [u32; 4]| c[2] as u64 | (c[3] as u64) << 32;
        assert_eq!(a(inv_pages(5, 0x1234_5000, 1)), 0x1234_5000 | 2);
        // The lowest clear bit from 12 up gives the size: 2 pages at 0x1000 straddle
        // 8 KiB blocks, so the 16 KiB block 0x0-0x3fff (bit 12 set, 13 clear).
        assert_eq!(a(inv_pages(5, 0x1000, 2)), 0x1000 | 3);
        // 32 KiB at 0x8000: bits 12-13 set, 14 clear.
        assert_eq!(a(inv_pages(5, 0x8000, 8)), 0xB000 | 3);
        assert_eq!(a(inv_pages(5, 0, u64::MAX)), INV_ALL_PAGES_ADDRESS | 3);
        assert_eq!(inv_pages(7, 0, 1)[1], 7 | 3 << 28);
    }

    #[test_case]
    fn amd_page_table_map_translate_unmap() {
        let root = pt_new().unwrap();
        let free0 = frame::free_frames();
        assert!(pt_map(root, 0x7F_FFFF_F000, 0x1234_5000, PTE_IR));
        assert!(pt_map(root, 0x7F_FFFF_E000, 0x9000, PTE_IR | PTE_IW));
        assert!(!pt_map(root, 0x7F_FFFF_F000, 0x1000, PTE_IR), "double map refused");
        assert_eq!(pt_translate(root, 0x7F_FFFF_F000), Some((0x1234_5000, PTE_IR)));
        assert_eq!(pt_translate(root, 0x7F_FFFF_E000), Some((0x9000, PTE_IR | PTE_IW)));
        assert_eq!(pt_translate(root, 0x1000), None);
        assert_eq!(free0 - frame::free_frames(), 2, "one level-2 and one level-1 table");
        assert_eq!(pt_unmap(root, 0x7F_FFFF_F000), Some(0x1234_5000));
        assert_eq!(pt_unmap(root, 0x7F_FFFF_F000), None);
        pt_free(root);
        assert_eq!(frame::free_frames(), free0 + 1);
    }
}
