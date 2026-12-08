//! Kernel library: shared by the main kernel binary and the integration tests.
#![no_std]
#![cfg_attr(test, no_main)]
#![feature(custom_test_frameworks)]
#![feature(abi_x86_interrupt)]
#![test_runner(crate::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;

pub mod acpi;
pub mod allocator;
pub mod ata;
pub mod elf;
pub mod ext2;
pub mod fs;
pub mod gdt;
pub mod interrupts;
pub mod ioapic;
pub mod lapic;
pub mod memory;
pub mod msi;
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
    interrupts::init_pic(); // 8259 + PIT until init_memory switches to the APIC
    x86_64::instructions::interrupts::enable();
    time::init(); // RTC + TSC calibration (needs the timer running)
}

/// Paging, frame allocator and kernel heap, then the platform (ACPI tables, APIC
/// interrupt routing, PCIe). Call after `init`. Returns usable RAM in bytes.
pub fn init_memory(boot_info: &'static bootloader::BootInfo) -> u64 {
    let phys = x86_64::VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { memory::init(phys) };
    let mut frames = unsafe { memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };
    let ram = frames.usable_bytes();
    allocator::init_heap(&mut mapper, &mut frames).expect("heap initialization failed");
    memory::install(phys, frames);
    // bootloader 0.9 gives us no RSDP; a UEFI loader would pass it here.
    init_platform(None);
    ram
}

/// Firmware tables and interrupt controllers. Needs `memory::install`.
pub fn init_platform(rsdp: Option<u64>) {
    match acpi::init(rsdp) {
        Ok(a) => serial_println!("[acpi] {}", a.summary()),
        Err(e) => serial_println!("[acpi] unavailable: {}", e),
    }
    if let Err(e) = interrupts::init_apic() {
        serial_println!("[apic] not used ({}), staying on the 8259 PIC", e);
    }
    match acpi::get().filter(|a| !a.mcfg.is_empty()) {
        Some(a) => match pci::init_ecam(&a.mcfg) {
            Ok(e) => serial_println!("[pci] ECAM at {:#x}, buses {}-{} (4 KiB config space)", e.phys, e.start_bus, e.end_bus),
            Err(e) => serial_println!("[pci] ECAM unusable ({}), using port I/O", e),
        },
        None => serial_println!("[pci] no MCFG: legacy port I/O config access (256 bytes)"),
    }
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
