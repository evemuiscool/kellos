//! A kernel panic ends up on the USB stick: the panic handler writes the rest of the
//! log, panic message included, with interrupts off and the controller lock broken.
//! The runner checks the stick afterwards (tools/usblog.py): the last boot must be
//! marked as panicked and hold the message.
#![no_std]
#![no_main]

extern crate alloc;

use core::panic::PanicInfo;
use kellos::drivers::usb;
use kellos::{exit_qemu, logdisk, serial_print, serial_println, QemuExitCode};

kellos::entry_point!(main, config = &kellos::BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut kellos::BootInfo) -> ! {
    serial_print!("usbstick_panic::panic_reaches_the_stick...\t");
    kellos::init();
    kellos::init_memory(boot_info);
    usb::init();
    kellos::process::init();
    let desc = logdisk::start().unwrap_or_else(|| {
        serial_println!("[failed]: no log partition");
        exit_qemu(QemuExitCode::Failed);
        kellos::hlt_loop();
    });
    serial_println!("\nlog: {}", desc);
    // Hold the controller lock while panicking, as a panic inside the USB driver would.
    usb::hold_a_controller_lock_for_tests();
    panic!("deliberate panic for the log test");
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    kellos::panic_prepare();
    serial_println!("KERNEL PANIC: {}", info);
    logdisk::panic_flush();
    serial_println!("[ok] (the runner checks the stick)");
    exit_qemu(QemuExitCode::Success);
    kellos::hlt_loop();
}
