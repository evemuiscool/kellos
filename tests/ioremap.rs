//! ioremap: cache types, the >4 GiB case, the physical-map alias, and the Phase 1
//! device mappings living in the ioremap region.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use core::ptr::{read_volatile, write_volatile};
use kellos::memory::{self, pte};
use kellos::pat::CacheType;
use kellos::{pci, serial_println, vmm};
use x86_64::instructions::port::Port;

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// Cache type of the kernel mapping of `va`.
fn mapped_type(va: u64) -> Option<CacheType> {
    let (e, level) = memory::kernel_leaf_entry(va)?;
    CacheType::from_pte(unsafe { *e }, level > 1)
}

fn in_ioremap_region(va: u64) -> bool {
    let b = memory::slot_base(memory::IOREMAP_SLOT);
    (b..b + memory::SLOT_SIZE).contains(&va)
}

#[test_case]
fn phase1_mappings_use_ioremap_uncached() {
    let lapic = kellos::lapic::virt_base();
    assert!(in_ioremap_region(lapic), "LAPIC at {:#x}", lapic);
    assert_eq!(kellos::vmm::ioremap_info(lapic), Some((kellos::lapic::phys_base(), CacheType::Uncached)));
    assert_eq!(mapped_type(lapic), Some(CacheType::Uncached));
    assert_eq!(memory::kernel_virt_to_phys(lapic), Some(kellos::lapic::phys_base()));
    // The old fixed MMIO window (PML4 slot 136) is gone.
    assert!(memory::kernel_virt_to_phys(0x4445_0000_0000).is_none());
}

#[test_case]
fn ioremap_refuses_ram_and_conflicting_types() {
    assert_eq!(vmm::ioremap(0x10_0000, 4096, CacheType::Uncached), Err("ioremap of RAM"));
    let lapic = kellos::lapic::phys_base();
    assert!(vmm::ioremap(lapic, 4096, CacheType::WriteCombining).is_err(), "LAPIC is mapped UC already");
    // Same type again is fine (a second mapping), and it can be unmapped.
    let v = vmm::ioremap(lapic, 4096, CacheType::Uncached).unwrap();
    assert_eq!(unsafe { read_volatile((v + 0x30) as *const u32) } & 0xFF, 0x14, "LAPIC version via the 2nd mapping");
    vmm::iounmap(v);
    assert!(memory::kernel_virt_to_phys(v).is_none());
}

#[test_case]
fn physmap_alias_of_mmio_is_not_write_back() {
    let lapic = kellos::lapic::phys_base();
    let alias = memory::phys_offset() + lapic;
    let t = mapped_type(alias).expect("the physical map covers the LAPIC");
    assert!(t == CacheType::UncachedMinus || t == CacheType::Uncached, "alias is {:?}", t);
    // RAM stays write-back.
    assert_eq!(mapped_type(memory::phys_offset() + 0x20_0000), Some(CacheType::WriteBack));
}

// ---- WC: the QEMU standard VGA (1234:1111) linear framebuffer ----

const VBE_INDEX: u16 = 0x1CE;
const VBE_DATA: u16 = 0x1CF;

fn vbe_write(index: u16, v: u16) {
    unsafe {
        Port::<u16>::new(VBE_INDEX).write(index);
        Port::<u16>::new(VBE_DATA).write(v);
    }
}
fn vbe_read(index: u16) -> u16 {
    unsafe {
        Port::<u16>::new(VBE_INDEX).write(index);
        Port::<u16>::new(VBE_DATA).read()
    }
}

#[test_case]
fn framebuffer_write_combining() {
    let vga = pci::find(0x1234, 0x1111).expect("no QEMU std VGA (1234:1111)");
    vga.enable_bus_master(); // memory decoding on
    let id = vbe_read(0);
    assert!((0xB0C0..=0xB0CF).contains(&id), "Bochs VBE id {:#x}", id);
    let (w, h) = (640u64, 480u64);
    // The console owns the start of VRAM (and has it mapped WC): draw at an offset
    // past it, shown via the Y offset, and put the console's mode back afterwards.
    let saved: [u16; 4] = [vbe_read(1), vbe_read(2), vbe_read(3), vbe_read(4)];
    let first_row = 3280u64; // 3280 * 640 * 4 = 0x80_2000: page aligned, past the console
    let lfb = vga.bar_address(0).expect("BAR0") + first_row * w * 4;
    vbe_write(4, 0); // disable
    vbe_write(1, w as u16);
    vbe_write(2, h as u16);
    vbe_write(3, 32);
    vbe_write(4, 0x01 | 0x40 | 0x80); // enable | linear framebuffer | don't clear VRAM
    vbe_write(9, first_row as u16); // Y offset
    let size = w * h * 4;
    let fb = vmm::ioremap(lfb, size, CacheType::WriteCombining).expect("ioremap WC");
    assert_eq!(mapped_type(fb), Some(CacheType::WriteCombining));
    let (e, _) = memory::kernel_leaf_entry(fb).unwrap();
    assert_eq!(unsafe { *e } & (pte::PWT | pte::PCD | pte::PAT_4K), pte::PWT, "WC = PAT index 1");

    let pixel = |x: u64, y: u64| -> u32 { (((x * 255 / w) as u32) << 16) | (((y * 255 / h) as u32) << 8) | (((x ^ y) & 0xFF) as u32) };
    let t0 = unsafe { core::arch::x86_64::_rdtsc() };
    for y in 0..h {
        for x in 0..w {
            unsafe { write_volatile((fb + (y * w + x) * 4) as *mut u32, pixel(x, y)) };
        }
    }
    unsafe { core::arch::asm!("sfence", options(nostack)) }; // drain the WC buffers
    let wc_cycles = unsafe { core::arch::x86_64::_rdtsc() } - t0;
    let mut bad = 0;
    for y in (0..h).step_by(7) {
        for x in (0..w).step_by(3) {
            if unsafe { read_volatile((fb + (y * w + x) * 4) as *const u32) } != pixel(x, y) { bad += 1; }
        }
    }
    assert_eq!(bad, 0, "framebuffer read-back mismatches");

    // Same writes through a UC mapping, for comparison (TCG doesn't model caches, so
    // expect no difference under QEMU; on hardware WC is many times faster).
    vmm::iounmap(fb);
    let uc = vmm::ioremap(lfb, size, CacheType::Uncached).unwrap();
    let t0 = unsafe { core::arch::x86_64::_rdtsc() };
    for i in 0..w * h { unsafe { write_volatile((uc + i * 4) as *mut u32, 0x00FF_FFFF - pixel(i % w, i / w)) }; }
    let uc_cycles = unsafe { core::arch::x86_64::_rdtsc() } - t0;
    vmm::iounmap(uc);
    // Asking for WC where a UC- mapping exists gives UC-, as on Linux (its bochs driver).
    let minus = vmm::ioremap(lfb, size, CacheType::UncachedMinus).unwrap();
    let settled = vmm::ioremap(lfb, 4096, CacheType::WriteCombining).expect("WC over UC-");
    assert_eq!(mapped_type(settled), Some(CacheType::UncachedMinus));
    vmm::iounmap(settled);
    vmm::iounmap(minus);
    // Leave the test pattern on screen for anyone taking a screendump.
    let fb = vmm::ioremap(lfb, size, CacheType::WriteCombining).unwrap();
    for y in 0..h { for x in 0..w { unsafe { write_volatile((fb + (y * w + x) * 4) as *mut u32, pixel(x, y)) }; } }
    unsafe { core::arch::asm!("sfence", options(nostack)) };
    serial_println!("[ioremap] LFB {:#x}: 1.2 MB written WC in {} Mcycles, UC in {} Mcycles", lfb, wc_cycles / 1_000_000, uc_cycles / 1_000_000);
    if let Some(ms) = option_env!("SCREENSHOT_PAUSE_MS") {
        let ms: u64 = ms.parse().unwrap_or(0);
        serial_println!("[ioremap] pattern drawn; pausing {} ms for a screendump", ms);
        let end = unsafe { core::arch::x86_64::_rdtsc() } + ms * kellos::time::tsc_mhz() * 1000;
        while unsafe { core::arch::x86_64::_rdtsc() } < end { core::hint::spin_loop(); }
    }
    vmm::iounmap(fb);
    vbe_write(4, 0);
    for (i, v) in saved.iter().enumerate().take(3) { vbe_write(i as u16 + 1, *v); }
    vbe_write(9, 0);
    vbe_write(4, saved[3] | 0x80);
}

// ---- above 4 GiB: move the NVMe controller's 64-bit BAR0 to 64 GiB ----

#[test_case]
fn ioremap_above_4gib() {
    let nvme = pci::find(0x1b36, 0x0010).expect("no QEMU NVMe controller");
    let bar0 = nvme.bar(0);
    assert_eq!(bar0 & 0x6, 0x4, "NVMe BAR0 should be 64-bit");
    let low = nvme.bar_address(0).unwrap();
    nvme.enable_bus_master();
    let v_low = vmm::ioremap(low, 0x1000, CacheType::Uncached).unwrap();
    let vs = unsafe { read_volatile((v_low + 0x08) as *const u32) };
    let cap = unsafe { read_volatile(v_low as *const u64) };
    vmm::iounmap(v_low);
    assert!(vs >= 0x0001_0000, "NVMe VS {:#x}", vs);

    let high: u64 = 64 << 30;
    let cmd = nvme.command();
    nvme.set_command(cmd & !0x2); // memory decode off while moving the BAR
    nvme.write(0x10, (high as u32) | (bar0 & 0xF));
    nvme.write(0x14, (high >> 32) as u32);
    nvme.set_command(cmd | 0x2);
    assert_eq!(nvme.bar_address(0), Some(high));
    let v = vmm::ioremap(high, 0x4000, CacheType::Uncached).expect("ioremap above 4 GiB");
    assert_eq!(memory::kernel_virt_to_phys(v + 0x08), Some(high + 0x08));
    let vs_high = unsafe { read_volatile((v + 0x08) as *const u32) };
    let cap_high = unsafe { read_volatile(v as *const u64) };
    // Its physical-map alias (the map spans ~1 TiB here) was switched away from WB:
    // the MTRRs leave everything above 4 GiB write-back.
    let alias = mapped_type(memory::phys_offset() + high);
    vmm::iounmap(v);
    // Put the BAR back where the firmware had it.
    nvme.set_command(cmd & !0x2);
    nvme.write(0x10, low as u32 | (bar0 & 0xF));
    nvme.write(0x14, (low >> 32) as u32);
    nvme.set_command(cmd);
    serial_println!("[ioremap] NVMe BAR0 moved {:#x} -> {:#x}: VS {:#x} / {:#x}, alias {:?}", low, high, vs, vs_high, alias);
    assert_eq!((vs_high, cap_high), (vs, cap), "registers read through the >4 GiB mapping");
    assert!(matches!(alias, Some(CacheType::UncachedMinus) | None), "alias {:?}", alias);
}

#[test_case]
fn ioremap_huge_pages_and_va_reuse() {
    // ECAM-sized aligned ranges use 2 MiB pages. Use the VGA BAR (16 MiB, aligned).
    let vga = pci::find(0x1234, 0x1111).unwrap();
    let lfb = vga.bar_address(0).unwrap();
    let before = vmm::ioremap_stats();
    let v = vmm::ioremap(lfb, 4 << 20, CacheType::WriteCombining).unwrap_or_else(|e| panic!("ioremap: {}", e));
    assert_eq!(v % (2 << 20), 0);
    let (_, level) = memory::kernel_leaf_entry(v).unwrap();
    assert_eq!(level, 2, "2 MiB page");
    assert_eq!(mapped_type(v), Some(CacheType::WriteCombining));
    assert_eq!(memory::kernel_virt_to_phys(v + 0x12345), Some(lfb + 0x12345));
    vmm::iounmap(v);
    let after = vmm::ioremap_stats();
    assert_eq!(after.allocations, before.allocations);
    assert_eq!(after.free_va, before.free_va, "VA space not returned");
}

/// Firmware-owned memory is not System RAM: drivers may map it, as on Linux (NVIDIA's
/// RM maps the ACPI RSDP; on bare metal it sits in a UEFI ACPI-reclaim region).
#[test_case]
fn ioremap_maps_acpi_tables() {
    let rsdp = kellos::boot::handover().and_then(|h| h.rsdp).expect("bootloader gave an RSDP");
    let v = vmm::ioremap(rsdp, 36, CacheType::WriteBack).expect("ioremap of the RSDP");
    let sig = unsafe { core::slice::from_raw_parts(v as *const u8, 8) };
    assert_eq!(sig, b"RSD PTR ");
    vmm::iounmap(v);
}
