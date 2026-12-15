//! FAT12, FAT16 and FAT32, read-write, with VFAT long file names ("vfat"), or 8.3 names
//! only ("msdos"), as a VFS filesystem on any `BlockDevice`.
//!
//! What is supported: long names (UTF-16 on disk, UTF-8 here) and their 8.3 aliases
//! (`NAME~1.EXT`), the Windows NT lower-case flags of short names, CP437 short names,
//! case-insensitive lookup (the dentry cache folds case too: `SuperBlock::casefold`),
//! files up to 4 GiB - 1, the read-only attribute (the owner write bit), timestamps
//! (local time on disk, taken as UTC here; 2 s resolution), FAT mirroring, FAT32's
//! FSInfo sector and the "dirty" state bit Linux keeps in the boot sector (set while
//! mounted read-write, cleared by a clean unmount; fsck.fat reports it).
//!
//! Not supported, as on Linux: hard links, symlinks, device nodes (EPERM), owners and
//! permission bits (the mount options `uid=`, `gid=`, `umask=`, `fmask=`, `dmask=`
//! decide them; chmod only toggles the read-only attribute, chown is ignored), holes
//! (writing past the end, or growing a file with truncate, writes zeros up to there).
//! RENAME_EXCHANGE is EINVAL.
//!
//! Inode numbers: FAT has no inodes; a file is its directory entry. An inode's number
//! is the disk position of its short entry / 32, except when that number is taken by a
//! live inode that has moved (rename) or lost its entry (unlinked but open): then it
//! gets a fresh number from a counter (`Inos`). The root is inode 1.
//!
//! Where things live (as in ext2): the FATs and directories go through the block
//! device's buffer cache (`vfs::bdev`), file data through each file's page cache and
//! straight to the disk. Clusters are allocated when a write is accepted
//! (`prepare_write`), so ENOSPC comes back from write(). An unlinked file keeps its
//! clusters until the last reference goes (`evict`).
//!
//! Locks, in order: the VFS inode lock; page locks; `FatNode::io` (the cluster chain
//! of one file or directory: held while mapping, doing data I/O and growing or
//! shrinking it); `FatFs::alloc` (free cluster count and search hint); buffer-cache
//! page locks. `FatNode::st` and `FatFs::inos` are spinlocks held only to copy fields.
use crate::block::BlockDevice;
use crate::sync::{Mutex, MutexGuard, SpinLockNoIrq};
use crate::syscall::errno::*;
use crate::vfs::bdev::{self, Bdev};
use crate::vfs::dentry::fold;
use crate::vfs::file::{generic_file_mmap, generic_file_read, generic_fsync, DirFile, File};
use crate::vfs::inode::{InodeMeta, InodeOps, SetAttr};
use crate::vfs::mount::{FileSystem, FileSystemType, SuperBlock, MS_RDONLY};
use crate::vfs::pagecache::{AddressSpace, AddressSpaceOps, PAGE};
use crate::vfs::{self, FileOps, Inode, InodeRef, Result, StatFs, Timespec};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub const MSDOS_SUPER_MAGIC: u64 = 0x4d44;
pub const ROOT_INO: u64 = 1;
/// Largest file: the size field is 32 bits.
pub const MAX_FILE: u64 = 0xFFFF_FFFF;
/// Largest directory: 65536 entries.
const MAX_DIR_BYTES: u64 = 65536 * 32;

const ATTR_RO: u8 = 0x01;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0F;
/// NT case flags (byte 12 of a short entry): base / extension shown in lower case.
const CASE_LOWER_BASE: u8 = 0x08;
const CASE_LOWER_EXT: u8 = 0x10;
const DELETED: u8 = 0xE5;

fn rd16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn rd32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn wr16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()) }
fn wr32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Fat12, Fat16, Fat32 }

impl Kind {
    pub fn name(self) -> &'static str { match self { Kind::Fat12 => "FAT12", Kind::Fat16 => "FAT16", Kind::Fat32 => "FAT32" } }
    /// FAT values from here up end a chain.
    fn eoc_min(self) -> u32 { match self { Kind::Fat12 => 0xFF8, Kind::Fat16 => 0xFFF8, Kind::Fat32 => 0x0FFF_FFF8 } }
    fn eoc(self) -> u32 { match self { Kind::Fat12 => 0xFFF, Kind::Fat16 => 0xFFFF, Kind::Fat32 => 0x0FFF_FFFF } }
}

struct Geo {
    kind: Kind,
    bps: u32,
    /// Bytes per cluster.
    cs: u32,
    /// Byte position and size of the first FAT.
    fat_pos: u64,
    fat_bytes: u64,
    nfats: u32,
    /// Changes go to every FAT (else only to `active`: FAT32 with mirroring off).
    mirror: bool,
    active: u32,
    /// FAT12/16's fixed root directory.
    root_pos: u64,
    root_entries: u32,
    data_pos: u64,
    /// Data clusters: valid cluster numbers are 2 ..= clusters + 1.
    clusters: u32,
    root_cluster: u32,
    fsinfo_pos: Option<u64>,
    /// Boot sector byte holding Linux's "dirty" bit (0x25 or 0x41).
    state_off: u64,
}

impl Geo {
    fn cpos(&self, c: u32) -> u64 { self.data_pos + (c - 2) as u64 * self.cs as u64 }
    fn max_cluster(&self) -> u32 { self.clusters + 1 }
    fn valid(&self, c: u32) -> bool { c >= 2 && c <= self.max_cluster() }
}

struct Alloc { free: u32, hint: u32, fsinfo_dirty: bool }

#[derive(Clone, Copy)]
struct Opts { uid: u32, gid: u32, fmask: u32, dmask: u32 }

/// Inode numbers handed out where the position-derived one was taken (see the top).
struct Inos { over: BTreeMap<u64, u64>, next: u64 }

/// One mounted FAT filesystem.
pub struct FatFs {
    bdev: Arc<Bdev>,
    g: Geo,
    alloc: Mutex<Alloc>,
    ro: AtomicBool,
    /// VFAT long names (false: "msdos", 8.3 only).
    lfn: bool,
    opts: Opts,
    inos: SpinLockNoIrq<Inos>,
    label: String,
}

/// A file's or directory's cluster chain, as runs of contiguous clusters:
/// (first file cluster index, first physical cluster, length).
#[derive(Default)]
struct Chain { loaded: bool, first: u32, runs: Vec<(u32, u32, u32)>, total: u32 }

impl Chain {
    fn last(&self) -> Option<u32> { self.runs.last().map(|r| r.1 + r.2 - 1) }
    fn push(&mut self, c: u32) {
        match self.runs.last_mut() {
            Some(r) if r.1 + r.2 == c => r.2 += 1,
            _ => self.runs.push((self.total, c, 1)),
        }
        self.total += 1;
    }
    /// Physical cluster of file cluster `idx` and how many clusters from it on are
    /// contiguous.
    fn lookup(&self, idx: u32) -> Option<(u32, u32)> {
        let i = self.runs.partition_point(|r| r.0 <= idx).checked_sub(1)?;
        let (f, p, n) = self.runs[i];
        (idx < f + n).then(|| (p + (idx - f), n - (idx - f)))
    }
    /// Keep only the first `keep` clusters.
    fn trim(&mut self, keep: u32) {
        self.runs.retain(|r| r.0 < keep);
        if let Some(r) = self.runs.last_mut() { r.2 = r.2.min(keep - r.0); }
        self.total = self.total.min(keep);
        if keep == 0 { self.first = 0; }
    }
}

struct NodeSt {
    /// Disk position of the short directory entry (None: the root, or unlinked).
    loc: Option<u64>,
    attr: u8,
    first: u32,
    size: u64,
    parent_ino: u64,
}

/// Per-inode FAT state, shared by the inode's operations and its page cache.
pub struct FatNode {
    fs: Arc<FatFs>,
    is_dir: bool,
    is_root: bool,
    st: SpinLockNoIrq<NodeSt>,
    io: Mutex<Chain>,
}

/// A directory entry found by a scan.
#[derive(Clone)]
struct Ent {
    name: String,
    /// The 8.3 alias as shown (case flags applied).
    short: String,
    /// Slot numbers of the first long-name slot (or the short entry) and of the short entry.
    first_slot: u32,
    slot: u32,
    /// Disk position of the short entry, and the entry itself.
    pos: u64,
    raw: [u8; 32],
}

impl Ent {
    fn attr(&self) -> u8 { self.raw[11] }
    fn is_dir(&self) -> bool { self.attr() & ATTR_DIR != 0 }
}

// ---------------- times ----------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// A FAT date and time (and 10 ms units) as Unix time.
fn fat_time(date: u16, time: u16, centis: u8) -> Timespec {
    if date == 0 { return Timespec::from_secs(days_from_civil(1980, 1, 1) * 86400); }
    let (y, m, d) = (1980 + (date >> 9) as i64, ((date >> 5) & 15).clamp(1, 12) as i64, (date & 31).max(1) as i64);
    let secs = (time >> 11) as i64 * 3600 + ((time >> 5) & 63) as i64 * 60 + (time & 31) as i64 * 2 + (centis / 100) as i64;
    Timespec { sec: days_from_civil(y, m, d) * 86400 + secs, nsec: (centis % 100) as u32 * 10_000_000 }
}

/// Unix time as a FAT (date, time, 10 ms units), clamped to 1980 ..= 2107.
fn to_fat_time(t: Timespec) -> (u16, u16, u8) {
    let lo = days_from_civil(1980, 1, 1) * 86400;
    let hi = days_from_civil(2107, 12, 31) * 86400 + 86399;
    let s = t.sec.clamp(lo, hi);
    let (y, m, d) = civil_from_days(s.div_euclid(86400));
    let r = s.rem_euclid(86400);
    let date = ((y - 1980) << 9 | m << 5 | d) as u16;
    let time = ((r / 3600) << 11 | (r / 60 % 60) << 5 | (r % 60) / 2) as u16;
    let centis = ((r % 2) * 100 + (t.nsec / 10_000_000) as i64) as u8;
    (date, time, centis)
}

// ---------------- names ----------------

/// Code page 437, bytes 0x80..=0xFF (short names).
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

fn cp437(b: u8) -> char {
    if b < 0x80 { b as char } else { CP437_HIGH.chars().nth((b - 0x80) as usize).unwrap_or('?') }
}

/// A short entry's name as shown: "NAME.EXT", lower-cased where the NT flags say.
fn short_display(raw: &[u8]) -> String {
    let flags = raw[12];
    let part = |bytes: &[u8], lower: bool| -> String {
        let n = bytes.iter().rposition(|&c| c != b' ').map_or(0, |p| p + 1);
        bytes[..n].iter().enumerate().map(|(i, &c)| {
            let c = if i == 0 && c == 0x05 && bytes.len() == 8 { 0xE5 } else { c };
            let ch = cp437(c);
            if lower { ch.to_ascii_lowercase() } else { ch }
        }).collect()
    };
    let mut s = part(&raw[0..8], flags & CASE_LOWER_BASE != 0);
    let ext = part(&raw[8..11], flags & CASE_LOWER_EXT != 0);
    if !ext.is_empty() { s.push('.'); s.push_str(&ext); }
    s
}

fn checksum(name11: &[u8]) -> u8 {
    name11.iter().fold(0u8, |s, &c| ((s & 1) << 7).wrapping_add(s >> 1).wrapping_add(c))
}

fn short_char_ok(c: u8) -> bool { c.is_ascii_alphanumeric() || b"!#$%&'()-@^_`{}~".contains(&c) }

/// Characters a long name may not hold.
fn long_name_ok(name: &str) -> bool { !name.chars().any(|c| (c as u32) < 0x20 || "\"*/:<>?\\|".contains(c)) }

/// `name` without the trailing dots and spaces Windows (and Linux vfat) drop.
fn clean(name: &str) -> Result<&str> {
    let n = name.trim_end_matches(['.', ' ']);
    if n.is_empty() { return Err(if name.is_empty() { ENOENT } else { EINVAL }); }
    Ok(n)
}

/// `name` as an 8.3 entry if it is exactly one: (name11, NT case flags). `any_case`: an
/// all-upper-or-lower base and extension isn't required (msdos: names are upper-cased).
fn exact_short(name: &str, any_case: bool) -> Option<([u8; 11], u8)> {
    let b = name.as_bytes();
    if !name.is_ascii() || b.iter().filter(|&&c| c == b'.').count() > 1 { return None; }
    let (base, ext) = match name.find('.') { Some(i) => (&b[..i], &b[i + 1..]), None => (b, &b[..0]) };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 || (name.contains('.') && ext.is_empty()) { return None; }
    if !base.iter().chain(ext).all(|&c| short_char_ok(c)) { return None; }
    let case = |p: &[u8], flag: u8| -> Option<u8> {
        let (up, low) = (p.iter().any(|c| c.is_ascii_uppercase()), p.iter().any(|c| c.is_ascii_lowercase()));
        if up && low { return if any_case { Some(0) } else { None }; }
        Some(if low && !any_case { flag } else { 0 })
    };
    let flags = case(base, CASE_LOWER_BASE)? | case(ext, CASE_LOWER_EXT)?;
    let mut n11 = [b' '; 11];
    for (i, &c) in base.iter().enumerate() { n11[i] = c.to_ascii_uppercase(); }
    for (i, &c) in ext.iter().enumerate() { n11[8 + i] = c.to_ascii_uppercase(); }
    Some((n11, flags))
}

/// An 8.3 alias for a long name, `BASIS~N.EXT`, not in `taken`.
fn make_alias(name: &str, taken: &BTreeSet<[u8; 11]>) -> Result<[u8; 11]> {
    let conv = |s: &str| -> Vec<u8> {
        s.chars().filter(|&c| c != ' ' && c != '.').map(|c| {
            let u = c.to_ascii_uppercase();
            if u.is_ascii() && short_char_ok(u as u8) { u as u8 } else { b'_' }
        }).collect()
    };
    let trimmed = name.trim_start_matches(['.', ' ']);
    let (base, ext) = match trimmed.rfind('.') { Some(i) => (conv(&trimmed[..i]), conv(&trimmed[i + 1..])), None => (conv(trimmed), Vec::new()) };
    let base = if base.is_empty() { vec![b'_'] } else { base };
    for n in 1..1_000_000u32 {
        let tail = alloc::format!("~{}", n);
        let keep = base.len().min(8 - tail.len());
        let mut n11 = [b' '; 11];
        n11[..keep].copy_from_slice(&base[..keep]);
        n11[keep..keep + tail.len()].copy_from_slice(tail.as_bytes());
        for (i, &c) in ext.iter().take(3).enumerate() { n11[8 + i] = c; }
        if !taken.contains(&n11) { return Ok(n11); }
    }
    Err(EEXIST)
}

/// The long-name slots for `name` (on-disk order: last part first).
fn lfn_slots(name: &str, n11: &[u8; 11]) -> Result<Vec<[u8; 32]>> {
    let units: Vec<u16> = name.encode_utf16().collect();
    if units.len() > 255 { return Err(ENAMETOOLONG); }
    let n = units.len().div_ceil(13);
    let csum = checksum(n11);
    let mut v = Vec::with_capacity(n);
    for k in (1..=n).rev() {
        let mut s = [0u8; 32];
        s[0] = k as u8 | if k == n { 0x40 } else { 0 };
        s[11] = ATTR_LFN;
        s[13] = csum;
        for j in 0..13 {
            let idx = (k - 1) * 13 + j;
            let u = if idx < units.len() { units[idx] } else if idx == units.len() { 0 } else { 0xFFFF };
            let off = if j < 5 { 1 + 2 * j } else if j < 11 { 14 + 2 * (j - 5) } else { 28 + 2 * (j - 11) };
            wr16(&mut s, off, u);
        }
        v.push(s);
    }
    Ok(v)
}

// ---------------- the filesystem: bytes, the FAT, allocation ----------------

impl FatFs {
    fn cs(&self) -> u64 { self.g.cs as u64 }
    fn ro_check(&self) -> Result<()> { if self.ro.load(Ordering::Relaxed) { Err(EROFS) } else { Ok(()) } }

    /// Read any number of bytes at a device position (through the buffer cache).
    fn read_bytes(&self, pos: u64, out: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            let p = pos + done as u64;
            let n = (PAGE - (p % PAGE as u64) as usize).min(out.len() - done);
            out[done..done + n].copy_from_slice(self.bdev.read(p, n)?.data());
            done += n;
        }
        Ok(())
    }

    fn write_bytes(&self, pos: u64, data: &[u8]) -> Result<()> {
        self.ro_check()?;
        let mut done = 0;
        while done < data.len() {
            let p = pos + done as u64;
            let n = (PAGE - (p % PAGE as u64) as usize).min(data.len() - done);
            self.bdev.modify(p, n, |b| b.copy_from_slice(&data[done..done + n]))?;
            done += n;
        }
        Ok(())
    }

    /// Set a device range to zeros in the buffer cache (a cluster becoming a directory).
    fn zero_bytes(&self, pos: u64, len: u64) -> Result<()> {
        let mut done = 0;
        while done < len {
            let p = pos + done;
            let n = (PAGE as u64 - p % PAGE as u64).min(len - done);
            self.bdev.zero(p, n as usize)?;
            done += n;
        }
        Ok(())
    }

    /// Forget unwritten directory data of a freed cluster.
    fn discard_cluster(&self, c: u32) {
        let (pos, len) = (self.g.cpos(c), self.cs());
        let mut done = 0;
        while done < len {
            let p = pos + done;
            let n = (PAGE as u64 - p % PAGE as u64).min(len - done);
            self.bdev.discard(p, n as usize);
            done += n;
        }
    }

    fn fat_base(&self, copy: u32) -> u64 { self.g.fat_pos + copy as u64 * self.g.fat_bytes }

    fn fat_get(&self, c: u32) -> Result<u32> {
        let base = self.fat_base(self.g.active);
        Ok(match self.g.kind {
            Kind::Fat12 => {
                let mut b = [0u8; 2];
                self.read_bytes(base + c as u64 * 3 / 2, &mut b)?;
                let v = u16::from_le_bytes(b) as u32;
                if c & 1 == 1 { v >> 4 } else { v & 0xFFF }
            }
            Kind::Fat16 => { let mut b = [0u8; 2]; self.read_bytes(base + c as u64 * 2, &mut b)?; u16::from_le_bytes(b) as u32 }
            Kind::Fat32 => { let mut b = [0u8; 4]; self.read_bytes(base + c as u64 * 4, &mut b)?; u32::from_le_bytes(b) & 0x0FFF_FFFF }
        })
    }

    fn fat_set(&self, c: u32, v: u32) -> Result<()> {
        self.ro_check()?;
        let copies: Vec<u32> = if self.g.mirror { (0..self.g.nfats).collect() } else { vec![self.g.active] };
        for copy in copies {
            let base = self.fat_base(copy);
            match self.g.kind {
                Kind::Fat12 => {
                    let pos = base + c as u64 * 3 / 2;
                    let mut b = [0u8; 2];
                    self.read_bytes(pos, &mut b)?;
                    let old = u16::from_le_bytes(b);
                    let new = if c & 1 == 1 { (old & 0x000F) | ((v as u16) << 4) } else { (old & 0xF000) | (v as u16 & 0xFFF) };
                    self.write_bytes(pos, &new.to_le_bytes())?;
                }
                Kind::Fat16 => self.write_bytes(base + c as u64 * 2, &(v as u16).to_le_bytes())?,
                Kind::Fat32 => {
                    let pos = base + c as u64 * 4;
                    let mut b = [0u8; 4];
                    self.read_bytes(pos, &mut b)?;
                    let new = (u32::from_le_bytes(b) & 0xF000_0000) | (v & 0x0FFF_FFFF);
                    self.write_bytes(pos, &new.to_le_bytes())?;
                }
            }
        }
        Ok(())
    }

    fn is_eoc(&self, v: u32) -> bool { v >= self.g.kind.eoc_min() }

    /// Call `f(cluster, value)` for FAT entries `from ..= max_cluster` until it returns
    /// false. FAT16/32 are read a page at a time.
    fn scan_fat(&self, from: u32, mut f: impl FnMut(u32, u32) -> bool) -> Result<()> {
        let max = self.g.max_cluster();
        if self.g.kind == Kind::Fat12 {
            for c in from..=max { if !f(c, self.fat_get(c)?) { break; } }
            return Ok(());
        }
        let w = if self.g.kind == Kind::Fat16 { 2u64 } else { 4 };
        let base = self.fat_base(self.g.active);
        let mut c = from;
        while c <= max {
            let pos = base + c as u64 * w;
            let n = ((PAGE as u64 - pos % PAGE as u64) / w).min((max - c + 1) as u64) as usize;
            let buf = self.bdev.read(pos, n * w as usize)?;
            let d = buf.data();
            for i in 0..n {
                let v = if w == 2 { rd16(d, i * 2) as u32 } else { rd32(d, i * 4) & 0x0FFF_FFFF };
                if !f(c + i as u32, v) { return Ok(()); }
            }
            c += n as u32;
        }
        Ok(())
    }

    /// A free cluster, at or after `goal` if possible, marked end-of-chain.
    fn alloc_cluster(&self, a: &mut Alloc, goal: u32) -> Result<u32> {
        self.ro_check()?;
        if a.free == 0 { return Err(ENOSPC); }
        let goal = if self.g.valid(goal) { goal } else if self.g.valid(a.hint) { a.hint } else { 2 };
        let mut found = None;
        self.scan_fat(goal, |c, v| { if v == 0 { found = Some(c); false } else { true } })?;
        if found.is_none() && goal > 2 {
            self.scan_fat(2, |c, v| { if c >= goal { return false; } if v == 0 { found = Some(c); false } else { true } })?;
        }
        let Some(c) = found else { a.free = 0; return Err(ENOSPC) };
        self.fat_set(c, self.g.kind.eoc())?;
        a.free -= 1;
        a.hint = c + 1;
        a.fsinfo_dirty = true;
        Ok(c)
    }

    /// Free the chain starting at `c`.
    fn free_chain(&self, a: &mut Alloc, mut c: u32) -> Result<()> {
        let mut n = 0;
        while self.g.valid(c) {
            let next = self.fat_get(c)?;
            self.fat_set(c, 0)?;
            self.discard_cluster(c);
            a.free += 1;
            a.fsinfo_dirty = true;
            if c < a.hint { a.hint = c; }
            n += 1;
            if self.is_eoc(next) || n > self.g.clusters { break; }
            c = next;
        }
        Ok(())
    }

    fn load_chain(&self, ch: &mut Chain) -> Result<()> {
        if ch.loaded { return Ok(()); }
        ch.runs.clear();
        ch.total = 0;
        let mut c = ch.first;
        while c != 0 {
            if !self.g.valid(c) || ch.total > self.g.clusters { return Err(EIO); }
            ch.push(c);
            let next = self.fat_get(c)?;
            if self.is_eoc(next) { break; }
            c = next;
        }
        ch.loaded = true;
        Ok(())
    }

    /// Grow `ch` to `want` clusters. Clusters linked before an error stay in the chain.
    fn grow(&self, ch: &mut Chain, want: u32) -> Result<()> {
        self.load_chain(ch)?;
        let mut a = self.alloc.lock();
        while ch.total < want {
            let goal = ch.last().map_or(a.hint, |l| l + 1);
            let c = self.alloc_cluster(&mut a, goal)?;
            match ch.last() {
                Some(l) => self.fat_set(l, c)?,
                None => ch.first = c,
            }
            ch.push(c);
        }
        Ok(())
    }

    /// Shrink `ch` to `keep` clusters, freeing the rest.
    fn shrink(&self, ch: &mut Chain, keep: u32) -> Result<()> {
        self.load_chain(ch)?;
        if keep >= ch.total { return Ok(()); }
        let mut a = self.alloc.lock();
        if keep == 0 {
            self.free_chain(&mut a, ch.first)?;
        } else {
            let last = ch.lookup(keep - 1).ok_or(EIO)?.0;
            let next = self.fat_get(last)?;
            self.fat_set(last, self.g.kind.eoc())?;
            if !self.is_eoc(next) { self.free_chain(&mut a, next)?; }
        }
        ch.trim(keep);
        Ok(())
    }

    fn write_fsinfo(&self) -> Result<()> {
        let Some(pos) = self.g.fsinfo_pos else { return Ok(()) };
        let (free, hint) = { let mut a = self.alloc.lock(); if !a.fsinfo_dirty { return Ok(()); } a.fsinfo_dirty = false; (a.free, a.hint) };
        let mut s = [0u8; 512];
        self.read_bytes(pos, &mut s)?;
        if rd32(&s, 0) != 0x4161_5252 || rd32(&s, 484) != 0x6141_7272 { return Ok(()); }
        wr32(&mut s, 488, free);
        wr32(&mut s, 492, hint);
        self.write_bytes(pos + 488, &s[488..496])
    }

    /// Set or clear Linux's "dirty" state bit in the boot sector.
    fn set_clean(&self, clean: bool) -> Result<()> {
        if self.ro.load(Ordering::Relaxed) { return Ok(()); }
        let mut b = [0u8; 1];
        self.read_bytes(self.g.state_off, &mut b)?;
        let v = if clean { b[0] & !1 } else { b[0] | 1 };
        if v != b[0] { self.write_bytes(self.g.state_off, &[v])?; }
        self.write_fsinfo()?;
        self.bdev.sync()?;
        self.bdev.flush()?;
        Ok(())
    }
}

// ---------------- directories ----------------

impl FatFs {
    /// Device positions of every sector of a directory.
    fn dir_sectors(&self, node: &FatNode) -> Result<Vec<u64>> {
        let bps = self.g.bps as u64;
        if node.is_root && self.g.kind != Kind::Fat32 {
            let n = (self.g.root_entries as u64 * 32).div_ceil(bps);
            return Ok((0..n).map(|i| self.g.root_pos + i * bps).collect());
        }
        let mut ch = node.io.lock();
        self.load_chain(&mut ch)?;
        let per = self.cs() / bps;
        let mut v = Vec::with_capacity((ch.total as u64 * per) as usize);
        for &(_, p, n) in &ch.runs {
            for c in p..p + n { for s in 0..per { v.push(self.g.cpos(c) + s * bps); } }
        }
        Ok(v)
    }

    fn slot_pos(&self, secs: &[u64], slot: u32) -> Option<u64> {
        let bps = self.g.bps as u64;
        let off = slot as u64 * 32;
        secs.get((off / bps) as usize).map(|s| s + off % bps)
    }

    /// Every entry of `dir` from slot `from` on (not "." and ".."), until `f` says stop.
    fn scan_dir(&self, dir: &FatNode, from: u32, mut f: impl FnMut(&Ent) -> bool) -> Result<()> {
        let secs = self.dir_sectors(dir)?;
        let per = self.g.bps / 32;
        // A long name being collected: its UTF-16 units, the slot it started at, its
        // checksum and the next sequence number expected.
        let mut lfn: Option<(Vec<u16>, u32, u8, u8)> = None;
        for (si, &spos) in secs.iter().enumerate() {
            let s0 = si as u32 * per;
            if s0 + per <= from { continue; }
            let buf = self.bdev.read(spos, self.g.bps as usize)?;
            let d = buf.data();
            for k in 0..per {
                let slot = s0 + k;
                if slot < from { continue; }
                let e = &d[k as usize * 32..k as usize * 32 + 32];
                if e[0] == 0 { return Ok(()); }
                if e[0] == DELETED { lfn = None; continue; }
                if e[11] & 0x3F == ATTR_LFN {
                    if !self.lfn { continue; }
                    let ord = e[0];
                    let seq = ord & 0x1F;
                    if ord & 0x40 != 0 && (1..=20).contains(&seq) {
                        lfn = Some((vec![0xFFFF; seq as usize * 13], slot, e[13], seq));
                    } else if !lfn.as_ref().is_some_and(|l| l.3 == seq + 1 && l.2 == e[13] && ord & 0x40 == 0) {
                        lfn = None;
                        continue;
                    }
                    let l = lfn.as_mut().unwrap();
                    l.3 = seq;
                    for j in 0..13 {
                        let off = if j < 5 { 1 + 2 * j } else if j < 11 { 14 + 2 * (j - 5) } else { 28 + 2 * (j - 11) };
                        l.0[(seq as usize - 1) * 13 + j] = rd16(e, off);
                    }
                    continue;
                }
                let l = lfn.take();
                if e[11] & ATTR_VOLUME != 0 || e[0] == b'.' { continue; }
                let mut raw = [0u8; 32];
                raw.copy_from_slice(e);
                let short = short_display(&raw);
                let (name, first_slot) = match l {
                    Some((units, start, csum, 1)) if csum == checksum(&raw[..11]) => {
                        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
                        let n: String = char::decode_utf16(units[..end].iter().copied()).map(|r| r.unwrap_or('\u{fffd}')).collect();
                        if n.is_empty() { (short.clone(), slot) } else { (n, start) }
                    }
                    _ => (short.clone(), slot),
                };
                let ent = Ent { name, short, first_slot, slot, pos: spos + k as u64 * 32, raw };
                if !f(&ent) { return Ok(()); }
            }
        }
        Ok(())
    }

    /// The entry called `name` (long name or 8.3 alias, any case).
    fn find(&self, dir: &FatNode, name: &str) -> Result<Option<Ent>> {
        let name = clean(name)?;
        let want = fold(name);
        let mut hit = None;
        self.scan_dir(dir, 0, |e| {
            if fold(&e.name) == want || fold(&e.short) == want { hit = Some(e.clone()); false } else { true }
        })?;
        Ok(hit)
    }

    fn is_empty_dir(&self, dir: &FatNode) -> Result<bool> {
        let mut empty = true;
        self.scan_dir(dir, 0, |_| { empty = false; false })?;
        Ok(empty)
    }

    /// Add `name` to `dir` with the short entry `tmpl` (its name and case bytes are
    /// filled in here). Returns the short entry's disk position.
    fn add_entry(&self, dir: &FatNode, name: &str, mut tmpl: [u8; 32]) -> Result<u64> {
        self.ro_check()?;
        let name = clean(name)?;
        if !long_name_ok(name) { return Err(EINVAL); }
        let mut slots: Vec<[u8; 32]> = Vec::new();
        match exact_short(name, !self.lfn) {
            Some((n11, flags)) => {
                if n11 == *b".          " || n11 == *b"..         " { return Err(EINVAL); }
                tmpl[..11].copy_from_slice(&n11);
                tmpl[12] = flags;
            }
            None if !self.lfn => return Err(EINVAL),
            None => {
                let mut taken = BTreeSet::new();
                self.scan_dir(dir, 0, |e| { let mut n = [0u8; 11]; n.copy_from_slice(&e.raw[..11]); taken.insert(n); true })?;
                let n11 = make_alias(name, &taken)?;
                slots = lfn_slots(name, &n11)?;
                tmpl[..11].copy_from_slice(&n11);
                tmpl[12] = 0;
            }
        }
        if tmpl[0] == DELETED { tmpl[0] = 0x05; }
        slots.push(tmpl);
        let need = slots.len() as u32;
        // A run of `need` free slots (deleted, or anything from the end marker on).
        loop {
            let secs = self.dir_sectors(dir)?;
            let per = self.g.bps / 32;
            let mut run_start = None;
            let mut run = 0u32;
            let mut at_end = false;
            'scan: for (si, &spos) in secs.iter().enumerate() {
                let buf = self.bdev.read(spos, self.g.bps as usize)?;
                let d = buf.data();
                for k in 0..per {
                    let b0 = d[k as usize * 32];
                    if b0 == 0 { at_end = true; }
                    if at_end || b0 == DELETED {
                        if run == 0 { run_start = Some(si as u32 * per + k); }
                        run += 1;
                        if run == need { break 'scan; }
                    } else {
                        run = 0;
                    }
                }
            }
            if run == need {
                let start = run_start.unwrap();
                for (i, s) in slots.iter().enumerate() {
                    let pos = self.slot_pos(&secs, start + i as u32).ok_or(EIO)?;
                    self.write_bytes(pos, s)?;
                }
                return self.slot_pos(&secs, start + need - 1).ok_or(EIO);
            }
            // No room: another cluster (the FAT12/16 root can't grow).
            if dir.is_root && self.g.kind != Kind::Fat32 { return Err(ENOSPC); }
            let mut ch = dir.io.lock();
            self.load_chain(&mut ch)?;
            if (ch.total as u64 + 1) * self.cs() > MAX_DIR_BYTES { return Err(ENOSPC); }
            let want = ch.total + 1;
            self.grow(&mut ch, want)?;
            let c = ch.last().ok_or(EIO)?;
            self.zero_bytes(self.g.cpos(c), self.cs())?;
        }
    }

    /// Mark an entry's slots deleted.
    fn remove_entry(&self, dir: &FatNode, e: &Ent) -> Result<()> {
        self.ro_check()?;
        let secs = self.dir_sectors(dir)?;
        for s in e.first_slot..=e.slot {
            let pos = self.slot_pos(&secs, s).ok_or(EIO)?;
            self.write_bytes(pos, &[DELETED])?;
        }
        Ok(())
    }

    /// Point a directory's ".." at its new parent (cluster 0 for the root).
    fn set_dotdot(&self, first: u32, parent_first: u32) -> Result<()> {
        if !self.g.valid(first) { return Ok(()); }
        let pos = self.g.cpos(first) + 32;
        let mut e = [0u8; 32];
        self.read_bytes(pos, &mut e)?;
        if &e[..2] != b".." { return Ok(()); }
        wr16(&mut e, 20, (parent_first >> 16) as u16);
        wr16(&mut e, 26, parent_first as u16);
        self.write_bytes(pos, &e)
    }
}

// ---------------- inodes ----------------

fn node_of(i: &Inode) -> &Arc<FatNode> {
    &i.ops.as_any().downcast_ref::<FatOps>().expect("not a FAT inode").node
}

fn first_cluster(raw: &[u8], kind: Kind) -> u32 {
    let hi = if kind == Kind::Fat32 { (rd16(raw, 20) as u32) << 16 } else { 0 };
    hi | rd16(raw, 26) as u32
}

/// A new short entry: attributes, first cluster and every timestamp now.
fn new_entry(attr: u8, first: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[11] = attr;
    let (date, time, centis) = to_fat_time(Timespec::now());
    e[13] = centis;
    wr16(&mut e, 14, time);
    wr16(&mut e, 16, date);
    wr16(&mut e, 18, date);
    wr16(&mut e, 20, (first >> 16) as u16);
    wr16(&mut e, 22, time);
    wr16(&mut e, 24, date);
    wr16(&mut e, 26, first as u16);
    e
}

impl FatFs {
    fn mode_for(&self, attr: u8, dir: bool) -> u32 {
        if dir { return vfs::S_IFDIR | (0o777 & !self.opts.dmask); }
        let m = vfs::S_IFREG | (0o777 & !self.opts.fmask);
        if attr & ATTR_RO != 0 { m & !0o222 } else { m }
    }

    /// The inode number for the entry at `pos` (see the top).
    fn ino_at(&self, pos: u64) -> u64 { self.inos.lock().over.get(&pos).copied().unwrap_or(pos / 32) }

    /// The VFS inode of entry `e` in the directory with inode number `parent`.
    fn iget_ent(self: &Arc<Self>, sb: &Arc<SuperBlock>, pos: u64, raw: &[u8; 32], parent: u64) -> Result<InodeRef> {
        let ino = self.ino_at(pos);
        let i = sb.iget(ino, || self.make_inode(sb, ino, Some(pos), raw, parent))?;
        if node_of(&i).st.lock().loc == Some(pos) { return Ok(i); }
        // The number belongs to a live inode that has moved or lost its entry.
        let fresh = {
            let mut t = self.inos.lock();
            t.next += 1;
            let n = t.next;
            t.over.insert(pos, n);
            n
        };
        sb.iget(fresh, || self.make_inode(sb, fresh, Some(pos), raw, parent))
    }

    fn make_inode(self: &Arc<Self>, sb: &Arc<SuperBlock>, ino: u64, loc: Option<u64>, raw: &[u8; 32], parent: u64) -> Result<InodeRef> {
        let is_root = ino == ROOT_INO && loc.is_none();
        let attr = if is_root { ATTR_DIR } else { raw[11] };
        let is_dir = attr & ATTR_DIR != 0;
        let first = if is_root { if self.g.kind == Kind::Fat32 { self.g.root_cluster } else { 0 } } else { first_cluster(raw, self.g.kind) };
        let size = if is_dir { 0 } else { rd32(raw, 28) as u64 };
        let node = Arc::new(FatNode {
            fs: self.clone(), is_dir, is_root,
            st: SpinLockNoIrq::new(NodeSt { loc, attr, first, size, parent_ino: parent }),
            io: Mutex::new(Chain { first, ..Default::default() }),
        });
        let (size, nlink) = if is_dir {
            let bytes = if is_root && self.g.kind != Kind::Fat32 {
                self.g.root_entries as u64 * 32
            } else {
                let mut ch = node.io.lock();
                self.load_chain(&mut ch)?;
                ch.total as u64 * self.cs()
            };
            let mut subdirs = 0;
            self.scan_dir(&node, 0, |e| { if e.is_dir() { subdirs += 1; } true })?;
            (bytes, 2 + subdirs)
        } else { (size, 1) };
        let (mtime, atime) = if is_root { (Timespec::from_secs(0), Timespec::from_secs(0)) }
            else { (fat_time(rd16(raw, 24), rd16(raw, 22), 0), fat_time(rd16(raw, 18), 0, 0)) };
        let meta = InodeMeta {
            mode: self.mode_for(attr, is_dir), uid: self.opts.uid, gid: self.opts.gid, nlink, size,
            blocks: size.div_ceil(self.cs()) * self.cs() / 512, atime, mtime, ctime: mtime, rdev: 0,
        };
        let mapping = (!is_dir).then(|| AddressSpace::new(sb, Box::new(FatAops { node: node.clone() })));
        Ok(Inode::new(sb, ino, meta, Box::new(FatOps { node }), mapping))
    }
}

struct FatOps { node: Arc<FatNode> }

/// Page cache of a regular file.
struct FatAops { node: Arc<FatNode> }

impl FatAops {
    /// Write back dirty sectors, with the file's I/O lock held (`writepages`).
    fn write_with(&self, mut ch: MutexGuard<'_, Chain>, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        let node = &self.node;
        let fs = &node.fs;
        fs.ro_check()?;
        let cs = fs.cs();
        fs.load_chain(&mut ch)?;
        let mut run: Option<(u64, Vec<u8>)> = None;
        let mut res = Ok(());
        let mut flush = |run: &mut Option<(u64, Vec<u8>)>| {
            if let Some((lba, data)) = run.take() {
                if fs.bdev.dev.write(lba, &data).is_err() { res = Err(EIO); }
            }
        };
        for (p, (buf, &mask)) in bufs.iter().zip(masks).enumerate() {
            for s in 0..8usize {
                if mask & (1 << s) == 0 { flush(&mut run); continue; }
                let f = (start + p as u64) * PAGE as u64 + s as u64 * 512;
                let Some((phys, _)) = ch.lookup((f / cs) as u32) else { flush(&mut run); continue };
                let lba = (fs.g.cpos(phys) + f % cs) / 512;
                let bytes = &buf[s * 512..(s + 1) * 512];
                match &mut run {
                    Some((l, d)) if *l + (d.len() / 512) as u64 == lba && d.len() < 256 * 1024 => d.extend_from_slice(bytes),
                    _ => { flush(&mut run); run = Some((lba, bytes.to_vec())); }
                }
            }
        }
        flush(&mut run);
        res
    }
}

impl AddressSpaceOps for FatAops {
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()> {
        let node = &self.node;
        let fs = &node.fs;
        let cs = fs.cs();
        for b in bufs.iter_mut() { b.fill(0); }
        let mut ch = node.io.lock();
        fs.load_chain(&mut ch)?;
        let size = node.st.lock().size;
        let base = start * PAGE as u64;
        let end = (base + (bufs.len() * PAGE) as u64).min(size.div_ceil(512) * 512);
        let mut f = base;
        let mut tmp: Vec<u8> = Vec::new();
        let r = (|| {
            while f < end {
                let (idx, within) = ((f / cs) as u32, f % cs);
                let Some((phys, contig)) = ch.lookup(idx) else { break };
                let n = (contig as u64 * cs - within).min(end - f).min(256 * 1024);
                tmp.resize(n as usize, 0);
                fs.bdev.dev.read((fs.g.cpos(phys) + within) / 512, &mut tmp).map_err(|_| EIO)?;
                let mut o = 0usize;
                while o < tmp.len() {
                    let lin = (f - base) as usize + o;
                    let (p, po) = (lin / PAGE, lin % PAGE);
                    let k = (PAGE - po).min(tmp.len() - o);
                    bufs[p][po..po + k].copy_from_slice(&tmp[o..o + k]);
                    o += k;
                }
                f += n;
            }
            Ok(())
        })();
        // Bytes past the end of the file read as zeros (the cluster may hold anything).
        if size < base + (bufs.len() * PAGE) as u64 && size >= base {
            let lin = (size - base) as usize;
            for (p, b) in bufs.iter_mut().enumerate() {
                let s = p * PAGE;
                if s + PAGE <= lin { continue; }
                b[lin.saturating_sub(s)..].fill(0);
            }
        }
        drop(ch);
        r
    }

    fn writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        self.write_with(self.node.io.lock(), start, bufs, masks)
    }

    fn try_writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        self.write_with(self.node.io.try_lock().ok_or(EAGAIN)?, start, bufs, masks)
    }

    fn prepare_write(&self, pos: u64, len: u64) -> Result<u8> {
        let node = &self.node;
        let fs = &node.fs;
        fs.ro_check()?;
        if pos + len > MAX_FILE { return Err(EFBIG); }
        let cs = fs.cs();
        let mut ch = node.io.lock();
        fs.load_chain(&mut ch)?;
        let want = (pos + len).div_ceil(cs) as u32;
        if ch.total >= want { return Ok(0); }
        let (old_first, old_total) = (ch.first, ch.total);
        let r = fs.grow(&mut ch, want);
        if ch.first != old_first {
            node.st.lock().first = ch.first;
            node.write_first(ch.first)?;
        }
        r?;
        // Sectors of this page in clusters just allocated.
        let pb = pos / PAGE as u64 * PAGE as u64;
        let (a, b) = ((old_total as u64 * cs).max(pb), (ch.total as u64 * cs).min(pb + PAGE as u64));
        Ok(if a < b { crate::page::sectors_for((a - pb) as usize, (b - pb) as usize) } else { 0 })
    }
}

impl FatNode {
    /// Store a new first cluster in the directory entry at once (so a chain is never
    /// lost if nothing else gets written).
    fn write_first(&self, first: u32) -> Result<()> {
        let Some(loc) = self.st.lock().loc else { return Ok(()) };
        let mut b = [0u8; 2];
        wr16(&mut b, 0, (first >> 16) as u16);
        if self.fs.g.kind == Kind::Fat32 { self.fs.write_bytes(loc + 20, &b)?; }
        self.fs.write_bytes(loc + 26, &(first as u16).to_le_bytes())
    }
}

impl FatOps {
    fn fs(&self) -> &Arc<FatFs> { &self.node.fs }

    /// Copy the VFS attributes into the directory entry (through the buffer cache).
    fn sync_raw(&self, i: &Inode) -> Result<()> {
        let fs = self.fs();
        if fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        let m = i.meta.lock().clone();
        let (loc, attr, first) = {
            let mut st = self.node.st.lock();
            if !self.node.is_dir {
                st.size = m.size;
                st.attr = if m.mode & 0o200 == 0 { st.attr | ATTR_RO } else { st.attr & !ATTR_RO };
            }
            (st.loc, st.attr, st.first)
        };
        let Some(loc) = loc else { return Ok(()) };
        let mut e = [0u8; 32];
        fs.read_bytes(loc, &mut e)?;
        e[11] = attr;
        if !self.node.is_dir { wr32(&mut e, 28, m.size as u32); }
        wr16(&mut e, 20, if fs.g.kind == Kind::Fat32 { (first >> 16) as u16 } else { 0 });
        wr16(&mut e, 26, first as u16);
        let (d, t, _) = to_fat_time(m.mtime);
        wr16(&mut e, 22, t);
        wr16(&mut e, 24, d);
        wr16(&mut e, 18, to_fat_time(m.atime).0);
        fs.write_bytes(loc, &e)
    }

    /// After a directory changed: times, and its size (it may have grown).
    fn dir_changed(&self, dir: &InodeRef) -> Result<()> {
        if !(self.node.is_root && self.fs().g.kind != Kind::Fat32) {
            let total = self.node.io.lock().total as u64;
            dir.meta.lock().size = total * self.fs().cs();
        }
        dir.touch_mc();
        self.sync_raw(dir)
    }

    fn first(&self) -> u32 { self.node.st.lock().first }

    /// Make a new entry and its inode.
    fn create_entry(&self, dir: &InodeRef, name: &str, tmpl: [u8; 32]) -> Result<InodeRef> {
        let fs = self.fs().clone();
        let pos = fs.add_entry(&self.node, name, tmpl)?;
        let mut raw = [0u8; 32];
        fs.read_bytes(pos, &mut raw)?;
        let i = fs.iget_ent(&dir.sb, pos, &raw, dir.ino)?;
        self.dir_changed(dir)?;
        Ok(i)
    }

    /// The live inode of entry `e`, if there is one.
    fn live(&self, sb: &SuperBlock, e: &Ent) -> Option<InodeRef> {
        sb.ifind(self.fs().ino_at(e.pos)).filter(|i| node_of(i).st.lock().loc == Some(e.pos))
    }

    /// `victim` lost its entry at `pos`: its clusters go when it does.
    fn detach(&self, victim: &InodeRef, pos: u64) {
        node_of(victim).st.lock().loc = None;
        let mut t = self.fs().inos.lock();
        if t.over.get(&pos) == Some(&victim.ino) { t.over.remove(&pos); }
    }
}

/// Grow a file to `to` bytes by writing zeros (FAT has no holes). The inode lock is held.
fn zero_extend(inode: &InodeRef, from: u64, to: u64) -> Result<()> {
    let m = inode.mapping.clone().ok_or(EINVAL)?;
    let zeros = vec![0u8; 64 * 1024];
    let mut p = from;
    while p < to {
        let n = (to - p).min(zeros.len() as u64) as usize;
        let w = vfs::file::write_locked(inode, &m, p, &zeros[..n])?;
        if w == 0 { return Err(ENOSPC); }
        p += w as u64;
    }
    Ok(())
}

/// Regular files: page-cache I/O, except that a write past the end fills the gap
/// with zeros first.
struct FatFile;

impl FileOps for FatFile {
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { generic_file_read(f, buf, pos) }
    fn write(&self, f: &File, data: &[u8], pos: &mut u64) -> Result<usize> {
        let inode = &f.inode;
        let m = inode.mapping.as_ref().ok_or(EINVAL)?;
        inode.sb.check_writable()?;
        let _g = inode.lock.lock();
        if f.flags() & vfs::O_APPEND != 0 { *pos = inode.size(); }
        if data.is_empty() { return Ok(0); }
        if *pos >= MAX_FILE { return Err(EFBIG); }
        let data = &data[..data.len().min((MAX_FILE - *pos) as usize)];
        let size = inode.size();
        if *pos > size { zero_extend(inode, size, *pos)?; }
        let n = vfs::file::write_locked(inode, m, *pos, data)?;
        *pos += n as u64;
        drop(_g);
        vfs::pagecache::balance_dirty(m);
        Ok(n)
    }
    fn mmap(&self, f: &File, vma: &mut crate::mm::Vma) -> Result<()> { generic_file_mmap(f, vma) }
    fn fsync(&self, f: &File, _datasync: bool) -> Result<()> { generic_fsync(f) }
}

impl InodeOps for FatOps {
    fn lookup(&self, dir: &InodeRef, name: &str) -> Result<Option<InodeRef>> {
        let fs = self.fs();
        if name.encode_utf16().count() > 255 { return Err(ENAMETOOLONG); }
        match fs.find(&self.node, name) {
            Ok(Some(e)) => fs.iget_ent(&dir.sb, e.pos, &e.raw, dir.ino).map(Some),
            Ok(None) => Ok(None),
            Err(EINVAL) => Ok(None), // "..." and the like: can't exist
            Err(e) => Err(e),
        }
    }

    fn create(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        let attr = ATTR_ARCHIVE | if mode & 0o200 == 0 { ATTR_RO } else { 0 };
        self.create_entry(dir, name, new_entry(attr, 0))
    }

    fn mkdir(&self, dir: &InodeRef, name: &str, _mode: u32) -> Result<InodeRef> {
        let fs = self.fs().clone();
        fs.ro_check()?;
        let c = { let mut a = fs.alloc.lock(); let h = a.hint; fs.alloc_cluster(&mut a, h)? };
        let res = (|| {
            fs.zero_bytes(fs.g.cpos(c), fs.cs())?;
            let parent_first = if self.node.is_root { 0 } else { self.first() };
            let mut dot = new_entry(ATTR_DIR, c);
            dot[..11].copy_from_slice(b".          ");
            let mut dotdot = new_entry(ATTR_DIR, parent_first);
            dotdot[..11].copy_from_slice(b"..         ");
            fs.write_bytes(fs.g.cpos(c), &dot)?;
            fs.write_bytes(fs.g.cpos(c) + 32, &dotdot)?;
            self.create_entry(dir, name, new_entry(ATTR_DIR, c))
        })();
        match res {
            Ok(i) => { dir.meta.lock().nlink += 1; Ok(i) }
            Err(e) => { let mut a = fs.alloc.lock(); let _ = fs.free_chain(&mut a, c); Err(e) }
        }
    }

    fn unlink(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let fs = self.fs();
        let e = fs.find(&self.node, name)?.ok_or(ENOENT)?;
        fs.remove_entry(&self.node, &e)?;
        self.detach(victim, e.pos);
        victim.meta.lock().nlink = 0;
        victim.touch_c();
        self.dir_changed(dir)
    }

    fn rmdir(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let fs = self.fs();
        if !fs.is_empty_dir(node_of(victim))? { return Err(ENOTEMPTY); }
        let e = fs.find(&self.node, name)?.ok_or(ENOENT)?;
        fs.remove_entry(&self.node, &e)?;
        self.detach(victim, e.pos);
        victim.meta.lock().nlink = 0;
        { let mut m = dir.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
        self.dir_changed(dir)
    }

    fn rename(&self, odir: &InodeRef, oname: &str, ndir: &InodeRef, nname: &str, flags: u32) -> Result<()> {
        if flags & vfs::namei::RENAME_EXCHANGE != 0 { return Err(EINVAL); }
        let fs = self.fs().clone();
        let nops = ndir.ops.as_any().downcast_ref::<FatOps>().ok_or(EXDEV)?;
        let src = fs.find(&self.node, oname)?.ok_or(ENOENT)?;
        // A live source may have attributes not yet in its entry.
        let live = self.live(&odir.sb, &src);
        if let Some(i) = &live { i.write_back()?; }
        let mut raw = [0u8; 32];
        fs.read_bytes(src.pos, &mut raw)?;
        // An existing target goes (unless it is the source itself: a change of case).
        if let Some(dst) = fs.find(&nops.node, nname)?.filter(|d| d.pos != src.pos) {
            let di = fs.iget_ent(&ndir.sb, dst.pos, &dst.raw, ndir.ino)?;
            if di.is_dir() && !fs.is_empty_dir(node_of(&di))? { return Err(ENOTEMPTY); }
            fs.remove_entry(&nops.node, &dst)?;
            nops.detach(&di, dst.pos);
            if di.is_dir() { let mut m = ndir.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
            di.meta.lock().nlink = 0;
            di.touch_c();
        }
        // The new entry first, then the old one goes.
        let mut tmpl = raw;
        tmpl[12] = 0;
        let npos = fs.add_entry(&nops.node, nname, tmpl)?;
        // (Adding never moves existing slots: `src` still says where the old one is.)
        fs.remove_entry(&self.node, &src)?;
        if let Some(i) = &live {
            let n = node_of(i);
            { let mut st = n.st.lock(); st.loc = Some(npos); st.parent_ino = ndir.ino; }
            let mut t = fs.inos.lock();
            if t.over.get(&src.pos) == Some(&i.ino) { t.over.remove(&src.pos); }
            if i.ino != npos / 32 { t.over.insert(npos, i.ino); }
        }
        let is_dir = raw[11] & ATTR_DIR != 0;
        if is_dir && !Arc::ptr_eq(odir, ndir) {
            let pf = if nops.node.is_root { 0 } else { nops.first() };
            fs.set_dotdot(first_cluster(&raw, fs.g.kind), pf)?;
            { let mut m = odir.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
            ndir.meta.lock().nlink += 1;
        }
        if let Some(i) = &live { i.touch_c(); }
        self.dir_changed(odir)?;
        if !Arc::ptr_eq(odir, ndir) { nops.dir_changed(ndir)?; }
        Ok(())
    }

    fn getattr(&self, inode: &InodeRef) -> Result<vfs::Stat> {
        let mut st = inode.stat_from_meta();
        let cs = self.fs().cs();
        st.blocks = st.size.div_ceil(cs) * cs / 512;
        st.blksize = cs;
        Ok(st)
    }

    fn setattr(&self, inode: &InodeRef, attr: &SetAttr) -> Result<()> {
        let fs = self.fs();
        fs.ro_check()?;
        if let Some(size) = attr.size {
            if inode.is_dir() { return Err(EISDIR); }
            if size > MAX_FILE { return Err(EFBIG); }
            let old = inode.size();
            if size > old {
                zero_extend(inode, old, size)?;
            } else if size < old {
                vfs::pagecache::truncate_pages(inode, size);
                self.truncate(inode, size)?;
                inode.meta.lock().size = size;
                if let Some(m) = &inode.mapping { crate::mm::unmap_mapping_range(m, size / PAGE as u64); }
            }
        }
        {
            let mut m = inode.meta.lock();
            if let Some(mode) = attr.mode {
                // Only the owner write bit means anything: the read-only attribute.
                let ro = if !inode.is_dir() && mode & 0o200 == 0 { ATTR_RO } else { 0 };
                m.mode = fs.mode_for(ro, inode.is_dir());
            }
            if let Some(t) = attr.atime { m.atime = t; }
            if let Some(t) = attr.mtime { m.mtime = t; }
            m.ctime = Timespec::now();
            if attr.size.is_some() && attr.mtime.is_none() { m.mtime = m.ctime; }
        }
        self.sync_raw(inode)
    }

    fn truncate(&self, inode: &InodeRef, size: u64) -> Result<()> {
        let fs = self.fs();
        fs.ro_check()?;
        let keep = size.div_ceil(fs.cs()) as u32;
        {
            let mut ch = self.node.io.lock();
            fs.shrink(&mut ch, keep)?;
            let mut st = self.node.st.lock();
            st.first = ch.first;
            st.size = st.size.min(size);
        }
        inode.meta.lock().size = size;
        self.sync_raw(inode)
    }

    fn write_inode(&self, inode: &Inode) -> Result<()> { self.sync_raw(inode) }

    fn readdir(&self, dir: &InodeRef, pos: u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> {
        let fs = self.fs();
        if pos == 0 && !emit(".", dir.ino, 4, 1) { return Ok(()); }
        if pos <= 1 {
            let parent = if self.node.is_root { ROOT_INO } else { self.node.st.lock().parent_ino };
            if !emit("..", parent, 4, 2) { return Ok(()); }
        }
        let mut from = pos.max(2) - 2;
        loop {
            // Entries are collected first; emit (which writes to user memory) runs
            // outside any lock.
            let mut list: Vec<(String, u64, u8, u64)> = Vec::new();
            fs.scan_dir(&self.node, from as u32, |e| {
                list.push((e.name.clone(), fs.ino_at(e.pos), if e.is_dir() { 4 } else { 8 }, e.slot as u64 + 3));
                list.len() < 64
            })?;
            let more = list.len() == 64;
            for (n, ino, t, np) in &list {
                if !emit(n, *ino, *t, *np) { return Ok(()); }
                from = np - 2;
            }
            if !more { return Ok(()); }
        }
    }

    fn evict(&self, inode: &Inode) -> Option<Box<dyn FnOnce() + Send>> {
        let fs = self.fs().clone();
        if let Some(loc) = self.node.st.lock().loc {
            let mut t = fs.inos.lock();
            if t.over.get(&loc) == Some(&inode.ino) { t.over.remove(&loc); }
        }
        if inode.meta.lock().nlink > 0 || fs.ro.load(Ordering::Relaxed) || self.node.is_root { return None; }
        let node = self.node.clone();
        Some(Box::new(move || {
            let fs = &node.fs;
            let mut ch = node.io.lock();
            if fs.shrink(&mut ch, 0).is_err() { crate::serial_println!("[fat] freeing a deleted file's clusters failed"); }
        }))
    }

    fn file_ops(&self, inode: &InodeRef) -> Arc<dyn FileOps> {
        if inode.is_dir() { Arc::new(DirFile) } else { Arc::new(FatFile) }
    }

    fn as_any(&self) -> &dyn core::any::Any { self }
}

// ---------------- superblock ----------------

struct FatSb { fs: Arc<FatFs> }

impl FileSystem for FatSb {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> {
        let free = self.fs.alloc.lock().free as u64;
        Ok(StatFs {
            fs_type: MSDOS_SUPER_MAGIC, bsize: self.fs.cs(), blocks: self.fs.g.clusters as u64,
            bfree: free, bavail: free, files: 0, ffree: 0, namelen: if self.fs.lfn { 255 } else { 12 }, flags: 0,
        })
    }

    fn sync(&self, _sb: &SuperBlock, _wait: bool) -> Result<()> {
        if self.fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        self.fs.write_fsinfo()?;
        self.fs.bdev.sync()?;
        self.fs.bdev.flush()
    }

    fn umount(&self, sb: &SuperBlock) -> Result<()> {
        self.sync(sb, true)?;
        self.fs.set_clean(true)
    }

    fn remount(&self, sb: &SuperBlock, flags: u64) -> Result<()> {
        let want_ro = flags & MS_RDONLY != 0;
        if want_ro == self.fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        if want_ro {
            self.sync(sb, true)?;
            self.fs.set_clean(true)?;
            self.fs.ro.store(true, Ordering::Relaxed);
        } else {
            if self.fs.bdev.dev.read_only() { return Err(EROFS); }
            self.fs.ro.store(false, Ordering::Relaxed);
            self.fs.set_clean(false)?;
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn core::any::Any { self }
}

fn parse_opts(data: &str) -> Result<Opts> {
    let mut o = Opts { uid: 0, gid: 0, fmask: 0o022, dmask: 0o022 };
    for opt in data.split(',').filter(|s| !s.is_empty()) {
        let (k, v) = opt.split_once('=').unwrap_or((opt, ""));
        let dec = || v.parse::<u32>().map_err(|_| EINVAL);
        let oct = || u32::from_str_radix(v, 8).map_err(|_| EINVAL);
        match k {
            "uid" => o.uid = dec()?,
            "gid" => o.gid = dec()?,
            "umask" => { o.fmask = oct()?; o.dmask = o.fmask; }
            "fmask" => o.fmask = oct()?,
            "dmask" => o.dmask = oct()?,
            _ => {} // iocharset=, codepage=, shortname=, utf8, quiet, ...: what we do anyway
        }
    }
    Ok(o)
}

/// Read and check the boot sector: the filesystem's geometry and label.
fn read_geometry(bdev: &Bdev) -> Result<(Geo, String)> {
    let b = bdev.read(0, 512)?.data().to_vec();
    if rd16(&b, 510) != 0xAA55 || !matches!(b[0], 0xEB | 0xE9) { return Err(EINVAL); }
    let bps = rd16(&b, 11) as u32;
    let spc = b[13] as u32;
    if !matches!(bps, 512 | 1024 | 2048 | 4096) || spc == 0 || !spc.is_power_of_two() { return Err(EINVAL); }
    let cs = bps * spc;
    if cs > 256 * 1024 { return Err(EINVAL); }
    let reserved = rd16(&b, 14) as u64;
    let nfats = b[16] as u32;
    let root_entries = rd16(&b, 17) as u32;
    let total = if rd16(&b, 19) != 0 { rd16(&b, 19) as u64 } else { rd32(&b, 32) as u64 };
    let fatsz = if rd16(&b, 22) != 0 { rd16(&b, 22) as u64 } else { rd32(&b, 36) as u64 };
    if reserved == 0 || nfats == 0 || fatsz == 0 || total == 0 { return Err(EINVAL); }
    let root_secs = (root_entries as u64 * 32).div_ceil(bps as u64);
    let meta = reserved + nfats as u64 * fatsz + root_secs;
    if total <= meta { return Err(EINVAL); }
    let clusters = (total - meta) / spc as u64;
    let kind = if clusters < 4085 { Kind::Fat12 } else if clusters < 65525 { Kind::Fat16 } else { Kind::Fat32 };
    if clusters > 0x0FFF_FFF5 { return Err(EINVAL); }
    if kind == Kind::Fat32 && (root_entries != 0 || rd16(&b, 22) != 0) { return Err(EINVAL); }
    if kind != Kind::Fat32 && root_entries == 0 { return Err(EINVAL); }
    let bits = match kind { Kind::Fat12 => 12, Kind::Fat16 => 16, Kind::Fat32 => 32 };
    if (clusters + 2) * bits > fatsz * bps as u64 * 8 { return Err(EINVAL); }
    if total * bps as u64 > bdev.dev.sectors() * 512 {
        crate::serial_println!("[fat] filesystem is larger than its device");
        return Err(EINVAL);
    }
    let bpsu = bps as u64;
    let (mirror, active, root_cluster, fsinfo_pos, state_off, label_off) = if kind == Kind::Fat32 {
        let ext = rd16(&b, 40);
        let fsinfo = rd16(&b, 48) as u64;
        let fi = (fsinfo != 0 && fsinfo != 0xFFFF && fsinfo < reserved).then_some(fsinfo * bpsu);
        (ext & 0x80 == 0, if ext & 0x80 != 0 { (ext & 0xF) as u32 } else { 0 }, rd32(&b, 44), fi, 0x41, 71)
    } else { (true, 0, 0, None, 0x25, 43) };
    if active >= nfats { return Err(EINVAL); }
    let boot_sig = if kind == Kind::Fat32 { b[66] } else { b[38] };
    let label = if boot_sig == 0x29 {
        String::from_utf8_lossy(&b[label_off..label_off + 11]).trim_end().into()
    } else { String::new() };
    let g = Geo {
        kind, bps, cs, fat_pos: reserved * bpsu, fat_bytes: fatsz * bpsu, nfats, mirror, active,
        root_pos: (reserved + nfats as u64 * fatsz) * bpsu, root_entries, data_pos: meta * bpsu,
        clusters: clusters as u32, root_cluster, fsinfo_pos, state_off,
    };
    if kind == Kind::Fat32 && !g.valid(root_cluster) { return Err(EINVAL); }
    Ok((g, label))
}

/// Mount the FAT filesystem on `dev`. `lfn`: VFAT long names ("vfat"), else 8.3 only
/// ("msdos").
pub fn mount_dev(dev: &Arc<BlockDevice>, flags: u64, source: &str, data: &str, lfn: bool) -> Result<(Arc<SuperBlock>, InodeRef)> {
    let bdev = bdev::get(dev);
    let (g, label) = read_geometry(&bdev)?;
    let opts = parse_opts(data)?;
    let ro = flags & MS_RDONLY != 0;
    if !ro && dev.read_only() { return Err(EROFS); }
    let cs = g.cs;
    let fs = Arc::new(FatFs {
        bdev, g, alloc: Mutex::new(Alloc { free: 0, hint: 2, fsinfo_dirty: false }), ro: AtomicBool::new(ro), lfn, opts,
        inos: SpinLockNoIrq::new(Inos { over: BTreeMap::new(), next: 1 << 40 }), label,
    });
    // Free clusters: counted (FSInfo's count may be stale).
    let (mut free, mut first_free) = (0u32, 0u32);
    fs.scan_fat(2, |c, v| { if v == 0 { free += 1; if first_free == 0 { first_free = c; } } true })?;
    {
        let mut a = fs.alloc.lock();
        a.free = free;
        a.hint = if first_free != 0 { first_free } else { 2 };
        a.fsinfo_dirty = fs.g.fsinfo_pos.is_some();
    }
    let name = if lfn { "vfat" } else { "msdos" };
    let vsb = SuperBlock::new(bdev::devno_of(dev), name, MSDOS_SUPER_MAGIC, cs, flags & MS_RDONLY, source, Box::new(FatSb { fs: fs.clone() }));
    vsb.casefold.store(true, Ordering::Relaxed);
    let root = vsb.iget(ROOT_INO, || fs.make_inode(&vsb, ROOT_INO, None, &[0u8; 32], ROOT_INO))?;
    if !ro { fs.set_clean(false)?; }
    Ok((vsb, root))
}

/// The "vfat" and "msdos" filesystem types for mount(2): the source is a block device
/// path (/dev/sdb1) or name (sdb1). Which devices may be mounted is ext2's rule
/// (`ext2::mount_source`): on bare metal, only the RAM disk and KELLOS partitions, or
/// devices the block layer keeps read-only.
pub struct FatType { name: &'static str, lfn: bool }

impl FileSystemType for FatType {
    fn name(&self) -> &'static str { self.name }
    fn mount(&self, source: &str, flags: u64, data: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
        let dev = if source.starts_with('/') {
            let p = vfs::namei::lookup_path(&vfs::current_root(), &vfs::current_cwd(), source, vfs::namei::FOLLOW)?;
            let i = p.inode();
            if i.mode() & vfs::S_IFMT != vfs::S_IFBLK { return Err(ENOTBLK); }
            let rdev = i.meta.lock().rdev;
            bdev::device(rdev).ok_or(ENXIO)?
        } else {
            crate::block::find(source).ok_or(ENOENT)?
        };
        if crate::ext2::mount_source(&dev).is_none() && !dev.read_only() && !crate::block::under_hypervisor() && dev.role().is_none() && !dev.is_unlocked() {
            return Err(EPERM);
        }
        let name = alloc::format!("/dev/{}", dev.name());
        mount_dev(&dev, flags, &name, data, self.lfn)
    }
}

pub static VFAT_TYPE: FatType = FatType { name: "vfat", lfn: true };
pub static MSDOS_TYPE: FatType = FatType { name: "msdos", lfn: false };

/// Register "vfat" and "msdos".
pub fn register() {
    crate::vfs::mount::register_fs(&VFAT_TYPE);
    crate::vfs::mount::register_fs(&MSDOS_TYPE);
}

/// (FAT type, label, cluster size, clusters, free clusters) of a mounted FAT
/// filesystem, for tests and the log.
pub fn info(sb: &SuperBlock) -> Option<(Kind, String, u32, u32, u32)> {
    let fs = &sb.fs.as_any().downcast_ref::<FatSb>()?.fs;
    let free = fs.alloc.lock().free;
    Some((fs.g.kind, fs.label.clone(), fs.g.cs, fs.g.clusters, free))
}
