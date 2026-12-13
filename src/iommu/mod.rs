//! IOMMU: DMA remapping, so a device can only reach the memory its driver handed it.
//!
//! Only AMD-Vi (`amd`, found through the ACPI IVRS table) is driven so far; on a
//! machine without one (or with Intel VT-d), DMA stays untranslated and `dma.rs` gives
//! devices physical addresses as before.
//!
//! When an IOMMU is on, every PCI requester starts out blocked. A device gets its own
//! translated domain (I/O page table + I/O virtual address space) the first time its
//! driver calls the DMA API (`dma.rs`), which then maps exactly the buffers the driver
//! hands the device and unmaps them (flushing the IOMMU's caches) when the driver is
//! done. A device whose driver doesn't use the DMA API instead gets an identity
//! (pass-through) entry: the NVIDIA driver, whose glue gives the GPU physical
//! addresses.
//!
//! Build-time policy, `KELLOS_IOMMU`: `on` (default: translate), `pt` (every device
//! passed through: the IOMMU is enabled but translates nothing), `off` (left disabled).
pub mod amd;
pub mod iova;
pub mod ivrs;

use crate::dma::DmaError;
use crate::pci;
use crate::sync::SpinLock;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use spin::Once;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy { Off, Passthrough, Translate }

pub fn policy() -> Policy {
    match option_env!("KELLOS_IOMMU") {
        Some("off") | Some("0") => Policy::Off,
        Some("pt") | Some("passthrough") => Policy::Passthrough,
        _ => Policy::Translate,
    }
}

struct State {
    ivrs: ivrs::Ivrs,
    units: Vec<amd::AmdIommu>,
    /// I/O addresses no domain may hand out: MSI window, PCI BARs (peer-to-peer).
    reserved: Vec<(u64, u64)>,
}

static STATE: Once<State> = Once::new();

/// What a requester ID is attached to.
#[derive(Clone)]
enum Attach { Translated(Arc<Domain>), Identity }

static DEVICES: SpinLock<BTreeMap<u16, Attach>> = SpinLock::new(BTreeMap::new());
static NEXT_DOMAIN: AtomicU16 = AtomicU16::new(1);
/// Pages mapped in all domains (leak checks).
static MAPPED_PAGES: AtomicU64 = AtomicU64::new(0);

pub fn devid(d: &pci::Device) -> u16 { (d.bus as u16) << 8 | (d.dev as u16) << 3 | d.func as u16 }

/// A translated DMA domain: one device (and its requester-ID alias).
pub struct Domain {
    pub id: u16,
    unit: usize,
    root: u64,
    pub devids: Vec<u16>,
    iova: SpinLock<iova::IovaSpace>,
}

/// Read/write permission of a mapping, from the device's point of view.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Prot { pub read: bool, pub write: bool }

impl Prot {
    pub const RW: Prot = Prot { read: true, write: true };
    fn bits(self) -> u64 { (if self.read { amd::PTE_IR } else { 0 }) | if self.write { amd::PTE_IW } else { 0 } }
}

impl Domain {
    fn unit(&self) -> &'static amd::AmdIommu { &STATE.get().unwrap().units[self.unit] }

    /// Map the 4 KiB pages `phys` (page-aligned physical addresses) at consecutive I/O
    /// addresses, all of them ending at or below `max` (the device's DMA mask).
    /// Returns the I/O address of the first page.
    pub fn map(&self, phys: &[u64], max: u64, prot: Prot) -> Result<u64, DmaError> {
        let n = phys.len() as u64;
        let limit = (max.saturating_add(1) >> 12).min(1 << (amd::IOVA_BITS - 12));
        let mut space = self.iova.lock();
        let first = space.alloc(n, limit).ok_or(DmaError::NoMemory)?;
        for (i, &p) in phys.iter().enumerate() {
            if !amd::pt_map(self.root, (first + i as u64) << 12, p, prot.bits()) {
                for j in 0..i as u64 { amd::pt_unmap(self.root, (first + j) << 12); }
                space.free(first, n);
                return Err(DmaError::NoMemory);
            }
        }
        if self.unit().np_cache() { self.unit().flush_pages(self.id, first << 12, n); }
        MAPPED_PAGES.fetch_add(n, Ordering::Relaxed);
        Ok(first << 12)
    }

    /// Undo `map`: `pages` pages from `iova` (page-aligned). The IOMMU's caches are
    /// flushed before the addresses can be handed out again.
    pub fn unmap(&self, iova: u64, pages: u64) {
        let mut space = self.iova.lock();
        let mut gone = 0;
        for i in 0..pages {
            if amd::pt_unmap(self.root, iova + (i << 12)).is_some() { gone += 1; }
        }
        if gone != pages {
            crate::serial_println!("[iommu] domain {}: unmap of {} pages at {:#x} found only {} mapped", self.id, pages, iova, gone);
        }
        self.unit().flush_pages(self.id, iova, pages);
        space.free(iova >> 12, pages);
        MAPPED_PAGES.fetch_sub(gone, Ordering::Relaxed);
    }

    /// (physical page, read, write) for an I/O address.
    pub fn translate(&self, iova: u64) -> Option<(u64, bool, bool)> {
        amd::pt_translate(self.root, iova).map(|(p, b)| (p | (iova & 0xFFF), b & amd::PTE_IR != 0, b & amd::PTE_IW != 0))
    }

    pub fn used_pages(&self) -> u64 { self.iova.lock().used_pages() }
}

/// Find the IOMMUs, enable them and block all DMA (or pass it through, per policy).
/// Called once PCI config access works and before any driver touches its device
/// (USB handoff from the firmware comes first: the firmware's USB DMA isn't ours to
/// map).
pub fn init() -> String {
    let pol = policy();
    let Some(t) = crate::acpi::table(b"IVRS") else { return "no IVRS table (no AMD IOMMU, or it is disabled in the firmware)".into() };
    let ivrs = match ivrs::parse(t) {
        Ok(i) => i,
        Err(e) => return alloc::format!("IVRS unusable: {}", e),
    };
    if pol == Policy::Off { return alloc::format!("{} AMD IOMMU(s) left off (KELLOS_IOMMU=off)", ivrs.iommus.len()); }
    let mut units = Vec::new();
    for h in ivrs.iommus.iter().filter(|h| h.segment == 0) {
        match amd::AmdIommu::new(h) {
            Ok(u) => units.push(u),
            Err(e) => {
                crate::serial_println!("[iommu] IOMMU at {:#x} not used: {}", h.base, e);
                return alloc::format!("AMD IOMMU at {:#x} failed: {}", h.base, e);
            }
        }
    }
    if units.is_empty() { return "IVRS lists no IOMMU in PCI segment 0".into(); }

    // Reserved I/O addresses: page 0 (a zero bus address is too often a bug), the MSI
    // window (writes there are interrupts, never DMA), every memory BAR (a device's DMA
    // to a peer's BAR address may be routed peer-to-peer, never reaching the IOMMU).
    let mut reserved = alloc::vec![(0u64, 4096u64), (0xFEE0_0000, 0x10_0000)];
    let devices = pci::scan();
    for d in &devices {
        for n in 0..6u8 {
            if let Some(pci::Bar::Memory { addr, size, .. }) = d.bar_info(n) {
                if addr != 0 && size != 0 { reserved.push((addr & !0xFFF, (size + (addr & 0xFFF)).div_ceil(4096) * 4096)); }
            }
        }
    }
    for u in &units { reserved.push((u.base, 0x4000)); }
    STATE.call_once(|| State { ivrs, units, reserved });
    let st = STATE.get().unwrap();

    let mut identity = 0;
    let mut eager = 0;
    for d in &devices {
        let id = devid(d);
        if st.ivrs.iommu_for(id).is_none() { continue; }
        if pol == Policy::Passthrough || d.vendor == 0x10DE {
            // NVIDIA: the RM glue gives the GPU physical addresses (nv-vm.c), not DMA API ones.
            set_identity(d);
            identity += 1;
        } else if st.ivrs.unity.iter().any(|m| m.applies_to(id)) {
            // Firmware-owned buffers the device must keep reaching: map them now.
            let _ = domain_for(d);
            eager += 1;
        }
    }
    for (i, u) in st.units.iter().enumerate() {
        // Event interrupts; without them faults are only seen by `poll_events`.
        let r = u.enable_interrupts(event_irq);
        if let Err(e) = r { crate::serial_println!("[iommu] {}: no event interrupt ({}), polling", i, e); }
    }
    let mut s = String::new();
    for u in &st.units {
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!("AMD-Vi at {:#x} ({:02x}:{:02x}.{}, EFR {:#x}{}){}; ",
            u.base, u.devid >> 8, (u.devid >> 3) & 0x1F, u.devid & 7, u.efr,
            if u.np_cache() { ", NpCache" } else { "" }, if u.msi.load(Ordering::Relaxed) { "" } else { " polled" }));
    }
    let _ = core::fmt::Write::write_fmt(&mut s, format_args!("{}, {}-bit I/O addresses, {} pass-through, {} unity-mapped",
        if pol == Policy::Passthrough { "pass-through (KELLOS_IOMMU=pt)" } else { "translating" },
        amd::IOVA_BITS, identity, eager));
    s
}

/// Event-log interrupts taken.
pub static EVENT_IRQS: AtomicU64 = AtomicU64::new(0);

fn event_irq() -> u8 {
    EVENT_IRQS.fetch_add(1, Ordering::Relaxed);
    poll_events();
    crate::interrupts::IRQ_NONE
}

/// Read every IOMMU's event log now; returns the number of new events.
pub fn poll_events() -> usize { STATE.get().map_or(0, |s| s.units.iter().map(|u| u.drain_events()).sum()) }

/// Is DMA remapping on?
pub fn enabled() -> bool { STATE.get().is_some() }

pub fn units() -> &'static [amd::AmdIommu] { STATE.get().map_or(&[], |s| &s.units) }

fn unit_for(id: u16) -> Option<usize> {
    let st = STATE.get()?;
    let i = st.ivrs.iommu_for(id)?;
    // `units` holds the segment-0 IVHDs in IVRS order.
    let base = st.ivrs.iommus[i].base;
    st.units.iter().position(|u| u.base == base)
}

/// Requester IDs DMA from `d` may carry: its own and its IVRS alias.
fn requester_ids(d: &pci::Device) -> Vec<u16> {
    let id = devid(d);
    let mut v = alloc::vec![id];
    if let Some(st) = STATE.get() {
        let a = st.ivrs.alias_of(id);
        if a != id { v.push(a); }
    }
    v
}

/// Let `d` DMA anywhere, untranslated (for drivers that don't use the DMA API).
pub fn set_identity(d: &pci::Device) {
    let Some(u) = unit_for(devid(d)) else { return };
    detach(d); // frees a translated domain it may have had
    let ids = requester_ids(d);
    let mut map = DEVICES.lock();
    for &id in &ids {
        STATE.get().unwrap().units[u].set_dte(id, amd::dte_passthrough());
        map.insert(id, Attach::Identity);
    }
}

/// The translated domain DMA from `d` goes through, created on first use; None when
/// there is no IOMMU, the device isn't behind one, or it is passed through (bus
/// address = physical address then).
pub fn domain_for(d: &pci::Device) -> Option<Arc<Domain>> {
    let st = STATE.get()?;
    let id = devid(d);
    let mut map = DEVICES.lock();
    match map.get(&id) {
        Some(Attach::Translated(dom)) => return Some(dom.clone()),
        Some(Attach::Identity) => return None,
        None => {}
    }
    let u = unit_for(id)?;
    let root = amd::pt_new()?;
    let mut space = iova::IovaSpace::new(0, 1 << (amd::IOVA_BITS - 12));
    for &(a, n) in &st.reserved { space.reserve(a >> 12, n.div_ceil(4096)); }
    let ids = requester_ids(d);
    let dom = Arc::new(Domain { id: NEXT_DOMAIN.fetch_add(1, Ordering::Relaxed), unit: u, root, devids: ids.clone(), iova: SpinLock::new(space) });
    // IVMD unity ranges: identity-mapped, and never handed out.
    for m in st.ivrs.unity.iter().filter(|m| ids.iter().any(|&i| m.applies_to(i))) {
        let (first, last) = (m.start >> 12, (m.start + m.len.max(1) - 1) >> 12);
        if last >= 1 << (amd::IOVA_BITS - 12) {
            crate::serial_println!("[iommu] unity range {:#x}+{:#x} is beyond the I/O address space; skipped", m.start, m.len);
            continue;
        }
        dom.iova.lock().reserve(first, last - first + 1);
        let mut prot = 0;
        if m.flags & ivrs::Ivmd::READ != 0 || m.flags & ivrs::Ivmd::EXCLUSION != 0 { prot |= amd::PTE_IR; }
        if m.flags & ivrs::Ivmd::WRITE != 0 || m.flags & ivrs::Ivmd::EXCLUSION != 0 { prot |= amd::PTE_IW; }
        for p in first..=last { amd::pt_map(root, p << 12, p << 12, prot); }
    }
    for &i in &ids {
        st.units[u].set_dte(i, amd::dte_translated(root, dom.id));
        map.insert(i, Attach::Translated(dom.clone()));
    }
    crate::serial_println!("[iommu] {:02x}:{:02x}.{} {:04x}:{:04x}: domain {}", d.bus, d.dev, d.func, d.vendor, d.device, dom.id);
    Some(dom)
}

/// Block all DMA from `d` again and forget its domain (its mappings must be gone).
pub fn detach(d: &pci::Device) {
    let Some(u) = unit_for(devid(d)) else { return };
    let mut map = DEVICES.lock();
    let mut dom = None;
    for id in requester_ids(d) {
        STATE.get().unwrap().units[u].set_dte(id, amd::dte_blocked());
        if let Some(Attach::Translated(x)) = map.remove(&id) { dom = Some(x); }
    }
    drop(map);
    if let Some(dom) = dom {
        dom.unit().flush_domain(dom.id);
        if let Ok(dom) = Arc::try_unwrap(dom) { amd::pt_free(dom.root); }
    }
}

pub fn mapped_pages() -> u64 { MAPPED_PAGES.load(Ordering::Relaxed) }
