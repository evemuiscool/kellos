//! FAT12/16/32 (src/fat), read-write: the partitions of target/test-fat.img
//! (tools/mkfattest.sh, filled by mkfs.fat and mtools; attached by tools/runner.sh as a
//! third AHCI disk, writable). For each: what the host wrote reads back; then creating,
//! writing, growing, truncating, renaming (case-only too) and deleting, which must
//! survive an unmount and a mount again. tools/fatcheck.sh then checks each partition
//! with `fsck.fat -n` and reads the files written here with mtools.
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
use rust_os::fat;
use rust_os::process::{self, exited};
use rust_os::syscall::errno::*;
use rust_os::vfs::mount::{self, Path, MS_RDONLY};
use rust_os::vfs::namei;
use rust_os::vfs::{self, O_CREAT, O_RDONLY, O_RDWR, O_WRONLY};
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

const PARTS: [&str; 3] = ["FAT12", "FAT16", "FAT32"];

fn root() -> Path { mount::root_path() }
fn lookup(path: &str) -> vfs::Result<Path> { namei::lookup_path(&root(), &root(), path, namei::FOLLOW) }
fn stat(path: &str) -> vfs::Stat { let p = lookup(path).unwrap_or_else(|e| panic!("{}: {}", path, e)); p.inode().ops.getattr(&p.inode()).unwrap() }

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

fn write(path: &str, data: &[u8]) {
    let f = namei::open(&root(), &root(), path, O_WRONLY | O_CREAT | vfs::O_TRUNC, 0o644)
        .unwrap_or_else(|e| panic!("create {}: {}", path, e));
    let mut done = 0;
    while done < data.len() { done += f.write(&data[done..]).unwrap(); }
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
    v.retain(|n| n != "." && n != "..");
    v.sort();
    v
}

fn part(gpt_name: &str) -> Arc<BlockDevice> {
    block::devices().into_iter().find(|d| d.gpt_name().as_deref() == Some(gpt_name))
        .unwrap_or_else(|| panic!("no partition {} (is target/test-fat.img attached?)", gpt_name))
}

fn mount_at(name: &str, fstype: &str, flags: u64) -> String {
    let dir = format!("/mnt/{}", name);
    let _ = namei::mkdir(&root(), &root(), "/mnt", 0o755);
    let _ = namei::mkdir(&root(), &root(), &dir, 0o755);
    mount::do_mount(&part(name).name(), &lookup(&dir).unwrap(), fstype, flags, "")
        .unwrap_or_else(|e| panic!("mount {} as {}: {}", name, fstype, e));
    dir
}

fn umount(dir: &str) { mount::do_umount(lookup(dir).unwrap(), 0).unwrap_or_else(|e| panic!("umount {}: {}", dir, e)); }

fn big(i: usize) -> u8 { ((i * 7) + (i >> 12)) as u8 }
fn newbin(i: usize) -> u8 { (i * 13 + 5 + (i >> 9)) as u8 }

/// What mkfattest.sh put on every partition.
fn check_host_files(m: &str, kind: &str) {
    let sb = lookup(m).unwrap().mnt.sb.clone();
    let (k, label, cs, clusters, free) = fat::info(&sb).expect("not a FAT superblock");
    serial_println!("[fat] {}: {} label {:?}, {} clusters of {} bytes, {} free", m, k.name(), label, clusters, cs, free);
    assert_eq!(k.name(), kind);
    assert_eq!(label.trim_end(), format!("{}TEST", kind));
    assert_eq!(read(&format!("{m}/hello.txt")), b"hello from fat\n");
    // Case-insensitive lookup, both ways.
    assert_eq!(read(&format!("{m}/HELLO.TXT")), b"hello from fat\n");
    assert_eq!(read(&format!("{m}/upper.txt")), b"upper\n");
    assert_eq!(read(&format!("{m}/A long file name, with spaces.txt")), b"long\n");
    assert_eq!(read(&format!("{m}/a LONG file name, WITH spaces.TXT")), b"long\n");
    assert_eq!(read(&format!("{m}/café ünïcode.txt")), b"unicode\n");
    assert_eq!(read(&format!("{m}/CAFÉ ÜNÏCODE.TXT")), b"unicode\n");
    // The 8.3 alias of a long name reaches the same file.
    assert_eq!(read(&format!("{m}/ALONGF~1.TXT")), b"long\n");
    assert_eq!(read(&format!("{m}/dir/sub/deep.txt")), b"deep\n");
    let st = stat(&format!("{m}/readonly.txt"));
    assert_eq!(st.mode & 0o222, 0, "read-only attribute: no write bits (mode {:o})", st.mode);
    assert_eq!(stat(&format!("{m}/dir")).mode & vfs::S_IFMT, vfs::S_IFDIR);
    // Names as written: lower-case short names (NT flags), long names, plain 8.3.
    let top = names(m);
    for n in ["A long file name, with spaces.txt", "UPPER.TXT", "after.bin", "big.bin", "café ünïcode.txt", "dir", "hello.txt", "many", "readonly.txt"] {
        assert!(top.iter().any(|x| x == n), "{} not in {}: {:?}", n, m, top);
    }
    let many = names(&format!("{m}/many"));
    assert_eq!(many.len(), 200, "{:?}", many);
    for i in [0, 57, 199] {
        let n = format!("file number {:03}.txt", i);
        assert!(many.contains(&n), "{} missing", n);
        assert_eq!(read(&format!("{m}/many/{n}")), format!("{:03}\n", i).as_bytes());
    }
    let b = read(&format!("{m}/big.bin"));
    assert_eq!(b.len(), 300 << 10);
    assert!(b.iter().enumerate().all(|(i, &x)| x == big(i)), "big.bin content");
    assert!(read(&format!("{m}/after.bin")).iter().all(|&x| x == b'A'));
}

/// Change things; the same state is what `check_changes` and tools/fatcheck.sh expect.
fn make_changes(m: &str, kind: &str) {
    write(&format!("{m}/Written by rust-os.txt"), format!("written on rust-os {}\n", kind).as_bytes());
    // A directory that grows over several clusters (60 long names: 3 entries each).
    namei::mkdir(&root(), &root(), &format!("{m}/new dir"), 0o755).unwrap();
    for i in 0..60 { write(&format!("{m}/new dir/entry {:02} with a long name.txt", i), format!("{}\n", i).as_bytes()); }
    // 200 KiB in odd-sized writes.
    {
        let data: Vec<u8> = (0..200 * 1024).map(newbin).collect();
        let f = namei::open(&root(), &root(), &format!("{m}/new.bin"), O_WRONLY | O_CREAT, 0o644).unwrap();
        for c in data.chunks(3001) { assert_eq!(f.write(c).unwrap(), c.len()); }
        f.fsync(false).unwrap();
    }
    // Truncate down, mid-cluster.
    namei::truncate(&lookup(&format!("{m}/big.bin")).unwrap().inode(), 100_000).unwrap();
    // Writing past the end: zeros in between (FAT has no holes).
    {
        let f = namei::open(&root(), &root(), &format!("{m}/grown.txt"), O_RDWR | O_CREAT, 0o644).unwrap();
        f.write(b"abc").unwrap();
        f.pwrite(b"xyz", 10_000).unwrap();
    }
    // Rename to another directory, and case-only.
    namei::rename(&root(), &root(), &format!("{m}/UPPER.TXT"), &root(), &format!("{m}/dir/sub/moved upper.txt"), 0).unwrap();
    namei::rename(&root(), &root(), &format!("{m}/hello.txt"), &root(), &format!("{m}/HeLLo.TXT"), 0).unwrap();
    // Delete half of many/.
    for i in 0..100 { namei::unlink(&root(), &root(), &format!("{m}/many/file number {:03}.txt", i)).unwrap(); }
    // A directory made and removed; rmdir of a non-empty one fails.
    namei::mkdir(&root(), &root(), &format!("{m}/gone"), 0o755).unwrap();
    namei::rmdir(&root(), &root(), &format!("{m}/gone")).unwrap();
    assert_eq!(namei::rmdir(&root(), &root(), &format!("{m}/dir")).err(), Some(ENOTEMPTY));
    // Unlinked while open: still readable; its clusters go when it closes.
    write(&format!("{m}/doomed.bin"), &[0x5a; 20000]);
    {
        let f = namei::open(&root(), &root(), &format!("{m}/doomed.bin"), O_RDONLY, 0).unwrap();
        namei::unlink(&root(), &root(), &format!("{m}/doomed.bin")).unwrap();
        assert!(lookup(&format!("{m}/doomed.bin")).is_err());
        let mut buf = vec![0u8; 20000];
        assert_eq!(f.pread(&mut buf, 0).unwrap(), 20000);
        assert!(buf.iter().all(|&x| x == 0x5a));
    }
    // Not on FAT.
    assert_eq!(namei::symlink(&root(), &root(), "hello", &format!("{m}/link")).err(), Some(EPERM));
    let hl = lookup(&format!("{m}/new.bin")).unwrap();
    assert_eq!(namei::link(&root(), &hl, &root(), &format!("{m}/hard")).err(), Some(EPERM));
    // An existing name, in another case, is that file: O_EXCL fails.
    let e = namei::open(&root(), &root(), &format!("{m}/WRITTEN BY RUST-OS.TXT"), O_WRONLY | O_CREAT | vfs::O_EXCL, 0o644).err();
    assert_eq!(e, Some(EEXIST));
}

fn check_changes(m: &str, kind: &str) {
    assert_eq!(read(&format!("{m}/written by rust-os.txt")), format!("written on rust-os {}\n", kind).as_bytes());
    let nd = names(&format!("{m}/new dir"));
    assert_eq!(nd.len(), 60, "{:?}", nd);
    assert_eq!(read(&format!("{m}/new dir/entry 42 with a long name.txt")), b"42\n");
    let nb = read(&format!("{m}/new.bin"));
    assert_eq!(nb.len(), 200 * 1024);
    assert!(nb.iter().enumerate().all(|(i, &x)| x == newbin(i)), "new.bin content");
    let b = read(&format!("{m}/big.bin"));
    assert_eq!(b.len(), 100_000);
    assert!(b.iter().enumerate().all(|(i, &x)| x == big(i)), "big.bin after truncate");
    let g = read(&format!("{m}/grown.txt"));
    assert_eq!(g.len(), 10_003);
    assert_eq!(&g[..3], b"abc");
    assert!(g[3..10_000].iter().all(|&x| x == 0), "grown.txt: zeros in the gap");
    assert_eq!(&g[10_000..], b"xyz");
    assert_eq!(read(&format!("{m}/dir/sub/moved upper.txt")), b"upper\n");
    assert!(lookup(&format!("{m}/UPPER.TXT")).is_err());
    let top = names(m);
    assert!(top.iter().any(|n| n == "HeLLo.TXT"), "case-only rename: {:?}", top);
    assert!(!top.iter().any(|n| n == "hello.txt" || n == "gone" || n == "doomed.bin"), "{:?}", top);
    assert_eq!(names(&format!("{m}/many")).len(), 100);
}

#[test_case]
fn a_read_write_remount_each_fat_type() {
    for kind in PARTS {
        let m = mount_at(kind, "vfat", 0);
        check_host_files(&m, kind);
        make_changes(&m, kind);
        check_changes(&m, kind);
        // The free count kept while allocating and freeing must match a fresh count.
        let free0 = fat::info(&lookup(&m).unwrap().mnt.sb).unwrap().4;
        umount(&m);
        let m = mount_at(kind, "vfat", 0);
        check_changes(&m, kind);
        let free1 = fat::info(&lookup(&m).unwrap().mnt.sb).unwrap().4;
        serial_println!("[fat] {}: {} free clusters before unmounting, {} counted at mount", kind, free0, free1);
        assert_eq!(free0, free1);
        umount(&m);
    }
}

#[test_case]
fn b_msdos_shows_short_names() {
    let m = mount_at("FAT16", "msdos", MS_RDONLY);
    let top = names(&m);
    serial_println!("[fat] msdos: {:?}", top);
    for n in &top {
        let (base, ext) = n.split_once('.').unwrap_or((n, ""));
        assert!(base.chars().count() <= 8 && ext.chars().count() <= 3 && !n.contains(' '), "not 8.3: {:?}", n);
    }
    assert!(top.iter().any(|n| n.eq_ignore_ascii_case("ALONGF~1.TXT")), "{:?}", top);
    assert_eq!(read(&format!("{m}/alongf~1.txt")), b"long\n");
    // Read-only mount.
    let e = namei::open(&root(), &root(), &format!("{m}/x"), O_WRONLY | O_CREAT, 0o644).err();
    assert_eq!(e, Some(EROFS));
    umount(&m);
}

#[test_case]
fn c_busybox_on_vfat() {
    if programs::find("busybox").is_none() { serial_println!("(skipped: BusyBox not built)"); return; }
    let dev = part("FAT32").name();
    let script = format!(r#"
mkdir -p /mnt/bb && mount -t vfat -o uid=1000,umask=022 /dev/{dev} /mnt/bb; echo "mount rc $?"
grep /mnt/bb /proc/mounts
cat /mnt/bb/HeLLo.TXT
ls /mnt/bb/many | wc -l
ls -ln /mnt/bb/new.bin
mkdir /mnt/bb/bbdir && cp /mnt/bb/new.bin /mnt/bb/bbdir/copy.bin && cmp /mnt/bb/new.bin /mnt/bb/bbdir/copy.bin && echo "cmp ok"
echo "from busybox" > /mnt/bb/bbdir/bb.txt
mv /mnt/bb/bbdir/bb.txt /mnt/bb/bbdir/BB.TXT && ls /mnt/bb/bbdir
df /mnt/bb | tail -1
umount /mnt/bb; echo "umount rc $?"
exit 0
"#);
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn_foreground("/bin/sh", &["sh"]).unwrap();
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).into_owned();
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    for w in ["mount rc 0", "vfat rw", "hello from fat", "100", "-rwxr-xr-x    1 1000", "cmp ok", "BB.TXT", "umount rc 0"] {
        assert!(out.contains(w), "missing {:?} in:\n{}", w, out);
    }
}
