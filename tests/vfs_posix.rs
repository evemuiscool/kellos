//! POSIX file semantics from user space (user/c/vfstest.c), on tmpfs (/tmp) and on
//! ext2 (/disk, the test disk).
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
use rust_os::{ext2, programs, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    ext2::init().expect("test disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn vfstest(test: &str, dir: &str) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn("/usr/bin/vfstest", &["vfstest", test, dir]).expect("spawn vfstest");
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(st, exited(0), "vfstest {} {}: {}", test, dir, out);
    assert!(out.contains("ok "), "{}", out);
}

fn both(test: &str) {
    vfstest(test, "/tmp");
    vfstest(test, "/disk");
}

#[test_case]
fn dup_and_fork_share_the_offset() { both("dupfork") }

#[test_case]
fn o_append_from_two_processes() { both("append") }

#[test_case]
fn unlink_while_open() { both("unlinkopen") }

#[test_case]
fn rename_over_an_existing_file() { both("renameover") }

#[test_case]
fn renameat2_noreplace_and_exchange() { both("renameat2") }

#[test_case]
fn symlink_loops_are_eloop() { both("symloop") }

#[test_case]
fn dotdot_across_mount_points() { vfstest("dotdot", "/") }

#[test_case]
fn getcwd_after_renaming_a_parent() { both("cwdrename") }

#[test_case]
fn readdir_while_the_directory_changes() { both("readdir") }

#[test_case]
fn two_descriptions_see_each_others_writes() { both("twofds") }

#[test_case]
fn mkfifo_between_two_processes() { both("fifo") }

#[test_case]
fn umount_and_remount_keeps_data() { vfstest("mount", "/") }
