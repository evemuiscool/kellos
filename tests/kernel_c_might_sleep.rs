//! Context checks reach C: a C function that sleeps holding a spinlock must panic in
//! `might_sleep` (with the reason) instead of deadlocking the CPU later.
#![no_std]
#![no_main]

extern crate alloc;

use core::panic::PanicInfo;
use kellos::{exit_qemu, serial_print, serial_println, QemuExitCode};

extern "C" {
    fn kc_test_sleep_under_spinlock() -> i32;
}

kellos::entry_point!(main, config = &kellos::BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut kellos::BootInfo) -> ! {
    serial_print!("kernel_c_might_sleep::sleep_under_spinlock_is_caught...\t");
    kellos::init();
    kellos::init_memory(boot_info);
    kellos::vfs::rootfs::init(kellos::programs::PROGRAMS);
    kellos::process::init();
    kellos::kc::init();
    unsafe { kc_test_sleep_under_spinlock() };
    serial_println!("[failed]: slept under a spinlock without a panic");
    exit_qemu(QemuExitCode::Failed);
    kellos::hlt_loop();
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
    kellos::hlt_loop();
}
