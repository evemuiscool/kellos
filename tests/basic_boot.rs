//! Integration test: the kernel environment works straight after boot, before init().
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

use core::panic::PanicInfo;
use rust_os::println;

rust_os::entry_point!(main, config = &rust_os::BOOTLOADER_CONFIG);

fn main(_boot_info: &'static mut rust_os::BootInfo) -> ! {
    test_main();
    loop {}
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn println_works_without_init() {
    println!("println works before init");
}
