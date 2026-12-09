//! A kernel panic ends up on the USB stick: the panic handler writes the rest of the
//! log, panic message included, with interrupts off and the controller lock broken.
//! The runner checks the stick afterwards (tools/usblog.py): the last boot must be
//! marked as panicked and hold the message.
#![no_std]
#![no_main]

extern crate alloc;

use core::panic::PanicInfo;
use rust_os::drivers::usb;
use rust_os::{exit_qemu, logdisk, serial_print, serial_println, QemuExitCode};

rust_os::entry_point!(main, config = &rust_os::BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut rust_os::BootInfo) -> ! {
    serial_print!("usbstick_panic::panic_reaches_the_stick...\t");
    rust_os::init();
    rust_os::init_memory(boot_info);
    usb::init();
    rust_os::process::init();
    let desc = logdisk::start().unwrap_or_else(|| {
        serial_println!("[failed]: no log partition");
        exit_qemu(QemuExitCode::Failed);
        rust_os::hlt_loop();
    });
    serial_println!("\nlog: {}", desc);
    // Hold the controller lock while panicking, as a panic inside the USB driver would.
    usb::hold_a_controller_lock_for_tests();
    panic!("deliberate panic for the log test");
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    rust_os::panic_prepare();
    serial_println!("KERNEL PANIC: {}", info);
    logdisk::panic_flush();
    serial_println!("[ok] (the runner checks the stick)");
    exit_qemu(QemuExitCode::Success);
    rust_os::hlt_loop();
}
