#![no_std] // no Rust standard library: there is no OS underneath us
#![no_main] // no normal `main`: the bootloader calls our entry point directly
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::task::executor::Executor;
use rust_os::task::timer::sleep_ms;
use rust_os::task::{keyboard, Task};
use rust_os::vga::{Color, WRITER};
use rust_os::{allocator, fs, println, process, programs, serial_println, statusbar, tty};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let boot_info: &'static BootInfo = boot_info;
    rust_os::init_console(boot_info); // framebuffer or VGA text, before anything prints
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = WRITER.lock();
        w.clear_screen();
    });
    println!("rust-os booting (x86_64 long mode)");

    rust_os::init(); // GDT/TSS, IDT, SSE, syscalls, 100 Hz timer, PIC, interrupts on

    let ram = rust_os::init_memory(boot_info); // heap, then ACPI + APIC + PCIe

    fs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    keyboard::init(); // scancode queue, before any keyboard can deliver
    println!("usb: {}", rust_os::usb::init());
    match rust_os::ext2::init() {
        Ok(desc) => println!("/disk: {}", desc),
        Err(e) => println!("/disk: not mounted ({})", e),
    }
    let net_up = match rust_os::net::init() {
        Ok(desc) => { println!("net: {}", desc); true }
        Err(e) => { println!("net: down ({})", e); false }
    };
    if net_up { rust_os::net::netconsole_from_config(); }
    println!("hardware: {}", rust_os::hw::summary());
    process::init();
    println!("{} MiB RAM, {} MiB kernel heap, {} programs in /bin, CPU ~{} MHz", ram >> 20,
        allocator::heap_size() >> 20, programs::PROGRAMS.len(), rust_os::time::tsc_mhz());
    serial_println!("[serial] kernel up");

    #[cfg(test)]
    test_main();

    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().set_color(Color::White, Color::Black));
    let mut executor = Executor::new();
    executor.spawn(Task::new("status-bar", statusbar::run()));
    executor.spawn(Task::new("init", init_supervisor()));
    if net_up { executor.spawn(Task::new("net", rust_os::net::run())); }
    executor.spawn(Task::new("usb", rust_os::usb::run()));
    executor.run(); // pid 0: runs async tasks, otherwise idles while processes run
}

/// Start /bin/sh as the first process and restart it if it exits; reap orphans.
async fn init_supervisor() {
    loop {
        // A login shell (argv[0] "-name" makes it read /etc/profile): GNU bash if it was
        // built into the image, else BusyBox ash.
        let (shell, argv0) = if rust_os::programs::find("bash").is_some() { ("/bin/bash", "-bash") } else { ("/bin/sh", "-sh") };
        let pid = match process::spawn(shell, &[argv0]) {
            Ok(pid) => pid,
            Err(e) => { println!("init: cannot start {} (errno {})", shell, e); return; }
        };
        process::INIT_PID.store(pid, Ordering::Relaxed);
        tty::set_foreground(pid);
        loop {
            sleep_ms(100).await;
            process::reap_orphans(pid);
            if let Some(st) = process::try_reap(pid) {
                println!("[init: {} exited (status {:#x}), restarting]", shell, st);
                break;
            }
        }
    }
}

#[cfg(not(test))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    x86_64::instructions::interrupts::disable();
    serial_println!("KERNEL PANIC: {}", info);
    rust_os::panic_to_screen(info);
    rust_os::hlt_loop();
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }
