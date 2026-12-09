//! Writes through a MAP_SHARED mapping reach the disk: a program fills a file on the
//! scratch ext2 image (tools/runner.sh: fresh image, 256 MiB guest, host `e2fsck -fn`
//! afterwards, which must find it clean) through a shared mapping, msyncs part of it
//! and exits with the rest still dirty in its page tables. After unmounting and
//! mounting the filesystem again (nothing cached), another program reads the file.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{ext2, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    let d = ext2::init().expect("scratch disk did not mount");
    serial_println!("[fsck] {}", d);
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn run(argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn(argv[0], argv).expect("spawn");
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into_owned())
}

fn remount_disk() {
    let root = vfs::mount::root_path();
    let m = vfs::mount::mounts().into_iter().find(|m| m.sb.fs_type == "ext2").expect("ext2 mounted");
    let source = m.sb.source.clone();
    drop(m);
    let target = vfs::namei::lookup_path(&root, &root, "/disk", vfs::namei::FOLLOW).expect("/disk");
    vfs::mount::do_umount(target, 0).expect("umount /disk");
    let target = vfs::namei::lookup_path(&root, &root, "/disk", vfs::namei::FOLLOW).expect("/disk");
    vfs::mount::do_mount(&source, &target, "ext2", 0, "").expect("mount /disk again");
    serial_println!("[fsck] remounted {} on /disk", source);
}

#[test_case]
fn a_shared_mapping_writes_reach_the_disk() {
    let (st, out) = run(&["/usr/bin/mmaptest", "persist-write", "/disk/mmapped"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    vfs::mount::sync_all().expect("sync");
    remount_disk();
    let (st, out) = run(&["/usr/bin/mmaptest", "persist-check", "/disk/mmapped"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn b_truncate_while_mapped_keeps_the_filesystem_consistent() {
    let (st, out) = run(&["/usr/bin/mmaptest", "sigbus", "/disk"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    let (st, out) = run(&["/usr/bin/mmaptest", "shared", "/disk"]);
    assert_eq!(st, exited(0), "{}", out);
}

#[test_case]
fn c_big_shared_mapping_under_memory_pressure() {
    let t0 = rust_os::task::timer::uptime_ms();
    let (st, out) = run(&["/usr/bin/mmaptest", "bigmap", "/disk/big"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    serial_println!("[fsck] 160 MiB through a shared mapping: {} ms; {} writeback errors",
        rust_os::task::timer::uptime_ms() - t0, rust_os::vfs::pagecache::WRITEBACK_ERRORS.load(core::sync::atomic::Ordering::Relaxed));
}

#[test_case]
fn z_sync_unmount_and_shut_down_cleanly() {
    vfs::mount::sync_all().expect("sync");
    vfs::mount::shutdown();
    assert!(!vfs::mount::mounts().iter().any(|m| m.sb.fs_type == "ext2"), "ext2 still mounted after shutdown");
    serial_println!("[fsck] filesystems unmounted; the runner checks the image with e2fsck");
}
