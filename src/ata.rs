//! ATA (IDE) disk driver, PIO mode with polling, LBA28 addressing.
//!
//! QEMU's first IDE bus has the boot image as master; we use the slave (`index=1`).
//! Interrupts are disabled on the drive (nIEN) since we poll.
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
}

fn inb(p: u16) -> u8 { unsafe { Port::<u8>::new(p).read() } }
fn outb(p: u16, v: u8) { unsafe { Port::<u8>::new(p).write(v) } }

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
        let mut d = Ata { io, ctrl, slave, sectors: 0, model: [b' '; 40] };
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
        Some(d)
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

    /// Write `data.len() / 512` sectors starting at `lba`, then flush the drive cache.
    pub fn write(&self, mut lba: u32, data: &[u8]) -> Result<(), &'static str> {
        assert!(data.len() % 512 == 0);
        let mut port = Port::<u16>::new(self.io);
        for chunk in data.chunks(512 * 128) {
            let n = chunk.len() / 512;
            self.command(lba, n as u8, 0x30)?; // WRITE SECTORS
            for sector in chunk.chunks(512) {
                self.wait_drq()?;
                for w in sector.chunks(2) {
                    unsafe { port.write(w[0] as u16 | (w[1] as u16) << 8) };
                }
            }
            lba += n as u32;
        }
        outb(self.io + 7, 0xE7); // FLUSH CACHE
        self.wait_not_busy()?;
        Ok(())
    }
}
