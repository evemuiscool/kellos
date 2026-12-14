//! Disk cache flushes (run as fsck3_flush: a fresh scratch ext3 image on AHCI, checked
//! with the host's e2fsck afterwards, tools/runner.sh). Writes don't flush the
//! device's write cache; sync, fsync, unmount and the journal's barriers do:
//! - a burst of writes and one sync: far fewer FLUSH CACHE commands than writes;
//! - fsync flushes, also for data overwritten in place (no transaction), and an fsync
//!   with nothing new written sends no flush;
//! - the JBD2 barriers, from the order of writes and flushes the disk saw: a flush
//!   before and after every commit block, and before the journal superblock marks the
//!   journal empty (the blocks it held are home), and unmount ends with a flush.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::block::{self, Event};
use kellos::drivers::block::ahci;
use kellos::vfs::mount::{self, Path};
use kellos::vfs::{self, namei, O_CREAT, O_RDWR, O_TRUNC, O_WRONLY};
use kellos::{entry_point, ext2, programs, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

static mut DISK: String = String::new();

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    let d = ext2::init().expect("scratch disk did not mount");
    serial_println!("[flush] {}", d);
    assert!(d.contains("ext3") && !d.contains("read-only"), "want ext3 read-write: {}", d);
    // "... on ahci0p1 (EmulatedDisk), ..."
    let name = d.split(" on ").nth(1).and_then(|s| s.split(' ').next()).expect("device name").into();
    unsafe { DISK = name };
    kellos::process::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn disk() -> &'static str { unsafe { (*core::ptr::addr_of!(DISK)).as_str() } }

fn root() -> Path { mount::root_path() }

fn open(path: &str, flags: u32) -> vfs::FileRef {
    namei::open(&root(), &root(), path, flags, 0o644).unwrap_or_else(|e| panic!("open {}: {:?}", path, e))
}

fn write_file(path: &str, data: &[u8]) {
    let f = open(path, O_WRONLY | O_CREAT | O_TRUNC);
    assert_eq!(f.write(data).unwrap(), data.len());
}

fn sync() { let _ = mount::sync_all(); block::flush_all(); }

/// (writes passed to drivers, FLUSH CACHE EXT commands) so far.
fn counts() -> (u64, u64) { (block::WRITES.load(Ordering::Relaxed), ahci::FLUSHES.load(Ordering::Relaxed)) }

#[test_case]
fn a_burst_of_writes_needs_few_flushes() {
    namei::mkdir(&root(), &root(), "/disk/burst", 0o755).unwrap();
    sync();
    let (w0, f0) = counts();
    for i in 0..300 {
        let data = vec![(i % 251) as u8; 4096 + i * 13];
        write_file(&format!("/disk/burst/f{}", i), &data);
    }
    sync();
    let (w1, f1) = counts();
    let (writes, flushes) = (w1 - w0, f1 - f0);
    serial_println!("[flush] 300 files then sync: {} writes, {} cache flushes", writes, flushes);
    assert!(writes >= 50, "only {} writes reached the disk", writes);
    assert!(flushes >= 1, "sync sent no flush");
    assert!(flushes * 10 <= writes, "{} flushes for {} writes: writes still flush", flushes, writes);
}

#[test_case]
fn fsync_flushes_and_a_clean_fsync_does_not() {
    write_file("/disk/fsync-me", &vec![1u8; 64 << 10]);
    sync();
    // Overwrite in place: no new blocks, so no transaction to commit; still a flush.
    let f = open("/disk/fsync-me", O_RDWR);
    f.write(&vec![2u8; 8192]).unwrap();
    let (_, f0) = counts();
    f.fsync(false).unwrap();
    let (_, f1) = counts();
    assert!(f1 > f0, "fsync of overwritten data sent no flush");
    // A new block (a transaction): flushes for the commit barriers.
    let g = open("/disk/fsync-new", O_WRONLY | O_CREAT | O_TRUNC);
    g.write(&vec![3u8; 4096]).unwrap();
    let (_, f2) = counts();
    g.fsync(false).unwrap();
    let (_, f3) = counts();
    assert!(f3 >= f2 + 2, "an fsync that commits sent {} flushes, want the two commit barriers", f3 - f2);
    // Nothing written since: nothing to flush.
    g.fsync(false).unwrap();
    let (_, f4) = counts();
    assert_eq!(f4, f3, "an fsync with nothing written flushed");
    serial_println!("[flush] fsync: overwrite {} flush(es), new block {}, clean 0", f1 - f0, f3 - f2);
}

const JBD2_MAGIC: u32 = 0xC03B_3998;

fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) }

/// The JBD2 block type of a traced write that starts a journal block, if it is one.
fn jbd2_type(e: &Event) -> Option<u32> {
    match e { Event::Write { head, .. } if be32(head, 0) == JBD2_MAGIC => Some(be32(head, 4)), _ => None }
}

/// Index of the first event after the write of the block whose first sector is at `i`.
fn after_block(t: &[Event], i: usize) -> usize {
    let Event::Write { lba, .. } = t[i] else { unreachable!() };
    let mut j = i + 1;
    while let Some(Event::Write { lba: l, .. }) = t.get(j) {
        if *l != lba + (j - i) as u64 { break; }
        j += 1;
    }
    j
}

#[test_case]
fn journal_barriers_in_disk_order() {
    block::trace_start();
    // Transactions: commits by fsync, by sync, and big enough ones to fill the journal
    // past half (checkpoints).
    for round in 0..6 {
        for i in 0..40 {
            write_file(&format!("/disk/burst/r{}-{}", round, i), &vec![round as u8; 3000]);
        }
        let f = open(&format!("/disk/burst/r{}-0", round), O_RDWR);
        f.fsync(false).unwrap();
        for i in 0..40 { let _ = namei::unlink(&root(), &root(), &format!("/disk/burst/r{}-{}", round, i)); }
        sync();
    }
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "ext3 still mounted after shutdown");
    let t = block::trace_stop(disk());
    let (mut commits, mut empties) = (0, 0);
    for (i, e) in t.iter().enumerate() {
        match jbd2_type(e) {
            Some(2) => {
                commits += 1;
                assert_eq!(t.get(i.wrapping_sub(1)), Some(&Event::Flush), "commit block at event {} not after a flush", i);
                assert_eq!(t.get(after_block(&t, i)), Some(&Event::Flush), "commit block at event {} not followed by a flush", i);
            }
            Some(4) | Some(3) => {
                let Event::Write { head, .. } = e else { unreachable!() };
                if be32(head, 28) == 0 {
                    // s_start = 0: the journal is empty, its blocks must be home.
                    empties += 1;
                    assert_eq!(t.get(i.wrapping_sub(1)), Some(&Event::Flush), "journal emptied at event {} without a flush first", i);
                }
            }
            _ => {}
        }
    }
    let writes = t.iter().filter(|e| **e != Event::Flush).count();
    let flushes = t.len() - writes;
    serial_println!("[flush] trace: {} sector writes, {} flushes, {} commits, {} times emptied", writes, flushes, commits, empties);
    assert!(commits >= 6, "only {} commits traced", commits);
    assert!(empties >= 1, "the journal was never checkpointed (unmount should)");
    assert_eq!(t.last(), Some(&Event::Flush), "unmount did not end with a flush");
    serial_println!("[flush] filesystems unmounted; the runner checks the image with e2fsck");
}
