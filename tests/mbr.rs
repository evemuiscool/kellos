//! Kellos's data partition on an MBR disk next to Linux (block::identify), as on real
//! hardware: the disks are attached as on bare metal (`SIMULATE_BARE_METAL`), so they
//! are read-only except Kellos's own partitions. tools/mkmbrtest.sh makes the disks
//! (see it for the layouts) and checks afterwards that nothing else changed:
//! - a: MBR like the development machine's NVMe after the install: Debian ext4 (p1),
//!   extended + swap (p2, p5), Kellos's EFI system partition (p3, FAT32 labelled
//!   KELLOS, mounted at /boot), and the data partition (p4, type 0x7F, ext3 labelled
//!   KELLOS-DATA). Persistence runs on p4.
//! - b: MBR partitions that only look like Kellos's: type 0x83 with the label, and type
//!   0x7F with another label, and another OS's EFI partition (label SYSTEM). Never
//!   written.
//! - c: GPT on an internal disk with a KELLOS-DATA partition: writable like a stick's.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::block::{self, BlockDevice, Role, SIMULATE_BARE_METAL};
use kellos::drivers::block::nvme;
use kellos::ext2;
use kellos::process::{self, exited};
use kellos::vfs;
use kellos::{entry_point, persist, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

const UUID_A: &str = "4b454c4c-0000-4000-8000-00000000000a";
const UUID_C: &str = "4b454c4c-0000-4000-8000-00000000000c";

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    // Every disk as on bare metal, from the start: the drivers too.
    SIMULATE_BARE_METAL.store(true, Ordering::Relaxed);
    block::probe();
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

/// Namespace 1 of the controller whose serial number is `serial`.
fn disk(serial: &str) -> Arc<BlockDevice> {
    let c = nvme::controllers().into_iter().find(|c| c.serial == serial).unwrap_or_else(|| panic!("no controller {}", serial));
    let name = alloc::format!("nvme{}n1", c.index);
    block::find(&name).unwrap_or_else(|| panic!("no {}", name))
}

fn part(d: &BlockDevice, i: u32) -> Arc<BlockDevice> {
    let name = alloc::format!("{}-part{}", d.name(), i);
    block::find(&name).unwrap_or_else(|| panic!("no {}", name))
}

fn sector(text: &str) -> Vec<u8> {
    let mut s = alloc::vec![0u8; 512];
    s[..text.len()].copy_from_slice(text.as_bytes());
    s
}

#[test_case]
fn a_the_mbr_disk_and_its_partitions() {
    let a = disk("kellos-mbr-a");
    assert!(a.read_only());
    let types: Vec<Option<u8>> = (1..=5).map(|i| part(&a, i).mbr_type()).collect();
    assert_eq!(types, [Some(0x83), Some(0x05), Some(0xEF), Some(0x7F), Some(0x82)]);
    let roles: Vec<Option<Role>> = (1..=5).map(|i| part(&a, i).role()).collect();
    assert_eq!(roles, [None, None, Some(Role::KellosBoot), Some(Role::KellosData), None]);
    assert_eq!(part(&a, 5).sectors(), 32768, "the logical swap partition");
    assert_eq!(a.write_windows(), &[(102400, 81920), (184320, 225280)], "only the EFI and data partitions");
    for i in [1, 2, 5] { assert!(part(&a, i).read_only(), "part{}", i); }
    assert!(!part(&a, 3).read_only() && !part(&a, 4).read_only());
    let mut bs = alloc::vec![0u8; 512];
    part(&a, 3).read(0, &mut bs).unwrap();
    assert_eq!(block::fat_label(&bs).as_deref(), Some("KELLOS"));
    assert!(ext2::is_data_device(&part(&a, 4)));
}

#[test_case]
fn b_nothing_outside_the_window_is_written() {
    let a = disk("kellos-mbr-a");
    let refused = block::WRITES_REFUSED.load(Ordering::Relaxed);
    let cmds = nvme::COMMANDS.load(Ordering::Relaxed);
    let one = sector("must never land");
    let two = [one.clone(), one.clone()].concat();
    let ro = Err("device is read-only");
    assert_eq!(a.write(0, &one), ro, "the MBR (GRUB's boot code and the table)");
    assert_eq!(a.write(2048, &one), ro, "Debian's partition");
    assert_eq!(a.write(67584, &one), ro, "the extended partition's EBR");
    assert_eq!(part(&a, 1).write(0, &one), ro);
    assert_eq!(part(&a, 2).write(0, &one), ro);
    assert_eq!(part(&a, 5).write(0, &one), ro, "swap");
    assert_eq!(a.write(102400 - 1, &two), ro, "straddling the EFI window's start");
    assert_eq!(a.write(184320 - 1, &two), ro, "straddling the EFI and data windows");
    assert_eq!(a.write(184320 + 225280 - 1, &two), ro, "straddling its end");
    assert_eq!(block::WRITES_REFUSED.load(Ordering::Relaxed), refused + 9);
    assert_eq!(nvme::COMMANDS.load(Ordering::Relaxed), cmds, "no command reached the disk");
    // Inside the window: ext2's unused boot sector, which the host checks.
    part(&a, 4).write(0, &sector("kellos window a")).unwrap();
    assert!(nvme::COMMANDS.load(Ordering::Relaxed) > cmds);
    // Debian's ext4 reads fine, and refuses changes.
    let mut fs = ext2::Ext2::mount(part(&a, 1)).unwrap();
    assert!(fs.read_only());
    assert_eq!(fs.label(), "Debian");
    let etc = fs.lookup(ext2::ROOT_INO, "etc").unwrap();
    let v = fs.lookup(etc, "debian_version").unwrap();
    assert_eq!(&fs.read_all(v).unwrap()[..], b"13.2\n");
    assert_eq!(fs.create(ext2::ROOT_INO, "new.txt", 0o644), Err(kellos::syscall::errno::EROFS));
}

#[test_case]
fn c_partitions_that_only_look_like_kellos_s_stay_read_only() {
    let b = disk("kellos-mbr-b");
    assert!(b.read_only());
    assert!(b.write_windows().is_empty());
    let (p1, p2, p3) = (part(&b, 1), part(&b, 2), part(&b, 3));
    assert_eq!((p1.mbr_type(), p2.mbr_type(), p3.mbr_type()), (Some(0x83), Some(0x7F), Some(0xEF)));
    let mut bs = alloc::vec![0u8; 512];
    p3.read(0, &mut bs).unwrap();
    assert_eq!(block::fat_label(&bs).as_deref(), Some("SYSTEM"), "another OS's EFI partition (FAT16)");
    // p1 has the label but Linux's type; p2 our type but another label.
    assert_eq!(ext2::Ext2::mount(p1.clone()).unwrap().label(), "KELLOS-DATA");
    assert_eq!(ext2::Ext2::mount(p2.clone()).unwrap().label(), "NOT-KELLOS");
    for p in [&p1, &p2, &p3] {
        assert_eq!(p.role(), None);
        assert!(p.read_only());
        assert!(!ext2::is_data_device(p));
        assert_eq!(p.write(0, &sector("no")), Err("device is read-only"));
    }
}

#[test_case]
fn d_a_gpt_data_partition_on_an_internal_disk_is_writable() {
    let c = disk("kellos-mbr-c");
    assert!(c.read_only());
    assert_eq!(c.write_windows(), &[(63488, 65536)]);
    let (p1, p2) = (part(&c, 1), part(&c, 2));
    assert_eq!((p1.role(), p2.role()), (None, Some(Role::KellosData)));
    assert!(p1.read_only() && !p2.read_only());
    assert_eq!(c.write(63487, &sector("no")), Err("device is read-only"));
    p2.write(0, &sector("kellos window c")).unwrap();
}

#[test_case]
fn e_the_boot_image_s_hint_picks_among_data_partitions() {
    let (a4, c2) = (part(&disk("kellos-mbr-a"), 4), part(&disk("kellos-mbr-c"), 2));
    let cands: Vec<Arc<BlockDevice>> = block::devices().into_iter().filter(|d| ext2::is_data_device(d)).collect();
    let names: Vec<String> = cands.iter().map(|d| d.name()).collect();
    assert_eq!(names.len(), 2, "{:?}", names);
    assert_eq!(ext2::fs_uuid(&a4).as_deref(), Some(UUID_A));
    let pick = |h: Option<&str>| ext2::choose_data(&cands, h).unwrap().name();
    assert_eq!(pick(Some(UUID_C)), c2.name());
    assert_eq!(pick(Some(UUID_A)), a4.name());
    assert_eq!(pick(None), names[0], "no hint: the first");
    assert_eq!(pick(Some("00000000-0000-0000-0000-000000000000")), names[0], "a hint for a missing disk");
}

#[test_case]
fn f_persistence_lives_on_the_mbr_data_partition() {
    let a4 = part(&disk("kellos-mbr-a"), 4);
    let (st, out) = sh(&alloc::format!("mkdir -p /disk/etc && echo UUID={} > {}\nexit 0\n", UUID_A, ext2::DATA_HINT));
    assert_eq!(st, exited(0), "{}", out);
    let desc = persist::setup().expect("no data partition").expect("setup failed");
    serial_println!("[test] /data: {}", desc);
    assert!(desc.contains(&a4.name()), "{}", desc);
    let flushes = nvme::FLUSHES.load(Ordering::Relaxed);
    let (st, out) = sh("echo kept on the nvme > /root/mbr-note.txt\n\
        printf '#!/bin/sh\\necho hello from the mbr disk\\n' > /usr/local/bin/hello-mbr\n\
        chmod 755 /usr/local/bin/hello-mbr\n\
        hello-mbr\n\
        sync\n\
        cat /root/mbr-note.txt\nexit 0\n");
    assert!(out.contains("hello from the mbr disk") && out.contains("kept on the nvme"), "{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(nvme::FLUSHES.load(Ordering::Relaxed) > flushes, "sync flushed the disk (allowed: it has a window)");
    // The EFI partition beside it at /boot, and a kernel installed into it from Kellos.
    let desc = persist::setup_boot().expect("no EFI partition").expect("mounting /boot failed");
    serial_println!("[test] /boot: {}", desc);
    assert!(desc.contains(&part(&disk("kellos-mbr-a"), 3).name()), "{}", desc);
    let (st, out) = sh("printf '\\177ELF kernel one' > /tmp/k1\n\
        printf '\\177ELF kernel two' > /tmp/k2\n\
        echo not a kernel > /tmp/k3\n\
        kellos-install-kernel /tmp/k1 || echo F''AIL1\n\
        kellos-install-kernel /tmp/k2 || echo F''AIL2\n\
        kellos-install-kernel /tmp/k3 2>&1 && echo F''AIL3\n\
        cat /boot/kernel-x86_64.prev; echo\n\
        kellos-install-kernel --rollback || echo F''AIL4\n\
        kellos-install-kernel --status\n\
        cat /boot/kernel-x86_64; echo\n\
        ls /boot\n\
        exit 0\n");
    serial_println!("[test] kellos-install-kernel:\n{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(!out.contains("FAIL"), "{}", out);
    assert!(out.contains("not an ELF file"), "{}", out);
    assert!(out.contains("ELF kernel one\n"), "{}", out);
    assert!(out.contains("kernel-x86_64.prev:"), "{}", out);
    vfs::mount::shutdown();
    assert!(!vfs::mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "still mounted after shutdown");
}
