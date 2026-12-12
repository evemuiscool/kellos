//! Intel 82540EM (e1000) driver: QEMU's `-device e1000`.
//!
//! The card DMAs packets to/from rings of 16-byte descriptors in RAM. We own the
//! descriptors between the head (card) and tail (us) pointers. Receive raises an
//! interrupt; the handler only acknowledges it and flags that packets are waiting.
use crate::dma::{dma_alloc_coherent, DmaDevice};
use crate::pci;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};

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
const MMIO_SIZE: u64 = 128 * 1024;

/// INTx lines with our handler installed.
static LINES: crate::sync::SpinLockNoIrq<Vec<u8>> = crate::sync::SpinLockNoIrq::new(Vec::new());

/// Register windows of every card we drive (the interrupt handler acks them all: they
/// may share a line).
static MMIO: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const RCTL_UPE: u32 = 1 << 3;
const RCTL_MPE: u32 = 1 << 4;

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
    let mut any = 0;
    for slot in MMIO.iter() {
        let m = slot.load(Ordering::Relaxed);
        if m != 0 { any |= unsafe { read_volatile(reg(m, ICR)) }; }
    }
    any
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

    pub fn init(dev: pci::Device) -> Result<E1000, &'static str> {
        dev.enable_bus_master();
        let bar0 = dev.bar(0);
        if bar0 & 1 != 0 { return Err("e1000 BAR0 is I/O, expected MMIO"); }
        let phys = (bar0 & !0xF) as u64;

        // Map the registers uncached, and allocate DMA memory for rings and buffers.
        let mmio = crate::vmm::ioremap(phys, MMIO_SIZE, crate::pat::CacheType::Uncached)?;
        // Descriptor rings and packet buffers: DMA-coherent memory (the 82540EM takes
        // 64-bit descriptor and buffer addresses, so no DMA32 restriction).
        let dma = DmaDevice::new("e1000", Some(dev));
        let ring = || dma_alloc_coherent(&dma, RING * 16, false).map_err(|_| "e1000: no DMA memory");
        let (rx_ring_v, rx_ring_p) = ring()?;
        let (tx_ring_v, tx_ring_p) = ring()?;
        let bufs = || -> Result<Vec<(u64, u64)>, &'static str> {
            let (v, b) = dma_alloc_coherent(&dma, RING * BUF, false).map_err(|_| "e1000: no DMA memory")?;
            Ok((0..RING as u64).map(|i| (b + i * BUF as u64, v + i * BUF as u64)).collect())
        };
        let rx_bufs = bufs()?;
        let tx_bufs = bufs()?;

        let mut nic = E1000 {
            mmio, rx_ring: rx_ring_v, tx_ring: tx_ring_v,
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
        nic.w(RCTL, 1 << 1 | RCTL_MPE | 1 << 15 | 1 << 26); // EN | MPE (all multicast: IPv6 ND) | BAM | SECRC; 2 KiB buffers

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

        let first = MMIO.iter().all(|m| m.load(Ordering::Relaxed) == 0);
        let lines_before: Vec<u8> = LINES.lock().clone();
        if let Some(slot) = MMIO.iter().find(|m| m.load(Ordering::Relaxed) == 0) { slot.store(nic.mmio, Ordering::Relaxed); }
        let _ = first;
        nic.w(IMS, 1 << 7 | 1 << 4 | 1 << 6 | 1 << 2); // RXT0 | RXDMT0 | RXO | LSC
        let _ = nic.r(ICR);
        // Reading ICR acknowledges the card (deasserting its level-triggered line).
        // Packets are processed by the stack's `poll`; the interrupt's job is to wake
        // the CPU from `hlt` so a process blocked on a socket gets scheduled promptly.
        fn nic_irq() -> u8 { ack_irq(); crate::net::irq_wake(); crate::interrupts::IRQ_NONE }
        if nic.irq != 0 && nic.irq != 0xFF && !lines_before.contains(&nic.irq) {
            LINES.lock().push(nic.irq);
            use crate::interrupts::{request_irq, IrqSource};
            if let Err(e) = request_irq(IrqSource::PciIntx(nic.irq), nic_irq) { crate::serial_println!("[e1000] irq {}: {}", nic.irq, e); }
        }
        Ok(nic)
    }
}

impl crate::net::NetDevice for E1000 {
    fn name(&self) -> alloc::string::String { "e1000".into() }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn irq_desc(&self) -> alloc::string::String { alloc::format!("INTx line {}", self.irq) }
    fn link_up(&self) -> bool { self.r(STATUS) & 2 != 0 }
    fn set_promisc(&mut self, on: bool) {
        let r = self.r(RCTL);
        self.w(RCTL, if on { r | RCTL_UPE } else { r & !RCTL_UPE });
    }

    /// Next received frame, if any.
    fn recv(&mut self) -> Option<Vec<u8>> {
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
            core::sync::atomic::fence(Ordering::SeqCst);
            self.w(RDT, done as u32); // hand the descriptor back to the card
            if frame.is_some() { return frame; }
        }
    }

    fn send(&mut self, frame: &[u8]) -> bool {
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
