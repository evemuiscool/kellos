//! Context checks reach C: a C function that sleeps holding a spinlock must panic in
//! `might_sleep` (with the reason) instead of deadlocking the CPU later.
#![no_std]
#![no_main]

extern crate alloc;

use core::panic::PanicInfo;
use rust_os::{exit_qemu, serial_print, serial_println, QemuExitCode};

extern "C" {
    fn kc_test_sleep_under_spinlock() -> i32;
}

rust_os::entry_point!(main, config = &rust_os::BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut rust_os::BootInfo) -> ! {
    serial_print!("kernel_c_might_sleep::sleep_under_spinlock_is_caught...\t");
    rust_os::init();
    rust_os::init_memory(boot_info);
    rust_os::vfs::rootfs::init(rust_os::programs::PROGRAMS);
    rust_os::process::init();
    rust_os::kc::init();
    unsafe { kc_test_sleep_under_spinlock() };
    serial_println!("[failed]: slept under a spinlock without a panic");
    exit_qemu(QemuExitCode::Failed);
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let msg = alloc::format!("{}", info.message());
    if msg.contains("sleeping function called from invalid context") && msg.contains("preempt count 1") {
        serial_println!("[ok]");
        exit_qemu(QemuExitCode::Success);
    } else {
        serial_println!("[failed]: unexpected panic: {}", info);
        exit_qemu(QemuExitCode::Failed);
    }
    rust_os::hlt_loop();
}
