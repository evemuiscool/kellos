//! Intel 82540EM (e1000) driver: QEMU's `-device e1000`.
//!
//! The card DMAs packets to/from rings of 16-byte descriptors in RAM. We own the
//! descriptors between the head (card) and tail (us) pointers. Receive raises an
//! interrupt; the handler only acknowledges it and flags that packets are waiting.
use crate::memory;
use crate::pci;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::structures::paging::{FrameAllocator, Mapper, Page, PageTableFlags as F, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

const CTRL: u64 = 0x0000;
const STATUS: u64 = 0x0008;
const EERD: u64 = 0x0014;
const ICR: u64 = 0x00C0;
const IMS: u64 = 0x00D0;
const IMC: u64 = 0x00D8;
const RCTL: u64 = 0x0100;
const TCTL: u64 = 0x0400;
const TIPG: u64 = 0x0410;
const RDBAL: u64 = 0x2800;
const RDBAH: u64 = 0x2804;
const RDLEN: u64 = 0x2808;
const RDH: u64 = 0x2810;
const RDT: u64 = 0x2818;
const TDBAL: u64 = 0x3800;
const TDBAH: u64 = 0x3804;
const TDLEN: u64 = 0x3808;
const TDH: u64 = 0x3810;
const TDT: u64 = 0x3818;
const MTA: u64 = 0x5200;
const RAL0: u64 = 0x5400;
const RAH0: u64 = 0x5404;

const RING: usize = 32;
const BUF: usize = 2048;
/// Where the card's registers are mapped (shares the heap's PML4 slot, so every
/// process address space sees it too).
const MMIO_VIRT: u64 = 0x4444_8000_0000;
const MMIO_SIZE: u64 = 128 * 1024;

static MMIO: AtomicU64 = AtomicU64::new(0);
/// Address of the status byte of the next receive descriptor, so the scheduler can
/// check for incoming packets without taking any lock.
static RX_STATUS: AtomicU64 = AtomicU64::new(0);

pub fn rx_pending() -> bool {
    let a = RX_STATUS.load(Ordering::Relaxed);
    a != 0 && unsafe { read_volatile(a as *const u8) } & 1 != 0
}

pub struct E1000 {
    mmio: u64,
    rx_ring: u64,
    tx_ring: u64,
    rx_bufs: Vec<u64>, // virtual addresses
    tx_bufs: Vec<u64>,
    rx_next: usize,
    tx_next: usize,
    pub mac: [u8; 6],
    pub irq: u8,
}

fn reg(mmio: u64, r: u64) -> *mut u32 { (mmio + r) as *mut u32 }

/// Called from the IRQ handler: reading ICR acknowledges the interrupt.
pub fn ack_irq() -> u32 {
    let m = MMIO.load(Ordering::Relaxed);
    if m == 0 { 0 } else { unsafe { read_volatile(reg(m, ICR)) } }
}

impl E1000 {
    fn r(&self, r: u64) -> u32 { unsafe { read_volatile(reg(self.mmio, r)) } }
    fn w(&self, r: u64, v: u32) { unsafe { write_volatile(reg(self.mmio, r), v) } }

    fn eeprom(&self, addr: u8) -> u16 {
        self.w(EERD, 1 | (addr as u32) << 8);
        for _ in 0..1_000_000 {
            let v = self.r(EERD);
            if v & (1 << 4) != 0 { return (v >> 16) as u16; }
        }
        0
    }

    pub fn init() -> Result<E1000, &'static str> {
        let dev = pci::find(0x8086, 0x100E).ok_or("no e1000 NIC on the PCI bus")?;
        dev.enable_bus_master();
        let bar0 = dev.bar(0);
        if bar0 & 1 != 0 { return Err("e1000 BAR0 is I/O, expected MMIO"); }
        let phys = (bar0 & !0xF) as u64;

        // Map the registers uncached, and allocate DMA memory for rings and buffers.
        let (rx_ring_p, tx_ring_p, rx_bufs, tx_bufs) = memory::with(|m| -> Result<_, &'static str> {
            let mut mapper = unsafe { memory::mapper_for(m.kernel_l4, m.phys_offset) };
            for off in (0..MMIO_SIZE).step_by(4096) {
                let page = Page::<Size4KiB>::containing_address(VirtAddr::new(MMIO_VIRT + off));
                let frame = PhysFrame::containing_address(PhysAddr::new(phys + off));
                let flags = F::PRESENT | F::WRITABLE | F::NO_CACHE | F::WRITE_THROUGH | F::NO_EXECUTE;
                unsafe { mapper.map_to(page, frame, flags, &mut m.frames).map_err(|_| "map MMIO")?.flush() };
            }
            let rx_ring = m.alloc_zeroed_frame().ok_or("OOM")?;
            let tx_ring = m.alloc_zeroed_frame().ok_or("OOM")?;
            let mut bufs = |n: usize| -> Result<Vec<(u64, u64)>, &'static str> {
                let mut v = Vec::new();
                for _ in 0..n / 2 {
                    let f = m.frames.allocate_frame().ok_or("OOM")?;
                    let p = f.start_address().as_u64();
                    v.push((p, m.phys_to_virt(PhysAddr::new(p)).as_u64()));
                    v.push((p + BUF as u64, m.phys_to_virt(PhysAddr::new(p + BUF as u64)).as_u64()));
                }
                Ok(v)
            };
            let rx = bufs(RING)?;
            let tx = bufs(RING)?;
            Ok((rx_ring.start_address().as_u64(), tx_ring.start_address().as_u64(), rx, tx))
        })?;
        let virt = |p: u64| memory::with(|m| m.phys_to_virt(PhysAddr::new(p)).as_u64());

        let mut nic = E1000 {
            mmio: MMIO_VIRT, rx_ring: virt(rx_ring_p), tx_ring: virt(tx_ring_p),
            rx_bufs: rx_bufs.iter().map(|b| b.1).collect(), tx_bufs: tx_bufs.iter().map(|b| b.1).collect(),
            rx_next: 0, tx_next: 0, mac: [0; 6], irq: dev.irq_line(),
        };

        // Reset, then bring the link up.
        nic.w(IMC, 0xFFFF_FFFF);
        nic.w(CTRL, nic.r(CTRL) | 1 << 26);
        for _ in 0..1_000_000 { if nic.r(CTRL) & (1 << 26) == 0 { break; } }
        nic.w(IMC, 0xFFFF_FFFF);
        let ctrl = nic.r(CTRL);
        nic.w(CTRL, (ctrl | 1 << 6 | 1 << 5) & !(1 << 3 | 1 << 31 | 1 << 7)); // SLU|ASDE, clear LRST/PHY_RST/ILOS

        for i in 0..3u8 {
            let w = nic.eeprom(i);
            nic.mac[2 * i as usize] = w as u8;
            nic.mac[2 * i as usize + 1] = (w >> 8) as u8;
        }
        let m = nic.mac;
        nic.w(RAL0, u32::from_le_bytes([m[0], m[1], m[2], m[3]]));
        nic.w(RAH0, u16::from_le_bytes([m[4], m[5]]) as u32 | 1 << 31); // Address Valid
        for i in 0..128 { nic.w(MTA + 4 * i, 0); }

        // Receive ring: every descriptor points at a buffer and belongs to the card.
        for (i, (p, _)) in rx_bufs.iter().enumerate() {
            let d = nic.rx_ring + 16 * i as u64;
            unsafe {
                write_volatile(d as *mut u64, *p);
                write_volatile((d + 12) as *mut u8, 0);
            }
        }
        nic.w(RDBAL, rx_ring_p as u32);
        nic.w(RDBAH, (rx_ring_p >> 32) as u32);
        nic.w(RDLEN, (RING * 16) as u32);
        nic.w(RDH, 0);
        nic.w(RDT, (RING - 1) as u32);
        nic.w(RCTL, 1 << 1 | 1 << 15 | 1 << 26); // EN | BAM (broadcast) | SECRC (strip CRC); 2 KiB buffers

        // Transmit ring: descriptors start "done" so they're free to use.
        for (i, (p, _)) in tx_bufs.iter().enumerate() {
            let d = nic.tx_ring + 16 * i as u64;
            unsafe {
                write_volatile(d as *mut u64, *p);
                write_volatile((d + 12) as *mut u8, 1); // DD
            }
        }
        nic.w(TDBAL, tx_ring_p as u32);
        nic.w(TDBAH, (tx_ring_p >> 32) as u32);
        nic.w(TDLEN, (RING * 16) as u32);
        nic.w(TDH, 0);
        nic.w(TDT, 0);
        nic.w(TCTL, 1 << 1 | 1 << 3 | 0x0F << 4 | 0x40 << 12); // EN | PSP | CT | COLD
        nic.w(TIPG, 0x0060_200A);

        MMIO.store(nic.mmio, Ordering::Relaxed);
        RX_STATUS.store(nic.rx_ring + 12, Ordering::Relaxed);
        nic.w(IMS, 1 << 7 | 1 << 4 | 1 << 6 | 1 << 2); // RXT0 | RXDMT0 | RXO | LSC
        let _ = nic.r(ICR);
        Ok(nic)
    }

    pub fn link_up(&self) -> bool { self.r(STATUS) & 2 != 0 }

    /// Next received frame, if any.
    pub fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            let d = self.rx_ring + 16 * self.rx_next as u64;
            let status = unsafe { read_volatile((d + 12) as *const u8) };
            if status & 1 == 0 { return None; } // DD: descriptor done
            let len = unsafe { read_volatile((d + 8) as *const u16) } as usize;
            let errors = unsafe { read_volatile((d + 13) as *const u8) };
            let eop = status & 2 != 0;
            let frame = if errors == 0 && eop && len <= BUF {
                let mut v = alloc::vec![0u8; len];
                unsafe { core::ptr::copy_nonoverlapping(self.rx_bufs[self.rx_next] as *const u8, v.as_mut_ptr(), len) };
                Some(v)
            } else {
                None // drop errored or multi-descriptor (jumbo) frames
            };
            unsafe { write_volatile((d + 12) as *mut u8, 0) };
            let done = self.rx_next;
            self.rx_next = (self.rx_next + 1) % RING;
            RX_STATUS.store(self.rx_ring + 16 * self.rx_next as u64 + 12, Ordering::Relaxed);
            core::sync::atomic::fence(Ordering::SeqCst);
            self.w(RDT, done as u32); // hand the descriptor back to the card
            if frame.is_some() { return frame; }
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> bool {
        if frame.len() > BUF { return false; }
        let d = self.tx_ring + 16 * self.tx_next as u64;
        for _ in 0..1_000_000 {
            if unsafe { read_volatile((d + 12) as *const u8) } & 1 != 0 { break; }
        }
        if unsafe { read_volatile((d + 12) as *const u8) } & 1 == 0 { return false; } // ring full
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), self.tx_bufs[self.tx_next] as *mut u8, frame.len());
            write_volatile((d + 8) as *mut u16, frame.len() as u16);
            write_volatile((d + 10) as *mut u8, 0); // CSO
            write_volatile((d + 11) as *mut u8, 1 | 2 | 8); // EOP | IFCS | RS
            write_volatile((d + 12) as *mut u8, 0);
        }
        self.tx_next = (self.tx_next + 1) % RING;
        core::sync::atomic::fence(Ordering::SeqCst);
        self.w(TDT, self.tx_next as u32);
        true
    }
}
