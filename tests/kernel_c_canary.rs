//! The C stack protector: a C function that overruns a local array must die in
//! `__stack_chk_fail` (the kernel panics with a clear message) instead of returning
//! through a corrupted frame.
#![no_std]
#![no_main]

extern crate alloc;

use core::panic::PanicInfo;
use kellos::{exit_qemu, serial_print, serial_println, QemuExitCode};

extern "C" {
    fn kc_test_smash(n: i32) -> i32;
}

kellos::entry_point!(main, config = &kellos::BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut kellos::BootInfo) -> ! {
    serial_print!("kernel_c_canary::overrun_is_caught...\t");
    kellos::init();
    kellos::init_memory(boot_info);
    // Initcalls may start kernel threads (NVIDIA's queues, with KELLOS_NVIDIA).
    kellos::process::init();
    kellos::kc::init(); // randomises the canary
    // In bounds: returns normally.
    assert_eq!(unsafe { kc_test_smash(16) }, b'A' as i32);
    // 64 bytes into a 16-byte array: over the canary (and the return address).
    unsafe { kc_test_smash(64) };
    serial_println!("[failed]: returned from a smashed frame");
    exit_qemu(QemuExitCode::Failed);
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let msg = alloc::format!("{}", info.message());
    if msg.contains("stack smashing") {
        serial_println!("[ok]");
        exit_qemu(QemuExitCode::Success);
    } else {
        serial_println!("[failed]: unexpected panic: {}", info);
        exit_qemu(QemuExitCode::Failed);
    }
    kellos::hlt_loop();
}
