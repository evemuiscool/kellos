//! AHCI on q35 (QEMU's ICH9): the boot image is on port 0, the test disk (a snapshot)
//! on port 1. Also the BlockDevice layer's read-only enforcement.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};
use rust_os::block::{self, BlockDevice, BlockDriver, DiskKind};
use rust_os::drivers::block::ahci;
use rust_os::{entry_point, frame, serial_println, vmm, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    block::probe();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn disk(name: &str) -> Arc<BlockDevice> {
    block::devices().into_iter().find(|d| d.name() == name).unwrap_or_else(|| panic!("no {}", name))
}

#[test_case]
fn finds_both_disks_with_identify() {
    let boot = disk("ahci0p0");
    let data = disk("ahci0p1");
    assert!(data.model().starts_with("QEMU HARDDISK"), "model {:?}", data.model());
    // 256 MiB from mkdisk.sh, more once tools/install-*.sh have grown it.
    assert!(data.sectors() >= (256 << 20) / 512, "test disk is {} sectors, want at least 256 MiB", data.sectors());
    assert!(boot.sectors() > 0);
    assert!(!data.read_only(), "QEMU disks are writable");
    // The boot image is GPT (protective MBR + "EFI PART" header) or MBR (BIOS).
    let mut s = vec![0u8; 1024];
    boot.read(0, &mut s).unwrap();
    assert_eq!(&s[510..512], &[0x55, 0xAA], "boot sector signature");
    assert!(block::devices().iter().all(|d| !d.name().starts_with("ata")), "q35 has no legacy IDE");
}

#[test_case]
fn ext2_mounts_from_ahci() {
    let desc = rust_os::ext2::init().expect("test disk did not mount");
    assert!(desc.contains("on ahci0p1 (EmulatedDisk)"), "{}", desc);
}

/// A vmalloc buffer whose pages are physically scattered.
fn scattered_vmalloc(pages: usize) -> *mut u8 {
    let block = frame::alloc_pages(9, frame::Zone::Any).unwrap(); // 512 frames
    for i in (0..512).step_by(2) { frame::free_frame(block + i * 4096u64); }
    let p = vmm::vmalloc(pages * 4096).unwrap();
    for i in (1..512).step_by(2) { frame::free_frame(block + i * 4096u64); }
    p
}

#[test_case]
fn dma_read_write_with_msi() {
    let d = disk("ahci0p1");
    let n = 1200 * 512; // > 1024 sectors: two commands, ~150 PRD entries
    let buf = scattered_vmalloc(n / 4096 + 1);
    let b = unsafe { core::slice::from_raw_parts_mut(buf, n) };
    let (irq0, cmd0) = (ahci::IRQS.load(Ordering::Relaxed), ahci::COMMANDS.load(Ordering::Relaxed));
    d.read(0, b).unwrap();
    assert_eq!(u16::from_le_bytes([b[1024 + 56], b[1024 + 57]]), 0xEF53, "ext2 superblock magic");
    // Pattern near the end of the (snapshot) disk, read back into another buffer.
    let lba = d.sectors() - 1200;
    for (i, x) in b.iter_mut().enumerate() { *x = (i * 7 % 251) as u8; }
    d.write(lba, b).unwrap();
    let mut back = vec![0u8; n];
    d.read(lba, &mut back).unwrap();
    assert!(back[..] == b[..], "write did not land");
    vmm::vfree(buf);
    let cmds = ahci::COMMANDS.load(Ordering::Relaxed) - cmd0;
    let irqs = ahci::IRQS.load(Ordering::Relaxed) - irq0;
    serial_println!("[ahci] {} commands, {} interrupts", cmds, irqs);
    assert!(cmds >= 7, "read 2 + write 2 + flush + read 2");
    assert!(irqs >= cmds, "every command completes with an MSI");
}

#[test_case]
fn odd_buffers_use_the_bounce_buffer() {
    let d = disk("ahci0p1");
    let mut a = vec![0u8; 8 * 512 + 1];
    let mut b = vec![0u8; 8 * 512];
    let bounced = ahci::BOUNCED.load(Ordering::Relaxed);
    d.read(0, &mut a[1..]).unwrap(); // odd address: the HBA needs word alignment
    assert!(ahci::BOUNCED.load(Ordering::Relaxed) > bounced);
    d.read(0, &mut b).unwrap();
    assert!(a[1..] == b[..]);
}

#[test_case]
fn bounds_are_checked() {
    let d = disk("ahci0p1");
    let mut b = vec![0u8; 1024];
    assert!(d.read_checked(d.sectors() - 1, &mut b).is_err());
    assert!(d.write(d.sectors(), &b[..512]).is_err());
}

/// A driver that counts the writes that reach it.
struct Probe { kind: DiskKind, writes: AtomicU64 }
impl BlockDriver for Probe {
    fn name(&self) -> String { "probe".into() }
    fn sectors(&self) -> u64 { 100 }
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), &'static str> { Ok(()) }
    fn write_sectors(&self, _: u64, _: &[u8]) -> Result<(), &'static str> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn kind(&self) -> DiskKind { self.kind }
}

#[test_case]
fn read_only_devices_refuse_writes_in_the_block_layer() {
    use rust_os::block::SIMULATE_BARE_METAL;
    // Under QEMU (a hypervisor) real-disk drivers may write; on bare metal only with
    // the `real-disk-writes` feature.
    assert!(block::under_hypervisor());
    assert!(block::real_disk_writes_allowed());
    let phys = Arc::new(Probe { kind: DiskKind::Physical, writes: AtomicU64::new(0) });
    BlockDevice::new(phys.clone(), false).write(0, &[0u8; 512]).unwrap();
    assert_eq!(phys.writes.load(Ordering::Relaxed), 1);
    // "Bare metal": a physical disk is read-only and the driver never sees the write.
    SIMULATE_BARE_METAL.store(true, Ordering::Relaxed);
    assert!(!block::under_hypervisor());
    assert_eq!(block::real_disk_writes_allowed(), cfg!(feature = "real-disk-writes"));
    let ro = BlockDevice::new(phys.clone(), false);
    assert!(ro.read_only());
    let refused = block::WRITES_REFUSED.load(Ordering::Relaxed);
    assert_eq!(ro.write(0, &[0u8; 512]), Err("device is read-only"));
    assert_eq!(phys.writes.load(Ordering::Relaxed), 1, "the write reached the driver");
    assert_eq!(block::WRITES_REFUSED.load(Ordering::Relaxed), refused + 1);
    // The RAM disk stays writable; a partition inherits its disk's flag.
    let ram = Arc::new(Probe { kind: DiskKind::Ram, writes: AtomicU64::new(0) });
    BlockDevice::new(ram.clone(), false).write(0, &[0u8; 512]).unwrap();
    assert_eq!(ram.writes.load(Ordering::Relaxed), 1);
    let part = Arc::new(Probe { kind: DiskKind::Partition, writes: AtomicU64::new(0) });
    assert!(BlockDevice::new(part.clone(), true).write(0, &[0u8; 512]).is_err());
    // The test disk would not be mounted on bare metal (not a RAM disk or RUSTOS partition).
    assert_eq!(rust_os::ext2::mount_source(&disk("ahci0p1")), None);
    SIMULATE_BARE_METAL.store(false, Ordering::Relaxed);
    assert_eq!(rust_os::ext2::mount_source(&disk("ahci0p1")), Some(rust_os::ext2::MountSource::EmulatedDisk));
}
