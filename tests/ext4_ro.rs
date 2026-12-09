//! ext3/ext4, read-only: the partitions of target/test-ext.img (tools/mkexttest.sh,
//! attached by tools/runner.sh as a third AHCI disk) mounted through the VFS. File
//! contents are the patterns the script wrote; the journal partition's expected state
//! is what `e2fsck` makes of it.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use rust_os::block::{self, BlockDevice};
use rust_os::process::{self, exited};
use rust_os::sync::SpinLockNoIrq;
use rust_os::syscall::errno::*;
use rust_os::vfs::mount::{self, Path, MS_RDONLY};
use rust_os::vfs::namei;
use rust_os::vfs::{self, O_RDONLY};
use rust_os::{entry_point, ext2, programs, serial_println, tty, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn root() -> Path { mount::root_path() }
fn lookup(path: &str) -> vfs::Result<Path> { namei::lookup_path(&root(), &root(), path, namei::FOLLOW) }
fn lstat(path: &str) -> vfs::Stat { let p = namei::lookup_path(&root(), &root(), path, 0).unwrap(); p.inode().ops.getattr(&p.inode()).unwrap() }
fn stat(path: &str) -> vfs::Stat { let p = lookup(path).unwrap(); p.inode().ops.getattr(&p.inode()).unwrap() }

fn read(path: &str) -> Vec<u8> {
    let f = namei::open(&root(), &root(), path, O_RDONLY, 0).unwrap_or_else(|e| panic!("open {}: {}", path, e));
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 { return out; }
        out.extend_from_slice(&buf[..n]);
    }
}

fn pread(path: &str, off: u64, len: usize) -> Vec<u8> {
    let f = namei::open(&root(), &root(), path, O_RDONLY, 0).unwrap();
    let mut buf = vec![0u8; len];
    let n = f.pread(&mut buf, off).unwrap();
    buf.truncate(n);
    buf
}

fn names(dir: &str) -> Vec<String> {
    let f = namei::open(&root(), &root(), dir, O_RDONLY, 0).unwrap();
    let mut pos = 0;
    let mut v = Vec::new();
    loop {
        let before = v.len();
        f.fops.readdir(&f, &mut pos, &mut |n, _, _, _| { v.push(String::from(n)); true }).unwrap();
        if v.len() == before { break; }
    }
    v.sort();
    v
}

fn part(gpt_name: &str) -> Arc<BlockDevice> {
    block::devices().into_iter().find(|d| d.gpt_name().as_deref() == Some(gpt_name))
        .unwrap_or_else(|| panic!("no partition {} (is target/test-ext.img attached?)", gpt_name))
}

static MOUNTED: SpinLockNoIrq<Vec<&'static str>> = SpinLockNoIrq::new(Vec::new());

/// Mount partition `name` (read-only, as `fstype`) at /mnt/<name> once; returns the path.
fn mnt(name: &'static str, fstype: &str) -> String {
    let dir = format!("/mnt/{}", name);
    if MOUNTED.lock().contains(&name) { return dir; }
    let _ = namei::mkdir(&root(), &root(), "/mnt", 0o755);
    namei::mkdir(&root(), &root(), &dir, 0o755).unwrap();
    mount::do_mount(&part(name).name(), &lookup(&dir).unwrap(), fstype, MS_RDONLY, "")
        .unwrap_or_else(|e| panic!("mount {} as {}: {}", name, fstype, e));
    MOUNTED.lock().push(name);
    dir
}

fn sb_of(path: &str) -> Arc<mount::SuperBlock> { lookup(path).unwrap().mnt.sb.clone() }

#[test_case]
fn crc32c_check_value() {
    assert_eq!(ext2::crc32c(b"123456789"), 0xE306_9283);
}

#[test_case]
fn ext4_is_read_only_and_says_ext4() {
    let p = part("EXT4");
    let _ = namei::mkdir(&root(), &root(), "/mnt", 0o755);
    namei::mkdir(&root(), &root(), "/mnt/rw", 0o755).unwrap();
    let r = mount::do_mount(&p.name(), &lookup("/mnt/rw").unwrap(), "ext4", 0, "");
    assert_eq!(r.err(), Some(EROFS), "ext4 must refuse a read-write mount");
    let m = mnt("EXT4", "ext4");
    let sb = sb_of(&m);
    assert_eq!((sb.fs_type, sb.block_size, sb.read_only()), ("ext4", 4096, true));
    let st = sb.fs.statfs(&sb).unwrap();
    assert_eq!((st.fs_type, st.bsize, st.blocks, st.files), (0xEF53, 4096, 12288, 12288));
    assert!(st.bfree > 0 && st.bfree < 12288 - 7000 + 200, "free blocks {}", st.bfree);
    // ~3025 inodes in use (3000 in many/, a few files, reserved inodes): summed from the
    // group descriptors, not the superblock's stale count.
    assert!((12288 - 3040..=12288 - 3020).contains(&st.ffree), "free inodes {}", st.ffree);
    // Nothing is writable.
    let r = namei::open(&root(), &root(), &format!("{}/new", m), vfs::O_CREAT | vfs::O_WRONLY, 0o644);
    assert_eq!(r.err(), Some(EROFS));
}

#[test_case]
fn ext4_small_files_links_and_timestamps() {
    let m = mnt("EXT4", "ext4");
    assert_eq!(read(&format!("{}/hello.txt", m)), b"hello from ext4\n");
    assert_eq!(read(&format!("{}/dir/sub/deep.txt", m)), b"in a subdirectory\n");
    let (h, hard) = (stat(&format!("{}/hello.txt", m)), stat(&format!("{}/hard.txt", m)));
    assert_eq!((h.ino, h.nlink), (hard.ino, 2), "hard link");
    // mtime 2024-02-29 12:34:56.123456789; atime has epoch bit 1: 2^32 s later.
    assert_eq!((h.mtime.sec, h.mtime.nsec), (1709210096, 123456789));
    assert_eq!((h.atime.sec, h.atime.nsec), (1709210096 + (1 << 32), 0));
    // Fast and slow symlinks.
    let l = lstat(&format!("{}/link", m));
    assert_eq!(l.mode & vfs::S_IFMT, vfs::S_IFLNK);
    assert_eq!(read(&format!("{}/link", m)), b"hello from ext4\n");
    let long = lookup(&format!("{}/longlink", m));
    let target = namei::lookup_path(&root(), &root(), &format!("{}/longlink", m), 0).unwrap();
    let t = target.inode().ops.readlink(&target.inode()).unwrap();
    assert!(t.len() > 60 && t.starts_with("dir/sub/../sub"), "{}", t);
    assert!(long.is_err(), "longlink points through a missing directory");
}

#[test_case]
fn ext4_contiguous_extent() {
    let m = mnt("EXT4", "ext4");
    let d = read(&format!("{}/big.bin", m));
    assert_eq!(d.len(), 3 << 20);
    for (i, &b) in d.iter().enumerate() {
        assert_eq!(b, ((i * 7) + (i >> 12)) as u8, "big.bin byte {}", i);
    }
}

#[test_case]
fn ext4_sparse_file_past_4gib() {
    let m = mnt("EXT4", "ext4");
    let p = format!("{}/sparse.bin", m);
    let st = stat(&p);
    assert_eq!(st.size, (5 << 30) + 4096);
    for k in 0..12u64 {
        let d = pread(&p, k << 20, 8192);
        for j in 0..8192 {
            let want = if j < 5000 { (k as usize * 7 + j) as u8 } else { 0 };
            assert_eq!(d[j], want, "sparse.bin at {} MiB + {}", k, j);
        }
    }
    assert!(pread(&p, 100 << 20, 4096).iter().all(|&b| b == 0), "hole");
    assert!(pread(&p, 5 << 30, 4096).iter().all(|&b| b == 0xAB), "data at 5 GiB");
    assert_eq!(pread(&p, (5 << 30) + 4096, 10).len(), 0, "EOF");
    // Only the data is allocated: 13 extents of 2 blocks or 1, plus the tree's leaf.
    assert!(st.blocks < 300, "i_blocks {}", st.blocks);
}

#[test_case]
fn ext4_depth_two_extent_tree() {
    let m = mnt("EXT4", "ext4");
    let d = read(&format!("{}/deep.bin", m));
    assert_eq!(d.len(), 1499 * 8192 + 4096);
    for k in 0..1500usize {
        let blk = &d[k * 8192..k * 8192 + 4096];
        assert!(blk.chunks(4).all(|c| u32::from_le_bytes(c.try_into().unwrap()) == k as u32), "deep.bin block {}", 2 * k);
        if k < 1499 { assert!(d[k * 8192 + 4096..(k + 1) * 8192].iter().all(|&b| b == 0), "hole after block {}", 2 * k); }
    }
}

#[test_case]
fn ext4_unwritten_extent_reads_zeros() {
    let m = mnt("EXT4", "ext4");
    let d = read(&format!("{}/prealloc.bin", m));
    assert_eq!(d.len(), 65536);
    assert!(d.iter().all(|&b| b == 0), "an unwritten extent's blocks hold 'X' on disk but must read as zeros");
}

#[test_case]
fn ext4_htree_directory() {
    let m = mnt("EXT4", "ext4");
    let n = names(&format!("{}/many", m));
    assert_eq!(n.len(), 3002, "3000 files + . + ..");
    assert_eq!((&n[0][..], &n[1][..], &n[2][..], &n[3001][..]), (".", "..", "f0000", "f2999"));
    for i in [0, 1, 1234, 2999] {
        assert_eq!(read(&format!("{}/many/f{:04}", m, i)), format!("file {}\n", i).as_bytes());
    }
    assert!(lookup(&format!("{}/many/f3000", m)).is_err());
}

#[test_case]
fn ext4_exec_from_the_page_cache() {
    // exec maps the ELF's pages from the file's page cache: extents -> page cache -> mmap.
    let m = mnt("EXT4", "ext4");
    let path = format!("{}/bin/hello", m);
    for _ in 0..2 {
        x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
        let pid = process::spawn(&path, &["hello", "from-ext4"]).expect("spawn from ext4");
        let st = process::wait_blocking(pid);
        let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
        let out = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(st, exited(0), "{}", out);
        assert!(out.contains("Hello from user space!") && out.contains("[from-ext4]"), "{}", out);
    }
}

#[test_case]
fn inline_data() {
    let m = mnt("INLINE", "ext4");
    assert_eq!(read(&format!("{}/tiny.txt", m)), b"tiny inline file\n");
    let mut want = vec![b'x'; 99];
    want.push(b'\n');
    assert_eq!(read(&format!("{}/small.txt", m)), want, "i_block + system.data");
    assert_eq!(names(&format!("{}/idir", m)), [".", "..", "a", "b", "c"]);
    assert_eq!(read(&format!("{}/idir/b", m)), b"two\n");
    assert_eq!(read(&format!("{}/idir/../idir/c", m)), b"three\n");
    assert_eq!(read(&format!("{}/ilink", m)), b"tiny inline file\n");
}

#[test_case]
fn ext3_block_maps() {
    let m = mnt("EXT3", "ext3");
    let sb = sb_of(&m);
    assert_eq!((sb.fs_type, sb.block_size), ("ext3", 1024));
    assert_eq!(read(&format!("{}/hello.txt", m)), b"hello from ext3\n");
    let d = read(&format!("{}/blockmap.bin", m));
    assert_eq!(d.len(), 1 << 20);
    for (i, &b) in d.iter().enumerate() { assert_eq!(b, ((i * 13) + (i >> 10)) as u8, "blockmap.bin byte {}", i); }
    let p = format!("{}/triple.bin", m);
    assert_eq!(stat(&p).size, (80 << 20) + 1000);
    assert!(pread(&p, 0, 4096).iter().all(|&b| b == 0));
    assert_eq!(pread(&p, 80 << 20, 2000), vec![0x5A; 1000], "triple-indirect block");
}

#[test_case]
fn journal_is_replayed_in_memory() {
    let p = part("JOURNAL");
    // The disk says the journal needs recovery...
    let mut sb = vec![0u8; 1024];
    p.read(2, &mut sb).unwrap();
    let incompat = u32::from_le_bytes(sb[96..100].try_into().unwrap());
    assert!(incompat & 4 != 0, "needs_recovery");
    let m = mnt("JOURNAL", "ext4");
    // ...and we see what e2fsck's replay makes of it.
    assert_eq!(read(&format!("{}/a.txt", m)), b"JOU", "transaction 1 (3 bytes of i_size)");
    assert_eq!(read(&format!("{}/b.txt", m)), b"original-b\n", "revoked by transaction 2");
    assert_eq!(read(&format!("{}/c.txt", m)), b"\xc0\x3b\x39\x98escaped", "escaped block, transaction 3");
    assert_eq!(names(&format!("{}/jdir", m)), [".", "..", "new.txt"], "directory block from transaction 3");
    assert_eq!(read(&format!("{}/jdir/new.txt", m)), b"x\n");
    // Transaction 4 has no commit block: a.txt is not "UNC". And nothing was written.
    let mut after = vec![0u8; 1024];
    p.read(2, &mut after).unwrap();
    assert_eq!(sb, after, "the superblock on disk is untouched");
}

#[test_case]
fn meta_bg_descriptors_in_later_groups() {
    let m = mnt("METABG", "ext4");
    let mut high = 0;
    for d in 0..40 {
        for f in 0..30 {
            let p = format!("{}/d{}/f{}", m, d, f);
            assert_eq!(read(&p), format!("d{} f{}\n", d, f).as_bytes());
            if stat(&p).ino > 16 * 64 { high += 1; }
        }
    }
    assert!(high > 0, "no inode in groups 16+ (descriptor block 2, in group 16)");
}

#[test_case]
fn busybox_mount_ls_cat_df() {
    if programs::find("busybox").is_none() { serial_println!("(skipped: BusyBox not built)"); return; }
    let dev = part("EXT4").name();
    let script = format!(r#"
mkdir -p /mnt/bb && mount -t ext4 /dev/{dev} /mnt/bb; echo "mount rc $?"
grep /mnt/bb /proc/mounts
cat /mnt/bb/hello.txt
ls /mnt/bb/many | wc -l
md5sum /mnt/bb/big.bin | cut -c1-8
touch /mnt/bb/x 2>/dev/null || echo "touch refused"
umount /mnt/bb; echo "umount rc $?"
exit 0
"#);
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn("/bin/sh", &["sh"]).unwrap();
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(st, exited(0), "{}", out);
    // BusyBox mount retries read-only on EROFS.
    for w in ["mount rc 0", "ext4 ro", "hello from ext4", "3000", "touch refused", "umount rc 0"] {
        assert!(out.contains(w), "missing {:?} in:\n{}", w, out);
    }
    let md5 = big_md5_prefix();
    assert!(out.contains(md5), "md5 {} in:\n{}", md5, out);
}

/// First 8 hex digits of big.bin's MD5 (python3 hashlib over the pattern on the host).
fn big_md5_prefix() -> &'static str { "9dcbd303" }
