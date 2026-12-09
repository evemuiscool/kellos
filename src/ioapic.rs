//! I/O APIC: routes GSIs (legacy ISA IRQs and PCI INTx lines) to LAPIC vectors.
//!
//! ISA IRQs go through the MADT interrupt source overrides (in QEMU the PIT, ISA IRQ 0,
//! is wired to GSI 2). A PCI device's Interrupt Line register is used as its GSI
//! (without an AML interpreter we can't evaluate _PRT), level-triggered.
//!
//! PCI INTx polarity, checked empirically in QEMU 10.0 (i440fx, TCG): it makes no
//! difference there. With the e1000's line (GSI 11) programmed active-high
//! (redirection entry 0x8031) and with it forced active-low (0xa031), `ping -c 2`
//! produced exactly 2 NIC interrupts and `ping`/`fetch`/`wget` all worked. QEMU's I/O
//! APIC model ignores the polarity bit: device models drive a logical "asserted"
//! level and no inversion is applied. So QEMU can't tell us the right answer; the
//! firmware has to. QEMU's MADT carries overrides for IRQ 5/9/10/11 with flags 0x000D
//! (level, active-high), matching its PIIX wiring, which doesn't invert PIRQ lines.
//! Rule used here: an override for the line wins (its flags are honoured); without
//! one, the PCI default (level, active-low), which is what real chipsets with
//! INTx on I/O APIC pins 16+ need. On real hardware getting this wrong means an
//! interrupt storm or silence, so later phases should take polarity from _PRT/_CRS.
use crate::acpi::{self, Polarity, Trigger};
use crate::interrupts::{self, IrqSource};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU8, Ordering};
use crate::sync::SpinLock;
use spin::Once;

const REG_ID: u32 = 0;
const REG_VER: u32 = 1;
const REDTBL: u32 = 0x10;

const MASKED: u32 = 1 << 16;
const LEVEL: u32 = 1 << 15;
const ACTIVE_LOW: u32 = 1 << 13;
const DELIVERY_NMI: u32 = 0b100 << 8;

struct IoApic { virt: u64, id: u8, gsi_base: u32, count: u32 }

static IOAPICS: Once<Vec<IoApic>> = Once::new();
/// IOREGSEL/IOWIN is a two-step access; serialise it.
static LOCK: SpinLock<()> = SpinLock::new(());
/// Vector given to each GSI (0 = not routed), so lines shared by several devices
/// get one vector.
static GSI_VECTOR: [AtomicU8; 256] = [const { AtomicU8::new(0) }; 256];

impl IoApic {
    fn read(&self, reg: u32) -> u32 {
        unsafe {
            write_volatile(self.virt as *mut u32, reg);
            read_volatile((self.virt + 0x10) as *const u32)
        }
    }
    fn write(&self, reg: u32, v: u32) {
        unsafe {
            write_volatile(self.virt as *mut u32, reg);
            write_volatile((self.virt + 0x10) as *mut u32, v);
        }
    }
    fn set_entry(&self, pin: u32, low: u32, high: u32) {
        // Mask first so the entry is never live half-written.
        self.write(REDTBL + 2 * pin, MASKED);
        self.write(REDTBL + 2 * pin + 1, high);
        self.write(REDTBL + 2 * pin, low);
    }
}

fn for_gsi(gsi: u32) -> Option<(&'static IoApic, u32)> {
    IOAPICS.get()?.iter().find(|a| (a.gsi_base..a.gsi_base + a.count).contains(&gsi)).map(|a| (a, gsi - a.gsi_base))
}

/// Map every I/O APIC from the MADT and mask all of its pins.
pub fn init(madt: &acpi::Madt) -> Result<(), &'static str> {
    if IOAPICS.get().is_some() { return Ok(()); }
    if madt.ioapics.is_empty() { return Err("no I/O APIC in the MADT"); }
    let mut v = Vec::new();
    for e in &madt.ioapics {
        let virt = crate::vmm::ioremap(e.address, 0x20, crate::pat::CacheType::Uncached)?;
        let mut a = IoApic { virt, id: e.id, gsi_base: e.gsi_base, count: 0 };
        a.count = ((a.read(REG_VER) >> 16) & 0xFF) + 1;
        let _ = a.read(REG_ID);
        for pin in 0..a.count { a.set_entry(pin, MASKED, 0); }
        v.push(a);
    }
    IOAPICS.call_once(|| v);
    // NMI sources: a GSI that delivers NMI to the boot CPU.
    let dest = crate::lapic::irq_target() << 24;
    for n in &madt.nmi_sources {
        if let Some((a, pin)) = for_gsi(n.gsi) {
            let mut low = DELIVERY_NMI;
            if acpi::polarity(n.flags) == Polarity::ActiveLow { low |= ACTIVE_LOW; }
            if acpi::trigger(n.flags) == Trigger::Level { low |= LEVEL; }
            let _g = LOCK.lock();
            a.set_entry(pin, low, dest);
        }
    }
    Ok(())
}

/// GSI, level-triggered?, active-low? for an interrupt source.
pub fn resolve(src: IrqSource) -> (u32, bool, bool) {
    let a = acpi::get();
    let ovr = |line: u8| a.and_then(|a| a.madt.as_ref())
        .and_then(|m| m.overrides.iter().find(|o| o.bus == 0 && o.source == line).copied());
    match src {
        IrqSource::Isa(irq) => {
            let (gsi, flags) = ovr(irq).map(|o| (o.gsi, o.flags)).unwrap_or((irq as u32, 0));
            // ISA bus default: edge, active high.
            (gsi, acpi::trigger(flags) == Trigger::Level, acpi::polarity(flags) == Polarity::ActiveLow)
        }
        IrqSource::PciIntx(line) => {
            let (gsi, flags) = ovr(line).map(|o| (o.gsi, o.flags)).unwrap_or((line as u32, 0));
            // PCI bus default: level, active low.
            (gsi, acpi::trigger(flags) != Trigger::Edge, acpi::polarity(flags) != Polarity::ActiveHigh)
        }
    }
}

/// Program the redirection entry for `src` (left masked) and return its vector.
pub fn route(src: IrqSource) -> Result<u8, &'static str> {
    let (gsi, level, active_low) = resolve(src);
    let (a, pin) = for_gsi(gsi).ok_or("GSI not handled by any I/O APIC")?;
    let slot = GSI_VECTOR.get(gsi as usize).ok_or("GSI out of range")?;
    let vector = match slot.load(Ordering::Relaxed) {
        0 => {
            let v = interrupts::alloc_vector().ok_or("out of interrupt vectors")?;
            slot.store(v, Ordering::Relaxed);
            v
        }
        v => v,
    };
    let mut low = vector as u32 | MASKED; // fixed delivery, physical destination
    if level { low |= LEVEL; }
    if active_low { low |= ACTIVE_LOW; }
    let _g = LOCK.lock();
    a.set_entry(pin, low, crate::lapic::irq_target() << 24);
    Ok(vector)
}

/// Vector already assigned to `src`'s GSI.
pub fn vector(src: IrqSource) -> Option<u8> {
    let (gsi, _, _) = resolve(src);
    GSI_VECTOR.get(gsi as usize).map(|v| v.load(Ordering::Relaxed)).filter(|&v| v != 0)
}

fn set_mask(src: IrqSource, masked: bool) {
    let (gsi, _, _) = resolve(src);
    if let Some((a, pin)) = for_gsi(gsi) {
        let _g = LOCK.lock();
        let low = a.read(REDTBL + 2 * pin);
        a.write(REDTBL + 2 * pin, if masked { low | MASKED } else { low & !MASKED });
    }
}

pub fn unmask(src: IrqSource) { set_mask(src, false) }
pub fn mask(src: IrqSource) { set_mask(src, true) }

/// Raw redirection entry for a GSI (tests/debugging).
pub fn entry(gsi: u32) -> Option<u64> {
    let (a, pin) = for_gsi(gsi)?;
    let _g = LOCK.lock();
    Some(a.read(REDTBL + 2 * pin) as u64 | (a.read(REDTBL + 2 * pin + 1) as u64) << 32)
}

pub fn summary() -> String {
    match IOAPICS.get() {
        Some(v) => v.iter().map(|a| format!("I/O APIC id {} GSIs {}-{}", a.id, a.gsi_base, a.gsi_base + a.count - 1))
            .collect::<Vec<_>>().join(", "),
        None => String::from("no I/O APIC"),
    }
}
