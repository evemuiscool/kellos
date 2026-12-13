#![no_std] // no Rust standard library: there is no OS underneath us
#![no_main] // no normal `main`: the bootloader calls our entry point directly
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::task::keyboard;
use rust_os::vga::{Color, WRITER};
use rust_os::{allocator, vfs, println, process, programs, serial_println, statusbar};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let boot_info: &'static BootInfo = boot_info;
    rust_os::init_console(boot_info); // framebuffer or VGA text, before anything prints
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = WRITER.lock();
        w.clear_screen();
    });
    // The boot log goes to the console grid (and serial, klog, the USB log) but the
    // screen shows the splash until the GUI takes over (Esc shows the log).
    #[cfg(not(test))]
    rust_os::splash::begin();
    println!("rust-os booting (x86_64 long mode)");

    rust_os::init(); // GDT/TSS, IDT, SSE, syscalls, 100 Hz timer, PIC, interrupts on

    let ram = rust_os::init_memory(boot_info); // heap, then ACPI + APIC + PCIe
    rust_os::splash::show_logo();
    rust_os::splash::progress(10);

    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    keyboard::init(); // scancode queue, before any keyboard can deliver
    println!("usb: {}", rust_os::drivers::usb::init());
    println!("sound: {}", rust_os::drivers::sound::init());
    rust_os::splash::progress(25);
    match rust_os::ext2::init() {
        Ok(desc) => println!("/disk: {}", desc),
        Err(e) => println!("/disk: not mounted ({})", e),
    }
    if let Some(desc) = rust_os::logdisk::start() { println!("log: {}", desc); }
    match rust_os::ext2::mount_data("/root") {
        Some(Ok(desc)) => println!("/root: {}", desc),
        Some(Err(e)) => println!("/root: data partition not mounted ({})", e),
        None => {}
    }
    rust_os::splash::progress(35);
    let net_up = match rust_os::net::init() {
        Ok(desc) => { println!("net: {}", desc); true }
        Err(e) => { println!("net: down ({})", e); false }
    };
    if net_up { rust_os::net::netconsole_from_config(); }
    println!("hardware: {}", rust_os::hw::summary());
    process::init();
    rust_os::splash::progress(45);
    rust_os::kc::init(); // C init calls (drivers in csrc/)
    rust_os::splash::progress(80);
    println!("{} MiB RAM, {} MiB kernel heap, {} programs in /bin, CPU ~{} MHz", ram >> 20,
        allocator::heap_size() >> 20, programs::PROGRAMS.len(), rust_os::time::tsc_mhz());
    serial_println!("[serial] kernel up");

    #[cfg(test)]
    test_main();

    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().set_color(Color::White, Color::Black));
    statusbar::start();
    if net_up { rust_os::net::start_background(); }
    rust_os::drivers::usb::start_background();
    rust_os::splash::done(); // the login shell starts the GUI
    init_supervisor() // pid 0 from here on
}

/// Pid 0's job: start the login shell and restart it if it exits; reap orphans. Sleeps
/// on its child-event queue (woken when a child exits), with 1 s as a safety net.
fn init_supervisor() -> ! {
    loop {
        // A login shell (argv[0] "-name" makes it read /etc/profile): GNU bash if it was
        // built into the image, else BusyBox ash.
        let (shell, argv0) = if rust_os::programs::find("bash").is_some() { ("/bin/bash", "-bash") } else { ("/bin/sh", "-sh") };
        let pid = match process::spawn_foreground(shell, &[argv0]) {
            Ok(pid) => pid,
            Err(e) => {
                println!("init: cannot start {} (errno {})", shell, e);
                loop { process::reap_orphans(0); process::wait_any_child_event(1000); }
            }
        };
        process::INIT_PID.store(pid, Ordering::Relaxed);
        loop {
            process::wait_any_child_event(1000);
            process::reap_orphans(pid);
            if let Some(st) = process::try_reap(pid) {
                if rust_os::power::shutting_down() {
                    // Shutting down (power.rs): reap, don't restart.
                    loop { process::wait_any_child_event(1000); process::reap_orphans(0); }
                }
                println!("[init: {} exited (status {:#x}), restarting]", shell, st);
                break;
            }
        }
    }
}

#[cfg(not(test))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    rust_os::panic_prepare();
    serial_println!("KERNEL PANIC: {}", info);
    rust_os::stack_scan();
    rust_os::panic_to_screen(info);
    rust_os::logdisk::panic_flush(); // the USB stick's log partition, if there is one
    rust_os::hlt_loop();
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }
