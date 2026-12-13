//! DMA API.
//!
//! Drivers must only ever hand a device addresses they got from this module. Without an
//! IOMMU (or for a device passed through by it) a device's bus address for a page is its
//! physical address. With one (`crate::iommu`), each device has its own I/O address
//! space: mapping a buffer gives it I/O addresses for exactly those pages, and
//! unmapping takes them away again (a late or stray DMA then faults in the IOMMU instead
//! of hitting whatever reused the memory). Every call takes the device (`DmaDevice`)
//! for that reason.
//!
//! x86 DMA is cache coherent (devices snoop the CPU caches), so coherent buffers are
//! ordinary write-back RAM reached through the physical-memory map, and the "sync"
//! operations are only compiler/CPU ordering fences.
//!
//! * `dma_alloc_coherent` / `dma_free_coherent`: physically contiguous, zeroed buffers
//!   for descriptor rings and the like, optionally below 4 GiB (bus address).
//! * `dma_map_single`: an existing physically contiguous kernel buffer.
//! * `dma_map_sg` / `dma_map_user_sg`: any kernel (vmalloc, heap) or user buffer, as a
//!   scatter-gather list. Adjacent pages are merged into one segment (with an IOMMU the
//!   whole buffer is one run of I/O addresses), and segments respect the device's
//!   maximum segment size and boundary.
//!
//! Streaming mappings (`map_single`, `map_sg`) must be unmapped; with an IOMMU they
//! hold I/O page table entries until then.
use crate::frame::{self, Zone};
use crate::memory;
use alloc::vec::Vec;
use core::sync::atomic::{fence, AtomicU64, Ordering};
use x86_64::structures::paging::PhysFrame;
use x86_64::PhysAddr;

/// An address as seen by a device.
pub type BusAddr = u64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    /// The device reads the buffer (e.g. a packet to transmit).
    ToDevice,
    /// The device writes the buffer (e.g. a disk read).
    FromDevice,
    Bidirectional,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DmaError {
    NoMemory,
    /// Part of the buffer isn't mapped.
    NotMapped,
    /// `dma_map_single` on a buffer that isn't physically contiguous (use `dma_map_sg`).
    NotContiguous,
    /// The buffer lies above the device's DMA mask (no IOMMU and no bounce buffers).
    BeyondMask,
    /// A user buffer the device would write is read-only.
    ReadOnly,
    /// A segment's address or length isn't a multiple of the device's alignment.
    Misaligned,
}

/// What the DMA layer knows about a device.
#[derive(Clone, Copy, Debug)]
pub struct DmaDevice {
    pub name: &'static str,
    pub pci: Option<crate::pci::Device>,
    /// Highest bus address the device can generate.
    pub dma_mask: u64,
    /// Longest scatter-gather segment the device accepts.
    pub max_segment: u64,
    /// Segments may not cross a multiple of this (a power of two).
    pub seg_boundary: u64,
    /// Every segment's bus address and length must be a multiple of this (a power of
    /// two; e.g. IDE bus masters ignore bit 0 of PRD addresses and byte counts).
    pub align: u64,
}

impl DmaDevice {
    /// A 64-bit capable device, 64 KiB segments, no boundary below 4 GiB (Linux's
    /// defaults for segment size and boundary).
    pub const fn new(name: &'static str, pci: Option<crate::pci::Device>) -> Self {
        DmaDevice { name, pci, dma_mask: u64::MAX, max_segment: 64 * 1024, seg_boundary: 1 << 32, align: 1 }
    }
    pub const fn with_mask_bits(mut self, bits: u32) -> Self {
        self.dma_mask = if bits >= 64 { u64::MAX } else { (1 << bits) - 1 };
        self
    }
    pub const fn with_max_segment(mut self, n: u64) -> Self { self.max_segment = n; self }
    pub const fn with_boundary(mut self, n: u64) -> Self { self.seg_boundary = n; self }
    pub const fn with_alignment(mut self, n: u64) -> Self { self.align = n; self }

    fn reaches(&self, bus: u64, len: u64) -> bool { len == 0 || bus.checked_add(len - 1).is_some_and(|e| e <= self.dma_mask) }
}

/// Live coherent allocations (bytes), for leak checks.
static COHERENT_BYTES: AtomicU64 = AtomicU64::new(0);
pub fn coherent_bytes() -> u64 { COHERENT_BYTES.load(Ordering::Relaxed) }

/// The IOMMU domain `dev`'s DMA is translated by, if any.
fn domain(dev: &DmaDevice) -> Option<alloc::sync::Arc<crate::iommu::Domain>> {
    if !crate::iommu::enabled() { return None; }
    crate::iommu::domain_for(dev.pci.as_ref()?)
}

/// What the device may do to a streaming mapping.
fn prot(dir: Direction) -> crate::iommu::Prot {
    crate::iommu::Prot { read: dir != Direction::FromDevice, write: dir != Direction::ToDevice }
}

/// The highest bus address a coherent buffer may get.
fn coherent_limit(dev: &DmaDevice, dma32: bool) -> u64 { if dma32 { dev.dma_mask.min(u32::MAX as u64) } else { dev.dma_mask } }

/// Allocate `size` bytes of zeroed, physically contiguous memory the device can reach.
/// `dma32` (or a device mask of 32 bits or less) takes it from below 4 GiB.
/// Returns (kernel virtual address, bus address).
pub fn dma_alloc_coherent(dev: &DmaDevice, size: usize, dma32: bool) -> Result<(u64, BusAddr), DmaError> {
    if size == 0 { return Err(DmaError::NoMemory); }
    let pages = (size as u64).div_ceil(4096);
    if let Some(dom) = domain(dev) {
        // The IOMMU gives the device whatever bus address it can reach: any RAM will do.
        let phys = frame::alloc_contiguous(pages, Zone::Any).ok_or(DmaError::NoMemory)?.as_u64();
        let list: Vec<u64> = (0..pages).map(|i| phys + i * 4096).collect();
        let bus = match dom.map(&list, coherent_limit(dev, dma32), crate::iommu::Prot::RW) {
            Ok(b) => b,
            Err(e) => { frame::free_range(PhysAddr::new(phys), pages); return Err(e); }
        };
        let virt = memory::phys_offset() + phys;
        unsafe { core::ptr::write_bytes(virt as *mut u8, 0, (pages * 4096) as usize) };
        COHERENT_BYTES.fetch_add(pages * 4096, Ordering::Relaxed);
        return Ok((virt, bus));
    }
    let zone = if dma32 || dev.dma_mask <= u32::MAX as u64 { Zone::Dma32 } else { Zone::Any };
    let phys = if dev.dma_mask < u32::MAX as u64 {
        // Fewer than 32 address bits (edu: 28): look for memory under the mask itself.
        frame::alloc_contiguous_below(pages, dev.dma_mask + 1)
    } else {
        frame::alloc_contiguous(pages, zone)
    }.ok_or(DmaError::NoMemory)?.as_u64();
    if !dev.reaches(phys, pages * 4096) {
        frame::free_range(PhysAddr::new(phys), pages); // e.g. a 24-bit ISA mask
        return Err(DmaError::BeyondMask);
    }
    let virt = memory::phys_offset() + phys;
    unsafe { core::ptr::write_bytes(virt as *mut u8, 0, (pages * 4096) as usize) };
    COHERENT_BYTES.fetch_add(pages * 4096, Ordering::Relaxed);
    Ok((virt, phys))
}

/// Map a coherent buffer (from `dma_alloc_coherent`) into user space: a driver's
/// `mmap` hook calls this with the VMA it was given (Linux's `dma_mmap_coherent`).
/// The pages are mapped write-back, like the kernel's own view of the buffer (DMA is
/// cache-coherent on x86), as SPECIAL entries holding no page references: the driver
/// must keep the buffer until the mapping is gone (e.g. free it from its
/// `VmOps::close`, or from `release` when only its own file can map it).
/// `offset` (bytes into the buffer) is the VMA's file offset.
pub fn dma_mmap_coherent(vma: &mut crate::mm::Vma, virt: u64, size: usize, offset: u64) -> Result<(), i64> {
    let pages = (size as u64).div_ceil(4096);
    if offset % 4096 != 0 || offset.checked_add(vma.len()).is_none_or(|e| e > pages * 4096) {
        return Err(crate::syscall::errno::EINVAL);
    }
    let phys = virt - memory::phys_offset() + offset;
    crate::mm::remap_pfn_range(vma, phys, vma.len(), crate::pat::CacheType::WriteBack)
}

/// Free a buffer from `dma_alloc_coherent` (same size).
pub fn dma_free_coherent(dev: &DmaDevice, virt: u64, bus: BusAddr, size: usize) {
    let pages = (size as u64).div_ceil(4096);
    let phys = virt - memory::phys_offset();
    match domain(dev) {
        Some(dom) => {
            debug_assert_eq!(dom.translate(bus).map(|t| t.0), Some(phys), "dma_free_coherent: virt/bus mismatch");
            dom.unmap(bus, pages);
        }
        None => assert_eq!(phys, bus, "dma_free_coherent: virt/bus mismatch"),
    }
    frame::free_range(PhysAddr::new(phys), pages);
    COHERENT_BYTES.fetch_sub(pages * 4096, Ordering::Relaxed);
}

/// Bus address of an existing kernel buffer `[virt, virt+len)`, which must be
/// physically contiguous (physical-map addresses, DMA-coherent buffers, heap blocks
/// inside one 2 MiB heap page...). Undo with `dma_unmap_single`.
pub fn dma_map_single(dev: &DmaDevice, virt: u64, len: usize, dir: Direction) -> Result<BusAddr, DmaError> {
    let start = memory::kernel_virt_to_phys(virt).ok_or(DmaError::NotMapped)?;
    let mut va = (virt & !0xFFF) + 0x1000;
    while va < virt + len as u64 {
        let p = memory::kernel_virt_to_phys(va).ok_or(DmaError::NotMapped)?;
        if p != start + (va - virt) { return Err(DmaError::NotContiguous); }
        va += 0x1000;
    }
    if (start | len as u64) & (dev.align - 1) != 0 { return Err(DmaError::Misaligned); }
    if let Some(dom) = domain(dev) {
        let first = start & !0xFFF;
        let pages = (start + len.max(1) as u64 - first).div_ceil(4096);
        let list: Vec<u64> = (0..pages).map(|i| first + i * 4096).collect();
        let bus = dom.map(&list, dev.dma_mask, prot(dir))?;
        sync_for_device(dev, dir);
        return Ok(bus + (start & 0xFFF));
    }
    if !dev.reaches(start, len as u64) { return Err(DmaError::BeyondMask); }
    sync_for_device(dev, dir);
    Ok(start)
}

/// The device is done with a `dma_map_single` buffer (same length).
pub fn dma_unmap_single(dev: &DmaDevice, bus: BusAddr, len: usize, dir: Direction) {
    sync_for_cpu(dev, dir);
    if let Some(dom) = domain(dev) {
        let first = bus & !0xFFF;
        dom.unmap(first, (bus + len.max(1) as u64 - first).div_ceil(4096));
    }
}

/// Before the device reads memory the CPU wrote: order the CPU's writes first.
pub fn sync_for_device(_dev: &DmaDevice, _dir: Direction) { fence(Ordering::SeqCst) }
/// Before the CPU reads what the device wrote.
pub fn sync_for_cpu(_dev: &DmaDevice, _dir: Direction) { fence(Ordering::SeqCst) }

/// One scatter-gather segment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SgEntry { pub bus: BusAddr, pub len: u32 }

#[derive(Debug, Default)]
pub struct SgList {
    pub entries: Vec<SgEntry>,
    pub total: u64,
    /// With an IOMMU: the run of I/O pages (first address, pages) to unmap.
    iova: Option<(u64, u64)>,
}

impl SgList {
    /// Append `[phys, phys+len)`, merging into the last segment when physically adjacent,
    /// and splitting at the device's max segment size / boundary.
    /// `bus` is the segment's bus address (the physical address without an IOMMU).
    fn push(&mut self, dev: &DmaDevice, phys: u64, len: u64) -> Result<(), DmaError> {
        if !dev.reaches(phys, len) { return Err(DmaError::BeyondMask); }
        // Page and boundary splits fall on aligned addresses, so checking each piece's
        // start and length checks every segment.
        if (phys | len) & (dev.align - 1) != 0 { return Err(DmaError::Misaligned); }
        let (mut p, mut n) = (phys, len);
        let bnd = dev.seg_boundary;
        while n > 0 {
            let window_end = (p & !(bnd - 1)).saturating_add(bnd);
            let room_bnd = window_end - p;
            let merge = self.entries.last().is_some_and(|l| {
                l.bus + l.len as u64 == p && (l.len as u64) < dev.max_segment && (l.bus & !(bnd - 1)) == (p & !(bnd - 1))
            });
            let take = if merge {
                let l = self.entries.last_mut().unwrap();
                let take = n.min(dev.max_segment - l.len as u64).min(room_bnd);
                l.len += take as u32;
                take
            } else {
                let take = n.min(dev.max_segment).min(room_bnd).min(u32::MAX as u64);
                self.entries.push(SgEntry { bus: p, len: take as u32 });
                take
            };
            p += take;
            n -= take;
            self.total += take;
        }
        Ok(())
    }
}

/// The physical pieces of `[virt, virt+len)`: (physical address, length), at most a
/// page each.
fn phys_chunks(virt: u64, len: usize, mut translate: impl FnMut(u64) -> Result<u64, DmaError>) -> Result<Vec<(u64, u64)>, DmaError> {
    let mut v = Vec::new();
    let (mut va, end) = (virt, virt + len as u64);
    while va < end {
        let chunk = (((va & !0xFFF) + 0x1000).min(end)) - va;
        v.push((translate(va)?, chunk));
        va += chunk;
    }
    Ok(v)
}

/// Turn physical chunks into a scatter-gather list: as they are, or (with an IOMMU)
/// mapped at one run of I/O addresses, keeping each chunk's offset in its page.
fn build_sg(dev: &DmaDevice, chunks: &[(u64, u64)], dir: Direction) -> Result<SgList, DmaError> {
    let mut sg = SgList::default();
    if chunks.iter().any(|&(p, l)| (p | l) & (dev.align - 1) != 0) { return Err(DmaError::Misaligned); }
    let Some(dom) = domain(dev) else {
        for &(p, l) in chunks { sg.push(dev, p, l)?; }
        return Ok(sg);
    };
    if chunks.is_empty() { return Ok(sg); }
    let pages: Vec<u64> = chunks.iter().map(|&(p, _)| p & !0xFFF).collect();
    let first = dom.map(&pages, dev.dma_mask, prot(dir))?;
    sg.iova = Some((first, pages.len() as u64));
    for (i, &(p, l)) in chunks.iter().enumerate() {
        if let Err(e) = sg.push(dev, first + ((i as u64) << 12) + (p & 0xFFF), l) {
            dom.unmap(first, pages.len() as u64);
            return Err(e);
        }
    }
    Ok(sg)
}

/// Scatter-gather list for a kernel buffer (vmalloc'd, heap, physical map...).
pub fn dma_map_sg(dev: &DmaDevice, virt: u64, len: usize, dir: Direction) -> Result<SgList, DmaError> {
    let chunks = phys_chunks(virt, len, |va| memory::kernel_virt_to_phys(va).ok_or(DmaError::NotMapped))?;
    let sg = build_sg(dev, &chunks, dir)?;
    sync_for_device(dev, dir);
    Ok(sg)
}

/// Scatter-gather list for a buffer in the user address space `l4`. Every page must be
/// mapped (in the current address space, missing pages are faulted in first); if the
/// device will write it, copy-on-write pages are broken first (so the device writes the
/// process's private copy) and read-only pages are refused.
///
/// No pinning yet: the caller must keep the process and the mapping alive until
/// `dma_unmap_sg` (nothing pages out, but munmap/exit would free the frames).
pub fn dma_map_user_sg(dev: &DmaDevice, l4: PhysFrame, uaddr: u64, len: usize, dir: Direction) -> Result<SgList, DmaError> {
    use crate::process::{self, COW, USER_END, USER_START};
    use x86_64::structures::paging::PageTableFlags as F;
    let end = uaddr.checked_add(len as u64).ok_or(DmaError::NotMapped)?;
    if uaddr < USER_START || end > USER_END { return Err(DmaError::NotMapped); }
    let device_writes = dir != Direction::ToDevice;
    // Pages not touched yet (or still copy-on-write) are faulted in first.
    if x86_64::registers::control::Cr3::read().0 == l4 && crate::process::can_sleep() {
        let _ = crate::syscall::check_user(uaddr, len as u64, device_writes);
    }
    let chunks = memory::with(|m| phys_chunks(uaddr, len, |va| {
        let (_, e) = memory::walk(l4, va).ok_or(DmaError::NotMapped)?;
        let flags = F::from_bits_truncate(e);
        if !flags.contains(F::USER_ACCESSIBLE) { return Err(DmaError::NotMapped); }
        if device_writes && !flags.contains(F::WRITABLE) {
            if !(flags.contains(COW) && process::resolve_cow(m, l4, va)) { return Err(DmaError::ReadOnly); }
        }
        memory::walk(l4, va).map(|(p, _)| p).ok_or(DmaError::NotMapped)
    }))?;
    let sg = build_sg(dev, &chunks, dir)?;
    sync_for_device(dev, dir);
    Ok(sg)
}

/// The device is done with a scatter-gather mapping.
pub fn dma_unmap_sg(dev: &DmaDevice, sg: &SgList, dir: Direction) {
    sync_for_cpu(dev, dir);
    if let Some((first, pages)) = sg.iova {
        if let Some(dom) = domain(dev) { dom.unmap(first, pages); }
    }
}
