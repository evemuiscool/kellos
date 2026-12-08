//! Memory types: the Page Attribute Table (PAT) and a read-only look at the MTRRs.
//!
//! The PAT is programmed with Linux's layout, so a page's PAT/PCD/PWT bits mean the
//! same thing here as there:
//!
//! | index (PAT PCD PWT) | type |
//! |---------------------|------|
//! | 0 (0 0 0)           | WB   |
//! | 1 (0 0 1)           | WC   |
//! | 2 (0 1 0)           | UC-  |
//! | 3 (0 1 1)           | UC   |
//! | 4 (1 0 0)           | WB   |
//! | 5 (1 0 1)           | WP   |
//! | 6 (1 1 0)           | UC-  |
//! | 7 (1 1 1)           | WT   |
//!
//! Indices 0, 2 and 3 match the power-on default, so mappings made before the PAT is
//! programmed (the bootloader's WB maps, Phase 1's PCD|PWT = UC MMIO) keep their type.
//!
//! The PAT bit is bit 7 in a 4 KiB PTE but bit 12 in a 2 MiB / 1 GiB entry (bit 7 is
//! the page-size bit there); `CacheType::pte_bits` takes care of that.
use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::registers::model_specific::Msr;

const IA32_PAT: u32 = 0x277;
const IA32_MTRRCAP: u32 = 0xFE;
const IA32_MTRR_DEF_TYPE: u32 = 0x2FF;
const IA32_MTRR_PHYSBASE0: u32 = 0x200;

const WB: u64 = 6;
const WC: u64 = 1;
const UC_MINUS: u64 = 7;
const UC: u64 = 0;
const WP: u64 = 5;
const WT: u64 = 4;

/// The Linux layout, PA0 in the low byte.
pub const PAT_VALUE: u64 = WB | WC << 8 | UC_MINUS << 16 | UC << 24 | WB << 32 | WP << 40 | UC_MINUS << 48 | WT << 56;

static PAT_ON: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CacheType {
    /// Write-back: normal RAM.
    WriteBack,
    /// Write-combining: framebuffers, GPU apertures. Writes are buffered and merged,
    /// reads are uncached; needs a fence (sfence/locked op) before the device looks.
    WriteCombining,
    /// Uncached, but an MTRR may weaken it to WC ("UC-").
    UncachedMinus,
    /// Strongly uncached: device registers.
    Uncached,
    /// Write-through.
    WriteThrough,
}

impl CacheType {
    /// Index into the PAT for this type (with our layout programmed).
    fn index(self) -> u64 {
        match self {
            CacheType::WriteBack => 0,
            CacheType::WriteCombining => 1,
            CacheType::UncachedMinus => 2,
            CacheType::Uncached => 3,
            CacheType::WriteThrough => 7,
        }
    }

    /// The type actually used: without a PAT (or before it's programmed) only the
    /// default entries 0-3 exist, where index 1 is WT, so WC degrades to UC- (as on
    /// Linux) and WT uses PWT (default PA1).
    pub fn effective(self) -> CacheType {
        if pat_enabled() { return self; }
        match self {
            CacheType::WriteCombining => CacheType::UncachedMinus,
            t => t,
        }
    }

    /// PWT/PCD/PAT bits for a page-table entry mapping a page of this type.
    /// `huge`: the entry maps a 2 MiB or 1 GiB page (PAT bit 12 instead of 7).
    pub fn pte_bits(self, huge: bool) -> u64 {
        let idx = if pat_enabled() {
            self.index()
        } else {
            match self { CacheType::WriteThrough => 1, t => t.effective().index() }
        };
        let mut bits = 0;
        if idx & 1 != 0 { bits |= crate::memory::pte::PWT; }
        if idx & 2 != 0 { bits |= crate::memory::pte::PCD; }
        if idx & 4 != 0 { bits |= if huge { crate::memory::pte::PAT_HUGE } else { crate::memory::pte::PAT_4K }; }
        bits
    }

    /// Decode a leaf entry's type (inverse of `pte_bits`, given our PAT layout).
    pub fn from_pte(entry: u64, huge: bool) -> Option<CacheType> {
        use crate::memory::pte;
        let pat = if huge { entry & pte::PAT_HUGE != 0 } else { entry & pte::PAT_4K != 0 };
        let idx = (pat as u64) << 2 | ((entry & pte::PCD != 0) as u64) << 1 | (entry & pte::PWT != 0) as u64;
        match (PAT_VALUE >> (8 * idx)) & 0xFF {
            WB => Some(CacheType::WriteBack),
            WC => Some(CacheType::WriteCombining),
            UC_MINUS => Some(CacheType::UncachedMinus),
            UC => Some(CacheType::Uncached),
            WT => Some(CacheType::WriteThrough),
            _ => None, // WP: not something we hand out
        }
    }
}

pub fn pat_enabled() -> bool { PAT_ON.load(Ordering::Relaxed) }

fn cpuid(leaf: u32) -> core::arch::x86_64::CpuidResult { core::arch::x86_64::__cpuid(leaf) }

pub fn cpu_has_pat() -> bool { cpuid(1).edx & (1 << 16) != 0 }
pub fn cpu_has_mtrr() -> bool { cpuid(1).edx & (1 << 12) != 0 }

/// Program this CPU's PAT. Per-CPU: every CPU must run it (the APs too, once there is
/// SMP) before using WC/WT mappings, and all CPUs must use the same layout.
///
/// Follows the SDM's procedure for changing memory types (vol. 3A 11.11.8, which
/// 11.12.4 refers to for the PAT): interrupts off, caching disabled (CR0.CD=1,
/// NW=0), caches written back and invalidated, TLBs flushed, PAT written, caches and
/// TLBs flushed again, caching re-enabled.
pub fn init_cpu() {
    if !cpu_has_pat() {
        crate::serial_println!("[pat] CPU has no PAT: WC mappings will be UC-");
        return;
    }
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        use x86_64::registers::control::{Cr0, Cr0Flags};
        let cr0 = Cr0::read();
        Cr0::write((cr0 | Cr0Flags::CACHE_DISABLE) - Cr0Flags::NOT_WRITE_THROUGH);
        core::arch::asm!("wbinvd", options(nostack));
        flush_tlb_all();
        Msr::new(IA32_PAT).write(PAT_VALUE);
        core::arch::asm!("wbinvd", options(nostack));
        flush_tlb_all();
        Cr0::write(cr0);
    });
    let now = unsafe { Msr::new(IA32_PAT).read() };
    assert_eq!(now, PAT_VALUE, "IA32_PAT did not take our value");
    PAT_ON.store(true, Ordering::Relaxed);
}

/// Flush every TLB entry, global ones included (toggle CR4.PGE if it's on).
fn flush_tlb_all() {
    use x86_64::registers::control::{Cr4, Cr4Flags};
    let cr4 = Cr4::read();
    if cr4.contains(Cr4Flags::PAGE_GLOBAL) {
        unsafe {
            Cr4::write(cr4 - Cr4Flags::PAGE_GLOBAL);
            Cr4::write(cr4);
        }
    } else {
        x86_64::instructions::tlb::flush_all();
    }
}

pub fn read_pat() -> u64 { unsafe { Msr::new(IA32_PAT).read() } }

fn type_name(t: u64) -> &'static str {
    match t { 0 => "UC", 1 => "WC", 4 => "WT", 5 => "WP", 6 => "WB", 7 => "UC-", _ => "?" }
}

/// One variable-range MTRR.
#[derive(Clone, Copy, Debug)]
pub struct VarMtrr { pub base: u64, pub size: u64, pub mem_type: u8 }

/// (default type, enabled, variable ranges that are valid).
pub fn read_mtrrs() -> Option<(u8, bool, alloc::vec::Vec<VarMtrr>)> {
    if !cpu_has_mtrr() { return None; }
    let cap = unsafe { Msr::new(IA32_MTRRCAP).read() };
    let def = unsafe { Msr::new(IA32_MTRR_DEF_TYPE).read() };
    let phys_bits = if cpuid(0x8000_0000).eax >= 0x8000_0008 { cpuid(0x8000_0008).eax & 0xFF } else { 36 };
    let addr_mask = ((1u64 << phys_bits) - 1) & !0xFFF;
    let mut v = alloc::vec::Vec::new();
    for i in 0..(cap & 0xFF) as u32 {
        let base = unsafe { Msr::new(IA32_MTRR_PHYSBASE0 + 2 * i).read() };
        let mask = unsafe { Msr::new(IA32_MTRR_PHYSBASE0 + 2 * i + 1).read() };
        if mask & (1 << 11) == 0 { continue; }
        let m = mask & addr_mask;
        let size = (!m & addr_mask) + 0x1000;
        v.push(VarMtrr { base: base & addr_mask, size, mem_type: base as u8 });
    }
    Some((def as u8, def & (1 << 11) != 0, v))
}

/// Log the MTRRs (read only: the firmware's setup is left alone).
pub fn log_mtrrs() {
    match read_mtrrs() {
        None => crate::serial_println!("[mtrr] none"),
        Some((def, enabled, vars)) => {
            crate::serial_println!("[mtrr] {}, default type {}, {} variable range(s) in use",
                if enabled { "enabled" } else { "disabled" }, type_name(def as u64), vars.len());
            for r in vars {
                crate::serial_println!("[mtrr]   {:#012x}..{:#012x} {}", r.base, r.base + r.size, type_name(r.mem_type as u64));
            }
        }
    }
}
