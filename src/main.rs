#![no_std] // no Rust standard library: there is no OS underneath us
#![no_main] // no normal `main`: the bootloader calls our entry point directly
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::task::keyboard;
use kellos::vga::{Color, WRITER};
use kellos::{allocator, vfs, println, process, programs, serial_println, statusbar};
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let boot_info: &'static BootInfo = boot_info;
    kellos::init_console(boot_info); // framebuffer or VGA text, before anything prints
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = WRITER.lock();
        w.clear_screen();
    });
    // The boot log goes to the console grid (and serial, klog, the USB log) but the
    // screen shows the splash until the GUI takes over (Esc shows the log).
    #[cfg(not(test))]
    kellos::splash::begin();
    println!("kellos booting (x86_64 long mode)");

    kellos::init(); // GDT/TSS, IDT, SSE, syscalls, 100 Hz timer, PIC, interrupts on

    let ram = kellos::init_memory(boot_info); // heap, then ACPI + APIC + PCIe
    kellos::drivers::virtio::init_early(); // the host's random numbers
    kellos::splash::show_logo();
    kellos::splash::progress(10);

    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    keyboard::init(); // scancode queue, before any keyboard can deliver
    println!("usb: {}", kellos::drivers::usb::init());
    println!("sound: {}", kellos::drivers::sound::init());
    kellos::splash::progress(25);
    match kellos::ext2::init() {
        Ok(desc) => println!("/disk: {}", desc),
        Err(e) => println!("/disk: not mounted ({})", e),
    }
    if let Some(desc) = kellos::logdisk::start() { println!("log: {}", desc); }
    kellos::splash::progress(35);
    let net_up = match kellos::net::init() {
        Ok(desc) => { println!("net: {}", desc); true }
        Err(e) => { println!("net: down ({})", e); false }
    };
    if net_up { kellos::net::netconsole_from_config(); }
    println!("hardware: {}", kellos::hw::summary());
    process::init();
    kellos::drivers::virtio::init(); // screen, keyboards, consoles, balloon
    // The data partition at /data, with /root, /usr/local, /etc, ... bound from it
    // (persist.rs). Files are written there, so after process::init.
    // An installer boot (tools/mkinstaller.sh) leaves installed systems' data and EFI
    // partitions alone: it runs from RAM.
    let installer = kellos::block::installer_mode();
    if installer { println!("installer: this is the Kellos installer (kellos-install)"); }
    match if installer { None } else { kellos::persist::setup() } {
        Some(Ok(desc)) => println!("/data: {}", desc),
        Some(Err(e)) => println!("/data: data partition not mounted ({})", e),
        None => {}
    }
    if let Err(e) = kellos::persist::machine_id() { println!("/etc/machine-id: {}", e); }
    match if installer { None } else { kellos::persist::setup_boot() } {
        Some(Ok(desc)) => println!("/boot: {}", desc),
        Some(Err(e)) => println!("/boot: EFI partition not mounted ({})", e),
        None => {}
    }
    kellos::splash::progress(45);
    kellos::kc::init(); // C init calls (drivers in csrc/)
    kellos::splash::progress(80);
    println!("{} MiB RAM, {} MiB kernel heap, {} programs in /bin, CPU ~{} MHz", ram >> 20,
        allocator::heap_size() >> 20, programs::PROGRAMS.len(), kellos::time::tsc_mhz());
    serial_println!("[serial] kernel up");

    #[cfg(test)]
    test_main();

    x86_64::instructions::interrupts::without_interrupts(|| WRITER.lock().set_color(Color::White, Color::Black));
    statusbar::start();
    // WiFi cards load firmware from the filesystems; their threads start the network's
    // background work themselves.
    let wifi = kellos::drivers::net::wifi::init() > 0;
    if net_up { kellos::net::start_background(); }
    kellos::drivers::usb::start_background();
    kellos::splash::done(); // the login shell starts the GUI
    init_supervisor((net_up || wifi) && !installer, wifi) // pid 0 from here on
}

/// Pid 0's job: start the login shell and restart it if it exits; reap orphans. Sleeps
/// on its child-event queue (woken when a child exits), with 1 s as a safety net.
/// `sshd`: start the SSH server too, once (user/scripts/kellos-sshd: it only listens if
/// root has authorized keys). `wifi`: join a saved WiFi network (user/c/wifi.c).
fn init_supervisor(mut sshd: bool, mut wifi: bool) -> ! {
    let mut ldconfig = true;
    loop {
        // A login shell (argv[0] "-name" makes it read /etc/profile): GNU bash if it was
        // built into the image, else BusyBox ash.
        let (shell, argv0) = if kellos::programs::find("bash").is_some() { ("/bin/bash", "-bash") } else { ("/bin/sh", "-sh") };
        let pid = match process::spawn_foreground(shell, &[argv0]) {
            Ok(pid) => pid,
            Err(e) => {
                println!("init: cannot start {} (errno {})", shell, e);
                loop { process::reap_orphans(0); process::wait_any_child_event(1000); }
            }
        };
        process::INIT_PID.store(pid, Ordering::Relaxed);
        // The dynamic linker's cache, for the libraries of this boot image and of what is
        // installed on the data partition: either may have changed since it was made.
        if core::mem::take(&mut ldconfig) {
            if let Err(e) = process::spawn("/bin/sh", &["sh", "-c", "[ ! -x /sbin/ldconfig ] || exec /sbin/ldconfig >/dev/null 2>&1 </dev/null"]) {
                println!("init: cannot start ldconfig (errno {})", e);
            }
        }
        if core::mem::take(&mut sshd) && kellos::programs::find("dropbearmulti").is_some() {
            if let Err(e) = process::spawn("/bin/sh", &["sh", "-c", "exec kellos-sshd start >/dev/null 2>>/var/log/sshd.log </dev/null"]) {
                println!("init: cannot start kellos-sshd (errno {})", e);
            }
        }
        if core::mem::take(&mut wifi) {
            if let Err(e) = process::spawn("/bin/sh", &["sh", "-c", "exec wifi auto >/dev/null 2>&1 </dev/null"]) {
                println!("init: cannot start wifi auto (errno {})", e);
            }
        }
        loop {
            process::wait_any_child_event(1000);
            process::reap_orphans(pid);
            if let Some(st) = process::try_reap(pid) {
                if kellos::power::shutting_down() {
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
    kellos::panic_prepare();
    serial_println!("KERNEL PANIC: {}", info);
    kellos::stack_scan();
    kellos::panic_to_screen(info);
    kellos::logdisk::panic_flush(); // the USB stick's log partition, if there is one
    kellos::hlt_loop();
}

#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }
