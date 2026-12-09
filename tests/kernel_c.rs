//! Step 4f: freestanding C in the kernel. The C self-tests (csrc/tests/selftest.c) run
//! against the C kernel API on every CPU, and the C driver for QEMU's edu device
//! (csrc/drivers/edu.c, bound by its init call) is driven from user space by
//! user/c/edutest.c: PCI probe, MSI, DMA, ioctl, mmap, poll.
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
use rust_os::{kc, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    process::init();
    kc::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

extern "C" {
    fn kc_test_printf() -> i32;
    fn kc_test_string() -> i32;
    fn kc_test_alloc() -> i32;
    fn kc_test_atomic() -> i32;
    fn kc_test_threads(nthreads: i32, iters: i32) -> i32;
    fn kc_test_waitqueue() -> i32;
    fn kc_test_timer_work() -> i32;
    fn kc_test_user_copy() -> i32;
    fn edu_rebind();
}

fn ok(name: &str, line: i32) { assert_eq!(line, 0, "C self-test {} failed at csrc/tests/selftest.c:{}", name, line); }

#[test_case]
fn c_abi_layout_matches() {
    kc::check_layout();
    let names = kc::initcall_names();
    assert!(names.contains(&"edu_init") && names.contains(&"rk_initcalls_anchor"), "{:?}", names);
}

#[test_case]
fn c_printf_formats() { ok("printf", unsafe { kc_test_printf() }); }

#[test_case]
fn c_string_functions() { ok("string", unsafe { kc_test_string() }); }

#[test_case]
fn c_atomics() { ok("atomic", unsafe { kc_test_atomic() }); }

#[test_case]
fn c_memory_allocators() {
    let frames = rust_os::frame::free_frames();
    ok("alloc", unsafe { kc_test_alloc() });
    // Pages and vmalloc space were all given back (the heap may keep what it grew).
    let after = rust_os::frame::free_frames();
    assert!(after + 64 >= frames, "C allocation test leaked {} frames", frames - after);
}

#[test_case]
fn c_threads_and_locks_on_every_cpu() { ok("threads", unsafe { kc_test_threads(8, 20000) }); }

#[test_case]
fn c_wait_queues_completions_semaphores() { ok("waitqueue", unsafe { kc_test_waitqueue() }); }

#[test_case]
fn c_timers_work_and_cpus() { ok("timer_work", unsafe { kc_test_timer_work() }); }

#[test_case]
fn c_user_copies() { ok("user_copy", unsafe { kc_test_user_copy() }); }

fn run(argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground(argv[0], argv).expect("spawn");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into_owned())
}

fn edu_bound() -> bool {
    kc::pci::devices().iter().any(|&p| unsafe { (*p).vendor == 0x1234 && (*p).device == 0x11e8 && !(*p).driver.is_null() })
}

#[test_case]
fn edu_driver_probed() {
    assert!(edu_bound(), "the C edu driver did not bind (QEMU -device edu missing?)");
    let devices = vfs::chrdev::drivers();
    assert!(devices.iter().any(|&(_, n)| n == "edu"), "{:?}", devices);
}

#[test_case]
fn edu_from_user_space() {
    let (st, out) = run(&["/usr/bin/edutest"]);
    serial_println!("{}", out.trim_end());
    assert_eq!(st, exited(0), "edutest:\n{}", out);
    assert!(out.contains("edutest: ok"), "{}", out);
}

#[test_case]
fn edu_remove_and_probe_again() {
    let frames = rust_os::frame::free_frames();
    unsafe { edu_rebind() };
    assert!(edu_bound(), "edu did not bind again");
    // The vectors, DMA buffer and mapping were freed and taken again: no growth.
    assert!(rust_os::frame::free_frames() + 16 >= frames);
    let (st, out) = run(&["/usr/bin/edutest"]);
    assert_eq!(st, exited(0), "edutest after rebind:\n{}", out);
}

#[test_case]
fn z_no_c_warnings() {
    assert_eq!(kc::WARNINGS.load(core::sync::atomic::Ordering::Relaxed), 0, "C code hit WARN_ON");
}
