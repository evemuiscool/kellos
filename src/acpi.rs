//! ACPI static tables: RSDP (v1/v2), RSDT/XSDT, MADT, MCFG and HPET. Other tables are
//! handed out raw (`table`) to the code that owns them (IVRS: `iommu::ivrs`).
//!
//! A small hand-written parser (no AML): every table's checksum is validated before it
//! is used. Physical addresses are read through the bootloader's physical-memory map;
//! the tables live in ACPI/reserved E820 regions, which that map covers.
//!
//! bootloader 0.11 hands over the RSDP (UEFI: from the system table; BIOS: its own
//! scan), passed in as `init(Some(addr))`. Only if it has none does `init(None)` scan
//! the EBDA and 0xE0000..0xFFFFF (the BIOS fallback).
use crate::memory;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use spin::Once;

#[derive(Debug, Clone, Copy)]
pub struct LocalApic { pub processor_uid: u32, pub apic_id: u32, pub enabled: bool, pub online_capable: bool }

#[derive(Debug, Clone, Copy)]
pub struct IoApic { pub id: u8, pub address: u64, pub gsi_base: u32 }

/// Interrupt source override: ISA IRQ `source` is wired to `gsi`.
#[derive(Debug, Clone, Copy)]
pub struct SourceOverride { pub bus: u8, pub source: u8, pub gsi: u32, pub flags: u16 }

/// Local APIC NMI: which LINT pin of which processor (0xFFFF_FFFF = all) carries NMI.
#[derive(Debug, Clone, Copy)]
pub struct LapicNmi { pub processor_uid: u32, pub flags: u16, pub lint: u8 }

/// A GSI that should be programmed as NMI at the I/O APIC.
#[derive(Debug, Clone, Copy)]
pub struct NmiSource { pub flags: u16, pub gsi: u32 }

/// MPS INTI flags (shared by overrides and NMI entries).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polarity { BusDefault, ActiveHigh, ActiveLow }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger { BusDefault, Edge, Level }

pub fn polarity(flags: u16) -> Polarity {
    match flags & 3 { 1 => Polarity::ActiveHigh, 3 => Polarity::ActiveLow, _ => Polarity::BusDefault }
}
pub fn trigger(flags: u16) -> Trigger {
    match (flags >> 2) & 3 { 1 => Trigger::Edge, 3 => Trigger::Level, _ => Trigger::BusDefault }
}

#[derive(Debug, Clone, Default)]
pub struct Madt {
    pub lapic_address: u64,
    /// Bit 0: PCAT_COMPAT (dual 8259s present; they must be masked in APIC mode).
    pub flags: u32,
    pub lapics: Vec<LocalApic>,
    pub ioapics: Vec<IoApic>,
    pub overrides: Vec<SourceOverride>,
    pub lapic_nmis: Vec<LapicNmi>,
    pub nmi_sources: Vec<NmiSource>,
}

/// One MCFG allocation: ECAM window for `segment`, buses `start_bus..=end_bus`.
#[derive(Debug, Clone, Copy)]
pub struct McfgEntry { pub base: u64, pub segment: u16, pub start_bus: u8, pub end_bus: u8 }

#[derive(Debug, Clone, Copy)]
pub struct Hpet { pub address: u64, pub number: u8, pub min_tick: u16 }

/// The parts of the FADT ("FACP") the kernel uses.
#[derive(Debug, Clone, Copy, Default)]
pub struct Fadt {
    pub revision: u8,
    /// IAPC_BOOT_ARCH (valid from FADT revision 2; 0 before that).
    pub boot_arch: u16,
    pub flags: u32,
    /// ACPI PM timer: I/O port, and whether it counts 32 bits (else 24).
    pub pm_timer: Option<u16>,
    pub pm_timer_32bit: bool,
}

pub const BOOT_ARCH_LEGACY_DEVICES: u16 = 1 << 0;
pub const BOOT_ARCH_8042: u16 = 1 << 1;
pub const BOOT_ARCH_VGA_NOT_PRESENT: u16 = 1 << 2;
pub const BOOT_ARCH_MSI_NOT_SUPPORTED: u16 = 1 << 3;
pub const BOOT_ARCH_CMOS_RTC_NOT_PRESENT: u16 = 1 << 5;

impl Fadt {
    /// Does the firmware say an 8042 (PS/2 controller) exists? Pre-2.0 FADTs have no
    /// IAPC_BOOT_ARCH: assume the PC default (yes) and let the probe decide.
    pub fn has_8042(&self) -> bool { self.revision < 2 || self.boot_arch & BOOT_ARCH_8042 != 0 }
    pub fn vga_absent(&self) -> bool { self.revision >= 2 && self.boot_arch & BOOT_ARCH_VGA_NOT_PRESENT != 0 }
    pub fn cmos_absent(&self) -> bool { self.revision >= 2 && self.boot_arch & BOOT_ARCH_CMOS_RTC_NOT_PRESENT != 0 }
}

#[derive(Debug, Clone)]
pub struct Acpi {
    pub rsdp_address: u64,
    pub revision: u8,
    pub oem_id: [u8; 6],
    /// Root table: XSDT if the RSDP is v2+ and has one, else RSDT.
    pub root_address: u64,
    pub xsdt: bool,
    /// Every table the root lists that passed its checksum: (signature, address).
    pub tables: Vec<([u8; 4], u64)>,
    pub madt: Option<Madt>,
    pub mcfg: Vec<McfgEntry>,
    pub hpet: Option<Hpet>,
    pub fadt: Option<Fadt>,
}

static ACPI: Once<Acpi> = Once::new();

/// Parsed tables, if `init` succeeded.
pub fn get() -> Option<&'static Acpi> { ACPI.get() }

// ---------- physical memory access ----------

fn phys_ptr(addr: u64) -> *const u8 { (memory::phys_offset() + addr) as *const u8 }

fn read_bytes(addr: u64, len: usize) -> Result<&'static [u8], &'static str> {
    if !memory::phys_range_mapped(addr, len as u64) { return Err("ACPI table outside the physical memory map"); }
    Ok(unsafe { core::slice::from_raw_parts(phys_ptr(addr), len) })
}

fn checksum_ok(b: &[u8]) -> bool { b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) == 0 }

fn u16_at(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn u32_at(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn u64_at(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

// ---------- RSDP ----------

/// Validate an RSDP candidate: the v1 checksum covers 20 bytes, v2+ adds an extended
/// checksum over the whole `length`.
fn rsdp_valid(addr: u64) -> bool {
    let Ok(b) = read_bytes(addr, 20) else { return false };
    if &b[0..8] != b"RSD PTR " || !checksum_ok(b) { return false; }
    if b[15] >= 2 {
        let Ok(b) = read_bytes(addr, 36) else { return false };
        let len = u32_at(b, 20) as usize;
        if !(36..=4096).contains(&len) { return false; }
        return read_bytes(addr, len).is_ok_and(checksum_ok);
    }
    true
}

/// BIOS search order (ACPI spec 5.2.5.1): first KiB of the EBDA, then the BIOS ROM area.
pub fn find_rsdp_bios() -> Option<u64> {
    let ebda = (unsafe { core::ptr::read_unaligned(phys_ptr(0x40E) as *const u16) } as u64) << 4;
    let ranges = [(ebda, ebda + 1024), (0xE0000, 0x100000)];
    for (start, end) in ranges {
        if start < 0x400 || start >= end { continue; }
        let mut a = start;
        while a + 20 <= end {
            if rsdp_valid(a) { return Some(a); }
            a += 16;
        }
    }
    None
}

// ---------- SDTs ----------

/// Map a System Description Table and validate its header and checksum.
fn sdt(addr: u64) -> Result<&'static [u8], &'static str> {
    let hdr = read_bytes(addr, 36)?;
    let len = u32_at(hdr, 4) as usize;
    if !(36..=1 << 20).contains(&len) { return Err("ACPI table has a bad length"); }
    let t = read_bytes(addr, len)?;
    if !checksum_ok(t) { return Err("ACPI table checksum mismatch"); }
    Ok(t)
}

fn parse_madt(t: &[u8]) -> Madt {
    if t.len() < 44 { return Madt::default(); } // no room for the LAPIC address and flags
    let mut m = Madt { lapic_address: u32_at(t, 36) as u64, flags: u32_at(t, 40), ..Default::default() };
    let mut o = 44;
    while o + 2 <= t.len() {
        let (ty, len) = (t[o], t[o + 1] as usize);
        if len < 2 || o + len > t.len() { break; }
        let e = &t[o..o + len];
        match (ty, len) {
            (0, 8..) => m.lapics.push(LocalApic {
                processor_uid: e[2] as u32, apic_id: e[3] as u32,
                enabled: u32_at(e, 4) & 1 != 0, online_capable: u32_at(e, 4) & 2 != 0,
            }),
            (1, 12..) => m.ioapics.push(IoApic { id: e[2], address: u32_at(e, 4) as u64, gsi_base: u32_at(e, 8) }),
            (2, 10..) => m.overrides.push(SourceOverride { bus: e[2], source: e[3], gsi: u32_at(e, 4), flags: u16_at(e, 8) }),
            (3, 8..) => m.nmi_sources.push(NmiSource { flags: u16_at(e, 2), gsi: u32_at(e, 4) }),
            (4, 6..) => m.lapic_nmis.push(LapicNmi {
                processor_uid: if e[2] == 0xFF { u32::MAX } else { e[2] as u32 }, flags: u16_at(e, 3), lint: e[5],
            }),
            (5, 12..) => m.lapic_address = u64_at(e, 4), // 64-bit LAPIC address override
            (9, 16..) => m.lapics.push(LocalApic { // x2APIC
                processor_uid: u32_at(e, 12), apic_id: u32_at(e, 4),
                enabled: u32_at(e, 8) & 1 != 0, online_capable: u32_at(e, 8) & 2 != 0,
            }),
            (0xA, 12..) => m.lapic_nmis.push(LapicNmi { processor_uid: u32_at(e, 4), flags: u16_at(e, 2), lint: e[8] }),
            _ => {}
        }
        o += len;
    }
    m
}

fn parse_mcfg(t: &[u8]) -> Vec<McfgEntry> {
    (44..t.len()).step_by(16).take_while(|o| o + 16 <= t.len()).map(|o| McfgEntry {
        base: u64_at(t, o), segment: u16_at(t, o + 8), start_bus: t[o + 10], end_bus: t[o + 11],
    }).collect()
}

fn parse_hpet(t: &[u8]) -> Option<Hpet> {
    if t.len() < 56 { return None; }
    // Generic Address Structure at 40: space id 0 = system memory, address at +4.
    Some(Hpet { address: u64_at(t, 44), number: t[52], min_tick: u16_at(t, 53) })
}

fn parse_fadt(t: &[u8]) -> Fadt {
    let revision = t[8];
    let g = |o: usize| if t.len() >= o + 4 { u32_at(t, o) } else { 0 };
    let boot_arch = if revision >= 2 && t.len() >= 111 { u16_at(t, 109) } else { 0 };
    let flags = g(112);
    // PM timer: X_PM_TMR_BLK (generic address at 208, ACPI 2.0+) if it is in I/O space,
    // else the 32-bit PM_TMR_BLK port at 76 (with PM_TMR_LEN at 91 == 4).
    let mut pm_timer = None;
    if t.len() >= 220 && t[208] == 1 && u64_at(t, 212) != 0 && u64_at(t, 212) <= 0xFFFF {
        pm_timer = Some(u64_at(t, 212) as u16);
    } else if t.len() >= 92 && g(76) != 0 && g(76) <= 0xFFFF && t[91] == 4 {
        pm_timer = Some(g(76) as u16);
    }
    Fadt { revision, boot_arch, flags, pm_timer, pm_timer_32bit: flags & (1 << 8) != 0 }
}

/// Parse the tables reachable from `rsdp` (found by scanning if `None`).
pub fn parse(rsdp: Option<u64>) -> Result<Acpi, &'static str> {
    let rsdp_address = match rsdp {
        Some(a) if rsdp_valid(a) => a,
        Some(_) => return Err("RSDP passed in by the loader is invalid"),
        None => find_rsdp_bios().ok_or("no RSDP found")?,
    };
    let r = read_bytes(rsdp_address, 20)?;
    let revision = r[15];
    let oem_id: [u8; 6] = r[9..15].try_into().unwrap();
    let rsdt = u32_at(r, 16) as u64;
    let xsdt_addr = if revision >= 2 { u64_at(read_bytes(rsdp_address, 36)?, 24) } else { 0 };
    let (root_address, xsdt) = if xsdt_addr != 0 { (xsdt_addr, true) } else { (rsdt, false) };
    let root = sdt(root_address)?;
    if &root[0..4] != if xsdt { b"XSDT" } else { b"RSDT" } { return Err("root table has the wrong signature"); }
    let width = if xsdt { 8 } else { 4 };
    let mut acpi = Acpi { rsdp_address, revision, oem_id, root_address, xsdt, tables: Vec::new(), madt: None, mcfg: Vec::new(), hpet: None, fadt: None };
    for o in (36..root.len()).step_by(width).take_while(|o| o + width <= root.len()) {
        let addr = if xsdt { u64_at(root, o) } else { u32_at(root, o) as u64 };
        let Ok(t) = sdt(addr) else { continue }; // skip tables that fail validation
        let sig: [u8; 4] = t[0..4].try_into().unwrap();
        acpi.tables.push((sig, addr));
        match &sig {
            b"APIC" => acpi.madt = Some(parse_madt(t)),
            b"MCFG" => acpi.mcfg = parse_mcfg(t),
            b"HPET" => acpi.hpet = parse_hpet(t),
            b"FACP" => acpi.fadt = Some(parse_fadt(t)),
            _ => {}
        }
    }
    Ok(acpi)
}

/// The raw bytes of the first table with signature `sig` (header included), e.g. the
/// IVRS for the IOMMU driver to parse.
pub fn table(sig: &[u8; 4]) -> Option<&'static [u8]> {
    get()?.tables.iter().find(|(s, _)| s == sig).and_then(|&(_, addr)| sdt(addr).ok())
}

/// The table at physical address `addr` (header included), if its checksum is right:
/// the DSDT, which the FADT points to rather than the root table.
pub fn table_at(addr: u64) -> Option<&'static [u8]> { sdt(addr).ok() }

/// Parse once and keep the result (see `get`).
pub fn init(rsdp: Option<u64>) -> Result<&'static Acpi, &'static str> {
    if let Some(a) = ACPI.get() { return Ok(a); }
    let a = parse(rsdp)?;
    Ok(ACPI.call_once(|| a))
}

impl Acpi {
    /// One-line summary for the boot log.
    pub fn summary(&self) -> String {
        let mut s = String::new();
        let oem = core::str::from_utf8(&self.oem_id).unwrap_or("?").trim_end();
        let _ = write!(s, "ACPI rev {} oem {} at {:#x}, {} {:#x}, tables:", self.revision, oem,
            self.rsdp_address, if self.xsdt { "XSDT" } else { "RSDT" }, self.root_address);
        for (sig, _) in &self.tables { let _ = write!(s, " {}", core::str::from_utf8(sig).unwrap_or("????")); }
        if let Some(m) = &self.madt {
            let _ = write!(s, "; MADT: {} cpu, {} ioapic, {} iso, {} nmi, lapic {:#x}",
                m.lapics.iter().filter(|l| l.enabled).count(), m.ioapics.len(), m.overrides.len(),
                m.lapic_nmis.len() + m.nmi_sources.len(), m.lapic_address);
        }
        match self.mcfg.first() {
            Some(e) => { let _ = write!(s, "; MCFG {:#x} buses {}-{}", e.base, e.start_bus, e.end_bus); }
            None => s.push_str("; no MCFG"),
        }
        if let Some(h) = &self.hpet { let _ = write!(s, "; HPET {:#x}", h.address); }
        if let Some(f) = &self.fadt {
            let _ = write!(s, "; FADT rev {} boot_arch {:#x} (8042 {}, VGA {}, CMOS {}), PM timer {}", f.revision, f.boot_arch,
                if f.has_8042() { "yes" } else { "no" }, if f.vga_absent() { "no" } else { "yes" },
                if f.cmos_absent() { "no" } else { "yes" },
                f.pm_timer.map(|p| alloc::format!("{:#x}{}", p, if f.pm_timer_32bit { "/32" } else { "/24" })).unwrap_or_else(|| "none".into()));
        }
        s
    }

    /// GSI and flags an ISA IRQ is wired to (identity unless an override says otherwise).
    pub fn isa_irq(&self, irq: u8) -> (u32, u16) {
        self.madt.as_ref()
            .and_then(|m| m.overrides.iter().find(|o| o.bus == 0 && o.source == irq))
            .map(|o| (o.gsi, o.flags))
            .unwrap_or((irq as u32, 0))
    }
}

#[test_case]
fn checksums_validate() {
    assert!(checksum_ok(&[0x10, 0xF0]));
    assert!(!checksum_ok(&[0x10, 0xF1]));
}

#[test_case]
fn inti_flags_decode() {
    assert_eq!(polarity(0x000D), Polarity::ActiveHigh);
    assert_eq!(trigger(0x000D), Trigger::Level);
    assert_eq!(polarity(0x0000), Polarity::BusDefault);
    assert_eq!(trigger(0x0004), Trigger::Edge);
    assert_eq!(polarity(0x0003), Polarity::ActiveLow);
}
