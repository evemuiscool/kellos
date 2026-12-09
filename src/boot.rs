//! Hand-over from the bootloader (bootloader 0.11, UEFI or BIOS).
//!
//! `BOOTLOADER_CONFIG` pins every mapping the bootloader creates in the kernel's
//! address space, so nothing it puts there can land in a PML4 slot the kernel or user
//! space uses (the full slot map is in memory.rs):
//!
//! | what                         | where                            | PML4 slot |
//! |------------------------------|----------------------------------|-----------|
//! | physical memory map          | 0xFFFF_8000_0000_0000            | 256..     |
//! | BootInfo + memory map        | 0xFFFF_E000_0000_0000            | 448       |
//! | boot framebuffer (replaced by a WC ioremap, then unmapped) | 0xFFFF_E080_0000_0000 | 449 |
//! | ramdisk                      | 0xFFFF_E100_0000_0000            | 450       |
//! | anything else "dynamic"      | 0xFFFF_E180_0000_0000..          | 451..459  |
//! | kernel stack (guard page + 512 KiB) | 0xFFFF_FF80_0000_0000     | 511       |
//! | kernel image (linked there, non-PIE, code-model=kernel) | 0xFFFF_FFFF_8000_0000 | 511 |
//!
//! The only low mappings the bootloader leaves are identity maps of its context-switch
//! page and its GDT frame (PML4[0]); `memory::init` drops them once our own GDT is
//! loaded, so PML4[0] belongs to user space alone.
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::info::{FrameBufferInfo, MemoryRegion};
use bootloader_api::BootInfo;

pub use bootloader_api::entry_point;

pub const PHYS_OFFSET: u64 = 0xFFFF_8000_0000_0000;
pub const KERNEL_STACK: u64 = 0xFFFF_FF80_0000_0000;
pub const KERNEL_STACK_SIZE: u64 = 512 * 1024;
pub const BOOT_INFO_SLOT: usize = 448;
pub const BOOT_FB_SLOT: usize = 449;
pub const RAMDISK_SLOT: usize = 450;
pub const DYNAMIC_SLOTS: core::ops::Range<usize> = 451..460;
/// Where the kernel is linked (x86_64-rust_os.json: --image-base).
pub const KERNEL_BASE: u64 = 0xFFFF_FFFF_8000_0000;

const fn slot(n: usize) -> u64 { 0xFFFF_0000_0000_0000 | (n as u64) << 39 }

/// Every kernel and test binary passes this to `entry_point!`.
pub const BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut c = BootloaderConfig::new_default();
    c.mappings.physical_memory = Some(Mapping::FixedAddress(PHYS_OFFSET));
    c.mappings.kernel_stack = Mapping::FixedAddress(KERNEL_STACK);
    c.kernel_stack_size = KERNEL_STACK_SIZE;
    c.mappings.boot_info = Mapping::FixedAddress(slot(BOOT_INFO_SLOT));
    c.mappings.framebuffer = Mapping::FixedAddress(slot(BOOT_FB_SLOT));
    c.mappings.ramdisk_memory = Mapping::FixedAddress(slot(RAMDISK_SLOT));
    c.mappings.dynamic_range_start = Some(slot(DYNAMIC_SLOTS.start));
    c.mappings.dynamic_range_end = Some(slot(DYNAMIC_SLOTS.end) - 0x1000);
    c.mappings.aslr = false;
    c
};

/// What the kernel keeps from `BootInfo` (BootInfo itself stays mapped in slot 448).
pub struct Handover {
    pub memory_regions: &'static [MemoryRegion],
    pub framebuffer: Option<(u64, FrameBufferInfo)>,
    pub rsdp: Option<u64>,
    pub ramdisk: Option<(u64, u64)>,
    pub kernel_phys: u64,
    pub kernel_len: u64,
}

static HANDOVER: spin::Once<Handover> = spin::Once::new();

/// Record the boot information. Idempotent: the first call wins.
pub fn take(bi: &'static BootInfo) -> &'static Handover {
    HANDOVER.call_once(|| {
        let phys = bi.physical_memory_offset.into_option();
        assert_eq!(phys, Some(PHYS_OFFSET), "bootloader ignored the physical-memory offset");
        Handover {
            memory_regions: &bi.memory_regions,
            framebuffer: bi.framebuffer.as_ref().map(|f| (f.buffer().as_ptr() as u64, f.info())),
            rsdp: bi.rsdp_addr.into_option(),
            ramdisk: bi.ramdisk_addr.into_option().map(|a| (a, bi.ramdisk_len)),
            kernel_phys: bi.kernel_addr,
            kernel_len: bi.kernel_len,
        }
    })
}

pub fn handover() -> Option<&'static Handover> { HANDOVER.get() }

/// Booted through UEFI: only a UEFI memory map has firmware-specific region types.
pub fn booted_uefi() -> bool {
    handover().is_some_and(|h| h.memory_regions.iter()
        .any(|r| matches!(r.kind, bootloader_api::info::MemoryRegionKind::UnknownUefi(_))))
}
