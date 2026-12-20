//! Intel 802.11ax cards: Wi-Fi 6 AX200 and Wi-Fi 6E AX210, as 802.11a/b/g/n ones with
//! 20 MHz channels. Not yet tried on a real card: only on the simulated one in
//! tools/wifi-test, which knows no more about them than this driver does.
//!
//! Nearly everything is up to the firmware, which is told in messages: which network to
//! listen to, what to scan. `fw` reads its files, `msg` writes the messages, `device`
//! runs the card; here is what ties that to PCI.
//!
//! Intel publishes no datasheet: registers, messages and the order of things are as in
//! their Linux driver (drivers/net/wireless/intel/iwlwifi, GPL-2.0 OR BSD-3-Clause).
use super::load_firmware;
use crate::dma::DmaDevice;
use crate::net::wifi::frame::Channel;
use crate::net::wifi::station::{Caps, Link, RxFrame, TxFrame};
use crate::net::wifi::Radio;
use crate::pci;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use device::{Device, Regs, IRQ_RX, IRQ_SW_RX, IRQ_TX};

pub mod device;
pub mod fw;
pub mod msg;

// Release 72: the newest both cards have, and which still speaks the older messages.
const FIRMWARE_AX200: &str = "iwlwifi-cc-a0-72.ucode";
const FIRMWARE_AX210: &str = "iwlwifi-ty-a0-gf-a0-72.ucode";
const FIRMWARE_AX210_PNVM: &str = "iwlwifi-ty-a0-gf-a0.pnvm";

const INT_PERIODIC: u64 = 0x005;
const INT: u64 = 0x008;
const INT_MASK: u64 = 0x00C;
const FH_INT: u64 = 0x010;
const FH_INT_RX: u32 = 1 << 30 | 1 << 17 | 1 << 16;
const FH_INT_TX: u32 = 1 << 1 | 1 << 0;
const IRQ_PERIODIC: u32 = 1 << 28;

/// What the interrupt handler knows of a card.
struct Slot { mmio: AtomicU64, mask: AtomicU32, causes: AtomicU32 }
static CARDS: [Slot; 4] = [const { Slot { mmio: AtomicU64::new(0), mask: AtomicU32::new(0), causes: AtomicU32::new(0) } }; 4];

fn irq() -> u8 {
    let r = |a: u64| unsafe { read_volatile(a as *const u32) };
    let w = |a: u64, v: u32| unsafe { write_volatile(a as *mut u32, v) };
    let mut ours = false;
    for s in &CARDS {
        let m = s.mmio.load(Ordering::Acquire);
        let mask = s.mask.load(Ordering::Acquire);
        if m == 0 || mask == 0 { continue; }
        // Masked while acknowledging, so that what comes in meanwhile is a new MSI.
        w(m + INT_MASK, 0);
        let all = r(m + INT);
        if all == !0 || all & !0xF == 0xA5A5_A5A0 { continue; } // gone, or asleep for good
        w(m + INT, all | !mask);
        let got = all & mask;
        if got & (IRQ_RX | IRQ_SW_RX) != 0 { w(m + FH_INT, FH_INT_RX); }
        if got & IRQ_TX != 0 { w(m + FH_INT, FH_INT_TX); }
        if got & (IRQ_RX | IRQ_SW_RX | IRQ_PERIODIC) != 0 {
            // It repeats the interrupt while frames keep coming, in case one is missed.
            let on = got & (IRQ_RX | IRQ_SW_RX) != 0;
            unsafe {
                write_volatile((m + INT_PERIODIC) as *mut u8, 0);
                if on { write_volatile((m + INT_PERIODIC) as *mut u8, 0xFF); }
            }
        }
        s.causes.fetch_or(got, Ordering::AcqRel);
        ours |= got != 0;
        w(m + INT_MASK, s.mask.load(Ordering::Acquire));
    }
    if ours { crate::net::wifi::irq_wake(); }
    crate::interrupts::IRQ_NONE
}

struct Card { mmio: u64, size: u64, slot: &'static Slot }
impl Card { fn at(&self, r: u32) -> u64 { assert!((r as u64) < self.size); self.mmio + r as u64 } }
impl Regs for Card {
    fn r32(&self, r: u32) -> u32 { unsafe { read_volatile(self.at(r) as *const u32) } }
    fn w32(&self, r: u32, v: u32) { unsafe { write_volatile(self.at(r) as *mut u32, v) } }
    fn w8(&self, r: u32, v: u8) { unsafe { write_volatile(self.at(r) as *mut u8, v) } }
    fn set_irqs(&self, mask: u32) {
        self.slot.mask.store(mask, Ordering::Release);
        self.w32(INT_MASK as u32, mask);
        if mask == 0 { self.w32(INT as u32, !0); self.w32(FH_INT as u32, !0); }
    }
    fn causes(&self) -> u32 { self.slot.causes.swap(0, Ordering::AcqRel) }
}

pub struct Intel { pci: pci::Device, ax210: bool, device: Option<Device<Card>>, slot: Option<&'static Slot>, failures: u32 }

impl Intel {
    pub fn new(pci: pci::Device) -> Intel { Intel { pci, ax210: pci.device == 0x2725, device: None, slot: None, failures: 0 } }

    /// The firmware, and the AX210's calibration.
    fn files(&self) -> Result<(Vec<u8>, Option<Vec<u8>>), String> {
        if !self.ax210 { return Ok((load_firmware(FIRMWARE_AX200)?, None)); }
        Ok((load_firmware(FIRMWARE_AX210)?, Some(load_firmware(FIRMWARE_AX210_PNVM)?)))
    }
}

impl Radio for Intel {
    fn name(&self) -> String { String::from(if self.ax210 { "ax210" } else { "ax200" }) }

    fn caps(&self) -> Caps {
        let Some(d) = &self.device else { return Caps { mac: [0; 6], ghz5: false, ht: None } };
        Caps { mac: d.mac, ghz5: d.nvm.as_ref().is_some_and(|n| n.ghz5), ht: Some(d.ht()) }
    }

    fn start(&mut self) -> Result<(), String> {
        let (firmware, pnvm) = self.files()?;
        let (phys, size) = match self.pci.bar_info(0) {
            Some(pci::Bar::Memory { addr, size, .. }) if size >= 0x3000 => (addr, size),
            _ => return Err(String::from("no registers in BAR 0")),
        };
        let mmio = crate::vmm::ioremap(phys, size, crate::pat::CacheType::Uncached)?;
        self.pci.write16(0x40, self.pci.read16(0x40) & 0xFF); // no retry timeout, which upsets it
        self.pci.enable_bus_master();
        let Some(slot) = CARDS.iter().find(|s| s.mmio.compare_exchange(0, mmio, Ordering::AcqRel, Ordering::Relaxed).is_ok()) else {
            return Err(String::from("too many cards"));
        };
        self.slot = Some(slot);
        match crate::msi::enable_msi(&self.pci, 1, irq) {
            Ok(m) => core::mem::forget(m),
            Err(_) => { let _ = crate::interrupts::request_irq(crate::interrupts::IrqSource::PciIntx(self.pci.irq_line()), irq); }
        }
        let dma = DmaDevice::new(if self.ax210 { "ax210" } else { "ax200" }, Some(self.pci)).with_mask_bits(32);
        self.device.insert(Device::new(Card { mmio, size, slot }, dma, self.ax210)).start(&firmware, pnvm.as_deref())
    }

    fn tune(&mut self, c: Channel) { if let Some(d) = &mut self.device { d.tune(c); } }
    fn link(&mut self, link: Option<&Link>) { if let Some(d) = &mut self.device { d.link(link); } }
    fn room(&mut self) -> bool { self.device.as_mut().is_none_or(|d| d.room()) }
    fn send(&mut self, f: TxFrame) { if let Some(d) = &mut self.device { d.send(&f); } }
    fn poll(&mut self, rx: &mut Vec<RxFrame>) { if let Some(d) = &mut self.device { d.poll(rx); } }

    fn watchdog(&mut self) {
        if !self.device.as_ref().is_some_and(|d| d.broken.is_some()) { self.failures = self.failures.saturating_sub(1); return; }
        // Each failure counts for a minute: a card that only fails is left alone.
        if self.failures > 150 { return; }
        self.failures += 30;
        let r = self.files().and_then(|(f, p)| self.device.as_mut().unwrap().restart(&f, p.as_deref()));
        if let Err(e) = r { crate::serial_println!("[{}] starting again: {e}", self.name()); }
    }

    fn trace(&mut self) -> String { self.device.as_mut().map_or(String::new(), |d| d.trace()) }

    fn stop(&mut self) {
        if let Some(d) = &mut self.device { d.stop(); }
        if let Some(s) = self.slot.take() { s.mmio.store(0, Ordering::Release); }
    }
}
