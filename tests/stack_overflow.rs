//! Integration test: infinite recursion must land in our double-fault handler
//! (running on its own IST stack) instead of triple-faulting the machine.
#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

use core::panic::PanicInfo;
use lazy_static::lazy_static;
use rust_os::{exit_qemu, serial_print, serial_println, QemuExitCode};
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};

lazy_static! {
    static ref TEST_IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        unsafe {
            idt.double_fault
                .set_handler_fn(test_double_fault_handler)
                .set_stack_index(rust_os::gdt::DOUBLE_FAULT_IST_INDEX);
        }
        idt
    };
}

rust_os::entry_point!(main, config = &rust_os::BOOTLOADER_CONFIG);

fn main(_boot_info: &'static mut rust_os::BootInfo) -> ! {
    serial_print!("stack_overflow::stack_overflow...\t");
    rust_os::gdt::init();
    TEST_IDT.load();
    stack_overflow();
    panic!("Execution continued after stack overflow");
}

#[allow(unconditional_recursion)]
fn stack_overflow() {
    stack_overflow();
    unsafe { core::ptr::read_volatile(&0u8) }; // stop tail-call optimisation
}

extern "x86-interrupt" fn test_double_fault_handler(_f: InterruptStackFrame, _c: u64) -> ! {
    serial_println!("[ok]");
    exit_qemu(QemuExitCode::Success);
    loop {}
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }
