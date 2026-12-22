//! The VFS core through its kernel API: tmpfs, open files, the dentry cache, mounts,
//! path resolution and the page cache.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::process;
use kellos::syscall::errno::*;
use kellos::vfs::mount::{self, Path};
use kellos::vfs::namei::{self, RENAME_EXCHANGE, RENAME_NOREPLACE};
use kellos::vfs::{self, dentry, pagecache, tmpfs, O_APPEND, O_CREAT, O_EXCL, O_NOFOLLOW, O_RDONLY, O_RDWR, O_WRONLY};
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

static TMPFS: tmpfs::TmpfsType = tmpfs::TmpfsType("tmpfs");
static HELLO: &[u8] = b"hello from the kernel image\n";

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    process::init();
    mount::register_fs(&TMPFS);
    let (sb, root) = tmpfs::new_instance("rootfs", 0, 0o755);
    let etc = tmpfs::add_dir(&root, "etc", 0o755);
    tmpfs::add_static(&etc, "hello", 0o644, HELLO);
    tmpfs::add_dir(&root, "mnt", 0o755);
    mount::set_root(sb, root);
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn root() -> Path { mount::root_path() }

fn open(path: &str, flags: u32) -> vfs::Result<vfs::FileRef> { namei::open(&root(), &root(), path, flags, 0o644) }

fn lookup(path: &str) -> vfs::Result<Path> { namei::lookup_path(&root(), &root(), path, namei::FOLLOW) }

fn read_all(f: &vfs::File) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 1000];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 { return out; }
        out.extend_from_slice(&buf[..n]);
    }
}

fn names(dir: &str) -> Vec<String> {
    let f = open(dir, O_RDONLY).unwrap();
    let mut pos = 0;
    let mut v = Vec::new();
    f.fops.readdir(&f, &mut pos, &mut |n, _, _, _| { v.push(String::from(n)); true }).unwrap();
    v
}

#[test_case]
fn create_write_read_stat() {
    let f = open("/t1", O_CREAT | O_EXCL | O_RDWR).unwrap();
    assert_eq!(f.write(b"abcdef").unwrap(), 6);
    assert_eq!(f.lseek(0, 0).unwrap(), 0);
    assert_eq!(read_all(&f), b"abcdef");
    let st = f.stat().unwrap();
    assert_eq!(st.size, 6);
    assert_eq!(st.nlink, 1);
    assert_eq!(st.mode & vfs::S_IFMT, vfs::S_IFREG);
    assert_eq!(open("/t1", O_CREAT | O_EXCL | O_RDWR).err(), Some(EEXIST));
    assert_eq!(open("/nope", O_RDONLY).err(), Some(ENOENT));
    assert_eq!(open("/t1/", O_RDONLY).err(), Some(ENOTDIR));
    namei::unlink(&root(), &root(), "/t1").unwrap();
}

#[test_case]
fn shared_and_separate_offsets() {
    let a = open("/t2", O_CREAT | O_RDWR).unwrap();
    let dup = a.clone(); // dup()/fork(): one open file description
    a.write(b"12345").unwrap();
    dup.write(b"678").unwrap();
    assert_eq!(*a.pos.lock(), 8);
    let b = open("/t2", O_RDWR).unwrap(); // a second open: its own offset
    assert_eq!(read_all(&b), b"12345678");
    b.pwrite(b"XY", 0).unwrap();
    a.lseek(0, 0).unwrap();
    assert_eq!(read_all(&a), b"XY345678", "writes through one open file are seen by another");
    let app = open("/t2", O_WRONLY | O_APPEND).unwrap();
    app.write(b"!").unwrap();
    assert_eq!(b.stat().unwrap().size, 9);
    namei::unlink(&root(), &root(), "/t2").unwrap();
}

#[test_case]
fn unlink_while_open_keeps_the_data() {
    let f = open("/t3", O_CREAT | O_RDWR).unwrap();
    f.write(&[7u8; 10000]).unwrap();
    namei::unlink(&root(), &root(), "/t3").unwrap();
    assert_eq!(lookup("/t3").err(), Some(ENOENT));
    assert_eq!(f.stat().unwrap().nlink, 0);
    f.lseek(0, 0).unwrap();
    let d = read_all(&f);
    assert_eq!(d.len(), 10000);
    assert!(d.iter().all(|&b| b == 7));
    let before = pagecache::cached_pages();
    drop(f); // last reference: the inode and its pages go
    assert!(pagecache::cached_pages() + 3 <= before, "{} -> {}", before, pagecache::cached_pages());
}

#[test_case]
fn directories_and_rename() {
    namei::mkdir(&root(), &root(), "/d", 0o755).unwrap();
    namei::mkdir(&root(), &root(), "/d/sub", 0o755).unwrap();
    assert_eq!(namei::mkdir(&root(), &root(), "/d", 0o755).err(), Some(EEXIST));
    assert_eq!(lookup("/d").unwrap().inode().nlink(), 3);
    open("/d/a", O_CREAT | O_WRONLY).unwrap().write(b"A").unwrap();
    open("/d/b", O_CREAT | O_WRONLY).unwrap().write(b"B").unwrap();
    // Over an existing file: atomic replace.
    namei::rename(&root(), &root(), "/d/a", &root(), "/d/b", 0).unwrap();
    assert_eq!(read_all(&open("/d/b", O_RDONLY).unwrap()), b"A");
    assert_eq!(lookup("/d/a").err(), Some(ENOENT));
    open("/d/c", O_CREAT | O_WRONLY).unwrap().write(b"C").unwrap();
    assert_eq!(namei::rename(&root(), &root(), "/d/b", &root(), "/d/c", RENAME_NOREPLACE).err(), Some(EEXIST));
    namei::rename(&root(), &root(), "/d/b", &root(), "/d/c", RENAME_EXCHANGE).unwrap();
    assert_eq!(read_all(&open("/d/b", O_RDONLY).unwrap()), b"C");
    assert_eq!(read_all(&open("/d/c", O_RDONLY).unwrap()), b"A");
    // A directory into itself: EINVAL. Moving it elsewhere renames its whole subtree.
    assert_eq!(namei::rename(&root(), &root(), "/d", &root(), "/d/sub/x", 0).err(), Some(EINVAL));
    let sub = lookup("/d/sub").unwrap();
    namei::rename(&root(), &root(), "/d", &root(), "/e", 0).unwrap();
    assert_eq!(mount::d_path(&sub, &root()), "/e/sub", "path of a dentry after its parent was renamed");
    assert_eq!(namei::rmdir(&root(), &root(), "/e").err(), Some(ENOTEMPTY));
    namei::rmdir(&root(), &root(), "/e/sub").unwrap();
    assert_eq!(mount::d_path(&sub, &root()), "/e/sub (deleted)");
    for n in ["/e/b", "/e/c"] { namei::unlink(&root(), &root(), n).unwrap(); }
    namei::rmdir(&root(), &root(), "/e").unwrap();
    assert_eq!(namei::rmdir(&root(), &root(), "/etc/hello").err(), Some(ENOTDIR));
}

#[test_case]
fn symlinks_and_loops() {
    namei::mkdir(&root(), &root(), "/sl", 0o755).unwrap();
    open("/sl/target", O_CREAT | O_WRONLY).unwrap().write(b"linked").unwrap();
    namei::symlink(&root(), &root(), "sl/target", "/l1").unwrap();
    namei::symlink(&root(), &root(), "/l1", "/l2").unwrap();
    assert_eq!(read_all(&open("/l2", O_RDONLY).unwrap()), b"linked");
    // Relative targets resolve from the link's directory.
    namei::symlink(&root(), &root(), "target", "/sl/rel").unwrap();
    assert_eq!(read_all(&open("/sl/rel", O_RDONLY).unwrap()), b"linked");
    assert_eq!(open("/l2", O_RDONLY | O_NOFOLLOW).err(), Some(ELOOP));
    let l = namei::lookup_path(&root(), &root(), "/l2", 0).unwrap();
    assert!(l.inode().is_lnk());
    namei::symlink(&root(), &root(), "/loopb", "/loopa").unwrap();
    namei::symlink(&root(), &root(), "/loopa", "/loopb").unwrap();
    assert_eq!(open("/loopa", O_RDONLY).err(), Some(ELOOP));
    // A chain of 40 links resolves; 41 is too many.
    namei::symlink(&root(), &root(), "/etc/hello", "/c0").unwrap();
    for i in 1..=40 {
        namei::symlink(&root(), &root(), &alloc::format!("/c{}", i - 1), &alloc::format!("/c{}", i)).unwrap();
    }
    assert!(open("/c39", O_RDONLY).is_ok());
    assert_eq!(open("/c40", O_RDONLY).err(), Some(ELOOP));
    for i in 0..=40 { namei::unlink(&root(), &root(), &alloc::format!("/c{}", i)).unwrap(); }
    for n in ["/l1", "/l2", "/loopa", "/loopb", "/sl/rel", "/sl/target"] { namei::unlink(&root(), &root(), n).unwrap(); }
    namei::rmdir(&root(), &root(), "/sl").unwrap();
}

#[test_case]
fn dotdot_crosses_mount_points() {
    let mnt = lookup("/mnt").unwrap();
    mount::do_mount("scratch", &mnt, "tmpfs", 0, "").unwrap();
    namei::mkdir(&root(), &root(), "/mnt/inner", 0o755).unwrap();
    let inner = lookup("/mnt/inner").unwrap();
    assert!(!core::ptr::eq(&*inner.mnt, &*root().mnt), "lookup went into the mounted fs");
    let up = namei::lookup_path(&root(), &inner, "../..", namei::FOLLOW).unwrap();
    assert!(up.same(&root()), "../.. from /mnt/inner is /");
    let etc = namei::lookup_path(&root(), &inner, "../../etc/hello", namei::FOLLOW).unwrap();
    assert!(etc.inode().is_reg());
    assert_eq!(mount::d_path(&inner, &root()), "/mnt/inner");
    // "/.." is "/".
    assert!(lookup("/../..").unwrap().same(&root()));
    assert_eq!(mount::do_umount(lookup("/mnt").unwrap(), 0).err(), Some(EBUSY), "inner is still in use");
    drop((inner, up, etc));
    mount::do_umount(lookup("/mnt").unwrap(), 0).unwrap();
    assert_eq!(lookup("/mnt/inner").err(), Some(ENOENT));
}

#[test_case]
fn readdir_offsets_survive_changes() {
    namei::mkdir(&root(), &root(), "/rd", 0o755).unwrap();
    for i in 0..100 { open(&alloc::format!("/rd/f{:03}", i), O_CREAT | O_WRONLY).unwrap(); }
    let f = open("/rd", O_RDONLY).unwrap();
    let mut pos = 0;
    let mut seen = Vec::new();
    // Read half, then delete entries already seen and some not yet seen, add new ones.
    f.fops.readdir(&f, &mut pos, &mut |n, _, _, _| { if seen.len() == 52 { return false; } seen.push(String::from(n)); true }).unwrap();
    for i in 0..30 { namei::unlink(&root(), &root(), &alloc::format!("/rd/f{:03}", i)).unwrap(); }
    for i in 90..100 { namei::unlink(&root(), &root(), &alloc::format!("/rd/f{:03}", i)).unwrap(); }
    open("/rd/new", O_CREAT | O_WRONLY).unwrap();
    f.fops.readdir(&f, &mut pos, &mut |n, _, _, _| { seen.push(String::from(n)); true }).unwrap();
    let mut files: Vec<&String> = seen.iter().filter(|n| n.starts_with('f')).collect();
    let total = files.len();
    files.dedup();
    assert_eq!(files.len(), total, "an entry was returned twice");
    // Every entry that existed throughout was returned.
    for i in 30..90 { assert!(seen.contains(&alloc::format!("f{:03}", i)), "f{:03} missing", i); }
    for n in names("/rd") { if n != "." && n != ".." { namei::unlink(&root(), &root(), &alloc::format!("/rd/{}", n)).unwrap(); } }
    namei::rmdir(&root(), &root(), "/rd").unwrap();
}

#[test_case]
fn static_files_materialize_on_write() {
    let f = open("/etc/hello", O_RDWR).unwrap();
    assert_eq!(read_all(&f), HELLO);
    let i = f.inode.clone();
    assert!(i.ops.static_data().is_some());
    f.pwrite(b"J", 0).unwrap();
    assert!(i.ops.static_data().is_none(), "written: no longer the image");
    assert_eq!(HELLO[0], b'h', "the kernel image is untouched");
    f.lseek(0, 0).unwrap();
    let d = read_all(&f);
    assert_eq!(&d[..6], b"Jello ");
    assert_eq!(d.len(), HELLO.len());
}

#[test_case]
fn truncate_and_large_files() {
    let f = open("/big", O_CREAT | O_RDWR).unwrap();
    let chunk: Vec<u8> = (0..65536u32).map(|i| (i * 7) as u8).collect();
    for _ in 0..16 { f.write(&chunk).unwrap(); } // 1 MiB
    assert_eq!(f.inode.mapping.as_ref().unwrap().nrpages(), 256);
    namei::truncate(&f.inode, 5000).unwrap();
    assert_eq!(f.inode.mapping.as_ref().unwrap().nrpages(), 2);
    namei::truncate(&f.inode, 12000).unwrap(); // grows with zeros
    let mut buf = vec![0xffu8; 12000];
    assert_eq!(f.pread(&mut buf, 0).unwrap(), 12000);
    assert_eq!(&buf[..5000], &chunk[..5000]);
    assert!(buf[5000..].iter().all(|&b| b == 0), "bytes past a truncation read back as zeros");
    // Writing far past the end leaves a hole of zeros.
    f.pwrite(b"end", 100_000).unwrap();
    assert_eq!(f.stat().unwrap().size, 100_003);
    let mut hole = vec![1u8; 1000];
    f.pread(&mut hole, 50_000).unwrap();
    assert!(hole.iter().all(|&b| b == 0));
    drop(f);
    namei::unlink(&root(), &root(), "/big").unwrap();
}

#[test_case]
fn dentry_cache_caches_and_shrinks() {
    namei::mkdir(&root(), &root(), "/dc", 0o755).unwrap();
    for i in 0..200 { open(&alloc::format!("/dc/{}", i), O_CREAT | O_WRONLY).unwrap(); }
    // Negative entries are cached too.
    for i in 0..50 { assert_eq!(lookup(&alloc::format!("/dc/missing{}", i)).err(), Some(ENOENT)); }
    let dc = lookup("/dc").unwrap();
    assert!(dc.dentry.cached_children() >= 250, "{}", dc.dentry.cached_children());
    let before = dentry::cached();
    let freed = dentry::shrink(10_000);
    assert!(freed >= 250 && dentry::cached() < before, "freed {} of {}", freed, before);
    // Still all there after the cache let go.
    for i in 0..200 { assert!(lookup(&alloc::format!("/dc/{}", i)).is_ok()); }
    for i in 0..200 { namei::unlink(&root(), &root(), &alloc::format!("/dc/{}", i)).unwrap(); }
    namei::rmdir(&root(), &root(), "/dc").unwrap();
}

/// Names looked up in a directory and not found stay cached, and a dentry keeps its
/// parent: a deleted directory must not live on (with its storage) for them.
#[test_case]
fn deleted_directories_are_freed() {
    use alloc::sync::Arc;
    let dir = |p: &str| {
        namei::mkdir(&root(), &root(), p, 0o755).unwrap();
        for n in ["a", "b"] { assert_eq!(lookup(&alloc::format!("{}/{}", p, n)).err(), Some(ENOENT)); }
        Arc::downgrade(&lookup(p).unwrap().inode())
    };
    let d = dir("/gone");
    namei::rmdir(&root(), &root(), "/gone").unwrap();
    assert!(d.upgrade().is_none(), "rmdir");

    // Replaced by a rename.
    let d = dir("/gone");
    dir("/new");
    namei::rename(&root(), &root(), "/new", &root(), "/gone", 0).unwrap();
    assert!(d.upgrade().is_none(), "rename");
    namei::rmdir(&root(), &root(), "/gone").unwrap();

    // Looked into after it was deleted, by someone still in it.
    let d = dir("/gone");
    let cwd = lookup("/gone").unwrap();
    namei::rmdir(&root(), &root(), "/gone").unwrap();
    assert!(namei::lookup_path(&root(), &cwd, "c", namei::FOLLOW).is_err());
    assert!(d.upgrade().is_some());
    drop(cwd);
    assert!(d.upgrade().is_none(), "deleted cwd");
}

#[test_case]
fn hard_links_and_exdev() {
    open("/h1", O_CREAT | O_WRONLY).unwrap().write(b"x").unwrap();
    let p = lookup("/h1").unwrap();
    namei::link(&root(), &p, &root(), "/h2").unwrap();
    assert_eq!(p.inode().nlink(), 2);
    assert!(alloc::sync::Arc::ptr_eq(&lookup("/h2").unwrap().inode(), &p.inode()));
    namei::unlink(&root(), &root(), "/h1").unwrap();
    assert_eq!(p.inode().nlink(), 1);
    let mnt = lookup("/mnt").unwrap();
    mount::do_mount("x", &mnt, "tmpfs", 0, "").unwrap();
    assert_eq!(namei::rename(&root(), &root(), "/h2", &root(), "/mnt/h2", 0).err(), Some(EXDEV));
    assert_eq!(namei::link(&root(), &lookup("/h2").unwrap(), &root(), "/mnt/h3").err(), Some(EXDEV));
    mount::do_umount(lookup("/mnt").unwrap(), 0).unwrap();
    namei::unlink(&root(), &root(), "/h2").unwrap();
}
