//! Filesystem integrity, clean shutdown: stress a fresh scratch ext2 image (ext3 as
//! fsck3_clean, the same file; not a
//! snapshot: tools/runner.sh attaches target/test-fsck.img and boots with -m 256M),
//! sync, unmount, and power off. The runner then runs the host's `e2fsck -fn` on the
//! image and fails the test unless it is clean.
//!
//! The big file (300 MiB: more than half of the 256 MiB guest, and more than all of it) is
//! read back twice through the page cache, which must be reclaimed, not run out.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::process::{self, exited};
use kellos::vfs::pagecache;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use kellos::{ext2, frame, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    let d = ext2::init().expect("scratch disk did not mount");
    serial_println!("[fsck] {}", d);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn run(path: &str, argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground(path, argv).expect("spawn");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into_owned())
}

#[test_case]
fn a_stress_the_scratch_filesystem_under_memory_pressure() {
    let total_mib = frame::stats().total_frames * 4096 >> 20;
    let t0 = kellos::task::timer::uptime_ms();
    let (st, out) = run("/usr/bin/fsstress", &["fsstress", "/disk", "300"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("fsstress done"), "{}", out);
    serial_println!("[fsck] stress took {} ms; guest RAM {} MiB; page cache now {} pages; {} pages reclaimed; {} flusher runs; {} writeback errors",
        kellos::task::timer::uptime_ms() - t0, total_mib, pagecache::cached_pages(),
        pagecache::RECLAIMED.load(Ordering::Relaxed), pagecache::FLUSHER_RUNS.load(Ordering::Relaxed),
        pagecache::WRITEBACK_ERRORS.load(Ordering::Relaxed));
    assert!(pagecache::RECLAIMED.load(Ordering::Relaxed) > 0, "more than RAM was read, yet nothing was reclaimed");
    assert_eq!(pagecache::WRITEBACK_ERRORS.load(Ordering::Relaxed), 0);
}

/// Reading a file's block map can need a frame when memory is short. Reclaim then runs
/// with the file's I/O lock held, and writing back dirty pages of that same file took the
/// lock again ("Mutex locked twice"). Set up exactly that: dirty pages, nothing clean to
/// drop, no free memory, and a read whose indirect block isn't cached.
#[test_case]
fn b_reclaim_under_a_files_io_lock_leaves_its_pages_dirty() {
    const PAGE: usize = 4096;
    const PAGES: u64 = 1024; // 4 MiB: 1 KiB blocks need indirect blocks from page 3 on
    assert_eq!(run("/bin/rm", &["rm", "/disk/big"]).0, exited(0)); // room for the next test
    let root = vfs::mount::root_path();
    let f = vfs::namei::open(&root, &root, "/disk/iolock", vfs::O_CREAT | vfs::O_RDWR, 0o644).expect("open");
    for i in 0..PAGES { assert_eq!(f.pwrite(&[i as u8; PAGE], i * PAGE as u64), Ok(PAGE)); }
    vfs::mount::sync_all().expect("sync");
    let mapping = f.inode.mapping.clone().expect("no page cache");
    let mut hog: Vec<x86_64::PhysAddr> = Vec::with_capacity(frame::free_frames() as usize + 65536);
    for i in 600..664 { assert_eq!(f.pwrite(&[0xd0 ^ i as u8; PAGE], i * PAGE as u64), Ok(PAGE)); }
    pagecache::drop_clean();
    while frame::free_frames() > pagecache::low_watermark() / 2 { hog.push(frame::alloc_frame().expect("frame")); }
    let dirty = mapping.ndirty();
    assert!(dirty > 0, "the flusher got there first");
    let mut buf = alloc::vec![0u8; PAGE];
    let r = mapping.ops.readpages(900, &mut [&mut buf[..]]);
    let still_dirty = mapping.ndirty();
    for p in hog.drain(..) { frame::free_frame(p); }
    assert_eq!(r, Ok(()));
    assert!(buf.iter().all(|&b| b == 900u64 as u8));
    assert_eq!(still_dirty, dirty, "pages of a file being read can't be written back");
    // Nothing was lost: written back now, and read again from the disk.
    vfs::mount::sync_all().expect("sync");
    assert_eq!(mapping.ndirty(), 0);
    pagecache::drop_clean();
    for i in 0..PAGES {
        assert_eq!(f.pread(&mut buf, i * PAGE as u64), Ok(PAGE));
        let want = if (600..664).contains(&i) { 0xd0 ^ i as u8 } else { i as u8 };
        assert!(buf.iter().all(|&b| b == want), "page {}", i);
    }
}

/// Several processes reading and writing two files bigger than RAM, all reclaiming from
/// each other's: no deadlock, and every block keeps its contents.
#[test_case]
fn c_reclaim_during_concurrent_file_io() {
    let (st, out) = run("/usr/bin/fsreclaim", &["fsreclaim", "/disk", "140", "4000"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("fsreclaim: done"), "{}", out);
    assert_eq!(pagecache::WRITEBACK_ERRORS.load(Ordering::Relaxed), 0);
}

#[test_case]
fn z_sync_unmount_and_shut_down_cleanly() {
    vfs::mount::sync_all().expect("sync");
    vfs::mount::shutdown();
    assert!(!vfs::mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "ext2/3 still mounted after shutdown");
    serial_println!("[fsck] filesystems unmounted; the runner checks the image with e2fsck");
}
