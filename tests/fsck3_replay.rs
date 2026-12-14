//! ext3 journal replay by Kellos: the image fsck3_crash left (the plug pulled mid-
//! stress, needs_recovery set) is mounted read-write, which replays the journal. The
//! files are listed and read, more changes are made, and the filesystem is unmounted;
//! the runner's `e2fsck -fn` must then find it clean.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::vec;
use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::process;
use kellos::vfs::mount::Path;
use kellos::vfs::namei;
use kellos::vfs::{O_CREAT, O_RDONLY, O_WRONLY};
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use kellos::{ext2, programs, serial_println, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    let d = ext2::init().expect("scratch disk did not mount");
    serial_println!("[fsck3] {}", d);
    assert!(!d.contains("read-only"), "ext3 mounted read-only: {}", d);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn root() -> Path { vfs::mount::root_path() }

fn open(path: &str, flags: u32) -> vfs::Result<vfs::FileRef> { namei::open(&root(), &root(), path, flags, 0o644) }

/// Read a file through; its size, and its first 64 bytes.
fn read_through(path: &str) -> (usize, Vec<u8>) {
    let f = open(path, O_RDONLY).unwrap_or_else(|e| panic!("open {}: {}", path, e));
    let mut buf = vec![0u8; 65536];
    let (mut total, mut head) = (0, Vec::new());
    loop {
        let n = f.read(&mut buf).unwrap_or_else(|e| panic!("read {}: {}", path, e));
        if n == 0 { return (total, head); }
        if head.len() < 64 { head.extend_from_slice(&buf[..n.min(64 - head.len())]); }
        total += n;
    }
}

fn names(dir: &str) -> Vec<String> {
    let f = open(dir, O_RDONLY).unwrap_or_else(|e| panic!("open {}: {}", dir, e));
    let mut pos = 0;
    let mut v = Vec::new();
    f.fops.readdir(&f, &mut pos, &mut |n, _, _, _| { if n != "." && n != ".." { v.push(String::from(n)); } true }).unwrap();
    v
}

#[test_case]
fn a_replayed_tree_reads_back() {
    let many = names("/disk/many");
    assert!(many.len() >= 2250, "/disk/many has {} entries", many.len());
    let mut files = 0;
    let mut bytes = 0;
    for d in ["/disk/dir0", "/disk/dir1", "/disk/dir2", "/disk/dir3"] {
        for n in names(d) {
            let p = format!("{}/{}", d, n);
            if n.starts_with("sl") { continue; } // may point at files unlinked since
            bytes += read_through(&p).0;
            files += 1;
        }
    }
    let big = read_through("/disk/big").0;
    serial_println!("[fsck3] {} entries in /disk/many; {} files ({} bytes) and /disk/big ({} bytes) read", many.len(), files, bytes, big);
}

#[test_case]
fn b_more_changes_after_replay() {
    namei::mkdir(&root(), &root(), "/disk/after", 0o755).unwrap();
    for i in 0..10 {
        let f = open(&format!("/disk/after/f{}", i), O_WRONLY | O_CREAT).unwrap();
        f.write(format!("hello {}\n", i).as_bytes()).unwrap();
    }
    for n in names("/disk/many") { namei::unlink(&root(), &root(), &format!("/disk/many/{}", n)).unwrap(); }
    namei::rmdir(&root(), &root(), "/disk/many").unwrap();
    namei::rename(&root(), &root(), "/disk/after", &root(), "/disk/after2", 0).unwrap();
    assert_eq!(read_through("/disk/after2/f7").1, b"hello 7\n");
}

#[test_case]
fn z_sync_unmount_and_shut_down_cleanly() {
    vfs::mount::sync_all().expect("sync");
    vfs::mount::shutdown();
    assert!(!vfs::mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "ext3 still mounted after shutdown");
    serial_println!("[fsck3] unmounted; the runner checks the image with e2fsck");
}
