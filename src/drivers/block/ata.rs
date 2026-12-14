//! ATA (IDE) disk driver with polling, LBA28 addressing: bus-master DMA through the
//! PIIX IDE function when there is one, PIO otherwise (and as the fallback whenever a
//! DMA transfer can't be set up or fails).
//!
//! QEMU's first IDE bus has the boot image as master; we use the slave (`index=1`).
//! Interrupts are disabled on the drive (nIEN) since we poll.
//!
//! Bus-master DMA (SFF-8038i): the controller walks a Physical Region Descriptor Table
//! (PRDT) of (32-bit address, byte count, end-of-table) entries. Buffers are described
//! with the DMA API's scatter-gather builder, which gives exactly the PRD rules: 32-bit
//! addresses, at most 64 KiB per entry, no entry crossing a 64 KiB boundary.
use crate::dma::{self, Direction, DmaDevice};
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::port::Port;

const BSY: u8 = 0x80;
const DF: u8 = 0x20;
const DRQ: u8 = 0x08;
const ERR: u8 = 0x01;

pub struct Ata {
    io: u16,
    ctrl: u16,
    slave: bool,
    pub sectors: u32,
    pub model: [u8; 40],
    dma: Option<BusMaster>,
    /// On bare metal: the sectors that may still be written (block.rs).
    windows: crate::block::DriverWindows,
}

/// The channel's bus-master registers and its PRDT.
struct BusMaster {
    base: u16,
    dev: DmaDevice,
    prdt_virt: u64,
    prdt_bus: u64,
}

/// PRDT entries that fit in its 4 KiB page (the table must not cross 64 KiB).
const PRD_MAX: usize = 512;
const BM_CMD_START: u8 = 0x01;
const BM_CMD_TO_MEMORY: u8 = 0x08;
const BM_ST_ACTIVE: u8 = 0x01;
const BM_ST_ERROR: u8 = 0x02;
const BM_ST_IRQ: u8 = 0x04;

/// Sectors moved by DMA / by PIO (for tests and /proc-style curiosity).
pub static DMA_SECTORS: AtomicU64 = AtomicU64::new(0);
pub static PIO_SECTORS: AtomicU64 = AtomicU64::new(0);

fn inb(p: u16) -> u8 { unsafe { Port::<u8>::new(p).read() } }
fn outb(p: u16, v: u8) { unsafe { Port::<u8>::new(p).write(v) } }
fn outl(p: u16, v: u32) { unsafe { Port::<u32>::new(p).write(v) } }

impl Ata {
    /// Primary bus slave: the second IDE disk QEMU gets with `-drive ...,if=ide,index=1`.
    pub fn primary_slave() -> Option<Ata> { Ata::probe(0x1F0, 0x3F6, true) }

    fn status(&self) -> u8 { inb(self.io + 7) }

    /// ~400 ns delay: reading alternate status 4 times.
    fn delay(&self) { for _ in 0..4 { inb(self.ctrl); } }

    fn select(&self, lba: u32) {
        outb(self.io + 6, 0xE0 | (self.slave as u8) << 4 | ((lba >> 24) & 0x0F) as u8);
        self.delay();
    }

    fn wait_not_busy(&self) -> Result<u8, &'static str> {
        for _ in 0..10_000_000 {
            let s = self.status();
            if s & BSY == 0 { return Ok(s); }
        }
        Err("ATA timeout")
    }

    fn wait_drq(&self) -> Result<(), &'static str> {
        let s = self.wait_not_busy()?;
        if s & (ERR | DF) != 0 { return Err("ATA device error"); }
        if s & DRQ == 0 {
            for _ in 0..1_000_000 {
                let s = self.status();
                if s & (ERR | DF) != 0 { return Err("ATA device error"); }
                if s & DRQ != 0 { return Ok(()); }
            }
            return Err("ATA DRQ timeout");
        }
        Ok(())
    }

    fn probe(io: u16, ctrl: u16, slave: bool) -> Option<Ata> {
        let mut d = Ata { io, ctrl, slave, sectors: 0, model: [b' '; 40], dma: None, windows: crate::block::DriverWindows::new() };
        if d.status() == 0xFF { return None; } // floating bus: no controller
        outb(ctrl, 0x02); // nIEN: no interrupts
        d.select(0);
        for r in 2..6 { outb(io + r, 0); }
        outb(io + 7, 0xEC); // IDENTIFY
        if d.status() == 0 { return None; } // no drive
        d.wait_not_busy().ok()?;
        if inb(io + 4) != 0 || inb(io + 5) != 0 { return None; } // ATAPI/SATA, not ATA
        d.wait_drq().ok()?;
        let mut id = [0u16; 256];
        let mut data = Port::<u16>::new(io);
        for w in id.iter_mut() { *w = unsafe { data.read() }; }
        d.sectors = id[60] as u32 | (id[61] as u32) << 16;
        for i in 0..20 {
            d.model[2 * i] = (id[27 + i] >> 8) as u8;
            d.model[2 * i + 1] = id[27 + i] as u8;
        }
        if d.sectors == 0 { return None; }
        // Word 49 bit 8: DMA supported.
        if id[49] & (1 << 8) != 0 { d.dma = BusMaster::find(io); }
        Some(d)
    }

    /// Is bus-master DMA in use?
    pub fn dma_enabled(&self) -> bool { self.dma.is_some() }
    /// Stop using DMA (tests: exercise the PIO path).
    pub fn disable_dma(&mut self) { self.dma = None; }

    /// One DMA command of up to 256 sectors: READ DMA (0xC8) or WRITE DMA (0xCA).
    fn dma_transfer(&self, lba: u32, buf: *mut u8, len: usize, read: bool) -> Result<(), &'static str> {
        let bm = self.dma.as_ref().ok_or("no DMA")?;
        let n = len / 512;
        if n == 0 || n > 256 { return Err("bad DMA length"); }
        let dir = if read { Direction::FromDevice } else { Direction::ToDevice };
        // read() syscalls hand ext2 the user's buffer directly: map it through the
        // current process's page tables.
        let user = (crate::process::USER_START..crate::process::USER_END).contains(&(buf as u64));
        let sg = if user {
            let l4 = x86_64::registers::control::Cr3::read().0;
            dma::dma_map_user_sg(&bm.dev, l4, buf as u64, len, dir)
        } else {
            dma::dma_map_sg(&bm.dev, buf as u64, len, dir)
        }.map_err(|e| if e == dma::DmaError::Misaligned { "misaligned buffer" } else { "buffer not DMA-able" })?;
        if sg.entries.len() > PRD_MAX { return Err("too many DMA segments"); }
        for (i, e) in sg.entries.iter().enumerate() {
            let last = i + 1 == sg.entries.len();
            let prd = (bm.prdt_virt + 8 * i as u64) as *mut u32;
            unsafe {
                prd.write_volatile(e.bus as u32);
                prd.add(1).write_volatile((e.len & 0xFFFF) | if last { 1 << 31 } else { 0 }); // 0 = 64 KiB
            }
        }
        dma::sync_for_device(&bm.dev, Direction::ToDevice); // the PRDT itself
        outb(bm.base, 0); // stopped
        outl(bm.base + 4, bm.prdt_bus as u32);
        outb(bm.base + 2, inb(bm.base + 2) | BM_ST_ERROR | BM_ST_IRQ); // write-1-to-clear
        outb(bm.base, if read { BM_CMD_TO_MEMORY } else { 0 });
        self.command(lba, n as u8, if read { 0xC8 } else { 0xCA })?;
        outb(bm.base, if read { BM_CMD_TO_MEMORY } else { 0 } | BM_CMD_START);
        let mut st = 0;
        let mut done = false;
        for _ in 0..50_000_000 {
            st = inb(bm.base + 2);
            if st & BM_ST_ACTIVE == 0 || st & BM_ST_ERROR != 0 { done = true; break; }
        }
        outb(bm.base, 0); // stop the engine whatever happened
        let ata = self.wait_not_busy();
        dma::dma_unmap_sg(&bm.dev, &sg, dir);
        if !done { return Err("ATA DMA timeout"); }
        if st & BM_ST_ERROR != 0 { return Err("ATA DMA bus error"); }
        if ata? & (ERR | DF) != 0 { return Err("ATA device error (DMA)"); }
        DMA_SECTORS.fetch_add(n as u64, Ordering::Relaxed);
        Ok(())
    }

    fn command(&self, lba: u32, count: u8, cmd: u8) -> Result<(), &'static str> {
        if lba as u64 + count.max(1) as u64 > self.sectors as u64 { return Err("ATA access past end of disk"); }
        self.wait_not_busy()?;
        self.select(lba);
        outb(self.io + 2, count);
        outb(self.io + 3, lba as u8);
        outb(self.io + 4, (lba >> 8) as u8);
        outb(self.io + 5, (lba >> 16) as u8);
        outb(self.io + 7, cmd);
        Ok(())
    }

    /// Read `buf.len() / 512` sectors starting at `lba`.
    pub fn read(&self, mut lba: u32, buf: &mut [u8]) -> Result<(), &'static str> {
        assert!(buf.len() % 512 == 0);
        for chunk in buf.chunks_mut(512 * 128) {
            let n = chunk.len() / 512;
            if self.dma.is_some() {
                match self.dma_transfer(lba, chunk.as_mut_ptr(), chunk.len(), true) {
                    Ok(()) => { lba += n as u32; continue; }
                    Err(e) => dma_failed(e),
                }
            }
            PIO_SECTORS.fetch_add(n as u64, Ordering::Relaxed);
            self.command(lba, n as u8, 0x20)?; // READ SECTORS
            for sector in chunk.chunks_mut(512) {
                self.wait_drq()?;
                // 256 words in one `rep insw` (much faster than a loop of `in`s, and
                // QEMU batches string I/O).
                unsafe {
                    core::arch::asm!("rep insw", in("dx") self.io, inout("rdi") sector.as_mut_ptr() => _,
                        inout("rcx") 256usize => _, options(nostack, preserves_flags));
                }
            }
            lba += n as u32;
        }
        Ok(())
    }

    /// Write `data.len() / 512` sectors starting at `lba` (into the drive cache: see `flush`).
    pub fn write(&self, mut lba: u32, data: &[u8]) -> Result<(), &'static str> {
        assert!(data.len() % 512 == 0);
        let mut port = Port::<u16>::new(self.io);
        for chunk in data.chunks(512 * 128) {
            let n = chunk.len() / 512;
            if self.dma.is_some() {
                match self.dma_transfer(lba, chunk.as_ptr() as *mut u8, chunk.len(), false) {
                    Ok(()) => { lba += n as u32; continue; }
                    Err(e) => dma_failed(e),
                }
            }
            PIO_SECTORS.fetch_add(n as u64, Ordering::Relaxed);
            self.command(lba, n as u8, 0x30)?; // WRITE SECTORS
            for sector in chunk.chunks(512) {
                self.wait_drq()?;
                for w in sector.chunks(2) {
                    unsafe { port.write(w[0] as u16 | (w[1] as u16) << 8) };
                }
            }
            lba += n as u32;
        }
        self.wait_not_busy()?;
        Ok(())
    }

    /// FLUSH CACHE: the drive's write cache to the media.
    pub fn flush(&self) -> Result<(), &'static str> {
        self.command(0, 0, 0xE7)?;
        let s = self.wait_not_busy()?;
        if s & (ERR | DF) != 0 { return Err("ATA flush failed"); }
        Ok(())
    }
}

impl crate::block::BlockDriver for Ata {
    fn name(&self) -> alloc::string::String {
        alloc::format!("ata{}{}", if self.io == 0x1F0 { 0 } else { 1 }, if self.slave { "s" } else { "m" })
    }
    fn sectors(&self) -> u64 { self.sectors as u64 }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        Ata::read(self, u32::try_from(lba).map_err(|_| "LBA beyond LBA28")?, buf)
    }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        // block.rs already refuses writes to physical disks on bare metal; re-check.
        if !crate::block::real_disk_writes_allowed() && !self.windows.allows(lba, (data.len() / 512) as u64) { return Err("device is read-only"); }
        Ata::write(self, u32::try_from(lba).map_err(|_| "LBA beyond LBA28")?, data)
    }
    fn set_write_windows(&self, w: &[(u64, u64)]) { self.windows.set(w) }
    fn flush(&self) -> Result<(), &'static str> {
        if !crate::block::real_disk_writes_allowed() && !self.windows.any() { return Ok(()); }
        Ata::flush(self)
    }
    fn model(&self) -> alloc::string::String { alloc::string::String::from_utf8_lossy(&self.model).trim().into() }
}

fn dma_failed(why: &str) {
    if why == "misaligned buffer" { return; } // expected for odd user buffers
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 4 { crate::serial_println!("[ata] DMA failed ({}), using PIO", why); }
}

impl BusMaster {
    /// The PIIX IDE function's bus-master block for the channel at `io`.
    fn find(io: u16) -> Option<BusMaster> {
        let pdev = crate::pci::scan().into_iter().find(|d| d.read(0x08) >> 16 == 0x0101 && d.read(0x08) >> 8 & 0x80 != 0)?;
        let bar4 = pdev.bar(4);
        if bar4 & 1 == 0 || bar4 & !3 == 0 { return None; }
        let base = (bar4 & 0xFFFC) as u16 + if io == 0x1F0 { 0 } else { 8 };
        pdev.enable_bus_master();
        // PRD rules: 32-bit addresses, <= 64 KiB per entry, no 64 KiB crossing, and
        // even addresses/counts (bit 0 is ignored; QEMU drops it too). Like Linux's
        // libata, insist on 4-byte alignment; anything else goes through PIO.
        let dev = DmaDevice::new("ata", Some(pdev)).with_mask_bits(32).with_max_segment(0x10000)
            .with_boundary(0x10000).with_alignment(4);
        let (prdt_virt, prdt_bus) = dma::dma_alloc_coherent(&dev, 4096, true).ok()?;
        crate::serial_println!("[ata] bus-master DMA via {:04x}:{:04x} at port {:#x}", pdev.vendor, pdev.device, base);
        Some(BusMaster { base, dev, prdt_virt, prdt_bus })
    }
}
