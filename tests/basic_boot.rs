//! Integration test: the kernel environment works straight after boot, before init().
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

use core::panic::PanicInfo;
use kellos::println;

kellos::entry_point!(main, config = &kellos::BOOTLOADER_CONFIG);

fn main(_boot_info: &'static mut kellos::BootInfo) -> ! {
    test_main();
    loop {}
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

#[test_case]
fn println_works_without_init() {
    println!("println works before init");
}
