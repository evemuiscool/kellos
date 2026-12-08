//! The RAM disk: an image file the bootloader loaded into memory (bootloader 0.11's
//! `ramdisk` feature; `tools/image-builder --ramdisk`). It is a `BlockDevice` like any
//! disk ("ram0") and, holding ext2, is what `/disk` is on real hardware: the machine's
//! own disks stay read-only (block.rs), so all writable data lives here. Writes change
//! memory only; they are gone after a reboot.
//!
//! The bootloader maps it at PML4 slot 450 (boot.rs) and reports its frames as used, so
//! the frame allocator never hands them out.
use crate::block::{self, BlockDriver, DiskKind, SECTOR};
use alloc::string::String;
use alloc::sync::Arc;

pub struct RamDisk { base: u64, len: u64 }

impl BlockDriver for RamDisk {
    fn name(&self) -> String { "ram0".into() }
    fn sectors(&self) -> u64 { self.len / SECTOR as u64 }
    fn kind(&self) -> DiskKind { DiskKind::Ram }
    fn model(&self) -> String { "bootloader ramdisk".into() }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        let off = lba * SECTOR as u64;
        unsafe { core::ptr::copy_nonoverlapping((self.base + off) as *const u8, buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        let off = lba * SECTOR as u64;
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (self.base + off) as *mut u8, data.len()) };
        Ok(())
    }
}

/// Register the RAM disk if the bootloader loaded one.
pub fn probe() {
    match crate::boot::handover().and_then(|h| h.ramdisk) {
        Some((base, len)) if len >= SECTOR as u64 => {
            crate::serial_println!("[ramdisk] {} KiB at {:#x}", len >> 10, base);
            block::register(Arc::new(RamDisk { base, len }));
        }
        _ => crate::serial_println!("[ramdisk] none loaded"),
    }
}
