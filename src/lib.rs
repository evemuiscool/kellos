//! Kernel library: shared by the main kernel binary and the integration tests.
#![no_std]
#![cfg_attr(test, no_main)]
#![feature(custom_test_frameworks)]
#![feature(abi_x86_interrupt)]
#![test_runner(crate::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;

pub mod allocator;
pub mod ata;
pub mod elf;
pub mod ext2;
pub mod fs;
pub mod gdt;
pub mod interrupts;
pub mod memory;
pub mod net;
pub mod pci;
pub mod pipe;
pub mod process;
pub mod programs;
pub mod serial;
pub mod signal;
pub mod statusbar;
pub mod syscall;
pub mod task;
pub mod time;
pub mod tty;
pub mod vga;

/// Bring up the CPU tables and hardware interrupts.
pub fn init() {
    gdt::init();
    interrupts::init_idt();
    enable_sse();
    syscall::init();
    interrupts::init_pit();
    unsafe {
        let mut pics = interrupts::PICS.lock();
        pics.initialize();
        // Only timer (IRQ0), keyboard (IRQ1) and the cascade (IRQ2) until drivers ask for more.
        pics.write_masks(0b1111_1000, 0b1111_1111);
    }
    x86_64::instructions::interrupts::enable();
    time::init(); // RTC + TSC calibration (needs the timer running)
}

/// Turn on SSE for user programs: every x86_64 binary assumes SSE2 exists, and
/// compilers vectorise ordinary loops with it. (The kernel itself is built soft-float,
/// so it never touches these registers and there's nothing to save on syscalls.)
fn enable_sse() {
    use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};
    unsafe {
        Cr0::update(|f| {
            f.remove(Cr0Flags::EMULATE_COPROCESSOR);
            f.insert(Cr0Flags::MONITOR_COPROCESSOR);
            // Ring 0 honours read-only pages too: a kernel write into a copy-on-write
            // page must fault rather than silently modify the other process's memory.
            f.insert(Cr0Flags::WRITE_PROTECT);
        });
        Cr4::update(|f| f.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE));
    }
}

/// Idle forever, sleeping the CPU between interrupts instead of spinning.
pub fn hlt_loop() -> ! {
    loop { x86_64::instructions::hlt(); }
}

// ---------- QEMU exit + test framework ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum QemuExitCode { Success = 0x10, Failed = 0x11 }

pub fn exit_qemu(code: QemuExitCode) {
    use x86_64::instructions::port::Port;
    unsafe { Port::new(0xf4).write(code as u32) };
}

pub trait Testable { fn run(&self); }

impl<T: Fn()> Testable for T {
    fn run(&self) {
        serial_print!("{}...\t", core::any::type_name::<T>());
        self();
        serial_println!("[ok]");
    }
}

pub fn test_runner(tests: &[&dyn Testable]) {
    serial_println!("Running {} tests", tests.len());
    for test in tests { test.run(); }
    exit_qemu(QemuExitCode::Success);
}

pub fn test_panic_handler(info: &PanicInfo) -> ! {
    serial_println!("[failed]\n\nError: {}\n", info);
    exit_qemu(QemuExitCode::Failed);
    hlt_loop();
}

#[cfg(test)]
bootloader::entry_point!(test_kernel_main);

#[cfg(test)]
fn test_kernel_main(_boot_info: &'static bootloader::BootInfo) -> ! {
    init();
    test_main();
    hlt_loop();
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! { test_panic_handler(info) }
