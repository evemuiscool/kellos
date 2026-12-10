//! Step 4c: VMAs, demand paging, file and device mmap. Each case runs a subtest of
//! user/c/mmaptest.c (tmpfs in /tmp and ext2 on the test disk snapshot in /disk) and
//! checks its exit status; a few look at the kernel's side (pixels, frames, leaks).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{ext2, mm, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    let _ = ext2::init();
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn run(argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground(argv[0], argv).expect("spawn");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into_owned())
}

fn mmaptest(args: &[&str]) -> String {
    let mut argv = alloc::vec!["/usr/bin/mmaptest"];
    argv.extend_from_slice(args);
    let (st, out) = run(&argv);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "mmaptest {:?}:\n{}", args, out);
    assert!(out.contains("done "), "{}", out);
    out
}

fn disk_mounted() -> bool { vfs::namei::lookup_path(&vfs::mount::root_path(), &vfs::mount::root_path(), "/disk/lost+found", vfs::namei::FOLLOW).is_ok() }

#[test_case]
fn anonymous_memory_is_lazy() { mmaptest(&["anon"]); }

#[test_case]
fn private_file_mappings_tmpfs() { mmaptest(&["private", "/tmp"]); }

#[test_case]
fn private_file_mappings_ext2() {
    if !disk_mounted() { serial_println!("(no /disk: skipped)"); return; }
    mmaptest(&["private", "/disk"]);
}

#[test_case]
fn shared_file_mappings_tmpfs() { mmaptest(&["shared", "/tmp"]); }

#[test_case]
fn shared_file_mappings_ext2() {
    if !disk_mounted() { serial_println!("(no /disk: skipped)"); return; }
    mmaptest(&["shared", "/disk"]);
}

#[test_case]
fn past_end_of_file_is_sigbus() {
    mmaptest(&["sigbus", "/tmp"]);
    if disk_mounted() { mmaptest(&["sigbus", "/disk"]); }
}

#[test_case]
fn mprotect_is_enforced() { mmaptest(&["mprotect"]); }

#[test_case]
fn munmap_splits_vmas() { mmaptest(&["split"]); }

#[test_case]
fn proc_pid_maps() {
    let out = mmaptest(&["maps"]);
    assert!(out.contains("[heap]") && out.contains("/usr/bin/mmaptest"), "{}", out);
    // BusyBox reading its own and another process's maps.
    if programs::find("busybox").is_none() { return; }
    let (st, out) = run(&["/bin/sh", "-c", "cat /proc/self/maps; cat /proc/$$/maps | grep -c stack"]);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("/bin/cat") && out.contains("[stack]") && out.lines().any(|l| l.trim() == "1"), "{}", out);
}

#[test_case]
fn mremap_grows_moves_shrinks() { mmaptest(&["mremap"]); }

#[test_case]
fn shared_anonymous_and_dev_zero() { mmaptest(&["zero"]); }

#[test_case]
fn stack_grows_on_demand() { mmaptest(&["stack"]); }

#[test_case]
fn madvise_and_mincore() { mmaptest(&["madvise"]); }

#[test_case]
fn exec_maps_programs_from_the_page_cache() { mmaptest(&["exec-shares"]); }

#[test_case]
fn framebuffer_mmap_draws_pixels() {
    let Some(info) = rust_os::fbcon::info() else { serial_println!("(no framebuffer: skipped)"); return };
    // The pixel at (40,40) through the kernel's own mapping (3 or 4 bytes).
    let pixel = || {
        let at = info.virt + 40 * info.pitch as u64 + 40 * info.bytes_per_pixel as u64;
        (0..info.bytes_per_pixel).fold(0u32, |v, b| v | (unsafe { core::ptr::read_volatile((at + b as u64) as *const u8) } as u32) << (8 * b))
    };
    let out = mmaptest(&["fb"]);
    assert!(rust_os::fbcon::graphics(), "the program switched to graphics mode");
    let px = pixel();
    let want = out.lines().find_map(|l| l.strip_prefix("fb-red ")).and_then(|h| u32::from_str_radix(h.trim().trim_start_matches("0x"), 16).ok());
    assert_eq!(Some(px), want, "pixel at (40,40)");
    // The console doesn't draw over it in graphics mode...
    rust_os::println!("this must not reach the screen");
    assert_eq!(pixel(), px);
    // ...and repaints when text mode comes back.
    rust_os::fbcon::set_graphics(false);
    assert_ne!(pixel(), px, "console redrawn over the square");
}

#[test_case]
fn dev_mem_maps_firmware_tables() {
    // An ACPI table (firmware memory, not RAM the kernel manages): its signature.
    let Some(acpi) = rust_os::acpi::get() else { serial_println!("(no ACPI: skipped)"); return };
    let &(sig, phys) = acpi.tables.first().expect("an ACPI table");
    let arg = alloc::format!("{:#x}", phys);
    let out = mmaptest(&["devmem", &arg]);
    let want = alloc::format!("devmem-mmap {}", core::str::from_utf8(&sig).unwrap());
    assert!(out.contains(&want), "expected {} in\n{}", want, out);
}

#[test_case]
fn z_no_frames_or_address_spaces_leak() {
    // Everything above again, a few times: frames, address spaces and the heap must
    // come back to where they were.
    for args in [&["anon"][..], &["private", "/tmp"], &["shared", "/tmp"], &["mprotect"], &["zero"], &["mremap"], &["madvise"], &["highva"]] {
        mmaptest(args);
    }
    let frames = process::frames_in_use();
    let heap = rust_os::allocator::heap_free_bytes();
    let mms = mm::mm_count();
    for _ in 0..3 {
        for args in [&["anon"][..], &["private", "/tmp"], &["shared", "/tmp"], &["sigbus", "/tmp"], &["mprotect"], &["split"],
                     &["zero"], &["mremap"], &["madvise"], &["stack"], &["highva"], &["memfd"]] {
            mmaptest(args);
        }
    }
    assert_eq!(mm::mm_count(), mms, "address spaces leaked");
    assert_eq!(mm::shared_writable_vmas(), 0, "VMA accounting");
    let now = process::frames_in_use();
    assert!(now <= frames + 16, "physical frames leaked: {} -> {}", frames, now);
    assert!(rust_os::allocator::heap_free_bytes() + 64 * 1024 >= heap, "kernel heap leaked");
}

#[test_case]
fn user_space_spans_128_tib() { mmaptest(&["highva"]); }

#[test_case]
fn memfd_create_shared_file() { mmaptest(&["memfd"]); }
