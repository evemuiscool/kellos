//! NVIDIA's resource manager (nv-kernel.o from tools/build-nvidia.sh) running on our
//! glue (csrc/nvidia/). Only meaningful in a kernel built with
//! RUSTOS_NVIDIA=target/nvidia/nv-kernel.o; otherwise every test passes as skipped.
//! QEMU has no NVIDIA GPU: this covers what RM does without one (its core init).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

use core::panic::PanicInfo;
use rust_os::process;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{kc, programs, serial_println, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    process::init();
    kc::init(); // runs nvidia_init_module -> rm_init_rm()
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[cfg(rustos_nvidia)]
extern "C" {
    static rk_nv_rm_state: i32;
}

#[test_case]
fn rm_core_initialises() {
    #[cfg(rustos_nvidia)]
    assert_eq!(unsafe { rk_nv_rm_state }, 1, "rm_init_rm() did not succeed (see NVRM lines above)");
    #[cfg(not(rustos_nvidia))]
    serial_println!("(skipped: built without RUSTOS_NVIDIA)");
}

#[test_case]
fn z_no_c_warnings() {
    assert_eq!(kc::WARNINGS.load(core::sync::atomic::Ordering::Relaxed), 0, "C code hit WARN_ON");
}
