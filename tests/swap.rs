//! Swap (mm/swap.rs). tools/runner.sh boots this with 256 MiB of RAM and a blank 512 MiB
//! scratch disk; the test disk (a snapshot) holds a swap file.
//!
//! - a swap partition: mkswap + swapon from BusyBox, then a program using more memory
//!   than the machine has (and forking, so swap entries are shared) gets every byte back;
//! - a swap file on ext2 at a higher priority: writes to it are refused while it is in
//!   use, and swapoff with its pages in use brings them back (pushing others out to the
//!   partition);
//! - when everything has exited, every slot is free again; swapoff of the partition.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::mm::swap;
use rust_os::process::{self, exited};
use rust_os::{block, entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{ext2, frame, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

/// Run a script with BusyBox ash.
fn ash(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

fn have_busybox() -> bool {
    let ok = programs::find("busybox").is_some();
    if !ok { serial_println!("(skipped: BusyBox not built; run tools/build-busybox.sh)"); }
    ok
}

/// The blank scratch disk (512 MiB).
fn swap_disk() -> String {
    let d = block::devices().into_iter().find(|d| d.sectors() == 512 * 2048).expect("no 512 MiB scratch disk");
    format!("/dev/{}", d.name())
}

fn stats(what: &str) {
    let (t, f) = swap::totals();
    serial_println!("[swap] {}: swap {} KiB, {} KiB used; {} pages out, {} in; {} KiB RAM free of {}",
        what, t * 4, (t - f) * 4, swap::PSWPOUT.load(Ordering::Relaxed), swap::PSWPIN.load(Ordering::Relaxed),
        frame::free_frames() * 4, frame::stats().total_frames * 4);
}

#[test_case]
fn a_swap_partition_holds_more_than_ram() {
    if !have_busybox() { return; }
    let dev = swap_disk();
    let (st, out) = ash(&format!("mkswap {dev} && swapon {dev} && cat /proc/swaps && free\nexit $?\n"));
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains(&dev) && out.contains("partition"), "{}", out);
    let (total, free) = swap::totals();
    assert!(total > 120_000 && free == total, "swap {} free {}", total, free);
    stats("after swapon");
    let out0 = swap::PSWPOUT.load(Ordering::Relaxed);
    let t0 = rust_os::task::timer::uptime_ms();
    // 300 MiB in a 256 MiB machine, then a child rewriting half of it (150 MiB more).
    let (st, out) = ash("/usr/bin/swaptest 300 1\nexit $?\n");
    serial_println!("{}", out);
    stats(&format!("after swaptest ({} ms)", rust_os::task::timer::uptime_ms() - t0));
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("swaptest ok"), "{}", out);
    assert!(swap::PSWPOUT.load(Ordering::Relaxed) - out0 > 20_000, "hardly anything was swapped out");
    assert!(swap::PSWPIN.load(Ordering::Relaxed) > 0, "nothing was swapped in");
    assert_eq!(swap::SWAP_WRITE_ERRORS.load(Ordering::Relaxed), 0);
    // Everyone exited: every slot is free again.
    let (total, free) = swap::totals();
    assert_eq!(free, total, "swap slots leaked: {} of {} used", total - free, total);
}

#[test_case]
fn b_swap_file_and_swapoff_with_pages_in_use() {
    if !have_busybox() { return; }
    let (st, out) = ash(concat!(
        "dd if=/dev/zero of=/disk/swapfile bs=4096 count=16384 2>/dev/null && mkswap /disk/swapfile && swapon -p 5 /disk/swapfile || exit 1\n",
        "cat /proc/swaps\n",
        "if echo x >> /disk/swapfile; then echo WRITE-ALLOWED; else echo write-refused; fi\n",
        "exit 0\n"));
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("/disk/swapfile") && out.contains("file"), "{}", out);
    assert!(out.contains("write-refused"), "an active swap file was writable:\n{}", out);
    stats("after swapon of the file");
    // The file (priority 5) fills first; swapoff of it then has 64 MiB to bring back
    // while the program's other pages are swapped out to the partition.
    let t0 = rust_os::task::timer::uptime_ms();
    let (st, out) = ash("/usr/bin/swaptest 280 0 /disk/swapfile\nexit $?\n");
    serial_println!("{}", out);
    stats(&format!("after swaptest with swapoff ({} ms)", rust_os::task::timer::uptime_ms() - t0));
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("swapoff /disk/swapfile ok") && out.contains("swaptest ok"), "{}", out);
    let (st, out) = ash("cat /proc/swaps\nif echo x >> /disk/swapfile; then echo write-ok; fi\nrm /disk/swapfile\nexit 0\n");
    assert_eq!(st, exited(0), "{}", out);
    assert!(!out.contains("/disk/swapfile "), "{}", out);
    assert!(out.contains("write-ok"), "the swap file stayed read-only after swapoff:\n{}", out);
}

#[test_case]
fn c_swapoff_the_partition() {
    if !have_busybox() { return; }
    let dev = swap_disk();
    let (st, out) = ash(&format!("swapoff {dev} && cat /proc/swaps\nexit $?\n"));
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert_eq!(swap::totals(), (0, 0));
    assert!(!out.contains("partition"), "still in /proc/swaps:\n{}", out);
}
