//! Linux's DRM code and amdgpu (target/amdgpu/linux.o from tools/build-amdgpu.sh) on our
//! glue (csrc/amdgpu). Only meaningful in a kernel built with
//! KELLOS_AMDGPU=target/amdgpu/linux.o; otherwise every test passes as skipped.
//! QEMU has no AMD GPU: amdgpu only registers here. What runs is Linux's bochs driver for
//! QEMU's own display, through the same DRM core, TTM, atomic modesetting and glue.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use kellos::process;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use kellos::{kc, programs, serial_println, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    process::init();
    #[cfg(kellos_amdgpu)]
    kc::linux::allow_test_drivers();
    // As in a real boot, the splash is up while the driver takes the display over.
    kellos::splash::begin();
    kellos::splash::show_logo();
    kc::init();
    assert!(kellos::splash::active() || !kellos::fbcon::present());
    kellos::splash::end();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// Both displays (the VGA and the bochs-display) got a DRM node, with no WARN on the way.
#[test_case]
fn drm_nodes() {
    #[cfg(kellos_amdgpu)]
    {
        let root = vfs::mount::root_path();
        for n in ["card0", "card1"] {
            let p = alloc::format!("/dev/dri/{n}");
            assert!(vfs::namei::lookup_path(&root, &root, &p, vfs::namei::FOLLOW).is_ok(), "{p} missing");
        }
        assert_eq!(kc::linux::WARNINGS.load(core::sync::atomic::Ordering::Relaxed), 0, "Linux code raised WARNs");
        return;
    }
    #[allow(unreachable_code)]
    { serial_println!("skipped: built without KELLOS_AMDGPU"); }
}

/// The console left the boot framebuffer for a buffer of the DRM driver's, and draws there
/// (also after drmtest had the display: tests run in order, and it checks again).
#[cfg(kellos_amdgpu)]
fn check_console() {
    let i = kellos::fbcon::info().expect("no framebuffer console");
    assert_eq!((i.width, i.height, i.bytes_per_pixel), (1280, 800, 4));
    let lit = |i: &kellos::fbcon::FbInfo| (0..i.height * i.pitch / 4)
        .filter(|n| unsafe { core::ptr::read_volatile((i.virt as *const u32).add(*n)) } & 0xFF_FFFF != 0).count();
    kellos::println!("{}", "#".repeat(100));
    let n = lit(&i);
    assert!(n > 1000, "the console's buffer is blank ({n} pixels lit)");
}

#[test_case]
fn console_on_drm() {
    #[cfg(kellos_amdgpu)]
    check_console();
}

/// user/c/drmtest.c on both displays: mode set, mapped buffers, page flips with events,
/// dma-bufs, fork.
#[test_case]
fn drm_client() {
    #[cfg(kellos_amdgpu)]
    for card in ["/dev/dri/card1", "/dev/dri/card0"] {
        use alloc::{string::String, vec::Vec};
        x86_64::instructions::interrupts::without_interrupts(|| *kellos::tty::CAPTURE.lock() = Some(Vec::new()));
        let pid = process::spawn_foreground("/usr/bin/drmtest", &["/usr/bin/drmtest", card]).expect("spawn");
        let st = process::wait_blocking(pid);
        let out = x86_64::instructions::interrupts::without_interrupts(|| kellos::tty::CAPTURE.lock().take().unwrap());
        let out = String::from_utf8_lossy(&out).into_owned();
        serial_println!("{}", out.trim_end());
        assert_eq!(st, process::exited(0), "drmtest {card}:\n{out}");
        assert!(out.contains("driver bochs-drm") && out.contains("drmtest: ok"), "{out}");
        assert_eq!(kc::linux::WARNINGS.load(core::sync::atomic::Ordering::Relaxed), 0, "Linux code raised WARNs");
        check_console();
    }
}
