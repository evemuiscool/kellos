//! AHCI (SATA) driver: QEMU's ICH9 controller on q35, and AMD/Intel/ASMedia SATA
//! controllers on real boards.
//!
//! Bring-up per controller (AHCI 1.3.1):
//! 1. BIOS/OS handoff (10.6.3) if CAP2.BOH: request ownership (BOHC.OOS), wait for the
//!    BIOS to drop BOS, then give it up to 2 s while BIOS Busy is set.
//! 2. HBA reset (GHC.HR, 10.4.3), then AHCI mode on (GHC.AE).
//! 3. Per implemented port: stop it (ST, FRE off and their status bits clear), give it
//!    a command list, a received-FIS area and one command table (DMA API, 32-bit if the
//!    HBA lacks S64A), spin up, wait for a device (SSTS.DET = 3), clear errors, start.
//! 4. ATA disks (signature 0x101) get IDENTIFY DEVICE; ATAPI and port multipliers are
//!    skipped.
//!
//! I/O: READ/WRITE DMA EXT (LBA48) through command slot 0, up to 512 KiB per command;
//! the PRDT comes from the DMA API's scatter-gather builder (user buffers included);
//! a buffer the HBA can't use directly (odd address) goes through a bounce buffer.
//! Completion is signalled by MSI (one vector per controller): the waiting CPU sleeps
//! with `sti; hlt` between interrupts and also checks the port, so a lost interrupt
//! costs at most one timer tick. Without MSI it polls.
//!
//! Disks on real hardware are read-only (block.rs decides; the driver re-checks).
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

// HBA registers
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0C;
const VS: u64 = 0x10;
const CAP2: u64 = 0x24;
const BOHC: u64 = 0x28;
const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;
const CAP_S64A: u32 = 1 << 31;
const CAP_SSS: u32 = 1 << 27;
const CAP2_BOH: u32 = 1 << 0;
const BOHC_BOS: u32 = 1 << 0;
const BOHC_OOS: u32 = 1 << 1;
const BOHC_BB: u32 = 1 << 4;

// Port registers (offset from the port's 0x80-byte block)
const P_CLB: u64 = 0x00;
const P_FB: u64 = 0x08;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const P_CMD: u64 = 0x18;
const P_TFD: u64 = 0x20;
const P_SIG: u64 = 0x24;
const P_SSTS: u64 = 0x28;
const P_SERR: u64 = 0x30;
const P_CI: u64 = 0x38;
const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const IS_TFES: u32 = 1 << 30;
const IS_ERRORS: u32 = 0x7D80_0010; // TFES HBFS HBDS IFS INFS OFS IPMS UFS
const TFD_BSY: u32 = 0x80;
const TFD_DRQ: u32 = 0x08;
const TFD_ERR: u32 = 0x01;
const SIG_ATA: u32 = 0x0000_0101;

const ATA_IDENTIFY: u8 = 0xEC;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_EXT: u8 = 0xEA;

/// Command table: 0x80 header + PRDT. 248 entries fill one 4 KiB page.
const PRDT_MAX: usize = 248;
const TABLE_SIZE: usize = 0x80 + PRDT_MAX * 16;
/// Sectors per command (512 KiB: at most 129 page-sized segments).
const CHUNK_SECTORS: usize = 1024;

/// Interrupts taken by AHCI controllers (tests check MSI delivery).
pub static IRQS: AtomicU64 = AtomicU64::new(0);
/// Commands completed, and how many needed the bounce buffer.
pub static COMMANDS: AtomicU64 = AtomicU64::new(0);
pub static BOUNCED: AtomicU64 = AtomicU64::new(0);
/// FLUSH CACHE EXT commands sent.
pub static FLUSHES: AtomicU64 = AtomicU64::new(0);

/// MMIO bases of controllers whose MSI is live (for the interrupt handler).
static IRQ_HBAS: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());

pub struct Controller {
    pub pci: Device,
    pub index: usize,
    abar: u64,
    dev: DmaDevice,
    pub msi: bool,
}

impl Controller {
    fn r(&self, off: u64) -> u32 { unsafe { read_volatile((self.abar + off) as *const u32) } }
    fn w(&self, off: u64, v: u32) { unsafe { write_volatile((self.abar + off) as *mut u32, v) } }
    fn pr(&self, p: u8, off: u64) -> u32 { self.r(0x100 + p as u64 * 0x80 + off) }
    fn pw(&self, p: u8, off: u64, v: u32) { self.w(0x100 + p as u64 * 0x80 + off, v) }
    pub fn version(&self) -> u32 { self.r(VS) }
}

/// Per-port DMA memory, used under the port's lock.
struct PortMem {
    clb: (u64, BusAddr),
    _fis: (u64, BusAddr), // received-FIS area: owned here, written by the HBA only
    table: (u64, BusAddr),
    bounce: Option<(u64, BusAddr)>,
}

pub struct AhciDisk {
    ctrl: Arc<Controller>,
    port: u8,
    sectors: u64,
    model: String,
    read_only: bool,
    /// On a read-only disk: the sectors that may still be written (block.rs).
    windows: block::DriverWindows,
    mem: Mutex<PortMem>,
}

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    loop {
        if f() { return true; }
        if crate::time::tsc_passed(end) { return f(); }
        crate::sync::cpu_relax();
    }
}

/// Tasks waiting for a command completion sleep here.
static COMPLETION_WQ: crate::sync::WaitQueue = crate::sync::WaitQueue::new();
static COMPLETION_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("ahci", || { COMPLETION_WQ.wake_all(); });

/// Top half: acknowledge the ports and the HBA; the bottom half wakes the waiters.
fn irq_handler() -> u8 {
    IRQS.fetch_add(1, Ordering::Relaxed);
    COMPLETION_TASKLET.schedule();
    let hbas = IRQ_HBAS.lock();
    for &abar in hbas.iter() {
        let r = |o: u64| unsafe { read_volatile((abar + o) as *const u32) };
        let w = |o: u64, v: u32| unsafe { write_volatile((abar + o) as *mut u32, v) };
        let is = r(IS);
        for p in 0..32u64 {
            if is & (1 << p) != 0 {
                let pis = r(0x100 + p * 0x80 + P_IS);
                w(0x100 + p * 0x80 + P_IS, pis); // ack the port first, then the HBA
            }
        }
        w(IS, is);
    }
    0
}

/// Find and start every AHCI controller; register its disks.
pub fn probe() {
    let ctrls: Vec<Device> = pci::scan().into_iter().filter(|d| d.read(0x08) >> 8 == 0x01_06_01).collect();
    if ctrls.is_empty() { serial_println!("[ahci] no AHCI controller"); }
    for (i, d) in ctrls.into_iter().enumerate() {
        match init_controller(d, i) {
            Ok(n) => serial_println!("[ahci] controller {} ({:04x}:{:04x}): {} disk(s)", i, d.vendor, d.device, n),
            Err(e) => serial_println!("[ahci] controller {} ({:04x}:{:04x}) skipped: {}", i, d.vendor, d.device, e),
        }
    }
}

fn init_controller(pdev: Device, index: usize) -> Result<usize, &'static str> {
    let bar = pdev.bar_info(5).ok_or("no ABAR (BAR5)")?;
    let (phys, size) = match bar { pci::Bar::Memory { addr, size, .. } => (addr, size.max(0x1100)), _ => return Err("ABAR is not MMIO") };
    let abar = crate::vmm::ioremap(phys, size, crate::pat::CacheType::Uncached)?;
    pdev.enable_bus_master();
    let mut c = Controller { pci: pdev, index, abar, dev: DmaDevice::new("ahci", Some(pdev)), msi: false };

    // 1. BIOS/OS handoff.
    if c.r(CAP2) & CAP2_BOH != 0 {
        c.w(BOHC, c.r(BOHC) | BOHC_OOS);
        if !wait(|| c.r(BOHC) & BOHC_BOS == 0, 25) { serial_println!("[ahci] BIOS still owns the HBA after 25 ms"); }
        crate::time::delay_ms(25);
        if c.r(BOHC) & BOHC_BB != 0 && !wait(|| c.r(BOHC) & BOHC_BB == 0, 2000) {
            serial_println!("[ahci] BIOS busy for 2 s, taking the HBA anyway");
        }
        serial_println!("[ahci] BIOS/OS handoff done (BOHC {:#x})", c.r(BOHC));
    }
    // 2. Reset, AHCI mode.
    c.w(GHC, c.r(GHC) | GHC_AE);
    c.w(GHC, c.r(GHC) | GHC_HR);
    if !wait(|| c.r(GHC) & GHC_HR == 0, 1000) { return Err("HBA reset did not complete"); }
    c.w(GHC, GHC_AE);
    let cap = c.r(CAP);
    let s64 = cap & CAP_S64A != 0;
    // PRD rules: word-aligned addresses and even byte counts, <= 4 MiB per entry.
    c.dev = DmaDevice::new("ahci", Some(pdev)).with_mask_bits(if s64 { 64 } else { 32 })
        .with_max_segment(4 << 20).with_alignment(2);
    let pi = c.r(PI);
    serial_println!("[ahci] {:04x}:{:04x} AHCI {}.{}, {} ports (PI {:#x}), {} slots, 64-bit {}",
        pdev.vendor, pdev.device, c.version() >> 16, (c.version() >> 8) & 0xFF,
        (cap & 0x1F) + 1, pi, ((cap >> 8) & 0x1F) + 1, s64);

    // MSI (interrupts stay off in GHC until the ports are set up).
    match crate::msi::enable_msi(&pdev, 1, irq_handler) {
        Ok(m) => {
            c.msi = true;
            x86_64::instructions::interrupts::without_interrupts(|| IRQ_HBAS.lock().push(abar));
            serial_println!("[ahci] MSI vector {}", m.vector);
        }
        Err(e) => serial_println!("[ahci] no MSI ({}): polling", e),
    }
    let ctrl = Arc::new(c);
    let mut disks = 0;
    for p in 0..32u8 {
        if pi & (1 << p) == 0 { continue; }
        match init_port(&ctrl, p, cap) {
            Ok(Some(d)) => { block::register(Arc::new(d)); disks += 1; }
            Ok(None) => {}
            Err(e) => serial_println!("[ahci] port {}: {}", p, e),
        }
    }
    if ctrl.msi { ctrl.w(IS, !0); ctrl.w(GHC, GHC_AE | GHC_IE); }
    Ok(disks)
}

fn stop_port(c: &Controller, p: u8) -> Result<(), &'static str> {
    let cmd = c.pr(p, P_CMD);
    if cmd & CMD_ST != 0 { c.pw(p, P_CMD, cmd & !CMD_ST); }
    if !wait(|| c.pr(p, P_CMD) & CMD_CR == 0, 500) { return Err("command list won't stop"); }
    let cmd = c.pr(p, P_CMD);
    if cmd & CMD_FRE != 0 { c.pw(p, P_CMD, cmd & !CMD_FRE); }
    if !wait(|| c.pr(p, P_CMD) & CMD_FR == 0, 500) { return Err("FIS receive won't stop"); }
    Ok(())
}

fn init_port(c: &Arc<Controller>, p: u8, cap: u32) -> Result<Option<AhciDisk>, &'static str> {
    stop_port(c, p)?;
    let alloc = |n: usize| dma::dma_alloc_coherent(&c.dev, n, c.dev.dma_mask <= u32::MAX as u64).map_err(|_| "out of DMA memory");
    let clb = alloc(1024)?;
    let fis = alloc(256)?;
    let table = alloc(TABLE_SIZE)?;
    for (v, _) in [clb, fis, table] { unsafe { core::ptr::write_bytes(v as *mut u8, 0, 256) }; }
    unsafe { core::ptr::write_bytes(clb.0 as *mut u8, 0, 1024) };
    let set64 = |off: u64, a: u64| { c.pw(p, off, a as u32); c.pw(p, off + 4, (a >> 32) as u32); };
    set64(P_CLB, clb.1);
    set64(P_FB, fis.1);
    c.pw(p, P_CMD, c.pr(p, P_CMD) | CMD_FRE);
    if cap & CAP_SSS != 0 { c.pw(p, P_CMD, c.pr(p, P_CMD) | CMD_SUD | CMD_POD); }
    // Device present and PHY communication established?
    if !wait(|| c.pr(p, P_SSTS) & 0xF == 3, 50) {
        stop_port(c, p)?;
        return Ok(None); // empty port (no point logging every one on a real board)
    }
    c.pw(p, P_SERR, !0);
    c.pw(p, P_IS, !0);
    if !wait(|| c.pr(p, P_TFD) & (TFD_BSY | TFD_DRQ) == 0, 2000) {
        stop_port(c, p)?;
        return Err("device stays busy");
    }
    let sig = c.pr(p, P_SIG);
    if sig != SIG_ATA {
        stop_port(c, p)?;
        serial_println!("[ahci] port {}: not an ATA disk (signature {:#x})", p, sig);
        return Ok(None);
    }
    c.pw(p, P_IE, if c.msi { 0x7D80_0001 | IS_TFES } else { 0 }); // D2H register FIS + errors
    c.pw(p, P_CMD, c.pr(p, P_CMD) | CMD_ST);
    let mut d = AhciDisk {
        ctrl: c.clone(), port: p, sectors: 0, model: String::new(),
        read_only: !block::real_disk_writes_allowed(),
        windows: block::DriverWindows::new(),
        mem: Mutex::new(PortMem { clb, _fis: fis, table, bounce: None }),
    };
    let mut id = alloc::vec![0u8; 512];
    d.command(ATA_IDENTIFY, 0, 0, id.as_mut_ptr(), 512, Direction::FromDevice)?;
    let w = |i: usize| u16::from_le_bytes([id[2 * i], id[2 * i + 1]]);
    let lba48 = w(83) & (1 << 10) != 0;
    d.sectors = if lba48 { (0..4).fold(0u64, |a, i| a | (w(100 + i) as u64) << (16 * i)) } else { w(60) as u64 | (w(61) as u64) << 16 };
    let mut model = String::new();
    for i in 27..47 { let v = w(i); model.push((v >> 8) as u8 as char); model.push(v as u8 as char); }
    d.model = model.trim().into();
    if !lba48 { serial_println!("[ahci] port {}: no LBA48, limited to {} sectors", p, d.sectors); }
    if d.sectors == 0 { return Err("IDENTIFY reports 0 sectors"); }
    Ok(Some(d))
}

impl AhciDisk {
    /// Issue one command in slot 0 and wait for it. `buf`/`len` may be 0 (no data).
    fn command(&self, cmd: u8, lba: u64, count: u16, buf: *mut u8, len: usize, dir: Direction) -> Result<(), &'static str> {
        let c = &*self.ctrl;
        let p = self.port;
        let mut mem = self.mem.lock();
        // Map the buffer: directly if the HBA can reach it, else through the bounce buffer.
        let user = (crate::process::USER_START..crate::process::USER_END).contains(&(buf as u64));
        let sg = if len == 0 { None } else if user {
            dma::dma_map_user_sg(&c.dev, x86_64::registers::control::Cr3::read().0, buf as u64, len, dir).ok()
        } else {
            dma::dma_map_sg(&c.dev, buf as u64, len, dir).ok()
        };
        let sg = sg.filter(|s| s.entries.len() <= PRDT_MAX);
        let bounce = if len > 0 && sg.is_none() {
            if mem.bounce.is_none() {
                mem.bounce = Some(dma::dma_alloc_coherent(&c.dev, CHUNK_SECTORS * SECTOR, c.dev.dma_mask <= u32::MAX as u64).map_err(|_| "no bounce buffer")?);
            }
            let (bv, _) = mem.bounce.unwrap();
            if dir == Direction::ToDevice { unsafe { core::ptr::copy_nonoverlapping(buf, bv as *mut u8, len) }; }
            BOUNCED.fetch_add(1, Ordering::Relaxed);
            true
        } else { false };
        // PRDT
        let prdt = (mem.table.0 + 0x80) as *mut u32;
        let mut n = 0usize;
        let put = |addr: u64, bytes: u32, n: &mut usize| unsafe {
            let e = prdt.add(*n * 4);
            write_volatile(e, addr as u32);
            write_volatile(e.add(1), (addr >> 32) as u32);
            write_volatile(e.add(2), 0);
            write_volatile(e.add(3), bytes - 1);
            *n += 1;
        };
        if bounce { put(mem.bounce.unwrap().1, len as u32, &mut n); }
        else if let Some(sg) = &sg { for e in &sg.entries { put(e.bus, e.len as u32, &mut n); } }
        // Command FIS (register host-to-device), at the start of the table.
        let mut f = [0u8; 20];
        f[0] = 0x27; f[1] = 0x80; f[2] = cmd;
        f[4] = lba as u8; f[5] = (lba >> 8) as u8; f[6] = (lba >> 16) as u8; f[7] = 0x40;
        f[8] = (lba >> 24) as u8; f[9] = (lba >> 32) as u8; f[10] = (lba >> 40) as u8;
        f[12] = count as u8; f[13] = (count >> 8) as u8;
        for (i, ch) in f.chunks(4).enumerate() {
            unsafe { write_volatile((mem.table.0 as *mut u32).add(i), u32::from_le_bytes(ch.try_into().unwrap())) };
        }
        // Command header 0: FIS length 5 dwords, W bit for writes, PRDT length.
        let flags = 5 | if dir == Direction::ToDevice && len > 0 { 1 << 6 } else { 0 } | (n as u32) << 16;
        let hdr = mem.clb.0 as *mut u32;
        unsafe {
            write_volatile(hdr, flags);
            write_volatile(hdr.add(1), 0); // PRDBC
            write_volatile(hdr.add(2), mem.table.1 as u32);
            write_volatile(hdr.add(3), (mem.table.1 >> 32) as u32);
        }
        dma::sync_for_device(&c.dev, Direction::ToDevice);
        if !wait(|| c.pr(p, P_TFD) & (TFD_BSY | TFD_DRQ) == 0, 1000) {
            if let Some(sg) = &sg { dma::dma_unmap_sg(&c.dev, sg, dir); }
            return Err("port busy before command");
        }
        c.pw(p, P_IS, !0);
        c.pw(p, P_CI, 1);
        let r = self.wait_slot0();
        if let Some(sg) = &sg { dma::dma_unmap_sg(&c.dev, sg, dir); }
        dma::sync_for_cpu(&c.dev, dir);
        r?;
        if bounce && dir == Direction::FromDevice {
            unsafe { core::ptr::copy_nonoverlapping(mem.bounce.unwrap().0 as *const u8, buf, len) };
        }
        COMMANDS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Wait until slot 0 completes: sleep between interrupts if they're on, else poll.
    fn wait_slot0(&self) -> Result<(), &'static str> {
        let c = &*self.ctrl;
        let p = self.port;
        let end = crate::time::tsc_deadline_ms(10_000);
        // Sleep until the bottom half wakes us if we may (re-checking every 10 ms in case
        // an interrupt is lost); else halt between interrupts if they're on, or poll.
        let block = c.msi && crate::process::can_sleep();
        // Halting until the completion interrupt only works on the CPU it is sent to.
        let sleep = c.msi && x86_64::instructions::interrupts::are_enabled() && crate::msi::targets_this_cpu();
        loop {
            if c.pr(p, P_IS) & IS_ERRORS != 0 || c.pr(p, P_TFD) & TFD_ERR != 0 {
                let (is, tfd, serr) = (c.pr(p, P_IS), c.pr(p, P_TFD), c.pr(p, P_SERR));
                self.recover();
                serial_println!("[ahci] {}: command failed: IS {:#x} TFD {:#x} SERR {:#x}", self.name(), is, tfd, serr);
                return Err("AHCI command failed");
            }
            if c.pr(p, P_CI) & 1 == 0 { return Ok(()); }
            if crate::time::tsc_passed(end) {
                self.recover();
                return Err("AHCI command timed out");
            }
            if block {
                COMPLETION_WQ.wait_event_timeout(|| c.pr(p, P_CI) & 1 == 0 || c.pr(p, P_TFD) & TFD_ERR != 0, 10_000_000);
            } else if sleep {
                // sti; hlt: an interrupt between the check and the hlt still wakes us.
                x86_64::instructions::interrupts::disable();
                if c.pr(p, P_CI) & 1 != 0 { x86_64::instructions::interrupts::enable_and_hlt(); }
                else { x86_64::instructions::interrupts::enable(); }
            } else {
                crate::sync::cpu_relax();
            }
        }
    }

    /// After an error: restart the port's command engine (AHCI 6.2.2.1).
    fn recover(&self) {
        let c = &*self.ctrl;
        let p = self.port;
        let _ = stop_port(c, p);
        c.pw(p, P_SERR, !0);
        c.pw(p, P_IS, !0);
        c.pw(p, P_CMD, c.pr(p, P_CMD) | CMD_FRE);
        c.pw(p, P_CMD, c.pr(p, P_CMD) | CMD_ST);
    }

    fn rw(&self, mut lba: u64, buf: *mut u8, len: usize, write: bool) -> Result<(), &'static str> {
        let mut done = 0;
        while done < len {
            let bytes = (len - done).min(CHUNK_SECTORS * SECTOR);
            let (cmd, dir) = if write { (ATA_WRITE_DMA_EXT, Direction::ToDevice) } else { (ATA_READ_DMA_EXT, Direction::FromDevice) };
            self.command(cmd, lba, (bytes / SECTOR) as u16, unsafe { buf.add(done) }, bytes, dir)?;
            lba += (bytes / SECTOR) as u64;
            done += bytes;
        }
        Ok(())
    }

    pub fn port(&self) -> u8 { self.port }
    pub fn controller(&self) -> &Controller { &self.ctrl }
}

impl BlockDriver for AhciDisk {
    fn name(&self) -> String { alloc::format!("ahci{}p{}", self.ctrl.index, self.port) }
    fn sectors(&self) -> u64 { self.sectors }
    fn model(&self) -> String { self.model.clone() }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        if buf.len() % SECTOR != 0 { return Err("length is not a multiple of 512"); }
        self.rw(lba, buf.as_mut_ptr(), buf.len(), false)
    }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        // Second line of defence: block.rs refuses writes to read-only disks first.
        if data.len() % SECTOR != 0 { return Err("length is not a multiple of 512"); }
        if self.read_only && !self.windows.allows(lba, (data.len() / SECTOR) as u64) { return Err("device is read-only"); }
        self.rw(lba, data.as_ptr() as *mut u8, data.len(), true)
    }
    fn set_write_windows(&self, w: &[(u64, u64)]) { self.windows.set(w) }
    fn flush(&self) -> Result<(), &'static str> {
        if self.read_only && !self.windows.any() { return Ok(()); }
        FLUSHES.fetch_add(1, Ordering::Relaxed);
        self.command(ATA_FLUSH_EXT, 0, 0, core::ptr::null_mut(), 0, Direction::ToDevice)
    }
}
