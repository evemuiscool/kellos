//! Intel igb-family gigabit NICs: the 82576 (QEMU's `-device igb`, 8086:10c9), I350,
//! I210 and I211 (the onboard NIC of the target board, 8086:1539).
//!
//! Register offsets and bring-up follow the 82576 / I211 datasheets and Linux's igb
//! driver (queue 0 registers at their legacy 0x2800/0x3800 aliases, which every family
//! member decodes):
//!
//! 1. Mask interrupts, stop RX/TX, global reset (CTRL.RST), wait for the NVM auto-read
//!    (EEC.AUTO_RD), tell firmware a driver is loaded (CTRL_EXT.DRV_LOAD).
//! 2. MAC address: RAL0/RAH0 as loaded from the NVM by the reset; if not valid, read
//!    NVM words 0..2 ourselves: EERD on the 82576/I350/I210, the iNVM (OTP) records on
//!    the I211, which has no flash.
//! 3. Link: CTRL.SLU, speed/duplex from the PHY's autonegotiation; the internal PHY is
//!    powered up over MDIO (BMCR power-down bit cleared, autoneg restarted). Link state
//!    changes arrive as the "other cause" interrupt (ICR.LSC).
//! 4. Queue 0: advanced one-buffer receive descriptors (SRRCTL.DESCTYPE = 1, 2 KiB
//!    buffers) and advanced transmit data descriptors, rings and buffers from the DMA
//!    API; RXDCTL/TXDCTL enabled and polled until they report enabled.
//! 5. MSI-X: vector 0 for RX/TX queue 0 (IVAR0), vector 1 for other causes (IVAR_MISC),
//!    auto-cleared (EIAC); INTx if the device has no MSI-X.
use crate::net::NetDevice;
use crate::dma::{dma_alloc_coherent, DmaDevice};
use crate::pci::{self, Device};
use crate::serial_println;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const CTRL: u64 = 0x0000;
const STATUS: u64 = 0x0008;
const EEC: u64 = 0x0010;
const EERD: u64 = 0x0014;
const CTRL_EXT: u64 = 0x0018;
const MDIC: u64 = 0x0020;
const ICR: u64 = 0x00C0;
const IMS: u64 = 0x00D0;
const IMC: u64 = 0x00D8;
const RCTL: u64 = 0x0100;
const TCTL: u64 = 0x0400;
const MDICNFG: u64 = 0x0E04;
const GPIE: u64 = 0x1514;
const EIMS: u64 = 0x1524;
const EIMC: u64 = 0x1528;
const EIAC: u64 = 0x152C;
const EIAM: u64 = 0x1530;
const IVAR0: u64 = 0x1700;
const IVAR_MISC: u64 = 0x1740;
const RDBAL0: u64 = 0x2800;
const RDBAH0: u64 = 0x2804;
const RDLEN0: u64 = 0x2808;
const SRRCTL0: u64 = 0x280C;
const RDH0: u64 = 0x2810;
const RDT0: u64 = 0x2818;
const RXDCTL0: u64 = 0x2828;
const TDBAL0: u64 = 0x3800;
const TDBAH0: u64 = 0x3804;
const TDLEN0: u64 = 0x3808;
const TDH0: u64 = 0x3810;
const TDT0: u64 = 0x3818;
const TXDCTL0: u64 = 0x3828;
const MTA: u64 = 0x5200;
const RAL0: u64 = 0x5400;
const RAH0: u64 = 0x5404;
const INVM_DATA: u64 = 0x12120;

const CTRL_SLU: u32 = 1 << 6;
const CTRL_FRCSPD: u32 = 1 << 11;
const CTRL_FRCDPLX: u32 = 1 << 12;
const CTRL_RST: u32 = 1 << 26;
const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;
const EEC_AUTO_RD: u32 = 1 << 9;
const STATUS_LU: u32 = 1 << 1;
const ICR_LSC: u32 = 1 << 2;
const ICR_RXT0: u32 = 1 << 7;
const ICR_RXDMT0: u32 = 1 << 4;
const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_RTLC: u32 = 1 << 24;
const XDCTL_ENABLE: u32 = 1 << 25;
const GPIE_NSICR: u32 = 1 << 0;
const GPIE_MSIX_MODE: u32 = 1 << 4;
const GPIE_EIAME: u32 = 1 << 30;
const GPIE_PBA: u32 = 1 << 31;
const IVAR_VALID: u32 = 0x80;
const SRRCTL_DESCTYPE_ADV_ONEBUF: u32 = 1 << 25;
const SRRCTL_DROP_EN: u32 = 1 << 31;
// Advanced TX data descriptor
const TXD_DTYP_DATA: u32 = 0x3 << 20;
const TXD_DCMD_EOP: u32 = 1 << 24;
const TXD_DCMD_IFCS: u32 = 1 << 25;
const TXD_DCMD_RS: u32 = 1 << 27;
const TXD_DCMD_DEXT: u32 = 1 << 29;
const TXD_PAYLEN_SHIFT: u32 = 14;

const RING: usize = 64; // descriptors per ring (RDLEN must be a multiple of 128 bytes)
const BUF: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family { E82576, I350, I210, I211 }

/// PCI device IDs this driver takes (vendor 8086).
pub fn family(device: u16) -> Option<Family> {
    Some(match device {
        0x10C9 | 0x10E6 | 0x10E7 | 0x10E8 | 0x1526 | 0x150A | 0x1518 | 0x150D => Family::E82576,
        0x1521 | 0x1522 | 0x1523 | 0x1524 => Family::I350,
        0x1533 | 0x1536 | 0x1537 | 0x1538 | 0x157B | 0x157C | 0x15F6 => Family::I210,
        0x1539 => Family::I211,
        _ => return None,
    })
}

const MAX: usize = 4;
/// Register windows of the cards we drive, by slot (the interrupt handlers have no
/// context, so the "other cause" handler looks at every card).
static MMIO: [AtomicU64; MAX] = [const { AtomicU64::new(0) }; MAX];
/// Link state changed (set by the "other cause" interrupt, logged by `poll_link`).
static LINK_CHANGED: [AtomicBool; MAX] = [const { AtomicBool::new(false) }; MAX];
pub static IRQS: AtomicU64 = AtomicU64::new(0);
/// INTx lines with our handler installed.
static LINES: crate::sync::SpinLockNoIrq<Vec<u8>> = crate::sync::SpinLockNoIrq::new(Vec::new());
const RCTL_UPE: u32 = 1 << 3;
const RCTL_MPE: u32 = 1 << 4;

/// MSI-X vector 0: queue 0 received or sent something. EICR auto-clears (EIAC); the
/// stack polls the rings, the interrupt only wakes the CPU.
fn queue_irq() -> u8 { IRQS.fetch_add(1, Ordering::Relaxed); crate::net::irq_wake(); crate::interrupts::IRQ_NONE }

/// MSI-X vector 1 (other causes) or the INTx line: reading ICR acknowledges it.
fn other_irq() -> u8 {
    IRQS.fetch_add(1, Ordering::Relaxed);
    for (slot, m) in MMIO.iter().enumerate() {
        let m = m.load(Ordering::Relaxed);
        if m == 0 { continue; }
        let icr = unsafe { read_volatile((m + ICR) as *const u32) };
        if icr & ICR_LSC != 0 { LINK_CHANGED[slot].store(true, Ordering::Relaxed); }
    }
    crate::net::irq_wake();
    crate::interrupts::IRQ_NONE
}

pub struct Igb {
    pci: Device,
    family: Family,
    mmio: u64,
    rx_ring: u64,
    tx_ring: u64,
    rx_bufs: Vec<(u64, u64)>, // (bus, virt)
    tx_bufs: Vec<(u64, u64)>,
    rx_next: usize,
    tx_next: usize,
    mac: [u8; 6],
    pub mac_source: &'static str,
    irq: String,
    link: bool,
    slot: usize,
}

impl Igb {
    fn r(&self, r: u64) -> u32 { unsafe { read_volatile((self.mmio + r) as *const u32) } }
    fn w(&self, r: u64, v: u32) { unsafe { write_volatile((self.mmio + r) as *mut u32, v) } }
    fn flush(&self) { let _ = self.r(STATUS); }

    pub fn probe() -> Option<Device> { Self::probe_all().into_iter().next() }

    /// Every igb-family card on the bus.
    pub fn probe_all() -> Vec<Device> {
        pci::scan().into_iter().filter(|d| d.vendor == 0x8086 && family(d.device).is_some()).collect()
    }

    pub fn init(dev: Device) -> Result<Igb, &'static str> {
        let fam = family(dev.device).ok_or("not an igb device")?;
        let (phys, size) = match dev.bar_info(0).ok_or("no BAR0")? {
            pci::Bar::Memory { addr, size, .. } => (addr, size.max(0x20000)),
            _ => return Err("BAR0 is not MMIO"),
        };
        let mmio = crate::vmm::ioremap(phys, size, crate::pat::CacheType::Uncached)?;
        dev.enable_bus_master();
        let dma = DmaDevice::new("igb", Some(dev));
        let ring = || dma_alloc_coherent(&dma, RING * 16, false).map_err(|_| "igb: no DMA memory");
        let (rx_ring, rx_ring_bus) = ring()?;
        let (tx_ring, tx_ring_bus) = ring()?;
        let bufs = || -> Result<Vec<(u64, u64)>, &'static str> {
            let (v, b) = dma_alloc_coherent(&dma, RING * BUF, false).map_err(|_| "igb: no DMA memory")?;
            Ok((0..RING as u64).map(|i| (b + i * BUF as u64, v + i * BUF as u64)).collect())
        };
        let mut nic = Igb {
            pci: dev, family: fam, mmio, rx_ring, tx_ring, rx_bufs: bufs()?, tx_bufs: bufs()?,
            rx_next: 0, tx_next: 0, mac: [0; 6], mac_source: "", irq: String::new(), link: false,
            slot: MMIO.iter().position(|m| m.load(Ordering::Relaxed) == 0).ok_or("igb: too many cards")?,
        };

        // 1. Reset.
        nic.w(IMC, !0);
        nic.w(EIMC, !0);
        nic.w(RCTL, 0);
        nic.w(TCTL, TCTL_PSP);
        nic.flush();
        crate::time::delay_ms(10);
        nic.w(CTRL, nic.r(CTRL) | CTRL_RST);
        crate::time::delay_ms(2); // the reset itself takes ~1 us; registers read back after
        if !wait(|| nic.r(CTRL) & CTRL_RST == 0, 100) { return Err("igb: reset did not complete"); }
        if !wait(|| nic.r(EEC) & EEC_AUTO_RD != 0, 20) { serial_println!("[igb] NVM auto-read not done after reset (EEC {:#x})", nic.r(EEC)); }
        nic.w(IMC, !0);
        nic.w(EIMC, !0);
        let _ = nic.r(ICR);
        nic.w(CTRL_EXT, nic.r(CTRL_EXT) | CTRL_EXT_DRV_LOAD);

        // 2. MAC address.
        let (mac, src) = nic.read_mac().ok_or("igb: no valid MAC address in RAL/RAH or the NVM")?;
        nic.mac = mac;
        nic.mac_source = src;
        nic.w(RAL0, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
        nic.w(RAH0, u16::from_le_bytes([mac[4], mac[5]]) as u32 | 1 << 31); // Address Valid
        for i in 0..128 { nic.w(MTA + 4 * i, 0); }

        // 3. Link: let the PHY autonegotiate.
        nic.w(CTRL, (nic.r(CTRL) | CTRL_SLU) & !(CTRL_FRCSPD | CTRL_FRCDPLX));
        nic.phy_power_up();

        // 4. Receive queue 0.
        for (i, (bus, _)) in nic.rx_bufs.iter().enumerate() {
            let d = nic.rx_ring + 16 * i as u64;
            unsafe { write_volatile(d as *mut u64, *bus); write_volatile((d + 8) as *mut u64, 0); }
        }
        nic.w(RXDCTL0, 0);
        nic.w(RDBAL0, rx_ring_bus as u32);
        nic.w(RDBAH0, (rx_ring_bus >> 32) as u32);
        nic.w(RDLEN0, (RING * 16) as u32);
        nic.w(SRRCTL0, (BUF / 1024) as u32 | SRRCTL_DESCTYPE_ADV_ONEBUF | SRRCTL_DROP_EN);
        nic.w(RDH0, 0);
        nic.w(RDT0, 0);
        nic.w(RXDCTL0, XDCTL_ENABLE | 1 << 16); // WTHRESH 1: write back every descriptor
        if !wait(|| nic.r(RXDCTL0) & XDCTL_ENABLE != 0, 10) { return Err("igb: RX queue won't enable"); }
        nic.w(RDT0, (RING - 1) as u32);
        nic.w(RCTL, RCTL_EN | RCTL_MPE | RCTL_BAM | RCTL_SECRC); // all multicast (IPv6 ND), 2 KiB buffers (BSIZE 00), no long packets

        // Transmit queue 0: descriptors start "done" (DD) so they're free to use.
        for i in 0..RING {
            let d = nic.tx_ring + 16 * i as u64;
            unsafe { write_volatile(d as *mut u64, 0); write_volatile((d + 8) as *mut u32, 0); write_volatile((d + 12) as *mut u32, 1); }
        }
        nic.w(TXDCTL0, 0);
        nic.w(TDBAL0, tx_ring_bus as u32);
        nic.w(TDBAH0, (tx_ring_bus >> 32) as u32);
        nic.w(TDLEN0, (RING * 16) as u32);
        nic.w(TDH0, 0);
        nic.w(TDT0, 0);
        nic.w(TXDCTL0, XDCTL_ENABLE | 1 << 16);
        if !wait(|| nic.r(TXDCTL0) & XDCTL_ENABLE != 0, 10) { return Err("igb: TX queue won't enable"); }
        nic.w(TCTL, TCTL_EN | TCTL_PSP | TCTL_RTLC | 0x0F << 4);

        MMIO[nic.slot].store(mmio, Ordering::Relaxed);

        // 5. Interrupts.
        nic.irq = nic.setup_irqs();
        nic.link = nic.link_up();
        Ok(nic)
    }

    fn setup_irqs(&self) -> String {
        match crate::msi::enable_msix(&self.pci, 2, queue_irq) {
            Ok(x) if x.vectors.len() == 2 => {
                // Entry 1 is the other-cause vector: swap its handler.
                crate::interrupts::clear_handler(x.vectors[1], queue_irq);
                let _ = crate::interrupts::set_handler(x.vectors[1], other_irq);
                self.w(GPIE, GPIE_NSICR | GPIE_MSIX_MODE | GPIE_EIAME | GPIE_PBA);
                // Queue 0 RX (bits 7:0) and TX (15:8) -> MSI-X entry 0; other causes -> 1.
                self.w(IVAR0, (self.r(IVAR0) & !0xFFFF) | IVAR_VALID | (IVAR_VALID) << 8);
                self.w(IVAR_MISC, (1 | IVAR_VALID) << 8);
                self.w(EIAC, 0b11);
                self.w(EIAM, 0);
                self.w(EIMS, 0b11);
                self.w(IMS, ICR_LSC);
                let s = alloc::format!("MSI-X {:?}", x.vectors);
                core::mem::forget(x);
                s
            }
            r => {
                if let Ok(x) = r { x.disable(); }
                // INTx: legacy interrupt causes, acknowledged by reading ICR.
                let line = self.pci.irq_line();
                self.w(GPIE, 0);
                self.w(IMS, ICR_LSC | ICR_RXT0 | ICR_RXDMT0);
                use crate::interrupts::{request_irq, IrqSource};
                if LINES.lock().contains(&line) { return alloc::format!("INTx line {} (shared)", line); }
                LINES.lock().push(line);
                match request_irq(IrqSource::PciIntx(line), other_irq) {
                    Ok(v) => alloc::format!("INTx line {} (vector {:#x})", line, v),
                    Err(e) => alloc::format!("no interrupt ({}): polled", e),
                }
            }
        }
    }

    /// MAC address and where it came from.
    fn read_mac(&self) -> Option<([u8; 6], &'static str)> {
        let valid = |m: &[u8; 6]| *m != [0; 6] && *m != [0xFF; 6] && m[0] & 1 == 0;
        let (ral, rah) = (self.r(RAL0), self.r(RAH0));
        let m = { let a = ral.to_le_bytes(); let b = (rah as u16).to_le_bytes(); [a[0], a[1], a[2], a[3], b[0], b[1]] };
        if rah & 1 << 31 != 0 && valid(&m) { return Some((m, "RAL/RAH")); }
        let words: Option<[u16; 3]> = if self.family == Family::I211 {
            (|| Some([self.invm_word(0)?, self.invm_word(1)?, self.invm_word(2)?]))()
        } else {
            (|| Some([self.eerd(0)?, self.eerd(1)?, self.eerd(2)?]))()
        };
        let w = words?;
        let m = [w[0] as u8, (w[0] >> 8) as u8, w[1] as u8, (w[1] >> 8) as u8, w[2] as u8, (w[2] >> 8) as u8];
        valid(&m).then_some((m, if self.family == Family::I211 { "iNVM" } else { "EEPROM (EERD)" }))
    }

    /// EEPROM word via EERD (82575+ layout: START bit 0, DONE bit 1, address << 2).
    fn eerd(&self, addr: u16) -> Option<u16> {
        self.w(EERD, 1 | (addr as u32) << 2);
        let mut v = 0;
        wait(|| { v = self.r(EERD); v & 2 != 0 }, 10).then_some((v >> 16) as u16)
    }

    /// I211 iNVM: 64 dwords of OTP records. Word-autoload records (type 1) carry a word
    /// address (bits 15:9) and value (31:16); CSR-autoload (2) and RSA-key (4) records
    /// are followed by 1 and 8 data dwords; an uninitialised dword (0) ends the list.
    fn invm_word(&self, addr: u16) -> Option<u16> {
        let mut i = 0u64;
        while i < 64 {
            let d = self.r(INVM_DATA + 4 * i);
            match d & 7 {
                0 => return None,
                1 if (d >> 9) & 0x7F == addr as u32 => return Some((d >> 16) as u16),
                2 => i += 1,
                4 => i += 8,
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// PHY address on the MDIO bus: from MDICNFG on the I350/I210/I211, 1 on the 82576.
    fn phy_addr(&self) -> u32 {
        match self.family {
            Family::E82576 => 1,
            _ => (self.r(MDICNFG) >> 21) & 0x1F,
        }
    }

    fn mdic(&self, write: bool, reg: u32, data: u16) -> Option<u16> {
        let op = if write { 1 << 26 } else { 2 << 26 };
        self.w(MDIC, data as u32 | (reg & 0x1F) << 16 | self.phy_addr() << 21 | op);
        let mut v = 0;
        if !wait(|| { v = self.r(MDIC); v & (1 << 28) != 0 }, 10) || v & (1 << 30) != 0 { return None; }
        Some(v as u16)
    }

    /// Clear BMCR's power-down bit and restart autonegotiation.
    fn phy_power_up(&self) {
        const BMCR: u32 = 0;
        const PDOWN: u16 = 1 << 11;
        const ANENABLE: u16 = 1 << 12;
        const ANRESTART: u16 = 1 << 9;
        match self.mdic(false, BMCR, 0) {
            Some(b) => {
                // Always restart: after a MAC reset the PHY may sit with autonegotiation
                // enabled but never run it (QEMU's igb does exactly that).
                let _ = self.mdic(true, BMCR, (b & !PDOWN) | ANENABLE | ANRESTART);
                if b & PDOWN != 0 { serial_println!("[igb] PHY {} powered up (BMCR was {:#06x})", self.phy_addr(), b); }
            }
            None => serial_println!("[igb] PHY {} not answering on MDIO; relying on its defaults", self.phy_addr()),
        }
    }

    pub fn family(&self) -> Family { self.family }

    fn speed(&self) -> u32 {
        match (self.r(STATUS) >> 6) & 3 { 0 => 10, 1 => 100, _ => 1000 }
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

impl NetDevice for Igb {
    fn name(&self) -> String {
        alloc::format!("igb ({:?}, {:04x}:{:04x})", self.family, self.pci.vendor, self.pci.device)
    }
    fn mac(&self) -> [u8; 6] { self.mac }
    fn link_up(&self) -> bool { self.r(STATUS) & STATUS_LU != 0 }
    fn irq_desc(&self) -> String { self.irq.clone() }

    fn set_promisc(&mut self, on: bool) {
        let r = self.r(RCTL);
        self.w(RCTL, if on { r | RCTL_UPE } else { r & !RCTL_UPE });
    }

    fn poll_link(&mut self) -> Option<bool> {
        let changed = LINK_CHANGED[self.slot].swap(false, Ordering::Relaxed);
        let up = self.link_up();
        if changed || up != self.link {
            self.link = up;
            if up { serial_println!("[igb] link up, {} Mb/s {} duplex", self.speed(), if self.r(STATUS) & 1 != 0 { "full" } else { "half" }); }
            else { serial_println!("[igb] link down"); }
            return Some(up);
        }
        None
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            let d = self.rx_ring + 16 * self.rx_next as u64;
            // Write-back format: status/error dword at +8 (bit 0 DD, bit 1 EOP, errors
            // in 31:20), packet length at +12.
            let st = unsafe { read_volatile((d + 8) as *const u32) };
            if st & 1 == 0 { return None; }
            let len = unsafe { read_volatile((d + 12) as *const u16) } as usize;
            let ok = st & 2 != 0 && st >> 20 == 0 && len <= BUF;
            let frame = ok.then(|| {
                let mut v = alloc::vec![0u8; len];
                unsafe { core::ptr::copy_nonoverlapping(self.rx_bufs[self.rx_next].1 as *const u8, v.as_mut_ptr(), len) };
                v
            });
            // Back to the read format: buffer address, no header buffer.
            unsafe {
                write_volatile(d as *mut u64, self.rx_bufs[self.rx_next].0);
                write_volatile((d + 8) as *mut u64, 0);
            }
            let done = self.rx_next;
            self.rx_next = (self.rx_next + 1) % RING;
            core::sync::atomic::fence(Ordering::SeqCst);
            self.w(RDT0, done as u32);
            if frame.is_some() { return frame; }
        }
    }

    fn send(&mut self, frame: &[u8]) -> bool {
        if frame.len() > BUF { return false; }
        let d = self.tx_ring + 16 * self.tx_next as u64;
        let free = || unsafe { read_volatile((d + 12) as *const u32) } & 1 != 0;
        if !wait(free, 10) { return false; } // ring full
        let (bus, virt) = self.tx_bufs[self.tx_next];
        unsafe {
            core::ptr::copy_nonoverlapping(frame.as_ptr(), virt as *mut u8, frame.len());
            write_volatile(d as *mut u64, bus);
            write_volatile((d + 8) as *mut u32, frame.len() as u32 | TXD_DTYP_DATA | TXD_DCMD_DEXT | TXD_DCMD_EOP | TXD_DCMD_IFCS | TXD_DCMD_RS);
            write_volatile((d + 12) as *mut u32, (frame.len() as u32) << TXD_PAYLEN_SHIFT);
        }
        self.tx_next = (self.tx_next + 1) % RING;
        core::sync::atomic::fence(Ordering::SeqCst);
        self.w(TDT0, self.tx_next as u32);
        true
    }
}
