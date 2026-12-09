//! PCI / PCIe configuration space, bus scan, capabilities, BARs.
//!
//! Config access goes through PCIe ECAM (memory-mapped, full 4 KiB per function) when
//! the ACPI MCFG table describes a window, and falls back to the legacy 0xCF8/0xCFC
//! port mechanism (first 256 bytes only) otherwise, e.g. on QEMU's default i440fx.
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use crate::sync::SpinLock;
use spin::Once;
use x86_64::instructions::port::Port;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Device {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
}

// ---------- config access backends ----------

/// Serialises the two-step 0xCF8/0xCFC access.
static PORT_LOCK: SpinLock<()> = SpinLock::new(());

fn port_addr(bus: u8, dev: u8, func: u8, off: u16) -> u32 {
    0x8000_0000 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC)
}

pub fn port_read32(bus: u8, dev: u8, func: u8, off: u16) -> u32 {
    if off >= 256 { return 0xFFFF_FFFF; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let _g = PORT_LOCK.lock();
        unsafe {
            Port::<u32>::new(0xCF8).write(port_addr(bus, dev, func, off));
            Port::<u32>::new(0xCFC).read()
        }
    })
}

pub fn port_write32(bus: u8, dev: u8, func: u8, off: u16, val: u32) {
    if off >= 256 { return; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let _g = PORT_LOCK.lock();
        unsafe {
            Port::<u32>::new(0xCF8).write(port_addr(bus, dev, func, off));
            Port::<u32>::new(0xCFC).write(val);
        }
    })
}

/// An ECAM window (segment 0 only for now).
#[derive(Debug, Clone, Copy)]
pub struct Ecam { pub phys: u64, pub virt: u64, pub start_bus: u8, pub end_bus: u8 }

static ECAM: Once<Ecam> = Once::new();

impl Ecam {
    fn ptr(&self, bus: u8, dev: u8, func: u8, off: u16) -> Option<*mut u32> {
        if bus < self.start_bus || bus > self.end_bus || off >= 4096 { return None; }
        let o = ((bus - self.start_bus) as u64) << 20 | (dev as u64) << 15 | (func as u64) << 12 | (off as u64 & 0xFFC);
        Some((self.virt + o) as *mut u32)
    }
    pub fn read32(&self, bus: u8, dev: u8, func: u8, off: u16) -> u32 {
        self.ptr(bus, dev, func, off).map_or(0xFFFF_FFFF, |p| unsafe { read_volatile(p) })
    }
    pub fn write32(&self, bus: u8, dev: u8, func: u8, off: u16, v: u32) {
        if let Some(p) = self.ptr(bus, dev, func, off) { unsafe { write_volatile(p, v) } }
    }
}

/// Use the MCFG's ECAM window (segment 0) for config access from now on. The window
/// is mapped uncacheable; a 256-bus window is 256 MiB (2 MiB pages).
pub fn init_ecam(mcfg: &[crate::acpi::McfgEntry]) -> Result<Ecam, &'static str> {
    if let Some(e) = ECAM.get() { return Ok(*e); }
    let m = mcfg.iter().find(|m| m.segment == 0).ok_or("no MCFG entry for segment 0")?;
    if m.end_bus < m.start_bus { return Err("MCFG bus range is empty"); }
    let size = ((m.end_bus - m.start_bus) as u64 + 1) << 20;
    // MCFG's base address is that of bus 0, even when start_bus isn't 0.
    let phys = m.base + ((m.start_bus as u64) << 20);
    let virt = crate::vmm::ioremap(phys, size, crate::pat::CacheType::Uncached)?;
    Ok(*ECAM.call_once(|| Ecam { phys, virt, start_bus: m.start_bus, end_bus: m.end_bus }))
}

pub fn ecam() -> Option<Ecam> { ECAM.get().copied() }

pub fn read32(bus: u8, dev: u8, func: u8, off: u16) -> u32 {
    match ECAM.get() {
        Some(e) if bus >= e.start_bus && bus <= e.end_bus => e.read32(bus, dev, func, off),
        _ => port_read32(bus, dev, func, off),
    }
}

pub fn write32(bus: u8, dev: u8, func: u8, off: u16, val: u32) {
    match ECAM.get() {
        Some(e) if bus >= e.start_bus && bus <= e.end_bus => e.write32(bus, dev, func, off, val),
        _ => port_write32(bus, dev, func, off, val),
    }
}

/// A 1- or 2-byte config write as a real sub-dword cycle (no read-modify-write, so
/// RW1C bits elsewhere in the dword, e.g. Status next to Command, are left alone).
/// `width` 4 is `write32`.
pub fn write_sized(bus: u8, dev: u8, func: u8, off: u16, val: u32, width: u8) {
    if width == 4 { return write32(bus, dev, func, off, val); }
    debug_assert!(off % width as u16 == 0, "unaligned config write");
    match ECAM.get() {
        Some(e) if bus >= e.start_bus && bus <= e.end_bus => {
            if let Some(p) = e.ptr(bus, dev, func, off) {
                let p = (p as u64 + (off & 3) as u64) as *mut u8;
                unsafe { if width == 1 { write_volatile(p, val as u8) } else { write_volatile(p as *mut u16, val as u16) } }
            }
        }
        _ => {
            if off >= 256 { return; }
            x86_64::instructions::interrupts::without_interrupts(|| {
                let _g = PORT_LOCK.lock();
                unsafe {
                    Port::<u32>::new(0xCF8).write(port_addr(bus, dev, func, off));
                    let data = 0xCFC + (off & 3);
                    if width == 1 { Port::<u8>::new(data).write(val as u8) } else { Port::<u16>::new(data).write(val as u16) }
                }
            })
        }
    }
}

/// Size of the config space reachable for a function: 4096 with ECAM, else 256.
pub fn config_space_size() -> u16 { if ECAM.get().is_some() { 4096 } else { 256 } }

// ---------- capability IDs ----------

pub const CAP_PM: u8 = 0x01;
pub const CAP_MSI: u8 = 0x05;
pub const CAP_PCIE: u8 = 0x10;
pub const CAP_MSIX: u8 = 0x11;

pub const CMD_IO: u16 = 1 << 0;
pub const CMD_MEM: u16 = 1 << 1;
pub const CMD_BUS_MASTER: u16 = 1 << 2;
pub const CMD_INTX_DISABLE: u16 = 1 << 10;

/// A decoded Base Address Register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bar {
    Io { port: u32, size: u32 },
    Memory { addr: u64, size: u64, prefetchable: bool, is64: bool },
}

impl Bar {
    pub fn addr(&self) -> u64 { match *self { Bar::Io { port, .. } => port as u64, Bar::Memory { addr, .. } => addr } }
    pub fn size(&self) -> u64 { match *self { Bar::Io { size, .. } => size as u64, Bar::Memory { size, .. } => size } }
}

impl Device {
    pub fn read(&self, off: u16) -> u32 { read32(self.bus, self.dev, self.func, off) }
    pub fn write(&self, off: u16, v: u32) { write32(self.bus, self.dev, self.func, off, v) }
    pub fn read16(&self, off: u16) -> u16 { (self.read(off & !3) >> ((off & 2) * 8)) as u16 }
    pub fn read8(&self, off: u16) -> u8 { (self.read(off & !3) >> ((off & 3) * 8)) as u8 }
    /// Read-modify-write of one 16-bit half of a dword.
    pub fn write16(&self, off: u16, v: u16) {
        let shift = (off & 2) * 8;
        let old = self.read(off & !3);
        self.write(off & !3, (old & !(0xFFFF << shift)) | (v as u32) << shift);
    }
    /// Raw BAR register.
    pub fn bar(&self, n: u8) -> u32 { self.read(0x10 + 4 * n as u16) }
    pub fn irq_line(&self) -> u8 { self.read8(0x3C) }
    pub fn irq_pin(&self) -> u8 { self.read8(0x3D) }
    pub fn header_type(&self) -> u8 { self.read8(0x0E) & 0x7F }
    pub fn command(&self) -> u16 { self.read16(0x04) }
    pub fn status(&self) -> u16 { self.read16(0x06) }
    /// Writing the command register must not clear status bits: those are RW1C and
    /// live in the same dword, so write zeros there.
    pub fn set_command(&self, cmd: u16) { self.write(0x04, cmd as u32) }

    /// Enable memory-space decoding and bus mastering (DMA).
    pub fn enable_bus_master(&self) { self.set_command(self.command() | CMD_MEM | CMD_BUS_MASTER) }

    pub fn set_intx_disabled(&self, off: bool) {
        let c = self.command();
        self.set_command(if off { c | CMD_INTX_DISABLE } else { c & !CMD_INTX_DISABLE });
    }

    /// Standard capabilities: (id, offset), following the list from 0x34.
    pub fn capabilities(&self) -> Vec<(u8, u16)> {
        let mut out = Vec::new();
        if self.status() & (1 << 4) == 0 { return out; }
        let mut p = (self.read8(0x34) & 0xFC) as u16;
        while p >= 0x40 && out.len() < 48 { // 48: the most that fit in 192 bytes; stops loops
            let id = self.read8(p);
            out.push((id, p));
            p = (self.read8(p + 1) & 0xFC) as u16;
        }
        out
    }

    pub fn find_capability(&self, id: u8) -> Option<u16> {
        self.capabilities().into_iter().find(|&(i, _)| i == id).map(|(_, o)| o)
    }

    /// PCIe extended capabilities from 0x100: (id, version, offset). Empty without ECAM.
    pub fn extended_capabilities(&self) -> Vec<(u16, u8, u16)> {
        let mut out = Vec::new();
        if config_space_size() < 4096 || self.find_capability(CAP_PCIE).is_none() { return out; }
        let mut p = 0x100u16;
        while p >= 0x100 && out.len() < 960 {
            let h = self.read(p);
            if h == 0 || h == 0xFFFF_FFFF { break; }
            out.push((h as u16, ((h >> 16) & 0xF) as u8, p));
            p = ((h >> 20) & 0xFFC) as u16;
            if p == 0 { break; }
        }
        out
    }

    /// Number of BAR slots in this header type (6 for devices, 2 for bridges).
    fn bar_slots(&self) -> u8 { match self.header_type() { 0 => 6, 1 => 2, _ => 0 } }

    /// Decode BAR `n` (a 64-bit BAR spans n and n+1; asking for n+1 gives None).
    /// The size comes from the standard probe: save, write all-ones, read back,
    /// restore, with I/O and memory decode turned off meanwhile so the device never
    /// decodes the bogus all-ones address.
    pub fn bar_info(&self, n: u8) -> Option<Bar> {
        if n >= self.bar_slots() { return None; }
        if n > 0 {
            let prev = self.bar(n - 1);
            if prev & 1 == 0 && (prev >> 1) & 3 == 2 && self.is_64bit_low(n - 1) { return None; }
        }
        let off = 0x10 + 4 * n as u16;
        let lo = self.read(off);
        let cmd = self.command();
        self.set_command(cmd & !(CMD_IO | CMD_MEM));
        let bar = if lo & 1 == 1 {
            self.write(off, 0xFFFF_FFFF);
            let mask = self.read(off) & !3;
            self.write(off, lo);
            let mask = mask | 0xFFFF_0000; // 16-bit I/O BARs read back zeros up top
            Bar::Io { port: lo & !3, size: (!mask).wrapping_add(1) }
        } else {
            let is64 = (lo >> 1) & 3 == 2;
            let hi = if is64 { self.read(off + 4) } else { 0 };
            self.write(off, 0xFFFF_FFFF);
            if is64 { self.write(off + 4, 0xFFFF_FFFF); }
            let mlo = self.read(off) & !0xF;
            let mhi = if is64 { self.read(off + 4) } else { 0xFFFF_FFFF };
            self.write(off, lo);
            if is64 { self.write(off + 4, hi); }
            let mask = (mhi as u64) << 32 | mlo as u64;
            let size = if mlo == 0 && (!is64 || mhi == 0) { 0 } else { (!mask).wrapping_add(1) };
            Bar::Memory { addr: (hi as u64) << 32 | (lo & !0xF) as u64, size, prefetchable: lo & 8 != 0, is64 }
        };
        self.set_command(cmd);
        Some(bar)
    }

    /// Is BAR `n` the low half of a 64-bit BAR? (Walks from BAR 0, since the upper
    /// half of a 64-bit BAR can look like anything.)
    fn is_64bit_low(&self, n: u8) -> bool {
        let mut i = 0;
        while i < self.bar_slots() {
            let b = self.bar(i);
            let wide = b & 1 == 0 && (b >> 1) & 3 == 2;
            if i == n { return wide; }
            i += if wide { 2 } else { 1 };
        }
        false
    }

    /// Physical address of memory BAR `n`, 64-bit aware.
    pub fn bar_address(&self, n: u8) -> Option<u64> {
        let lo = self.bar(n);
        if lo & 1 != 0 { return None; }
        let hi = if (lo >> 1) & 3 == 2 { self.read(0x10 + 4 * (n as u16 + 1)) as u64 } else { 0 };
        Some(hi << 32 | (lo & !0xF) as u64)
    }
}

pub fn scan() -> Vec<Device> {
    let mut out = Vec::new();
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let id = read32(bus, dev, func, 0);
                if id & 0xFFFF == 0xFFFF {
                    if func == 0 { break; }
                    continue;
                }
                let class = read32(bus, dev, func, 8);
                out.push(Device {
                    bus, dev, func, vendor: id as u16, device: (id >> 16) as u16,
                    class: (class >> 24) as u8, subclass: (class >> 16) as u8,
                });
                let header = (read32(bus, dev, func, 0x0C) >> 16) & 0xFF;
                if func == 0 && header & 0x80 == 0 { break; } // single-function device
            }
        }
    }
    out
}

pub fn find(vendor: u16, device: u16) -> Option<Device> {
    scan().into_iter().find(|d| d.vendor == vendor && d.device == device)
}
