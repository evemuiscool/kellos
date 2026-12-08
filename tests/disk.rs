//! ext2-on-ATA tests. Boots with target/test-disk.img as a snapshot, so writes vanish.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{ext2, fs, programs, tty};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    rust_os::init();
    let phys = VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { rust_os::memory::init(phys) };
    let mut frames = unsafe { rust_os::memory::BootInfoFrameAllocator::init(&boot_info.memory_map) };
    rust_os::allocator::init_heap(&mut mapper, &mut frames).expect("heap init failed");
    rust_os::memory::install(phys, frames);
    fs::init(programs::PROGRAMS);
    ext2::init().expect("test disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn("/usr/bin/sh", &["sh"]).unwrap();
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8(out).unwrap())
}

#[test_case]
fn reads_files_made_by_mkfs_and_debugfs() {
    let (st, out) = sh("cat /disk/README.txt\nls /disk\nexit\n");
    assert_eq!(st, exited(0));
    assert!(out.contains("ext2 disk image"), "{}", out);
    assert!(out.contains("lost+found/") && out.contains("docs/"), "{}", out);
}

#[test_case]
fn create_write_append_remove() {
    let (st, out) = sh("\
mkdir /disk/t
echo first > /disk/t/f
echo second >> /disk/t/f
cat /disk/t/f
cd /disk/t
ls -l
rm f
cd /
rm /disk/t
ls /disk
exit 5
");
    assert_eq!(st, exited(5), "{}", out);
    assert!(out.contains("first\nsecond\n"), "{}", out);
    assert!(out.contains("13  f"), "ls -l should show a 13-byte file: {}", out);
    let after_rm = &out[out.rfind("ls /disk").unwrap_or(0)..];
    assert!(!after_rm.contains("t/"), "{}", out);
}

#[test_case]
fn run_a_program_stored_on_disk() {
    // rust-hello is ~13 KiB: more than 12 direct blocks, so it needs an indirect block.
    let (st, out) = sh("cp /bin/rust-hello /disk/rh\n/disk/rh\nrm /disk/rh\nexit\n");
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("Hello from Rust in ring 3"), "{}", out);
    assert!(out.contains("[exit 42]"), "{}", out);
}

#[test_case]
fn large_file_uses_double_indirect_and_frees_everything() {
    let free_before = ext2::with(|f| Ok(f.free_blocks())).unwrap();
    let data: Vec<u8> = (0..300 * 1024u32).map(|i| (i * 7 % 251) as u8).collect();
    ext2::with(|f| {
        let ino = f.create(2, "big", 0o644)?;
        assert_eq!(f.write(ino, 0, &data)?, data.len());
        let mut back = alloc::vec![0u8; data.len()];
        assert_eq!(f.read(ino, 0, &mut back)?, data.len());
        assert!(back == data, "read back differs");
        // 300 data blocks + 1 single-indirect + 1 double + 1 second-level table
        assert_eq!(free_before - f.free_blocks(), 300 + 3);
        f.unlink(2, "big")?;
        Ok(())
    }).unwrap();
    assert_eq!(ext2::with(|f| Ok(f.free_blocks())).unwrap(), free_before, "blocks leaked");
}

#[test_case]
fn many_directory_entries_spill_into_new_blocks() {
    ext2::with(|f| {
        let d = f.mkdir(2, "many")?;
        for i in 0..100 { f.create(d, &alloc::format!("file-number-{:03}", i), 0o644)?; }
        let names: Vec<String> = f.dir_entries(d)?.into_iter().map(|e| e.0).collect();
        assert_eq!(names.len(), 102); // + "." and ".."
        assert!(f.read_inode(d)?.size() > 1024, "directory should have grown past one block");
        for i in 0..100 { f.unlink(d, &alloc::format!("file-number-{:03}", i))?; }
        f.rmdir(2, "many")?;
        assert_eq!(f.lookup(2, "many"), Err(rust_os::syscall::errno::ENOENT));
        Ok(())
    }).unwrap();
}

#[test_case]
fn errors_match_linux() {
    let (_, out) = sh("rm /disk/docs\nmkdir /disk/docs\ncat /disk/nope\nrm /disk\nexit\n");
    assert!(out.contains("Directory not empty"), "{}", out);
    assert!(out.contains("File exists"), "{}", out);
    assert!(out.contains("No such file or directory"), "{}", out);
    let _ = "x".to_string();
}
