//! Memory reclaim: user frames, page tables, COW copies and kernel stacks all go back
//! to the frame allocator / heap when processes exit, exec or munmap.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{allocator, frame, vfs, programs, serial_println, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn run(argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn("/usr/bin/reclaim", argv).expect("spawn failed");
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8(out).unwrap())
}

/// Run `argv` once to warm up (heap growth, caches), then for real, and check free
/// frames come back to within `slack` frames of the baseline.
fn reclaims(argv: &[&str], slack: u64) {
    let (st, out) = run(&[argv[0], argv[1], "2"]);
    assert_eq!(st, exited(0), "{}", out);
    let before = frame::free_frames();
    let heap_before = allocator::heap_free_bytes();
    let t0 = rust_os::task::timer::uptime_ms();
    let (st, out) = run(argv);
    assert_eq!(st, exited(0), "{}", out);
    let after = frame::free_frames();
    let min_kb: u64 = out.trim().rsplit(' ').next().and_then(|v| v.parse().ok()).unwrap_or(0);
    serial_println!(
        "[reclaim] {:?}: free before {} KiB, lowest during {} KiB, after {} KiB (diff {} frames), heap free {} -> {} KiB, {} ms",
        argv, before * 4, min_kb, after * 4, before as i64 - after as i64,
        heap_before / 1024, allocator::heap_free_bytes() / 1024, rust_os::task::timer::uptime_ms() - t0);
    assert!(after + slack >= before, "{:?} leaked {} frames", argv, before - after);
    assert!(allocator::heap_free_bytes() + 256 * 1024 >= heap_before, "{:?} leaked kernel heap", argv);
}

#[test_case]
fn fork_exec_exit_cycles() { reclaims(&["reclaim", "forkexec", "300"], 0); }

#[test_case]
fn cow_heavy_forks() { reclaims(&["reclaim", "cow", "100"], 0); }

#[test_case]
fn mmap_munmap_cycles_free_frames_and_page_tables() {
    // Each 4 MiB mapping lands at a fresh address (needs new page tables); munmap must
    // free the page tables too, not only the data frames, or the process grows.
    let before = frame::free_frames();
    let (st, out) = run(&["reclaim", "mmap", "200"]);
    assert_eq!(st, exited(0), "{}", out);
    let min_kb: u64 = out.trim().rsplit(' ').next().and_then(|v| v.parse().ok()).unwrap_or(0);
    serial_println!("[reclaim] mmap: free before {} KiB, lowest during {} KiB, after {} KiB",
        before * 4, min_kb, frame::free_frames() * 4);
    // During the run at most one 4 MiB mapping (+ tables + the program) is live.
    assert!(min_kb + 5 * 1024 >= before * 4, "munmap'd memory was not reused: {} KiB lowest vs {} KiB", min_kb, before * 4);
    assert!(frame::free_frames() + 8 >= before);
}

#[test_case]
fn kernel_stacks_are_freed_on_reap() {
    let heap0 = allocator::heap_free_bytes();
    for _ in 0..3 { assert_eq!(run(&["reclaim", "forkexec", "20"]).0, exited(0)); }
    // 60 processes x 64 KiB kernel stacks = 3.75 MiB if they were kept.
    assert!(allocator::heap_free_bytes() + 512 * 1024 >= heap0, "heap {} -> {}", heap0, allocator::heap_free_bytes());
}
