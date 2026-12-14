//! kellos-install (user/scripts/kellos-install) onto a disk laid out like the
//! development machine's NVMe: Debian's ext4 filling most of an MBR disk, an extended
//! partition with swap at its end, GRUB's code in sector 0. Disks as on bare metal
//! (`SIMULATE_BARE_METAL`): read-only until the installer unlocks one, which the kernel
//! allows only on an installer boot image (/disk/etc/kellos-installer).
//! tools/mkinsttest.sh makes the disks (target and payload) and afterwards checks that
//! Debian was shrunk and is intact, nothing else of it changed, and Kellos is installed.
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
use kellos::process::{self, exited};
use kellos::{entry_point, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    SIMULATE_BARE_METAL.store(true, Ordering::Relaxed);
    block::probe();
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    // ext2::init's registrations, without its /disk mount (/disk stays a RAM directory).
    for t in [&kellos::ext2::EXT2_TYPE, &kellos::ext2::EXT3_TYPE, &kellos::ext2::EXT4_TYPE] { vfs::mount::register_fs(t); }
    vfs::devfs::add_block_devices();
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

fn disk(serial: &str) -> Arc<BlockDevice> {
    let c = nvme::controllers().into_iter().find(|c| c.serial == serial).unwrap_or_else(|| panic!("no controller {}", serial));
    let name = alloc::format!("nvme{}n1", c.index);
    block::find(&name).unwrap_or_else(|| panic!("no {}", name))
}

#[test_case]
fn a_not_an_installer_no_unlock() {
    let t = disk("kellos-inst-target");
    assert!(t.read_only());
    let (st, out) = sh(&alloc::format!("rm -f /disk/etc/kellos-installer\nkellos-blk unlock /dev/{} 2>&1 || echo REFUSED\nexit 0\n", t.name()));
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("REFUSED\n") || out.lines().any(|l| l == "REFUSED"), "unlocked without the marker: {}", out);
    assert!(t.read_only() && !t.is_unlocked());
}

#[test_case]
fn b_list_shows_the_disk_and_what_debian_can_shrink_to() {
    let (st, out) = sh("kellos-install list\nexit 0\n");
    serial_println!("[test] kellos-install list:\n{}", out);
    assert_eq!(st, exited(0), "{}", out);
    let t = disk("kellos-inst-target");
    assert!(out.contains(&alloc::format!("disk\t{}\t16384\t", t.name())), "{}", out);
    assert!(out.contains("\text4\tDebian\t"), "{}", out);
    assert!(!out.contains(&alloc::format!("disk\t{}\t", disk("kellos-inst-payload").name())), "the payload disk is listed: {}", out);
    let (_, plan) = sh(&alloc::format!("kellos-install plan {} 2>&1\nexit 0\n", t.name()));
    assert!(plan.contains("no free space") || plan.contains("too small"), "a plan without --shrink: {}", plan);
}

#[test_case]
fn c_install_shrinking_debian() {
    let t = disk("kellos-inst-target");
    let script = alloc::format!(
        "mkdir -p /disk/etc && echo test > /disk/etc/kellos-installer\n\
         kellos-install plan {d} --shrink 1:2048 2>&1\n\
         kellos-install install {d} --shrink 1:2048 --yes 2>&1 && echo INSTALL-OK\n\
         rm -f /disk/etc/kellos-installer\n\
         cat /proc/partitions\n\
         exit 0\n", d = t.name());
    let (st, out) = sh(&script);
    serial_println!("[test] kellos-install:\n{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.lines().any(|l| l == "INSTALL-OK"), "{}", out);
    assert!(out.contains("## 100 Kellos is installed"), "{}", out);
    assert!(t.is_unlocked());
    // The new partitions, as the kernel sees them after the rescans.
    let parts = t.partitions();
    let roles: Vec<Option<Role>> = parts.iter().map(|p| p.role()).collect();
    assert!(roles.contains(&Some(Role::KellosBoot)) && roles.contains(&Some(Role::KellosData)), "{:?}", roles);
    vfs::mount::shutdown();
}
