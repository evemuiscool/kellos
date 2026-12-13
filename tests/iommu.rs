//! IOMMU (AMD-Vi) DMA remapping, under QEMU's `-device amd-iommu` (runner: iommu*).
//!
//! The edu device (PCI 1234:11e8) does DMA to whatever address it is told, so it shows
//! the IOMMU translating mapped buffers and faulting everything else: unmapped
//! addresses, unmapped-again buffers (the IOTLB was flushed) and writes to read-only
//! mappings. Then every driver with DMA (AHCI, NVMe, e1000, xHCI, HD Audio) runs
//! through its own domain without a single fault.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU64, Ordering};
use rust_os::dma::{self, Direction, DmaDevice};
use rust_os::iommu::{self, amd};
use rust_os::pci::{self, Bar};
use rust_os::{entry_point, memory, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info); // ACPI, PCI, and the IOMMU
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

/// Wait (up to ~2 s) for `f`.
fn wait_for(f: impl Fn() -> bool) -> bool {
    let end = rust_os::task::timer::ticks() + 200;
    while !f() {
        if rust_os::task::timer::ticks() > end { return false; }
        x86_64::instructions::hlt();
    }
    true
}

#[test_case]
fn amd_iommu_is_found_and_on() {
    assert!(iommu::enabled(), "no IOMMU: is the runner adding -device amd-iommu?");
    let u = &iommu::units()[0];
    let d = u.pci.expect("the IOMMU's PCI function");
    assert_eq!((d.vendor, d.device), (0x1022, 0x1419), "QEMU's AMDVI-PCI");
    assert!(u.control() & 1 != 0, "IommuEn");
    assert!(u.msi.load(Ordering::Relaxed), "event log interrupt over MSI");
    let st = u.status();
    assert!(st & (1 << 3) != 0 && st & (1 << 4) != 0, "event log and command buffer running: status {:#x}", st);
    assert_eq!(amd::IO_PAGE_FAULTS.load(Ordering::Relaxed), 0, "nothing faulted at boot");
}

// ---------- edu ----------

const EDU_DMA_SRC: u64 = 0x80;
const EDU_DMA_DST: u64 = 0x88;
const EDU_DMA_COUNT: u64 = 0x90;
const EDU_DMA_CMD: u64 = 0x98;
const EDU_BUF: u64 = 0x40000; // the device's own 4 KiB buffer, in its address space

static EDU_MMIO: AtomicU64 = AtomicU64::new(0);

fn edu() -> (pci::Device, DmaDevice) {
    let d = pci::find(0x1234, 0x11E8).expect("no edu device");
    if EDU_MMIO.load(Ordering::Relaxed) == 0 {
        d.enable_bus_master();
        let Some(Bar::Memory { addr, .. }) = d.bar_info(0) else { panic!("edu BAR0") };
        EDU_MMIO.store(rust_os::vmm::ioremap(addr, 4096, rust_os::pat::CacheType::Uncached).unwrap(), Ordering::Relaxed);
    }
    // Tests run in name order: make sure edu is translated (not blocked) whichever is first.
    if !iommu::units().is_empty() { let _ = iommu::domain_for(&d); }
    (d, DmaDevice::new("edu", Some(d)).with_mask_bits(28)) // edu clamps DMA addresses to 28 bits
}

fn edu_w64(r: u64, v: u64) { unsafe { write_volatile((EDU_MMIO.load(Ordering::Relaxed) + r) as *mut u64, v) } }
fn edu_r32(r: u64) -> u32 { unsafe { read_volatile((EDU_MMIO.load(Ordering::Relaxed) + r) as *const u32) } }

/// One edu DMA: `to_device` copies `len` bytes from bus address `bus` into the edu
/// buffer, otherwise from the edu buffer to `bus`. Polled (no interrupt).
fn edu_dma(bus: u64, len: u64, to_device: bool) {
    if to_device { edu_w64(EDU_DMA_SRC, bus); edu_w64(EDU_DMA_DST, EDU_BUF); }
    else { edu_w64(EDU_DMA_SRC, EDU_BUF); edu_w64(EDU_DMA_DST, bus); }
    edu_w64(EDU_DMA_COUNT, len);
    edu_w64(EDU_DMA_CMD, 1 | if to_device { 0 } else { 2 });
    assert!(wait_for(|| edu_r32(EDU_DMA_CMD) & 1 == 0), "edu DMA did not finish");
}

#[test_case]
fn edu_dma_round_trip_through_its_domain() {
    let (d, dev) = edu();
    let (a, a_bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    let (b, b_bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    let dom = iommu::domain_for(&d).expect("edu has a translated domain");
    for (v, bus) in [(a, a_bus), (b, b_bus)] {
        assert_ne!(bus, v - memory::phys_offset(), "bus address is an I/O address, not the physical one");
        assert!(bus + 4096 <= 1 << 28, "below the 28-bit mask: {:#x}", bus);
        assert_eq!(dom.translate(bus), Some((v - memory::phys_offset(), true, true)));
    }
    let sa = unsafe { core::slice::from_raw_parts_mut(a as *mut u8, 4096) };
    let sb = unsafe { core::slice::from_raw_parts_mut(b as *mut u8, 4096) };
    for (i, x) in sa.iter_mut().enumerate() { *x = (i * 13 % 256) as u8; }
    let f0 = amd::IO_PAGE_FAULTS.load(Ordering::Relaxed);
    edu_dma(a_bus, 4096, true);
    edu_dma(b_bus, 4096, false);
    assert!(sa == sb, "data went RAM -> edu -> RAM through the IOMMU");
    assert_eq!(amd::IO_PAGE_FAULTS.load(Ordering::Relaxed), f0);
    dma::dma_free_coherent(&dev, a, a_bus, 4096);
    dma::dma_free_coherent(&dev, b, b_bus, 4096);
    assert_eq!(dom.translate(a_bus), None);
    assert_eq!(dom.used_pages(), 0);
}

/// A page of RAM below 256 MiB (edu's reach), filled with `fill`: (virt, phys).
fn low_page(fill: u8) -> (u64, u64) {
    let phys = rust_os::frame::alloc_contiguous_below(1, 1 << 28).expect("a page below 256 MiB").as_u64();
    let virt = memory::phys_offset() + phys;
    unsafe { core::ptr::write_bytes(virt as *mut u8, fill, 4096) };
    (virt, phys)
}

fn page_is(virt: u64, x: u8) -> bool { unsafe { core::slice::from_raw_parts(virt as *const u8, 4096) }.iter().all(|&b| b == x) }

// QEMU's AMD-Vi logs no events at all: amdvi_log_event() returns early because
// amdvi_test_mask() is `reg | mask` (always true) in QEMU 10.0. Real IOMMUs log
// IO_PAGE_FAULT for all of the blocked DMA below. So blocked DMA is checked by looking at
// the memory; events are checked only if they arrive.

#[test_case]
fn dma_to_an_unmapped_address_is_blocked() {
    let (d, _) = edu();
    let dom = iommu::domain_for(&d).unwrap();
    let (v, phys) = low_page(0x55);
    assert_eq!(dom.translate(phys), None, "not mapped for edu");
    // Without an IOMMU this would land: the bus address is the page's physical address.
    edu_dma(phys, 4096, false);
    assert!(page_is(v, 0x55), "DMA to an unmapped I/O address reached RAM");
    rust_os::frame::free_frame(x86_64::PhysAddr::new(phys));
}

#[test_case]
fn unmap_revokes_access() {
    let (_, dev) = edu();
    let mut buf = vec![0u8; 4096 * 2];
    let p = (buf.as_mut_ptr() as u64 + 4095) & !4095; // a page of heap (one 2 MiB heap page)
    let bus = dma::dma_map_single(&dev, p, 4096, Direction::FromDevice).unwrap();
    unsafe { core::ptr::write_bytes(p as *mut u8, 0x55, 4096) };
    // Fill edu's buffer with a known pattern first (from a coherent page).
    let (src, src_bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    unsafe { core::ptr::write_bytes(src as *mut u8, 0xC3, 4096) };
    edu_dma(src_bus, 4096, true);
    edu_dma(bus, 4096, false);
    assert!(unsafe { core::slice::from_raw_parts(p as *const u8, 4096) }.iter().all(|&x| x == 0xC3), "mapped: DMA lands");
    dma::dma_unmap_single(&dev, bus, 4096, Direction::FromDevice);
    unsafe { core::ptr::write_bytes(p as *mut u8, 0x55, 4096) };
    // The IOMMU translated (and cached) `bus` a moment ago; only an IOTLB flush stops this.
    edu_dma(bus, 4096, false);
    assert!(page_is(p, 0x55), "unmapped: memory untouched");
    dma::dma_free_coherent(&dev, src, src_bus, 4096);
    drop(buf);
}

#[test_case]
fn to_device_mappings_are_read_only() {
    let (d, dev) = edu();
    let buf = vec![0x77u8; 4096 * 2];
    let p = (buf.as_ptr() as u64 + 4095) & !4095;
    let bus = dma::dma_map_single(&dev, p, 4096, Direction::ToDevice).unwrap();
    assert_eq!(iommu::domain_for(&d).unwrap().translate(bus).map(|t| (t.1, t.2)), Some((true, false)));
    // Reading is fine; writing is blocked.
    let (src, src_bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    edu_dma(bus, 4096, true);
    edu_dma(src_bus, 4096, false);
    assert!(page_is(src, 0x77), "edu read the read-only buffer");
    unsafe { core::ptr::write_bytes(src as *mut u8, 0x31, 4096) };
    edu_dma(src_bus, 4096, true);
    edu_dma(bus, 4096, false);
    dma::dma_free_coherent(&dev, src, src_bus, 4096);
    assert!(unsafe { core::slice::from_raw_parts(p as *const u8, 4096) }.iter().all(|&x| x == 0x77));
    dma::dma_unmap_single(&dev, bus, 4096, Direction::ToDevice);
    drop(buf);
}

#[test_case]
fn scatter_gather_is_one_run_of_io_addresses() {
    let (d, dev) = edu();
    let dev = dev.with_max_segment(1 << 20);
    let dom = iommu::domain_for(&d).unwrap();
    let used0 = dom.used_pages();
    let mapped0 = iommu::mapped_pages();
    // vmalloc: physically scattered pages.
    let n = 37 * 4096 + 100;
    let p = rust_os::vmm::vmalloc(n + 4096).unwrap();
    for _ in 0..200 {
        let sg = dma::dma_map_sg(&dev, p as u64 + 100, n, Direction::Bidirectional).unwrap();
        assert_eq!(sg.entries.len(), 1, "contiguous I/O addresses merge: {:?}", &sg.entries[..sg.entries.len().min(4)]);
        assert_eq!((sg.entries[0].bus & 0xFFF, sg.total), (100, n as u64));
        for page in 0..38u64 {
            let va = p as u64 + 100 + page * 4096;
            let pa = memory::kernel_virt_to_phys(va & !0xFFF).unwrap();
            assert_eq!(dom.translate((sg.entries[0].bus & !0xFFF) + page * 4096).map(|t| t.0), Some(pa));
        }
        dma::dma_unmap_sg(&dev, &sg, Direction::Bidirectional);
    }
    rust_os::vmm::vfree(p);
    assert_eq!(dom.used_pages(), used0, "I/O addresses all given back");
    assert_eq!(iommu::mapped_pages(), mapped0, "page table entries all cleared");
    // A device's boundary still splits the run: 64 KiB windows.
    let dev64 = DmaDevice::new("edu", Some(d)).with_mask_bits(28).with_boundary(1 << 16).with_max_segment(1 << 20);
    let v: Vec<u8> = vec![0; 300 * 1024];
    let sg = dma::dma_map_sg(&dev64, v.as_ptr() as u64, v.len(), Direction::ToDevice).unwrap();
    assert!(sg.entries.iter().all(|e| e.bus >> 16 == (e.bus + e.len as u64 - 1) >> 16), "{:?}", sg.entries);
    assert!(sg.entries.len() >= 5);
    dma::dma_unmap_sg(&dev64, &sg, Direction::ToDevice);
}

#[test_case]
fn bad_device_table_entry_blocks_and_is_reported() {
    let (d, _) = edu();
    let u = &iommu::units()[0];
    let id = iommu::devid(&d);
    let good = u.dte(id);
    let (irqs0, e0) = (iommu::EVENT_IRQS.load(Ordering::Relaxed), amd::EVENTS.load(Ordering::Relaxed));
    u.set_dte(id, [good[0] | 1 << 63, good[1]]); // DTE bit 63 is reserved
    let (v, phys) = low_page(0x66);
    edu_dma(phys, 64, false);
    assert!(page_is(v, 0x66), "DMA through an illegal device table entry landed");
    // ILLEGAL_DEV_TABLE_ENTRY over the event MSI (not from QEMU 10.0: see above).
    if wait_for(|| amd::EVENTS.load(Ordering::Relaxed) > e0) {
        let e = *amd::recent_events().last().unwrap();
        assert_eq!((e.code, e.devid), (1, id), "{:?}", e);
        assert!(iommu::EVENT_IRQS.load(Ordering::Relaxed) > irqs0, "the event came with an interrupt");
    } else {
        serial_println!("[iommu] no event logged (QEMU's AMD-Vi never logs any)");
    }
    u.set_dte(id, good);
    rust_os::frame::free_frame(x86_64::PhysAddr::new(phys));
}

#[test_case]
fn passthrough_and_detach() {
    let (d, dev) = edu();
    let (v, bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    dma::dma_free_coherent(&dev, v, bus, 4096);
    // Identity: bus address = physical address, nothing translated.
    iommu::set_identity(&d);
    assert!(iommu::domain_for(&d).is_none());
    let (v, bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    assert_eq!(bus, v - memory::phys_offset());
    unsafe { core::ptr::write_bytes(v as *mut u8, 0x9A, 4096) };
    edu_dma(bus, 4096, true);
    unsafe { core::ptr::write_bytes(v as *mut u8, 0, 4096) };
    edu_dma(bus, 4096, false);
    assert!(page_is(v, 0x9A));
    dma::dma_free_coherent(&dev, v, bus, 4096);
    // Detached (everything freed first): blocked. (Real IOMMUs log blocked DMA as a page
    // fault; QEMU's drops it silently, so look at the memory.)
    iommu::detach(&d);
    let (v, phys) = low_page(0x11);
    edu_dma(phys, 4096, false);
    assert!(page_is(v, 0x11), "blocked DMA landed");
    rust_os::frame::free_frame(x86_64::PhysAddr::new(phys));
    // Back to a (new) translated domain on the next DMA API call.
    let (v, bus) = dma::dma_alloc_coherent(&dev, 4096, false).unwrap();
    assert!(iommu::domain_for(&d).is_some());
    dma::dma_free_coherent(&dev, v, bus, 4096);
}

// ---------- real drivers ----------

#[test_case]
fn drivers_work_through_the_iommu() {
    let f0 = amd::IO_PAGE_FAULTS.load(Ordering::Relaxed);
    let e0 = amd::EVENTS.load(Ordering::Relaxed);
    // AHCI (boot disk + test disk) and NVMe (a scratch namespace).
    rust_os::block::probe();
    let disks = rust_os::block::devices();
    let names: Vec<_> = disks.iter().map(|d| d.name()).collect();
    serial_println!("[iommu] disks: {:?}", names);
    let data = disks.iter().find(|d| d.name() == "ahci0p1").expect("AHCI test disk");
    let mut b = vec![0u8; 64 * 1024];
    data.read(0, &mut b).unwrap();
    assert_eq!(u16::from_le_bytes([b[1024 + 56], b[1024 + 57]]), 0xEF53, "ext2 superblock read by AHCI DMA");
    let nvme = disks.iter().find(|d| d.name().starts_with("nvme")).expect("NVMe disk");
    let pat: Vec<u8> = (0..256 * 1024).map(|i| (i * 31 % 253) as u8).collect();
    nvme.write(8, &pat).unwrap();
    let mut back = vec![0u8; pat.len()];
    nvme.read(8, &mut back).unwrap();
    assert!(back == pat, "NVMe write + read back (PRP lists)");
    for (v, id) in [(0x8086, 0x2922), (0x1B36, 0x0010)] {
        let p = pci::find(v, id).unwrap();
        assert!(iommu::domain_for(&p).is_some(), "{:04x}:{:04x} translated", v, id);
    }
    // xHCI and HD Audio bring up their rings.
    serial_println!("[iommu] usb: {}", rust_os::drivers::usb::init());
    serial_println!("[iommu] sound: {}", rust_os::drivers::sound::init());
    // e1000: DHCP over DMA rings.
    let net = rust_os::net::init().expect("network");
    serial_println!("[iommu] net: {}", net);
    let e1000 = pci::find(0x8086, 0x100E).expect("e1000");
    assert!(iommu::domain_for(&e1000).is_some());
    iommu::poll_events();
    assert_eq!(amd::EVENTS.load(Ordering::Relaxed), e0, "no IOMMU events: {:?}", amd::recent_events());
    assert_eq!(amd::IO_PAGE_FAULTS.load(Ordering::Relaxed), f0);
}
