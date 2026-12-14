//! NVMe (QEMU `-device nvme`, see tools/runner.sh): a 512-byte-sector scratch disk, a
//! 4 KiB-sector scratch namespace and a GPT disk with "KELLOS" and "OTHER" partitions.
//! Also the real-hardware safety rule: read-only disks and the ext2 mount policy.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::block::{self, BlockDevice, DiskKind, SIMULATE_BARE_METAL};
use kellos::ext2::{self, MountSource};
use kellos::drivers::block::nvme;
use kellos::{entry_point, frame, serial_println, vmm, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    block::probe();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// Namespace 1 of the controller whose serial number is `serial`.
fn ns(serial: &str) -> Arc<BlockDevice> {
    let c = nvme::controllers().into_iter().find(|c| c.serial == serial).unwrap_or_else(|| panic!("no controller {}", serial));
    let name = alloc::format!("nvme{}n1", c.index);
    block::find(&name).unwrap_or_else(|| panic!("no {}", name))
}

fn scattered_vmalloc(pages: usize) -> *mut u8 {
    let block = frame::alloc_pages(9, frame::Zone::Any).unwrap();
    for i in (0..512).step_by(2) { frame::free_frame(block + i * 4096u64); }
    let p = vmm::vmalloc(pages * 4096).unwrap();
    for i in (1..512).step_by(2) { frame::free_frame(block + i * 4096u64); }
    p
}

#[test_case]
fn controllers_and_namespaces_identify() {
    let cs = nvme::controllers();
    assert!(cs.len() >= 4, "msix + scratch + 4k + gpt controllers, got {}", cs.len());
    assert!(cs.iter().all(|c| c.model.starts_with("QEMU NVMe")), "model");
    let d = ns("kellos-nvme0");
    assert_eq!(d.sectors(), (32 << 20) / 512);
    assert_eq!(d.kind(), DiskKind::Physical);
    assert!(!d.read_only(), "QEMU disks are writable");
    assert_eq!(ns("kellos-nvme4k").sectors(), (16 << 20) / 512);
    // The MSI-X test controller has no namespace and is left disabled.
    let msix = cs.iter().find(|c| c.serial == "kellos-msix").expect("MSI-X test controller");
    let prefix = alloc::format!("nvme{}n", msix.index);
    assert!(block::devices().iter().all(|d| !d.name().starts_with(&prefix)));
}

#[test_case]
fn reads_and_writes_with_prp_lists_and_msix() {
    let d = ns("kellos-nvme0");
    let n = 600 * 512; // 300 KiB: PRP list, two 512 KiB-limited commands are not needed
    let buf = scattered_vmalloc(n / 4096 + 1);
    let b = unsafe { core::slice::from_raw_parts_mut(buf, n) };
    for (i, x) in b.iter_mut().enumerate() { *x = (i * 13 % 251) as u8; }
    let (irq0, cmd0) = (nvme::IRQS.load(Ordering::Relaxed), nvme::COMMANDS.load(Ordering::Relaxed));
    d.write(1000, b).unwrap();
    let mut back = vec![0u8; n];
    d.read(1000, &mut back).unwrap();
    assert!(back[..] == b[..], "data did not round-trip");
    vmm::vfree(buf);
    let cmds = nvme::COMMANDS.load(Ordering::Relaxed) - cmd0;
    let irqs = nvme::IRQS.load(Ordering::Relaxed) - irq0;
    serial_println!("[nvme] {} commands, {} interrupts", cmds, irqs);
    assert!(cmds >= 2, "write + read (writes no longer flush)");
    assert!(irqs >= cmds, "every I/O completion arrives as an MSI-X interrupt");
    // Flushes only on request. (Here: safety_rule_* leaves the controllers unusable.)
    let b = vec![0xA5u8; 8 * 512];
    d.flush().unwrap();
    let f0 = nvme::FLUSHES.load(Ordering::Relaxed);
    for i in 0..8 { d.write(4000 + i * 8, &b).unwrap(); }
    assert_eq!(nvme::FLUSHES.load(Ordering::Relaxed), f0, "a write flushed the cache");
    d.flush().unwrap();
    assert_eq!(nvme::FLUSHES.load(Ordering::Relaxed), f0 + 1, "flush sent no NVMe FLUSH");
    d.flush().unwrap();
    assert_eq!(nvme::FLUSHES.load(Ordering::Relaxed), f0 + 1, "a flush with nothing written since went to the disk");
}

#[test_case]
fn large_transfers_are_split_and_odd_buffers_bounce() {
    let d = ns("kellos-nvme0");
    let n = 3 << 20; // 3 MiB: several commands
    let mut a = vec![0u8; n];
    for (i, x) in a.iter_mut().enumerate() { *x = (i % 253) as u8; }
    d.write(4096, &a).unwrap();
    let mut back = vec![0u8; n];
    d.read(4096, &mut back).unwrap();
    assert!(back == a);
    // A buffer at an odd address can't be a PRP: it goes through the bounce buffer.
    let bounced = nvme::BOUNCED.load(Ordering::Relaxed);
    let mut odd = vec![0u8; 8 * 512 + 1];
    d.read(4096, &mut odd[1..]).unwrap();
    assert!(nvme::BOUNCED.load(Ordering::Relaxed) > bounced);
    assert!(odd[1..] == a[..8 * 512]);
}

#[test_case]
fn four_kib_sector_namespace_does_read_modify_write() {
    let d = ns("kellos-nvme4k");
    let mut before = vec![0u8; 16 * 512];
    for (i, x) in before.iter_mut().enumerate() { *x = (i / 512) as u8 + 1; }
    d.write(0, &before).unwrap(); // two whole 4 KiB blocks
    // Three sectors in the middle of block 0 and into block 1: partial blocks.
    let patch = vec![0xEEu8; 3 * 512];
    d.write(6, &patch).unwrap();
    let mut after = vec![0u8; 16 * 512];
    d.read(0, &mut after).unwrap();
    for s in 0..16 {
        let want = if (6..9).contains(&s) { 0xEE } else { s as u8 + 1 };
        assert!(after[s * 512..(s + 1) * 512].iter().all(|&x| x == want), "sector {}", s);
    }
    let mut one = vec![0u8; 512];
    d.read(9, &mut one).unwrap();
    assert!(one.iter().all(|&x| x == 10));
}

#[test_case]
fn gpt_partitions_are_found_and_only_kellos_is_mountable() {
    let disk = ns("kellos-gpt");
    let p1 = block::find(&alloc::format!("{}-part1", disk.name())).expect("partition 1");
    let p2 = block::find(&alloc::format!("{}-part2", disk.name())).expect("partition 2");
    assert_eq!(p1.gpt_name().as_deref(), Some("KELLOS"));
    assert_eq!(p2.gpt_name().as_deref(), Some("OTHER"));
    assert_eq!((p1.sectors(), p2.sectors()), (32768, 32768));
    // Reads are offset to the partition: each holds its own ext2.
    let fs = ext2::Ext2::mount(p1.clone()).unwrap();
    assert_eq!(fs.label(), "kellos-part");
    assert_eq!(ext2::mount_source(&p1), Some(MountSource::KellosPartition));
    assert_eq!(ext2::mount_source(&p2), None, "a partition not named KELLOS");
    // Out of everything here (test disk on AHCI, scratch NVMe, both partitions), the
    // KELLOS partition wins.
    let (chosen, src) = ext2::choose_device(&block::devices()).expect("something mountable");
    assert_eq!((chosen.name(), src), (p1.name(), MountSource::KellosPartition));
    // A partition can't reach outside itself.
    let mut b = vec![0u8; 1024];
    assert!(p1.read(p1.sectors() - 1, &mut b).is_err());
}

/// Tests run in name order; this one must be last ("safety..." sorts last): re-attaching
/// resets the controllers, so the handles the other tests use stop working.
#[test_case]
fn safety_rule_bare_metal_disks_are_read_only_and_mounts_follow_policy() {
    // Leave a marker while the disk is still writable.
    let marker: alloc::vec::Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
    ns("kellos-nvme0").write(8000, &marker).unwrap();
    SIMULATE_BARE_METAL.store(true, Ordering::Relaxed);
    let find = |serial: &str| nvme::controllers().into_iter().find(|c| c.serial == serial).unwrap().pci;
    // The scratch disk as it would be on real hardware.
    let devs = nvme::attach(find("kellos-nvme0"), 10).unwrap();
    let d = &devs[0];
    assert!(d.read_only());
    let refused = block::WRITES_REFUSED.load(Ordering::Relaxed);
    let cmds = nvme::COMMANDS.load(Ordering::Relaxed);
    assert_eq!(d.write(0, &[0u8; 512]), Err("device is read-only"));
    assert_eq!(nvme::COMMANDS.load(Ordering::Relaxed), cmds, "no command reached the disk");
    assert_eq!(block::WRITES_REFUSED.load(Ordering::Relaxed), refused + 1);
    let mut b = vec![0u8; 512];
    d.read(8000, &mut b).unwrap(); // reading is fine
    assert!(b == marker, "marker written before the re-attach");
    // A whole disk is never mounted on bare metal, even with ext2 on it.
    assert_eq!(ext2::mount_source(d), None);
    // The GPT disk: KELLOS mounts, but read-only (its disk is), and refuses changes.
    let gdevs = nvme::attach(find("kellos-gpt"), 11).unwrap();
    let parts: alloc::vec::Vec<_> = block::devices().into_iter().filter(|p| p.name().starts_with("nvme11n1-part")).collect();
    assert_eq!(parts.len(), 2);
    assert!(gdevs[0].read_only() && parts.iter().all(|p| p.read_only()));
    let kellos = parts.iter().find(|p| p.gpt_name().as_deref() == Some("KELLOS")).unwrap();
    assert_eq!(ext2::mount_source(kellos), Some(MountSource::KellosPartition));
    let mut fs = ext2::Ext2::mount(kellos.clone()).unwrap();
    assert!(fs.read_only());
    let root = ext2::ROOT_INO;
    let ino = fs.lookup(root, "marker.txt").unwrap();
    assert_eq!(&fs.read_all(ino).unwrap()[..], b"this is the kellos-part filesystem\n");
    assert_eq!(fs.create(root, "new.txt", 0o644), Err(kellos::syscall::errno::EROFS));
    assert_eq!(fs.write(ino, 0, b"x"), Err(kellos::syscall::errno::EROFS));
    SIMULATE_BARE_METAL.store(false, Ordering::Relaxed);
}
