//! Message Signalled Interrupts: MSI and MSI-X.
//!
//! The device writes `data` to `address` to interrupt; on x86 the address selects a
//! LAPIC (0xFEE0_0000 | dest APIC ID << 12, physical destination mode) and the data
//! carries the vector (fixed delivery, edge). Vectors come from the shared IDT
//! allocator, and handlers run through the same dispatch as every other interrupt.
use crate::interrupts::{self, IrqHandler};
use crate::lapic;
use crate::pci::{self, Device};
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

/// Message address and data that deliver `vector` to the LAPIC with `apic_id`.
pub fn message(apic_id: u32, vector: u8) -> (u64, u32) {
    (0xFEE0_0000 | ((apic_id as u64 & 0xFF) << 12), vector as u32)
}

// ---------- MSI ----------

/// Register offsets inside an MSI capability, which depend on the 64-bit and
/// per-vector-masking bits of its control word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsiLayout { pub addr_hi: Option<u16>, pub data: u16, pub mask: Option<u16>, pub pending: Option<u16> }

pub fn msi_layout(control: u16) -> MsiLayout {
    let is64 = control & (1 << 7) != 0;
    let maskable = control & (1 << 8) != 0;
    let data = if is64 { 0x0C } else { 0x08 };
    let mask = if maskable { Some(if is64 { 0x10 } else { 0x0C }) } else { None };
    MsiLayout { addr_hi: is64.then_some(0x08), data, mask, pending: mask.map(|m| m + 4) }
}

pub struct Msi {
    pub dev: Device,
    pub cap: u16,
    pub layout: MsiLayout,
    /// First vector; the block is `count` consecutive vectors.
    pub vector: u8,
    pub count: u8,
}

/// Enable MSI on `dev` with up to `want` vectors (rounded to a power of two the
/// device supports), all handled by `h`. INTx is disabled.
pub fn enable_msi(dev: &Device, want: u8, h: IrqHandler) -> Result<Msi, &'static str> {
    let cap = dev.find_capability(pci::CAP_MSI).ok_or("device has no MSI capability")?;
    let ctrl = dev.read16(cap + 2);
    let layout = msi_layout(ctrl);
    let max = 1u8 << ((ctrl >> 1) & 7).min(5);
    let count = want.clamp(1, max).next_power_of_two().min(max);
    let vector = interrupts::alloc_vectors(count).ok_or("out of interrupt vectors")?;
    for v in vector..vector + count { interrupts::set_handler(v, h)?; }
    dev.write16(cap + 2, ctrl & !1); // disabled while we program it
    let (addr, data) = message(lapic::irq_target(), vector);
    dev.write(cap + 4, addr as u32);
    if let Some(hi) = layout.addr_hi { dev.write(cap + hi, (addr >> 32) as u32); }
    else if addr >> 32 != 0 { return Err("32-bit MSI can't reach the LAPIC"); }
    dev.write16(cap + layout.data, data as u16);
    if let Some(m) = layout.mask { dev.write(cap + m, 0); } // unmask all vectors
    let mme = count.trailing_zeros() as u16;
    dev.set_intx_disabled(true);
    dev.write16(cap + 2, (ctrl & !(0b111 << 4)) | mme << 4 | 1);
    Ok(Msi { dev: *dev, cap, layout, vector, count })
}

impl Msi {
    pub fn is_enabled(&self) -> bool { self.dev.read16(self.cap + 2) & 1 != 0 }
    /// Per-vector mask (false if the device has no masking).
    pub fn set_masked(&self, i: u8, masked: bool) -> bool {
        let Some(m) = self.layout.mask else { return false };
        let v = self.dev.read(self.cap + m);
        self.dev.write(self.cap + m, if masked { v | 1 << i } else { v & !(1 << i) });
        true
    }
    pub fn pending(&self) -> Option<u32> { self.layout.pending.map(|p| self.dev.read(self.cap + p)) }
    pub fn disable(self) {
        self.dev.write16(self.cap + 2, self.dev.read16(self.cap + 2) & !1);
        for v in self.vector..self.vector + self.count { interrupts::free_vector(v); }
    }
}

// ---------- MSI-X ----------

pub struct MsiX {
    pub dev: Device,
    pub cap: u16,
    pub table: u64, // virtual address of the vector table
    pub pba: u64,   // virtual address of the pending-bit array
    pub size: u16,
    /// Vector per programmed table entry.
    pub vectors: Vec<u8>,
}

fn table_location(dev: &Device, reg: u32) -> Result<u64, &'static str> {
    let bir = (reg & 7) as u8;
    let base = dev.bar_address(bir).ok_or("MSI-X table BAR is not a memory BAR")?;
    if base == 0 { return Err("MSI-X table BAR is unassigned"); }
    Ok(base + (reg & !7) as u64)
}

/// Enable MSI-X on `dev`: map the table, give the first `n` entries a vector each
/// (all handled by `h`), leave the rest masked. INTx is disabled.
pub fn enable_msix(dev: &Device, n: u16, h: IrqHandler) -> Result<MsiX, &'static str> {
    let cap = dev.find_capability(pci::CAP_MSIX).ok_or("device has no MSI-X capability")?;
    let ctrl = dev.read16(cap + 2);
    let size = (ctrl & 0x7FF) + 1;
    let n = n.clamp(1, size);
    let table_phys = table_location(dev, dev.read(cap + 4))?;
    let pba_phys = table_location(dev, dev.read(cap + 8))?;
    let table = crate::vmm::ioremap(table_phys, size as u64 * 16, crate::pat::CacheType::Uncached)?;
    let pba = crate::vmm::ioremap(pba_phys, (size as u64).div_ceil(64) * 8, crate::pat::CacheType::Uncached)?;
    dev.enable_bus_master(); // memory decode for the table, bus mastering for the writes
    // Enable with the whole function masked while the entries are programmed.
    dev.write16(cap + 2, ctrl | 1 << 15 | 1 << 14);
    let mut x = MsiX { dev: *dev, cap, table, pba, size, vectors: Vec::new() };
    for i in 0..size { x.write_entry(i, 3, 0); x.set_masked(i, true); }
    for i in 0..n {
        let v = interrupts::alloc_vector().ok_or("out of interrupt vectors")?;
        interrupts::set_handler(v, h)?;
        let (addr, data) = message(lapic::irq_target(), v);
        x.write_entry(i, addr, data);
        x.set_masked(i, false);
        x.vectors.push(v);
    }
    dev.set_intx_disabled(true);
    dev.write16(cap + 2, (dev.read16(cap + 2) | 1 << 15) & !(1 << 14));
    Ok(x)
}

impl MsiX {
    fn entry(&self, i: u16) -> *mut u32 { (self.table + 16 * i as u64) as *mut u32 }
    fn write_entry(&self, i: u16, addr: u64, data: u32) {
        let e = self.entry(i);
        unsafe {
            write_volatile(e, addr as u32);
            write_volatile(e.add(1), (addr >> 32) as u32);
            write_volatile(e.add(2), data);
        }
    }
    pub fn set_masked(&self, i: u16, masked: bool) {
        let ctl = unsafe { self.entry(i).add(3) };
        unsafe { write_volatile(ctl, (read_volatile(ctl) & !1) | masked as u32) };
    }
    pub fn is_masked(&self, i: u16) -> bool {
        let ctl = unsafe { read_volatile(self.entry(i).add(3)) };
        ctl & 1 != 0
    }
    pub fn pending(&self, i: u16) -> bool {
        let w = unsafe { read_volatile((self.pba + 8 * (i as u64 / 64)) as *const u64) };
        w & (1 << (i % 64)) != 0
    }
    pub fn is_enabled(&self) -> bool { self.dev.read16(self.cap + 2) & (1 << 15) != 0 }
    pub fn disable(self) {
        self.dev.write16(self.cap + 2, self.dev.read16(self.cap + 2) & !(1 << 15));
        for v in self.vectors { interrupts::free_vector(v); }
    }
}

#[test_case]
fn msi_register_layouts() {
    // 32-bit, no masking
    assert_eq!(msi_layout(0x0000), MsiLayout { addr_hi: None, data: 0x08, mask: None, pending: None });
    // 64-bit, no masking (QEMU's edu device)
    assert_eq!(msi_layout(0x0080), MsiLayout { addr_hi: Some(0x08), data: 0x0C, mask: None, pending: None });
    // 32-bit with per-vector masking
    assert_eq!(msi_layout(0x0100), MsiLayout { addr_hi: None, data: 0x08, mask: Some(0x0C), pending: Some(0x10) });
    // 64-bit with per-vector masking
    assert_eq!(msi_layout(0x0180), MsiLayout { addr_hi: Some(0x08), data: 0x0C, mask: Some(0x10), pending: Some(0x14) });
    assert_eq!(message(3, 0x41), (0xFEE0_3000, 0x41));
}

/// Are device interrupts delivered to this CPU (so halting until one arrives works)?
pub fn targets_this_cpu() -> bool { crate::sync::percpu::cpu_id() == 0 }
