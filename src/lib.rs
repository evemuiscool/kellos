//! Kernel library: shared by the main kernel binary and the integration tests.
#![no_std]
#![cfg_attr(test, no_main)]
#![feature(custom_test_frameworks)]
#![feature(abi_x86_interrupt)]
#![test_runner(crate::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;

pub mod abi;
pub mod acpi;
pub mod allocator;
pub mod block;
pub mod boot;
pub mod bpf;
pub mod compat;
pub mod cred;
pub mod pidns;
pub mod userns;
pub mod dma;
pub mod drivers;
pub mod elf;
pub mod ext2;
pub mod fat;
pub mod fbcon;
pub mod frame;
pub mod gdt;
pub mod hw;
pub mod interrupts;
pub mod iommu;
pub mod ipc;
pub mod kc;
#[cfg(kellos_kcov)]
pub mod kcov;
pub mod klog;
#[cfg(kellos_kcov)]
pub mod lockup;
pub mod logdisk;
pub mod futex;
pub mod kthread;
pub mod softirq;
pub mod tasklet;
pub mod timer;
pub mod workqueue;
pub mod ioapic;
pub mod lapic;
pub mod memory;
pub mod mm;
pub mod fbdev;
pub mod msi;
pub mod net;
pub mod p9fs;
pub mod page;
pub mod pat;
pub mod pci;
pub mod pipe;
pub mod persist;
pub mod posix_timers;
pub mod power;
pub mod pty;
pub mod process;
pub mod ramdisk;
pub mod random;
pub mod programs;
pub mod seccomp;
pub mod serial;
pub mod signal;
pub mod smp;
pub mod splash;
pub mod statusbar;
pub mod sync;
pub mod syscall;
pub mod task;
pub mod time;
pub mod tlb;
pub mod tty;
pub mod uaccess;
pub mod vga;
pub mod vfs;
pub mod vmm;

/// Bring up the CPU tables and hardware interrupts.
pub fn init() {
    gdt::init();
    interrupts::init_idt();
    pat::init_cpu(); // per-CPU: APs will call it too
    enable_sse();
    syscall::init();
    timer::init();
    tasklet::init();
    interrupts::init_pic(); // 8259 + PIT until init_memory switches to the APIC
    x86_64::instructions::interrupts::enable();
    time::init(); // RTC + TSC calibration (needs the timer running)
    random::init(); // before anything wants a random number
}

pub use boot::BOOTLOADER_CONFIG;
pub use bootloader_api::{entry_point, BootInfo};

/// Pick the console display from the boot information: the bootloader's framebuffer
/// (UEFI GOP / VESA) if there is one, else VGA text mode. Safe to call before anything
/// else (no heap needed) and more than once.
pub fn init_console(boot_info: &'static BootInfo) {
    let h = boot::take(boot_info);
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = vga::WRITER.lock();
        if w.backend() != vga::Backend::None { return; }
        match h.framebuffer {
            Some((virt, info)) => {
                let (cols, rows) = fbcon::init(virt, info);
                w.attach(vga::Backend::Framebuffer, cols, rows);
            }
            None if vga::text_mode_present() => {
                serial_println!("[console] no framebuffer: VGA text mode");
                w.attach(vga::Backend::VgaText, 80, 25);
            }
            None => {
                // Logged to serial now; recorded in hw::skipped once the heap exists.
                serial_println!("[console] no framebuffer and no VGA text buffer: serial console only");
                NO_DISPLAY.store(true, core::sync::atomic::Ordering::Relaxed);
            }
        }
    });
}

static NO_DISPLAY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Re-map the framebuffer write-combining (much faster than the bootloader's mapping,
/// which gets whatever the MTRRs say, usually UC) and drop the bootloader's mapping.
fn remap_framebuffer_wc() {
    let Some((virt, len)) = fbcon::mapping() else { return };
    if memory::slot_base(boot::BOOT_FB_SLOT) > virt || virt >= memory::slot_base(boot::BOOT_FB_SLOT) + memory::SLOT_SIZE {
        return; // already remapped
    }
    let Some(phys) = memory::kernel_virt_to_phys(virt) else { return };
    fbcon::set_phys(phys);
    match vmm::ioremap(phys, len as u64, pat::CacheType::WriteCombining) {
        Ok(wc) => {
            x86_64::instructions::interrupts::without_interrupts(|| {
                let _w = vga::WRITER.lock(); // no rendering while the base moves
                fbcon::set_base(wc);
                memory::clear_kernel_slot(boot::BOOT_FB_SLOT);
            });
            serial_println!("[fbcon] framebuffer {:#x} (+{:#x}) remapped write-combining at {:#x}", phys, len, wc);
        }
        Err(e) => serial_println!("[fbcon] keeping the bootloader's framebuffer mapping (ioremap: {})", e),
    }
}

/// Paging, frame allocator and kernel heap, then the platform (ACPI tables, APIC
/// interrupt routing, PCIe). Call after `init`. Returns usable RAM in bytes.
pub fn init_memory(boot_info: &'static BootInfo) -> u64 {
    init_console(boot_info);
    memory::init(boot_info);
    if NO_DISPLAY.load(core::sync::atomic::Ordering::Relaxed) {
        hw::skipped("vga", "no framebuffer and no VGA text buffer: serial console only");
    }
    remap_framebuffer_wc();
    pat::log_mtrrs();
    let ram = frame::stats().total_frames * 4096;
    // The bootloader passes the RSDP (UEFI: from the system table; BIOS: its own scan).
    // acpi::init(None) falls back to scanning the BIOS areas.
    init_platform(boot::handover().and_then(|h| h.rsdp));
    ram
}

/// Firmware tables and interrupt controllers. Needs `memory::install`.
pub fn init_platform(rsdp: Option<u64>) {
    match acpi::init(rsdp) {
        Ok(a) => serial_println!("[acpi] {}", a.summary()),
        Err(e) => serial_println!("[acpi] unavailable: {}", e),
    }
    let _ = drivers::clocksource::hpet::init();
    time::calibrate_late(); // no PIT: TSC from the ACPI PM timer, before the LAPIC timer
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
    check_vga();
    // USB controllers belong to the firmware until we ask for them; on many boards its
    // SMM code also fakes a PS/2 keyboard until then. So: handoff first, then PS/2.
    drivers::usb::handoff_all();
    drivers::input::ps2::init();
    serial::init_irq();

    // DMA remapping before any driver gives a device an address (and after the USB
    // handoff: until then the firmware's USB DMA is still running).
    serial_println!("[iommu] {}", iommu::init());
}

/// The console fell back to VGA text mode: drop it if the FADT says there is no VGA.
fn check_vga() {
    let absent = acpi::get().and_then(|a| a.fadt).is_some_and(|f| f.vga_absent());
    if !absent { return; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = vga::WRITER.lock();
        if w.backend() == vga::Backend::VgaText { w.attach(vga::Backend::None, 80, 25); }
    });
    if !fbcon::present() { hw::skipped("vga", "ACPI FADT: VGA not present; console on serial only"); }
}

/// Turn on SSE for user programs: every x86_64 binary assumes SSE2 exists, and
/// compilers vectorise ordinary loops with it. (The kernel itself is built soft-float,
/// so it never touches these registers and there's nothing to save on syscalls.)
///
/// Everything is set explicitly rather than inherited: UEFI firmware may leave
/// CR4.OSXSAVE on (then CPUID tells programs AVX state is OS-managed, but context
/// switches only FXSAVE the SSE state), so it is turned off, like it is after a BIOS
/// boot; programs then see no AVX and stick to SSE.
pub(crate) fn enable_sse() {
    use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};
    unsafe {
        Cr0::update(|f| {
            f.remove(Cr0Flags::EMULATE_COPROCESSOR | Cr0Flags::TASK_SWITCHED);
            // NUMERIC_ERROR: x87 exceptions are #MF, not an interrupt from the PIC.
            f.insert(Cr0Flags::MONITOR_COPROCESSOR | Cr0Flags::NUMERIC_ERROR);
            // Ring 0 honours read-only pages too: a kernel write into a copy-on-write
            // page must fault rather than silently modify the other process's memory.
            f.insert(Cr0Flags::WRITE_PROTECT);
        });
        Cr4::update(|f| {
            f.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE);
            f.remove(Cr4Flags::OSXSAVE);
        });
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
    serial::flush(); // buffered output first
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

/// Make the console usable from a panic: interrupts off, the per-CPU atomic counts
/// cleared (so might_sleep checks don't fire again) and the serial lock broken.
pub fn panic_prepare() {
    x86_64::instructions::interrupts::disable();
    smp::stop_others();
    unsafe {
        sync::percpu::reset_for_panic();
        if serial::SERIAL1.is_locked() { serial::SERIAL1.force_unlock(); }
        klog::force_unlock();
    }
    serial::panic_mode();
}

pub fn test_panic_handler(info: &PanicInfo) -> ! {
    panic_prepare();
    serial_println!("[failed]\n\nError: {} (cpu {})\n", info, sync::percpu::cpu_id());
    stack_scan();
    panic_to_screen(info);
    exit_qemu(QemuExitCode::Failed);
    hlt_loop();
}

/// A rough backtrace for panics: the words on the current stack that are return
/// addresses into kernel text (the bytes before them are a call), innermost first, as
/// `[bt] 0x...` lines for `addr2line -f -i -C -e <kernel elf>`. Like Linux's
/// "unreliable" stack dump: stale return addresses show up too. (The kernel has no
/// frame pointers or unwinder.) Reads only pages the page tables map.
pub fn stack_scan() {
    extern "C" { static __ehdr_start: u8; static etext: u8; }
    let (lo, hi) = unsafe { (&__ehdr_start as *const u8 as u64, &etext as *const u8 as u64) };
    let rsp: u64;
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp) };
    #[cfg(kellos_kcov)]
    let rsp = lockup::scan_from(rsp);
    let off = memory::phys_offset();
    // Is `va` mapped (4-level walk from CR3 through the direct map)?
    let mapped = |va: u64| -> bool {
        if off == 0 { return false; }
        let mut table = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
        for level in (0..4).rev() {
            let idx = (va >> (12 + 9 * level)) & 0x1ff;
            let e = unsafe { core::ptr::read_volatile((off + table + idx * 8) as *const u64) };
            if e & 1 == 0 { return false; }
            if level > 0 && level < 3 && e & 0x80 != 0 { return true; } // 1 GiB / 2 MiB page
            table = e & 0x000f_ffff_ffff_f000;
        }
        true
    };
    let is_call = |ret: u64| -> bool {
        if ret < lo + 8 || ret > hi || !mapped(ret - 8) { return false; }
        let b = unsafe { core::slice::from_raw_parts((ret - 8) as *const u8, 8) };
        b[3] == 0xe8 || [2usize, 3, 4, 6, 7].iter().any(|&k| b[8 - k] == 0xff && (b[9 - k] >> 3) & 7 == 2)
    };
    let mut n = 0;
    let mut a = rsp & !7;
    let end = rsp.saturating_add(process::KSTACK_SIZE as u64);
    while a < end && n < 48 {
        if a & 0xfff == 0 || a == rsp & !7 { if !mapped(a) { break; } }
        let v = unsafe { core::ptr::read_volatile(a as *const u64) };
        if v >= lo && v < hi && is_call(v) { serial_println!("[bt] {:#x}", v); n += 1; }
        a += 8;
    }
}

/// Print a panic message on the console even if the panicking code held its locks.
pub fn panic_to_screen(info: &PanicInfo) {
    use core::fmt::Write;
    x86_64::instructions::interrupts::disable();
    unsafe {
        if vga::WRITER.is_locked() { vga::WRITER.force_unlock(); }
        fbcon::force_unlock();
    }
    if splash::end_for_panic() {
        fbcon::redraw();
    }
    let mut w = vga::WRITER.lock();
    let _ = write!(w, "\x1b[0m\x1b[1;37;41mKERNEL PANIC: {}\x1b[0m\n", info);
    drop(w);
    drivers::virtio::gpu::panic_flush();
}

#[cfg(test)]
bootloader_api::entry_point!(test_kernel_main, config = &BOOTLOADER_CONFIG);

#[cfg(test)]
fn test_kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // Same as the integration tests: unit tests (GPT, DHCP, HID, klog...) use the heap.
    init();
    init_memory(boot_info);
    test_main();
    hlt_loop();
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! { test_panic_handler(info) }
