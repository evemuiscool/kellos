//! Persistent storage: the KELLOS-DATA partition, mounted at /data, holds everything
//! that should survive a reboot or a Kellos update. Its layout:
//!
//! ```text
//! /data/root       -> /root        the home directory
//! /data/home       -> /home        other users' homes
//! /data/usr/local  -> /usr/local   installed software (bin, sbin, lib, include, share, src)
//! /data/opt        -> /opt         self-contained packages: /opt/<name>/bin is on PATH
//! /data/var        -> /var         lib, log, cache, tmp
//! /data/etc        -> /etc         configuration (see below)
//! /data/README     what this is
//! ```
//!
//! Each is a bind mount over the directory of the same name in the RAM root, so
//! everything else (/bin, /usr/bin, /lib, /usr/lib: the programs and libraries built
//! into the kernel image) still comes from the image and is replaced by every update.
//!
//! /etc: the kernel's default files (`rootfs::etc_defaults`) are kept in
//! /data/etc the way Debian keeps package configuration files. A default the user
//! never changed is replaced by the new kernel's version; one the user edited is kept,
//! with the new version beside it as `<name>.kellos-new`. Missing defaults are
//! recreated. The defaults last installed are in /data/etc/.kellos-defaults. Files the
//! user adds (/etc/profile.d/*.sh, ...) are simply files on the partition.
//!
//! On a partition without /.kellos-layout (a new one, or a stick made by an older
//! tools/flashusb.sh, whose root directory was /root itself), the existing top-level
//! entries are moved into /data/root first.
//!
//! How the partition is found (GPT today, `ext2::is_data_device`) is separate from
//! this: `layout` works on any directory the data filesystem is mounted at.
use crate::vfs::{self, mount, namei, SetAttr, O_CREAT, O_DIRECTORY, O_RDONLY, O_TRUNC, O_WRONLY};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Where the data partition is mounted.
pub const DATA: &str = "/data";

/// Marker file of a laid-out partition (its contents: the layout version).
const MARKER: &str = ".kellos-layout";
const LAYOUT_VERSION: &[u8] = b"1\n";

/// Directories of the layout, with their modes.
const DIRS: &[(&str, u32)] = &[
    ("root", 0o700), ("home", 0o755),
    ("usr", 0o755), ("usr/local", 0o755), ("usr/local/bin", 0o755), ("usr/local/sbin", 0o755),
    ("usr/local/lib", 0o755), ("usr/local/include", 0o755), ("usr/local/share", 0o755), ("usr/local/src", 0o755),
    ("opt", 0o755),
    ("var", 0o755), ("var/lib", 0o755), ("var/log", 0o755), ("var/cache", 0o755), ("var/tmp", 0o1777),
    ("etc", 0o755), ("etc/profile.d", 0o755), ("etc/.kellos-defaults", 0o755),
];

/// The bind mounts: (directory on the partition, where it appears).
pub const BINDS: &[(&str, &str)] = &[
    ("root", "/root"), ("home", "/home"), ("usr/local", "/usr/local"),
    ("opt", "/opt"), ("var", "/var"), ("etc", "/etc"),
];

const README: &[u8] = b"Kellos data partition (KELLOS-DATA)
====================================

Kellos mounts this partition at /data and shows these directories in its place:

  root       /root        the home directory
  home       /home        other users' home directories
  usr/local  /usr/local   installed software: bin (on PATH), sbin, lib (searched by
                          the dynamic linkers), include, share, src
  opt        /opt         self-contained packages, one directory each:
                          /opt/<name>/bin is on PATH in login shells
  var        /var         lib, log, cache, tmp
  etc        /etc         configuration

Everything else (/bin, /usr/bin, /lib, /usr/lib) is part of Kellos itself and is
replaced when Kellos is updated; what is here is kept.

/etc: Kellos's default files are copied here. One you have not changed is updated
with Kellos; one you edited is kept, and the new default is put beside it as
<name>.kellos-new. Delete a file to get the default back at the next boot.
.kellos-defaults holds the defaults last installed. Add your own files freely:
/etc/profile.d/*.sh is read by login shells (installed toolchains put their
environment there).

Installing software:
  - one program: /usr/local/bin
  - a toolchain or anything with its own bin/, lib/, ...: /opt/<name>
    (e.g. /opt/rust, /opt/gcc), plus /etc/profile.d/<name>.sh for its environment
  - shared libraries: /usr/local/lib, or add a directory to
    /etc/ld-kellos-x86_64.path (Kellos programs) / /etc/ld-musl-x86_64.path (musl)

This file is rewritten by Kellos at every boot.
";

fn root() -> vfs::Path { mount::root_path() }

pub(crate) fn read(path: &str) -> Option<Vec<u8>> {
    let r = root();
    let f = namei::open(&r, &r, path, O_RDONLY, 0).ok()?;
    if f.inode.is_dir() { return None; }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match f.read(&mut buf) {
            Ok(0) => return Some(out),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
}

fn write(path: &str, data: &[u8], mode: u32) -> Result<(), &'static str> {
    let r = root();
    let f = namei::open(&r, &r, path, O_CREAT | O_WRONLY | O_TRUNC, mode).map_err(|_| "cannot create a file")?;
    let mut done = 0;
    while done < data.len() {
        match f.write(&data[done..]) {
            Ok(0) | Err(_) => return Err("write failed"),
            Ok(n) => done += n,
        }
    }
    Ok(())
}

fn exists(path: &str) -> bool {
    let r = root();
    namei::lookup_path(&r, &r, path, 0).is_ok()
}

/// `mkdir -p`-like for one level (the parents come first in `DIRS`), and the mode
/// set exactly (no umask), also on a directory that was already there.
fn mkdir(path: &str, mode: u32) -> Result<(), &'static str> {
    let r = root();
    match namei::mkdir(&r, &r, path, mode) {
        Ok(()) | Err(crate::syscall::errno::EEXIST) => {}
        Err(_) => return Err("cannot make a directory"),
    }
    let p = namei::lookup_path(&r, &r, path, namei::FOLLOW).map_err(|_| "cannot make a directory")?;
    if !p.inode().is_dir() { return Err("not a directory where one belongs"); }
    if p.inode().mode() & 0o7777 != mode {
        namei::setattr(&p.inode(), &SetAttr { mode: Some(mode), ..Default::default() }).map_err(|_| "cannot chmod")?;
    }
    Ok(())
}

fn list(path: &str) -> Vec<String> {
    let r = root();
    let mut names = Vec::new();
    let Ok(f) = namei::open(&r, &r, path, O_RDONLY | O_DIRECTORY, 0) else { return names };
    let mut pos = 0;
    let _ = f.fops.readdir(&f, &mut pos, &mut |name, _, _, _| {
        if name != "." && name != ".." { names.push(name.to_string()); }
        true
    });
    names
}

/// Where Kellos's EFI partition (bootloader, kernel, ramdisk) is mounted.
pub const BOOT: &str = "/boot";

/// The EFI partition to mount at /boot (`block::Role::KellosBoot`, writable): the one
/// on the same disk as the data partition, else the only one there is.
pub fn boot_device(data: Option<&str>) -> Option<alloc::sync::Arc<crate::block::BlockDevice>> {
    let cands: Vec<_> = crate::block::devices().into_iter()
        .filter(|d| d.role() == Some(crate::block::Role::KellosBoot) && !d.read_only()).collect();
    let disk_of = |n: &str| n.rsplit_once("-part").map(|(d, _)| String::from(d));
    if let Some(dd) = data.and_then(disk_of) {
        if let Some(d) = cands.iter().find(|d| disk_of(&d.name()).as_deref() == Some(dd.as_str())) { return Some(d.clone()); }
    }
    if cands.len() == 1 { return cands.into_iter().next(); }
    if cands.len() > 1 { crate::serial_println!("[persist] several kellos EFI partitions, none beside /data: /boot not mounted"); }
    None
}

/// Mount Kellos's EFI partition read-write at /boot, so a kernel built here can be
/// installed (kellos-install-kernel); `None` when there is none (booted from a stick).
pub fn setup_boot() -> Option<Result<String, &'static str>> {
    let data = crate::ext2::DATA_DEVICE.lock().clone();
    let dev = boot_device(data.as_deref())?;
    Some((|| {
        let source = format!("/dev/{}", dev.name());
        let (sb, top) = crate::fat::mount_dev(&dev, 0, &source, "", true).map_err(|_| "cannot mount the FAT filesystem")?;
        let r = root();
        let at = namei::lookup_path(&r, &r, BOOT, namei::FOLLOW).map_err(|_| "no /boot")?;
        mount::mount_sb(sb.clone(), top, &at, 0).map_err(|_| "cannot mount")?;
        let (kind, label, cs, clusters, free) = crate::fat::info(&sb).ok_or("not FAT")?;
        Ok(format!("{} \"{}\" on {}, {} of {} MiB free", kind.name(), label, dev.name(),
            free as u64 * cs as u64 >> 20, clusters as u64 * cs as u64 >> 20))
    })())
}

/// Mount the data partition at /data and lay it out; `None` when there is none
/// (then nothing changes: /root and the rest stay in RAM).
pub fn setup() -> Option<Result<String, &'static str>> {
    let desc = match crate::ext2::mount_data(DATA)? {
        Ok(d) => d,
        Err(e) => return Some(Err(e)),
    };
    Some(layout(DATA).map(|binds| format!("{}; {}", desc, binds)))
}

/// Give this system its /etc/machine-id (D-Bus and Steam want one): random, made at the
/// first boot, and kept when /etc is on the data partition.
pub fn machine_id() -> Result<(), &'static str> {
    const FILE: &str = "/etc/machine-id";
    if read(FILE).is_some_and(|b| b.trim_ascii().len() == 32) { return Ok(()); }
    let mut id = [0u8; 16];
    crate::net::wifi::random(&mut id);
    // As systemd makes them: a version 4 UUID.
    id[6] = id[6] & 0x0f | 0x40;
    id[8] = id[8] & 0x3f | 0x80;
    let mut s = String::new();
    for b in id { s.push_str(&format!("{:02x}", b)); }
    s.push('\n');
    write(FILE, s.as_bytes(), 0o444)
}

/// Lay out the data filesystem mounted at `data` and bind its directories into
/// place. Returns a description of what was done.
pub fn layout(data: &str) -> Result<String, &'static str> {
    let at = |p: &str| format!("{}/{}", data, p);
    let mut note = String::new();
    if !exists(&at(MARKER)) {
        // A partition from before the layout held /root's files at its top level.
        let old: Vec<String> = list(data).into_iter().filter(|n| n != "lost+found").collect();
        if !old.is_empty() && !old.iter().any(|n| n == "root") {
            mkdir(&at("root"), 0o700)?;
            let r = root();
            for n in &old {
                namei::rename(&r, &r, &at(n), &r, &at(&format!("root/{}", n)), 0).map_err(|_| "cannot move old files into root/")?;
            }
            note = format!(", {} old entries moved into root/", old.len());
        } else if old.is_empty() {
            note = String::from(", new layout");
        }
    }
    for (d, mode) in DIRS { mkdir(&at(d), *mode)?; }
    if read(&at("README")).as_deref() != Some(README) { write(&at("README"), README, 0o444)?; }
    let (installed, kept) = sync_etc(data, &crate::vfs::rootfs::etc_defaults())?;
    for (name, target) in crate::vfs::rootfs::ETC_SYMLINKS {
        let p = at(&format!("etc/{}", name));
        if !exists(&p) {
            let r = root();
            namei::symlink(&r, &r, target, &p).map_err(|_| "cannot make an /etc symlink")?;
        }
    }
    if !exists(&at(MARKER)) { write(&at(MARKER), LAYOUT_VERSION, 0o444)?; }
    let r = root();
    for (src, target) in BINDS {
        let s = namei::lookup_path(&r, &r, &at(src), namei::FOLLOW).map_err(|_| "no layout directory")?;
        let t = namei::lookup_path(&r, &r, target, namei::FOLLOW).map_err(|_| "no mount point")?;
        mount::bind(&s, &t).map_err(|_| "cannot bind")?;
    }
    let mut desc = format!("/root /home /usr/local /opt /var /etc from {}{}", data, note);
    if installed > 0 { desc += &format!(", {} /etc defaults installed", installed); }
    if kept > 0 { desc += &format!(", {} edited /etc files kept", kept); }
    Ok(desc)
}

/// Bring `data`/etc up to date with `defaults` (name, contents), as described at the
/// top. Returns (defaults installed or updated, edited files kept).
pub fn sync_etc(data: &str, defaults: &[(&str, &[u8])]) -> Result<(usize, usize), &'static str> {
    let (mut installed, mut kept) = (0, 0);
    for (name, new) in defaults {
        // A default in a subdirectory ("kpkg/repos"): make its directories, in /etc
        // and in .kellos-defaults.
        let mut dir = String::new();
        for c in name.split('/').rev().skip(1).collect::<Vec<_>>().into_iter().rev() {
            if !dir.is_empty() { dir.push('/'); }
            dir.push_str(c);
            for base in ["etc", "etc/.kellos-defaults"] {
                let p = format!("{}/{}/{}", data, base, dir);
                if !exists(&p) { mkdir(&p, 0o755)?; }
            }
        }
        let file = format!("{}/etc/{}", data, name);
        let saved = format!("{}/etc/.kellos-defaults/{}", data, name);
        let side = format!("{}.kellos-new", file);
        let cur = read(&file);
        let old = read(&saved);
        match cur {
            Some(ref c) if c == new => {}
            None => { write(&file, new, 0o644)?; installed += 1; }
            Some(ref c) if old.as_deref() == Some(c.as_slice()) => { write(&file, new, 0o644)?; installed += 1; }
            Some(_) => {
                // Edited: keep it; offer the new default beside it if it changed.
                if old.as_deref() != Some(*new) || exists(&side) {
                    if read(&side).as_deref() != Some(*new) { write(&side, new, 0o644)?; }
                }
                kept += 1;
            }
        }
        if old.as_deref() != Some(*new) { write(&saved, new, 0o644)?; }
    }
    Ok((installed, kept))
}
