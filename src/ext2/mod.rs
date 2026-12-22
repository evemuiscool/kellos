//! ext2 and ext3 read/write (ext3 journalled), ext4 read-only, as a VFS filesystem on
//! any `BlockDevice`.
//!
//! Read/write: what `mke2fs -t ext2` makes (revision 0 or 1, `filetype`, sparse
//! superblocks, large files, any block size up to 4 KiB): direct to triple-indirect
//! blocks, linear directories (an htree index is dropped when we change a directory,
//! as a non-htree kernel does), hard links, fast and slow symlinks, device nodes,
//! FIFOs and sockets.
//!
//! ext3 (`has_journal`, an internal journal, no other feature beyond ext2's) is mounted
//! read-write with ordered-data journalling of all metadata in jbd2's format
//! (`journal.rs`): a power cut leaves a filesystem that the next mount (ours, Linux's)
//! or `e2fsck` makes consistent by replaying the journal.
//!
//! Read-only (any ext4 feature makes the filesystem read-only, see `mount_dev`):
//! extent trees (`extents.rs`; unwritten extents read as zeros), 64-bit block numbers
//! and 64-byte group descriptors, `meta_bg` descriptor placement, `flex_bg`, inline
//! data (`inline.rs`), huge files, nanosecond timestamps, htree directories (read
//! linearly: an htree's index blocks look like empty directory blocks), `metadata_csum`
//! (only the superblock checksum is verified). A journal that needs recovery is
//! replayed: into memory on a read-only mount (the replayed blocks shadow the disk's,
//! which is never written), to the disk on a read-write one. Not supported: encrypted file contents (ENOKEY), external journals
//! needing recovery, fast-commit blocks (the main journal is still replayed).
//!
//! Where things live:
//! - Metadata (superblock, group descriptors, bitmaps, inode tables, directory and
//!   indirect blocks, symlink blocks) goes through the block device's buffer cache
//!   (`vfs::bdev`): changes mark only the sectors they touch dirty, written back by
//!   sync/the flusher/umount. With a journal they are held back (not dirty) until
//!   their transaction commits, and every change happens inside a journal handle
//!   (`Ext2Fs::handle`, taken before any other lock here).
//! - File data goes through each file's page cache and straight to the disk on
//!   writeback (contiguous blocks in one command).
//! - Blocks are allocated when a write is accepted (`prepare_write`), so ENOSPC is
//!   reported by write(); near the file's previous block (or its inode's group).
//! - An unlinked inode keeps its blocks until the last reference goes (`evict`).
//!
//! Features: read-write needs INCOMPAT to be at most `filetype` (and `needs_recovery`),
//! RO_COMPAT at most `sparse_super` and `large_file`, and any journal internal, without
//! checksums or fast commits. Other INCOMPAT bits we can read
//! (`INCOMPAT_READABLE`) and other RO_COMPAT bits make it read-only; unknown INCOMPAT
//! bits refuse the mount.
//!
//! Locks, in order (see sync/mod.rs): the VFS inode lock; page locks of the file;
//! `E2Node::io` (one file's block map: held across mapping and doing data I/O, and
//! while blocks are freed); `Ext2Fs::st` (allocation, superblock and group
//! descriptors); buffer-cache page locks (short, inside `Bdev::modify`). Node `raw`
//! spinlocks are held only to copy fields in or out.
use crate::block::{BlockDevice, DiskKind};
use crate::sync::{Mutex, MutexGuard, SpinLockNoIrq};
use crate::syscall::errno::*;
use crate::vfs::bdev::{self, Bdev};
use crate::vfs::file::{DirFile, RegularFile};
use crate::vfs::inode::{InodeMeta, InodeOps};
use crate::vfs::mount::{self, FileSystem, FileSystemType, SuperBlock, MS_RDONLY};
use crate::vfs::pagecache::{AddressSpace, AddressSpaceOps, PAGE};
use crate::vfs::{self, FileOps, Inode, InodeRef, Result, StatFs, Timespec};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

mod crc32c;
mod extents;
mod inline;
mod journal;
pub use journal::COMMITS as JOURNAL_COMMITS;

pub use crc32c::crc32c;

pub const ROOT_INO: u32 = 2;
pub const EXT2_MAGIC: u16 = 0xEF53;
pub const S_IFMT: u16 = 0xF000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;

const COMPAT_HAS_JOURNAL: u32 = 0x4;
const COMPAT_SPARSE_SUPER2: u32 = 0x200;
const INCOMPAT_FILETYPE: u32 = 0x2;
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_MMP: u32 = 0x100;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const INCOMPAT_EA_INODE: u32 = 0x400;
const INCOMPAT_CSUM_SEED: u32 = 0x2000;
const INCOMPAT_LARGEDIR: u32 = 0x4000;
const INCOMPAT_INLINE_DATA: u32 = 0x8000;
const INCOMPAT_ENCRYPT: u32 = 0x10000;
const INCOMPAT_CASEFOLD: u32 = 0x20000;
/// INCOMPAT features we can read (anything but `filetype` makes it read-only).
const INCOMPAT_READABLE: u32 = INCOMPAT_FILETYPE | INCOMPAT_RECOVER | INCOMPAT_META_BG | INCOMPAT_EXTENTS
    | INCOMPAT_64BIT | INCOMPAT_MMP | INCOMPAT_FLEX_BG | INCOMPAT_EA_INODE | INCOMPAT_CSUM_SEED
    | INCOMPAT_LARGEDIR | INCOMPAT_INLINE_DATA | INCOMPAT_ENCRYPT | INCOMPAT_CASEFOLD;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_LARGE_FILE: u32 = 0x2;
const RO_COMPAT_HUGE_FILE: u32 = 0x8;
const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
const RO_COMPAT_SUPPORTED: u32 = RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE;
const INDEX_FL: u32 = 0x1000;
const ENCRYPT_FL: u32 = 0x800;
const HUGE_FILE_FL: u32 = 0x40000;
const EXTENTS_FL: u32 = 0x80000;
const INLINE_DATA_FL: u32 = 0x1000_0000;
const STATE_VALID: u16 = 1;

fn rd16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn rd32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn wr16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()) }
fn wr32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()) }

/// Directory-entry file types.
fn ftype_of(mode: u32) -> u8 {
    match mode & vfs::S_IFMT {
        vfs::S_IFREG => 1, vfs::S_IFDIR => 2, vfs::S_IFCHR => 3, vfs::S_IFBLK => 4,
        vfs::S_IFIFO => 5, vfs::S_IFSOCK => 6, vfs::S_IFLNK => 7, _ => 0,
    }
}

/// An on-disk inode (raw bytes) with accessors for the fields we use.
#[derive(Clone)]
pub struct RawInode(Vec<u8>);

impl RawInode {
    pub fn mode(&self) -> u16 { rd16(&self.0, 0) }
    pub fn is_dir(&self) -> bool { self.mode() & S_IFMT == S_IFDIR }
    fn is_reg(&self) -> bool { self.mode() & S_IFMT == S_IFREG }
    /// i_size, with i_size_high for files and directories (ext4's `largedir`; zero in
    /// every ext2 directory: it was the never-used i_dir_acl).
    pub fn size(&self) -> u64 {
        let lo = rd32(&self.0, 4) as u64;
        if self.is_reg() || self.is_dir() { lo | (rd32(&self.0, 108) as u64) << 32 } else { lo }
    }
    fn set_size(&mut self, s: u64) {
        wr32(&mut self.0, 4, s as u32);
        if self.is_reg() || self.is_dir() { wr32(&mut self.0, 108, (s >> 32) as u32); }
    }
    /// 512-byte sectors in use. With `huge_file`: 48 bits, in filesystem blocks if the
    /// inode says so.
    fn blocks512(&self, huge_file: bool, bs: usize) -> u64 {
        if !huge_file { return self.sectors() as u64; }
        let n = self.sectors() as u64 | (rd16(&self.0, 116) as u64) << 32;
        if self.flags() & HUGE_FILE_FL != 0 { n * (bs / 512) as u64 } else { n }
    }
    /// Whether an extra (ext4 large-inode) field at byte `off` is present.
    fn has_extra(&self, off: usize) -> bool {
        self.0.len() > 128 && 128 + rd16(&self.0, 128) as usize >= off + 4
    }
    /// A timestamp: seconds at `off`, and nanoseconds + epoch bits at `extra` if present.
    fn time(&self, off: usize, extra: usize) -> Timespec {
        let sec = rd32(&self.0, off) as i32 as i64;
        if !self.has_extra(extra) { return Timespec { sec, nsec: 0 }; }
        let x = rd32(&self.0, extra);
        Timespec { sec: sec + (((x & 3) as i64) << 32), nsec: (x >> 2).min(999_999_999) }
    }
    fn set_time(&mut self, off: usize, extra: usize, t: Timespec) {
        wr32(&mut self.0, off, t.sec as u32);
        if self.has_extra(extra) {
            let epoch = ((t.sec - t.sec as i32 as i64) >> 32) as u32 & 3;
            wr32(&mut self.0, extra, t.nsec << 2 | epoch);
        }
    }
    fn uses_extents(&self) -> bool { self.flags() & EXTENTS_FL != 0 }
    fn inline_data(&self) -> bool { self.flags() & INLINE_DATA_FL != 0 }
    pub fn links(&self) -> u16 { rd16(&self.0, 26) }
    pub fn mtime(&self) -> u32 { rd32(&self.0, 16) }
    /// i_blocks: 512-byte sectors allocated (data and indirect blocks).
    fn sectors(&self) -> u32 { rd32(&self.0, 28) }
    fn add_sectors(&mut self, d: i64) { let v = (self.sectors() as i64 + d).max(0) as u32; wr32(&mut self.0, 28, v) }
    fn flags(&self) -> u32 { rd32(&self.0, 32) }
    fn ptr(&self, i: usize) -> u32 { rd32(&self.0, 40 + 4 * i) }
    fn set_ptr(&mut self, i: usize, v: u32) { wr32(&mut self.0, 40 + 4 * i, v) }
    fn file_acl(&self) -> u32 { rd32(&self.0, 104) }
    fn uid(&self) -> u32 { rd16(&self.0, 2) as u32 | (rd16(&self.0, 120) as u32) << 16 }
    fn gid(&self) -> u32 { rd16(&self.0, 24) as u32 | (rd16(&self.0, 122) as u32) << 16 }

    fn new(size: usize, mode: u32, links: u16) -> RawInode {
        let mut r = RawInode(vec![0u8; size]);
        wr16(&mut r.0, 0, mode as u16);
        let now = crate::time::unix_seconds() as u32;
        for o in [8, 12, 16] { wr32(&mut r.0, o, now); }
        wr16(&mut r.0, 26, links);
        if size > 128 { wr16(&mut r.0, 128, 0); } // i_extra_isize: no extra fields
        r
    }

    /// Device number of a device node (Linux's old or new encoding in i_block).
    fn rdev(&self) -> u64 {
        let (a, b) = (self.ptr(0), self.ptr(1));
        if a != 0 { vfs::makedev((a >> 8) & 0xff, a & 0xff) }
        else { vfs::makedev((b & 0xfff00) >> 8, (b & 0xff) | ((b >> 12) & 0xfff00)) }
    }
    fn set_rdev(&mut self, dev: u64) {
        let (ma, mi) = (vfs::major(dev), vfs::minor(dev));
        if ma < 256 && mi < 256 { self.set_ptr(0, ma << 8 | mi); self.set_ptr(1, 0); }
        else { self.set_ptr(0, 0); self.set_ptr(1, (mi & 0xff) | (ma << 8) | ((mi & !0xff) << 12)); }
    }
    /// A symlink whose target is in i_block itself.
    fn fast_symlink(&self, bs: usize) -> bool {
        let acl = if self.file_acl() != 0 { (bs / 512) as u32 } else { 0 };
        self.sectors() == acl
    }
}

struct Geometry {
    bs: usize,
    groups: u32,
    ipg: u32,
    bpg: u32,
    first_data: u32,
    blocks_count: u64,
    inodes_count: u32,
    inode_size: usize,
    filetype: bool,
    /// Where each block of the group descriptor table lives (consecutive after the
    /// superblock, or spread over the groups with `meta_bg`).
    gdt_locs: Vec<u64>,
    /// Group descriptor size: 32, or `s_desc_size` (64) with `64bit`.
    desc_size: usize,
    huge_file: bool,
}

struct State {
    /// The superblock (1024 bytes) and the group descriptor table, written to the
    /// buffer cache by `flush_meta`.
    sb: Vec<u8>,
    gdt: Vec<u8>,
    /// Group descriptor size (as in `Geometry`).
    ds: usize,
    meta_dirty: bool,
    /// Group the last directory went to (spreading directories out).
    last_dir_group: u32,
}

/// Filesystem blocks replayed from the journal (read-only mounts only): these shadow
/// the disk's blocks for every read, metadata and file data.
type Overlay = BTreeMap<u64, Box<[u8]>>;

/// One mounted ext2/3/4 filesystem.
pub struct Ext2Fs {
    bdev: Arc<Bdev>,
    g: Geometry,
    st: Mutex<State>,
    ro: AtomicBool,
    /// Can't be mounted read-write (ext3/ext4 features, a journal).
    ro_only: Option<&'static str>,
    overlay: Overlay,
    /// The journal, on a read-write ext3 mount (`journal.rs`).
    jnl: spin::Once<journal::Journal>,
    /// The thread that commits the journal every few seconds.
    committer: SpinLockNoIrq<Option<crate::kthread::Kthread>>,
    /// Started (or not wanted): mounts before the scheduler runs start it later.
    committer_on: AtomicBool,
    me: spin::Once<Weak<Ext2Fs>>,
}

/// Per-inode ext2 state, shared by the inode's operations and its page cache.
pub struct E2Node {
    fs: Arc<Ext2Fs>,
    ino: u32,
    raw: SpinLockNoIrq<RawInode>,
    io: Mutex<()>,
    /// The extent last found by a lookup (extents.rs): sequential reads don't walk the
    /// tree for every block.
    ext_cache: SpinLockNoIrq<Option<extents::Cached>>,
    /// The file's page cache (regular files): a journal commit writes its data first.
    mapping: SpinLockNoIrq<Weak<AddressSpace>>,
}

/// A filesystem block (or part of one) read for metadata: from the buffer cache or
/// from the journal overlay.
pub enum Blk<'a> { Cache(bdev::Buf), Journal(&'a [u8]) }

impl Blk<'_> {
    pub fn data(&self) -> &[u8] { match self { Blk::Cache(b) => b.data(), Blk::Journal(s) => s } }
}

/// A file block's mapping: `len` file blocks from the one asked for are at `phys`,
/// `phys + 1`, ... (`phys` 0: a hole, or unwritten, of `len` blocks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Map { pub phys: u64, pub len: u64 }

impl E2Node {
    fn new(fs: Arc<Ext2Fs>, ino: u32, raw: RawInode) -> E2Node {
        E2Node { fs, ino, raw: SpinLockNoIrq::new(raw), io: Mutex::new(()), ext_cache: SpinLockNoIrq::new(None), mapping: SpinLockNoIrq::new(Weak::new()) }
    }
    fn raw(&self) -> RawInode { self.raw.lock().clone() }
}

// ---------------- superblock, groups, allocation ----------------

impl Ext2Fs {
    fn bs(&self) -> usize { self.g.bs }
    fn block_pos(&self, b: u64) -> u64 { b * self.g.bs as u64 }

    fn read_block(&self, b: u64) -> Result<Blk<'_>> {
        if b == 0 || b >= self.g.blocks_count { return Err(EIO); }
        if let Some(d) = self.overlay.get(&b) { return Ok(Blk::Journal(d)); }
        Ok(Blk::Cache(self.bdev.read(self.block_pos(b), self.g.bs)?))
    }
    /// `len` bytes at byte `pos` of the filesystem, within one block.
    fn read_bytes(&self, pos: u64, len: usize) -> Result<Blk<'_>> {
        let bs = self.g.bs as u64;
        if let Some(d) = self.overlay.get(&(pos / bs)) {
            let o = (pos % bs) as usize;
            return Ok(Blk::Journal(&d[o..o + len]));
        }
        Ok(Blk::Cache(self.bdev.read(pos, len)?))
    }
    fn modify_block<R>(&self, b: u64, f: impl FnOnce(&mut [u8]) -> R) -> Result<R> {
        if b == 0 || b >= self.g.blocks_count { return Err(EIO); }
        self.mwrite(self.block_pos(b), self.g.bs, f)
    }

    /// Change `len` bytes of metadata at byte `pos` (within one block): in the buffer
    /// cache, dirty; or, journalled, held in the running transaction until it commits.
    fn mwrite<R>(&self, pos: u64, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Result<R> {
        self.ro_check()?;
        let Some(j) = self.jnl.get() else { return self.bdev.modify(pos, len, f) };
        let (r, part) = self.bdev.modify_held(pos, len, f)?;
        let b = pos / self.g.bs as u64;
        j.dirty(b, self.bdev.read(self.block_pos(b), self.g.bs)?);
        drop(part);
        Ok(r)
    }

    /// Block `b` becomes metadata: zeros, whatever the cache held.
    fn mzero(&self, b: u64) -> Result<()> {
        let Some(j) = self.jnl.get() else { return self.bdev.zero(self.block_pos(b), self.g.bs) };
        j.dirty(b, self.bdev.zero_held(self.block_pos(b), self.g.bs)?);
        Ok(())
    }

    /// Open a journal handle: the metadata changes until it is dropped commit together
    /// (a no-op without a journal). Taken before any other ext2 lock or page lock.
    fn handle(&self) -> journal::Handle<'_> {
        let Some(j) = self.jnl.get() else { return journal::Handle::none() };
        if !self.committer_on.load(Ordering::Relaxed) && crate::process::sched_running() {
            if let Some(me) = self.me.get().and_then(|w| w.upgrade()) { me.start_committer(); }
        }
        j.begin(self)
    }
    fn ro_check(&self) -> Result<()> { if self.ro.load(Ordering::Relaxed) { Err(EROFS) } else { Ok(()) } }

    fn gd(st: &State, g: u32, off: usize) -> u32 { rd32(&st.gdt, g as usize * st.ds + off) }
    fn gd16(st: &State, g: u32, off: usize) -> u16 { rd16(&st.gdt, g as usize * st.ds + off) }
    /// A 64-bit group descriptor field: low half at `off`, high half at `off + 0x20`
    /// (64-byte descriptors only).
    fn gd64(st: &State, g: u32, off: usize) -> u64 {
        let hi = if st.ds >= 64 { Self::gd(st, g, off + 0x20) as u64 } else { 0 };
        Self::gd(st, g, off) as u64 | hi << 32
    }
    /// A 32-bit counter split into 16-bit halves (free blocks/inodes).
    fn gd_count(st: &State, g: u32, off: usize) -> u64 {
        let hi = if st.ds >= 64 { Self::gd16(st, g, off + 0x20) as u64 } else { 0 };
        Self::gd16(st, g, off) as u64 | hi << 16
    }
    fn add_gd16(st: &mut State, g: u32, off: usize, d: i32) {
        let v = (Self::gd16(st, g, off) as i32 + d) as u16;
        let ds = st.ds;
        wr16(&mut st.gdt, g as usize * ds + off, v);
        st.meta_dirty = true;
    }
    fn add_sb32(st: &mut State, off: usize, d: i64) {
        let v = (rd32(&st.sb, off) as i64 + d) as u32;
        wr32(&mut st.sb, off, v);
        st.meta_dirty = true;
    }

    /// Write the superblock and group descriptors into the buffer cache.
    fn flush_meta(&self, st: &mut State) -> Result<()> { self.flush_meta_to(st, false) }

    /// `flush_meta`; `direct`: past the journal (it is empty: mount and umount).
    fn flush_meta_to(&self, st: &mut State, direct: bool) -> Result<()> {
        if !st.meta_dirty || self.ro.load(Ordering::Relaxed) { return Ok(()); }
        wr32(&mut st.sb, 48, crate::time::unix_seconds() as u32); // s_wtime
        let sb = st.sb.clone();
        let put = |pos: u64, data: &[u8]| -> Result<()> {
            if direct { self.bdev.modify(pos, data.len(), |b| b.copy_from_slice(data)) }
            else { self.mwrite(pos, data.len(), |b| b.copy_from_slice(data)) }
        };
        put(1024, &sb)?;
        for (i, chunk) in st.gdt.clone().chunks(self.g.bs).enumerate() {
            put(self.block_pos(self.g.gdt_locs[i]), chunk)?;
        }
        st.meta_dirty = false;
        Ok(())
    }

    /// Find and set a clear bit in a group's bitmap, starting at `start`. Skips full
    /// bytes, so a mostly-full bitmap is scanned 8 bits at a time.
    fn take_bit(&self, bitmap: u64, start: u32, limit: u32) -> Result<Option<u32>> {
        let buf = self.read_block(bitmap)?;
        let bm = buf.data();
        let find = |from: u32, to: u32| -> Option<u32> {
            let mut i = from;
            while i < to {
                if i % 8 == 0 && bm[(i / 8) as usize] == 0xff { i += 8; continue; }
                if bm[(i / 8) as usize] & (1 << (i % 8)) == 0 { return Some(i); }
                i += 1;
            }
            None
        };
        let Some(bit) = find(start.min(limit), limit).or_else(|| find(0, start.min(limit))) else { return Ok(None) };
        drop(buf);
        self.modify_block(bitmap, |b| b[(bit / 8) as usize] |= 1 << (bit % 8))?;
        Ok(Some(bit))
    }

    fn clear_bit(&self, bitmap: u64, bit: u32) -> Result<bool> {
        self.modify_block(bitmap, |b| {
            let was = b[(bit / 8) as usize] & (1 << (bit % 8)) != 0;
            b[(bit / 8) as usize] &= !(1 << (bit % 8));
            was
        })
    }

    /// Allocate a block, as close after `goal` as possible. `meta`: it will hold
    /// metadata (initialised to zeros in the buffer cache). Read-write filesystems are
    /// plain ext2: block numbers fit in 32 bits.
    fn alloc_block(&self, st: &mut State, goal: u64, meta: bool) -> Result<u64> {
        self.ro_check()?;
        let g = &self.g;
        let blocks = g.blocks_count as u32;
        let goal = if goal < g.first_data as u64 || goal >= g.blocks_count { g.first_data } else { goal as u32 };
        let g0 = (goal - g.first_data) / g.bpg;
        for k in 0..g.groups {
            let grp = (g0 + k) % g.groups;
            if Self::gd16(st, grp, 12) == 0 { continue; }
            let limit = g.bpg.min(blocks - g.first_data - grp * g.bpg);
            let start = if k == 0 { (goal - g.first_data) % g.bpg } else { 0 };
            let Some(bit) = self.take_bit(Self::gd(st, grp, 0) as u64, start, limit)? else { continue };
            Self::add_gd16(st, grp, 12, -1);
            Self::add_sb32(st, 12, -1);
            let b = (g.first_data + grp * g.bpg + bit) as u64;
            if meta { self.mzero(b)?; }
            return Ok(b);
        }
        Err(ENOSPC)
    }

    fn free_block(&self, st: &mut State, b: u64) -> Result<()> {
        let g = &self.g;
        if b < g.first_data as u64 || b >= g.blocks_count { return Err(EIO); }
        let b = b as u32;
        let (grp, bit) = ((b - g.first_data) / g.bpg, (b - g.first_data) % g.bpg);
        // Pending writes of whatever the block held as metadata must not land later (nor
        // the journal's copies of it, on a replay).
        self.bdev.discard(self.block_pos(b as u64), g.bs);
        if let Some(j) = self.jnl.get() { j.forget(b as u64); }
        if self.clear_bit(Self::gd(st, grp, 0) as u64, bit)? {
            Self::add_gd16(st, grp, 12, 1);
            Self::add_sb32(st, 12, 1);
        }
        Ok(())
    }

    /// Allocate an inode: directories go to a group with free inodes and plenty of free
    /// blocks (spread out), other files near their directory.
    fn alloc_inode(&self, st: &mut State, dir_ino: u32, is_dir: bool) -> Result<u32> {
        self.ro_check()?;
        let g = &self.g;
        let parent_group = (dir_ino.max(1) - 1) / g.ipg;
        let start = if is_dir {
            let avg_free = rd32(&st.sb, 12) / g.groups;
            let mut pick = None;
            for k in 1..=g.groups {
                let grp = (st.last_dir_group + k) % g.groups;
                if Self::gd16(st, grp, 14) > 0 && Self::gd16(st, grp, 12) as u32 >= avg_free { pick = Some(grp); break; }
            }
            pick.unwrap_or(parent_group)
        } else { parent_group };
        for k in 0..g.groups {
            let grp = (start + k) % g.groups;
            if Self::gd16(st, grp, 14) == 0 { continue; }
            let Some(bit) = self.take_bit(Self::gd(st, grp, 4) as u64, 0, g.ipg)? else { continue };
            let ino = grp * g.ipg + bit + 1;
            if ino < self.first_ino(st) { continue; } // reserved (shouldn't be clear)
            Self::add_gd16(st, grp, 14, -1);
            Self::add_sb32(st, 16, -1);
            if is_dir { Self::add_gd16(st, grp, 16, 1); st.last_dir_group = grp; }
            return Ok(ino);
        }
        Err(ENOSPC)
    }

    fn first_ino(&self, st: &State) -> u32 { if rd32(&st.sb, 76) >= 1 { rd32(&st.sb, 84) } else { 11 } }

    fn free_inode(&self, st: &mut State, ino: u32, is_dir: bool) -> Result<()> {
        let grp = (ino - 1) / self.g.ipg;
        if self.clear_bit(Self::gd(st, grp, 4) as u64, (ino - 1) % self.g.ipg)? {
            Self::add_gd16(st, grp, 14, 1);
            Self::add_sb32(st, 16, 1);
            if is_dir { Self::add_gd16(st, grp, 16, -1); }
        }
        Ok(())
    }

    // ---------------- inodes ----------------

    fn inode_pos(&self, ino: u32) -> Result<u64> {
        if ino == 0 || ino > self.g.inodes_count { return Err(EIO); }
        let grp = (ino - 1) / self.g.ipg;
        let idx = ((ino - 1) % self.g.ipg) as u64;
        let table = { let st = self.st.lock(); Self::gd64(&st, grp, 8) };
        if table == 0 || table >= self.g.blocks_count { return Err(EIO); }
        Ok(self.block_pos(table) + idx * self.g.inode_size as u64)
    }

    pub fn load_inode(&self, ino: u32) -> Result<RawInode> {
        let pos = self.inode_pos(ino)?;
        let b = self.read_bytes(pos, self.g.inode_size)?;
        Ok(RawInode(b.data().to_vec()))
    }

    fn store_inode(&self, ino: u32, raw: &RawInode) -> Result<()> {
        self.ro_check()?;
        let pos = self.inode_pos(ino)?;
        // Unchanged (an fsync or sync of a clean inode): no write, and with a journal
        // no transaction (and so no commit and its cache flushes) for nothing.
        if self.read_bytes(pos, self.g.inode_size)?.data() == &raw.0[..] { return Ok(()); }
        self.mwrite(pos, self.g.inode_size, |b| b.copy_from_slice(&raw.0))
    }

    // ---------------- block maps ----------------

    /// Where a file block index lives in the tree: (top slot, depth, index below).
    fn path(&self, idx: u64) -> Result<(usize, u32, u64)> {
        let per = (self.g.bs / 4) as u64;
        if idx < 12 { return Ok((idx as usize, 0, 0)); }
        let i = idx - 12;
        if i < per { return Ok((12, 1, i)); }
        let i = i - per;
        if i < per * per { return Ok((13, 2, i)); }
        let i = i - per * per;
        if i < per * per * per { return Ok((14, 3, i)); }
        Err(EFBIG)
    }

    /// Where file block `idx` and the blocks after it are (extent trees or block maps).
    /// Not for inline-data inodes (they have no blocks).
    fn map(&self, node: &E2Node, idx: u64) -> Result<Map> {
        let (extents, inline) = { let r = node.raw.lock(); (r.uses_extents(), r.inline_data()) };
        if inline { return Err(EIO); }
        if extents { return extents::lookup(self, node, idx); }
        Ok(Map { phys: self.bmap(node, idx, None)?.0, len: 1 })
    }

    /// Physical block of file block `idx` (0: a hole). With `alloc`, fills the hole
    /// (allocating indirect blocks as needed) near `goal` and returns (block, new).
    /// Extent-mapped files are read-only: they can only be looked up.
    fn bmap(&self, node: &E2Node, idx: u64, alloc: Option<(&mut State, u64)>) -> Result<(u64, bool)> {
        if node.raw.lock().uses_extents() {
            if alloc.is_some() { return Err(EROFS); }
            return Ok((extents::lookup(self, node, idx)?.phys, false));
        }
        let (slot, depth, mut rel) = self.path(idx)?;
        let per = (self.g.bs / 4) as u64;
        let spb = (self.g.bs / 512) as i64;
        let mut blk = node.raw.lock().ptr(slot) as u64;
        let mut alloc = alloc;
        let mut fresh = false;
        if blk == 0 {
            let Some((st, goal)) = alloc.as_mut() else { return Ok((0, false)) };
            blk = self.alloc_block(st, *goal, depth > 0)?;
            { let mut r = node.raw.lock(); r.set_ptr(slot, blk as u32); r.add_sectors(spb); }
            fresh = depth == 0;
        }
        for level in (0..depth).rev() {
            let span = per.pow(level);
            let i = (rel / span) as usize;
            rel %= span;
            let next = rd32(self.read_block(blk)?.data(), i * 4) as u64;
            if next != 0 { blk = next; continue; }
            let Some((st, goal)) = alloc.as_mut() else { return Ok((0, false)) };
            let nb = self.alloc_block(st, *goal, level > 0)?;
            self.modify_block(blk, |t| wr32(t, i * 4, nb as u32))?;
            node.raw.lock().add_sectors(spb);
            blk = nb;
            fresh = level == 0;
        }
        Ok((blk, fresh))
    }

    /// Free the blocks of the subtree rooted at `blk` (depth levels of indirection)
    /// that map file blocks >= `first` (relative to the subtree's first block).
    /// Returns (sectors freed, subtree now empty).
    fn free_from(&self, st: &mut State, blk: u64, depth: u32, first: u64) -> Result<(i64, bool)> {
        let spb = (self.g.bs / 512) as i64;
        if depth == 0 {
            if first == 0 { self.free_block(st, blk)?; return Ok((spb, true)); }
            return Ok((0, false));
        }
        let per = (self.g.bs / 4) as u64;
        let span = per.pow(depth - 1);
        let table: Vec<u64> = { let b = self.read_block(blk)?; (0..per as usize).map(|i| rd32(b.data(), i * 4) as u64).collect() };
        let mut freed = 0;
        let mut all_empty = true;
        for (i, &e) in table.iter().enumerate() {
            let base = i as u64 * span;
            if e == 0 { continue; }
            if base + span <= first { all_empty = false; continue; }
            let (f, empty) = self.free_from(st, e, depth - 1, first.saturating_sub(base))?;
            freed += f;
            if empty { self.modify_block(blk, |t| wr32(t, i * 4, 0))?; } else { all_empty = false; }
        }
        if all_empty {
            self.free_block(st, blk)?;
            freed += spb;
        }
        Ok((freed, all_empty))
    }

    /// Free every block of the file from block index `first` on.
    fn truncate_blocks(&self, node: &E2Node, first: u64) -> Result<()> {
        let mut st = self.st.lock();
        let per = (self.g.bs / 4) as u64;
        let starts = [0u64, 12, 12 + per, 12 + per + per * per, 12 + per + per * per + per * per * per];
        let mut freed = 0i64;
        for slot in 0..15 {
            let (depth, base) = if slot < 12 { (0, slot as u64) } else { (slot as u32 - 11, starts[slot - 11]) };
            let span_end = if slot < 12 { base + 1 } else { starts[slot - 10] };
            if span_end <= first { continue; }
            let b = node.raw.lock().ptr(slot) as u64;
            if b == 0 { continue; }
            let (f, empty) = self.free_from(&mut st, b, depth, first.saturating_sub(base))?;
            freed += f;
            if empty { node.raw.lock().set_ptr(slot, 0); }
        }
        node.raw.lock().add_sectors(-freed);
        self.flush_meta(&mut st)
    }

    // ---------------- directories ----------------

    /// The physical blocks of a directory.
    fn dir_blocks(&self, node: &E2Node) -> Result<Vec<u64>> {
        let n = node.raw().size().div_ceil(self.g.bs as u64);
        let mut v = Vec::with_capacity(n as usize);
        while (v.len() as u64) < n {
            let m = self.map(node, v.len() as u64)?;
            for k in 0..m.len.min(n - v.len() as u64) { v.push(if m.phys == 0 { 0 } else { m.phys + k }); }
        }
        Ok(v)
    }

    fn entry_name_len(&self, blk: &[u8], pos: usize) -> usize {
        if self.g.filetype { blk[pos + 6] as usize } else { rd16(blk, pos + 6) as usize }
    }

    /// Every entry: (name, inode, type, byte position in the directory, record length).
    fn for_entries(&self, node: &E2Node, from: u64, mut f: impl FnMut(&str, u32, u8, u64, usize) -> bool) -> Result<()> {
        let raw = node.raw();
        if raw.inline_data() { return inline::for_entries(self, node.ino, &raw, from, f); }
        let bs = self.g.bs;
        for (bi, b) in self.dir_blocks(node)?.into_iter().enumerate() {
            if ((bi + 1) * bs) as u64 <= from || b == 0 { continue; }
            let buf = self.read_block(b)?;
            if !self.walk_entries(buf.data(), (bi * bs) as u64, from, &mut f) { return Ok(()); }
        }
        Ok(())
    }

    /// The entries of one directory block (or inline region) that starts at directory
    /// position `base`. Returns false if `f` asked to stop.
    fn walk_entries(&self, blk: &[u8], base: u64, from: u64, f: &mut impl FnMut(&str, u32, u8, u64, usize) -> bool) -> bool {
        let len = blk.len();
        let mut pos = 0;
        while pos + 8 <= len {
            let ino = rd32(blk, pos);
            let rec = rd16(blk, pos + 4) as usize;
            if rec < 8 || pos + rec > len { break; } // corrupt: stop here
            let nlen = self.entry_name_len(blk, pos);
            let at = base + pos as u64;
            if ino != 0 && at >= from && pos + 8 + nlen <= len {
                let name = core::str::from_utf8(&blk[pos + 8..pos + 8 + nlen]).unwrap_or("?");
                let t = if self.g.filetype { blk[pos + 7] } else { 0 };
                if !f(name, ino, t, at, rec) { return false; }
            }
            pos += rec;
        }
        true
    }

    fn find_entry(&self, dir: &E2Node, name: &str) -> Result<Option<(u32, u8)>> {
        let mut found = None;
        self.for_entries(dir, 0, |n, ino, t, _, _| { if n == name { found = Some((ino, t)); false } else { true } })?;
        Ok(found)
    }

    fn write_entry(&self, blk: &mut [u8], pos: usize, rec: usize, ino: u32, name: &str, ftype: u8) {
        wr32(blk, pos, ino);
        wr16(blk, pos + 4, rec as u16);
        if self.g.filetype { blk[pos + 6] = name.len() as u8; blk[pos + 7] = ftype; }
        else { wr16(blk, pos + 6, name.len() as u16); }
        blk[pos + 8..pos + 8 + name.len()].copy_from_slice(name.as_bytes());
    }

    fn drop_index(&self, dir: &E2Node) {
        let mut r = dir.raw.lock();
        let fl = r.flags();
        if fl & INDEX_FL != 0 { wr32(&mut r.0, 32, fl & !INDEX_FL); }
    }

    fn add_entry(&self, dir: &E2Node, name: &str, ino: u32, ftype: u8) -> Result<()> {
        if name.is_empty() { return Err(ENOENT); }
        if name.len() > 255 { return Err(ENAMETOOLONG); }
        self.ro_check()?;
        let bs = self.g.bs;
        let need = (8 + name.len() + 3) & !3;
        self.drop_index(dir);
        let blocks = self.dir_blocks(dir)?;
        for &b in &blocks {
            if b == 0 { continue; }
            let slot = {
                let buf = self.read_block(b)?;
                let blk = buf.data();
                let mut pos = 0;
                let mut slot = None;
                while pos + 8 <= bs {
                    let e_ino = rd32(blk, pos);
                    let rec = rd16(blk, pos + 4) as usize;
                    if rec < 8 || pos + rec > bs { break; }
                    let used = if e_ino == 0 { 0 } else { (8 + self.entry_name_len(blk, pos) + 3) & !3 };
                    if rec >= used + need { slot = Some((pos, rec, used)); break; }
                    pos += rec;
                }
                slot
            };
            if let Some((pos, rec, used)) = slot {
                self.modify_block(b, |blk| {
                    if used == 0 { self.write_entry(blk, pos, rec, ino, name, ftype); }
                    else { wr16(blk, pos + 4, used as u16); self.write_entry(blk, pos + used, rec - used, ino, name, ftype); }
                })?;
                return Ok(());
            }
        }
        // No room: a new block at the end.
        let n = blocks.len() as u64;
        let goal = blocks.last().copied().unwrap_or(0) + 1;
        let b = {
            let mut st = self.st.lock();
            let (b, _) = self.bmap(dir, n, Some((&mut st, goal)))?;
            self.flush_meta(&mut st)?;
            b
        };
        // Data-path allocation doesn't initialise: a directory block is metadata.
        self.mzero(b)?;
        self.modify_block(b, |blk| self.write_entry(blk, 0, bs, ino, name, ftype))?;
        dir.raw.lock().set_size((n + 1) * bs as u64);
        Ok(())
    }

    /// Remove `name`, returning its inode number.
    fn remove_entry(&self, dir: &E2Node, name: &str) -> Result<u32> {
        self.ro_check()?;
        let bs = self.g.bs;
        self.drop_index(dir);
        for b in self.dir_blocks(dir)? {
            if b == 0 { continue; }
            let hit = {
                let buf = self.read_block(b)?;
                let blk = buf.data();
                let (mut pos, mut prev) = (0usize, None::<usize>);
                let mut hit = None;
                while pos + 8 <= bs {
                    let e_ino = rd32(blk, pos);
                    let rec = rd16(blk, pos + 4) as usize;
                    if rec < 8 || pos + rec > bs { break; }
                    let nlen = self.entry_name_len(blk, pos);
                    if e_ino != 0 && pos + 8 + nlen <= bs && &blk[pos + 8..pos + 8 + nlen] == name.as_bytes() {
                        hit = Some((pos, prev, rec, e_ino));
                        break;
                    }
                    prev = Some(pos);
                    pos += rec;
                }
                hit
            };
            if let Some((pos, prev, rec, e_ino)) = hit {
                self.modify_block(b, |blk| match prev {
                    // Merge into the previous record: the positions of the others stay.
                    Some(p) => { let pr = rd16(blk, p + 4) as usize; wr16(blk, p + 4, (pr + rec) as u16); }
                    None => wr32(blk, pos, 0),
                })?;
                return Ok(e_ino);
            }
        }
        Err(ENOENT)
    }

    /// Point the existing entry `name` at another inode (rename over a file).
    fn retarget_entry(&self, dir: &E2Node, name: &str, ino: u32, ftype: u8) -> Result<()> {
        let bs = self.g.bs;
        self.drop_index(dir);
        let mut at = None;
        self.for_entries(dir, 0, |n, _, _, pos, _| { if n == name { at = Some(pos); false } else { true } })?;
        let pos = at.ok_or(ENOENT)?;
        let b = self.bmap(dir, pos / bs as u64, None)?.0;
        let off = (pos % bs as u64) as usize;
        let filetype = self.g.filetype;
        self.modify_block(b, |blk| { wr32(blk, off, ino); if filetype { blk[off + 7] = ftype; } })
    }

    fn dir_is_empty(&self, dir: &E2Node) -> Result<bool> {
        let mut empty = true;
        self.for_entries(dir, 0, |n, _, _, _, _| { if n != "." && n != ".." { empty = false; false } else { true } })?;
        Ok(empty)
    }

    fn set_dotdot(&self, dir: &E2Node, parent: u32) -> Result<()> {
        let mut at = None;
        self.for_entries(dir, 0, |n, _, _, pos, _| { if n == ".." { at = Some(pos); false } else { true } })?;
        let pos = at.ok_or(EIO)?;
        let b = self.bmap(dir, pos / self.g.bs as u64, None)?.0;
        let off = (pos % self.g.bs as u64) as usize;
        self.modify_block(b, |blk| wr32(blk, off, parent))
    }
}

// ---------------- the VFS side ----------------

fn node_of(i: &Inode) -> &Arc<E2Node> {
    &i.ops.as_any().downcast_ref::<E2Ops>().expect("not an ext2 inode").node
}

struct E2Ops { node: Arc<E2Node> }

/// Page cache of a regular file.
struct E2Aops { node: Arc<E2Node> }

impl E2Aops {
    /// Write back dirty sectors, with the file's I/O lock held (`writepages`).
    fn write_with(&self, _io: MutexGuard<'_, ()>, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        let node = &self.node;
        let fs = &node.fs;
        if fs.ro.load(Ordering::Relaxed) { return Err(EROFS); }
        let bs = fs.bs();
        let bpp = PAGE / bs;
        let spb = bs / 512;
        // Dirty sectors, as (disk sector, page, byte offset), merged into runs.
        let mut run: Option<(u64, Vec<u8>)> = None;
        let mut res = Ok(());
        let mut flush = |run: &mut Option<(u64, Vec<u8>)>| {
            if let Some((lba, data)) = run.take() {
                if fs.bdev.dev.write(lba, &data).is_err() { res = Err(EIO); }
            }
        };
        for (p, (buf, &mask)) in bufs.iter().zip(masks).enumerate() {
            for k in 0..bpp {
                let secs = (mask >> (k * spb)) & (((1u16 << spb) - 1) as u8);
                if secs == 0 { flush(&mut run); continue; }
                let phys = fs.bmap(node, (start + p as u64) * bpp as u64 + k as u64, None)?.0;
                if phys == 0 { flush(&mut run); continue; } // a hole (zeroed by truncate)
                for s in 0..spb {
                    if secs & (1 << s) == 0 { flush(&mut run); continue; }
                    let lba = phys as u64 * spb as u64 + s as u64;
                    let off = k * bs + s * 512;
                    let bytes = &buf[off..off + 512];
                    match &mut run {
                        Some((l, d)) if *l + (d.len() / 512) as u64 == lba && d.len() < 256 * 1024 => d.extend_from_slice(bytes),
                        _ => { flush(&mut run); run = Some((lba, bytes.to_vec())); }
                    }
                }
            }
        }
        flush(&mut run);
        res
    }
}

impl AddressSpaceOps for E2Aops {
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()> {
        let node = &self.node;
        let fs = &node.fs;
        let bs = fs.bs();
        let bpp = PAGE / bs;
        let _io = node.io.lock();
        let raw = node.raw();
        if raw.flags() & ENCRYPT_FL != 0 { return Err(ENOKEY); }
        if raw.inline_data() {
            // At most one page of data, all in the inode.
            let data = inline::data(fs, &raw)?;
            for (p, b) in bufs.iter_mut().enumerate() {
                b.fill(0);
                let off = (start as usize + p) * PAGE;
                if off < data.len() { let n = (data.len() - off).min(PAGE); b[..n].copy_from_slice(&data[off..off + n]); }
            }
            return Ok(());
        }
        // Physical block for every block of these pages, from as few lookups as the
        // mapping allows (one per extent).
        let total = bufs.len() * bpp;
        let mut map: Vec<u64> = Vec::with_capacity(total);
        while map.len() < total {
            let m = fs.map(node, start * bpp as u64 + map.len() as u64)?;
            for k in 0..m.len.min((total - map.len()) as u64) { map.push(if m.phys == 0 { 0 } else { m.phys + k }); }
        }
        // Runs of physically contiguous blocks: one disk read each. Blocks replayed from
        // the journal come from there.
        let spb = (bs / 512) as u64;
        let mut i = 0;
        let mut tmp: Vec<u8> = Vec::new();
        while i < map.len() {
            let (p, o) = (i / bpp, (i % bpp) * bs);
            if map[i] == 0 || map[i] >= fs.g.blocks_count {
                if map[i] != 0 { return Err(EIO); }
                bufs[p][o..o + bs].fill(0);
                i += 1;
                continue;
            }
            if let Some(d) = fs.overlay.get(&map[i]) {
                bufs[p][o..o + bs].copy_from_slice(d);
                i += 1;
                continue;
            }
            let mut n = 1;
            while i + n < map.len() && map[i + n] == map[i] + n as u64 && n < 256 && !fs.overlay.contains_key(&map[i + n]) { n += 1; }
            if map[i] + n as u64 > fs.g.blocks_count { return Err(EIO); }
            tmp.resize(n * bs, 0);
            fs.bdev.dev.read(map[i] * spb, &mut tmp[..n * bs]).map_err(|_| EIO)?;
            for k in 0..n {
                let (p, o) = ((i + k) / bpp, ((i + k) % bpp) * bs);
                bufs[p][o..o + bs].copy_from_slice(&tmp[k * bs..(k + 1) * bs]);
            }
            i += n;
        }
        Ok(())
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
        let bs = fs.bs() as u64;
        // Left open on success: `write_end` closes it once the data is in the page and the
        // size is set (a commit in between would find blocks past the end of the file).
        let h = fs.handle();
        let _io = node.io.lock();
        let mut st = fs.st.lock();
        let mut fresh = 0u8;
        let mut grew = false;
        let (first, last) = (pos / bs, (pos + len - 1) / bs);
        for idx in first..=last {
            if fs.bmap(node, idx, None)?.0 != 0 { continue; }
            // Goal: right after the previous block of the file, else the inode's group.
            let prev = if idx > 0 { fs.bmap(node, idx - 1, None)?.0 } else { 0 };
            let goal = if prev != 0 { prev + 1 } else { (fs.g.first_data + ((node.ino - 1) / fs.g.ipg) * fs.g.bpg) as u64 };
            let (_, new) = fs.bmap(node, idx, Some((&mut st, goal)))?;
            grew = true;
            if new {
                let off = ((idx * bs) % PAGE as u64) as usize;
                fresh |= crate::page::sectors_for(off, off + bs as usize);
            }
        }
        fs.flush_meta(&mut st)?;
        drop(st);
        let raw = node.raw();
        fs.store_inode(node.ino, &raw)?;
        // Ordered data: the new blocks' contents reach the disk before the commit.
        if let (true, Some(j)) = (grew, fs.jnl.get()) { j.add_data(node.ino, node.mapping.lock().clone()); }
        core::mem::forget(h);
        Ok(fresh)
    }

    fn write_end(&self, pos: u64, len: u64) {
        let node = &self.node;
        let fs = &node.fs;
        let Some(j) = fs.jnl.get() else { return };
        // The size the VFS is about to give the file, in the same transaction as its blocks.
        let raw = {
            let mut r = node.raw.lock();
            if pos + len > r.size() { r.set_size(pos + len); Some(r.clone()) } else { None }
        };
        if let Some(raw) = raw { let _ = fs.store_inode(node.ino, &raw); }
        j.end();
    }
}

impl Ext2Fs {
    /// The VFS inode for `ino` (from the inode cache, or read from disk).
    fn iget(self: &Arc<Self>, sb: &Arc<SuperBlock>, ino: u32) -> Result<InodeRef> {
        sb.iget(ino as u64, || {
            let raw = self.load_inode(ino)?;
            if raw.links() == 0 && ino != ROOT_INO { return Err(EIO); } // a freed inode: corrupt entry
            Ok(self.make_inode(sb, ino, raw))
        })
    }

    fn make_inode(self: &Arc<Self>, sb: &Arc<SuperBlock>, ino: u32, raw: RawInode) -> InodeRef {
        let mode = raw.mode() as u32;
        let meta = InodeMeta {
            mode, uid: raw.uid(), gid: raw.gid(), nlink: raw.links() as u32, size: raw.size(),
            blocks: raw.blocks512(self.g.huge_file, self.g.bs),
            atime: raw.time(8, 140), ctime: raw.time(12, 132), mtime: raw.time(16, 136),
            rdev: if matches!(mode & vfs::S_IFMT, vfs::S_IFCHR | vfs::S_IFBLK) { raw.rdev() } else { 0 },
        };
        let node = Arc::new(E2Node::new(self.clone(), ino, raw));
        let mapping = vfs::is_reg(mode).then(|| AddressSpace::new(sb, Box::new(E2Aops { node: node.clone() })));
        if let Some(m) = &mapping { *node.mapping.lock() = Arc::downgrade(m); }
        Inode::new(sb, ino as u64, meta, Box::new(E2Ops { node }), mapping)
    }

    /// Make a new inode on disk (not yet linked anywhere): (number, VFS inode).
    fn new_inode(self: &Arc<Self>, sb: &Arc<SuperBlock>, dir: u32, mode: u32, setup: impl FnOnce(&mut RawInode)) -> Result<InodeRef> {
        let ino = {
            let mut st = self.st.lock();
            let i = self.alloc_inode(&mut st, dir, vfs::is_dir(mode))?;
            self.flush_meta(&mut st)?;
            i
        };
        let mut raw = RawInode::new(self.g.inode_size, mode, 1);
        // Keep the generation number moving (NFS-style handles; e2fsck doesn't care).
        wr32(&mut raw.0, 100, crate::syscall::rand_u64() as u32);
        setup(&mut raw);
        self.store_inode(ino, &raw)?;
        let i = self.make_inode(sb, ino, raw);
        sb.iadd(&i);
        Ok(i)
    }

    /// Undo `new_inode` (linking it failed).
    fn abandon_inode(&self, i: InodeRef) {
        i.meta.lock().nlink = 0;
        drop(i); // evict frees it
    }
}

impl E2Ops {
    fn fs(&self) -> &Arc<Ext2Fs> { &self.node.fs }

    /// Copy the VFS attributes into the on-disk inode and write it (to the buffer cache).
    fn sync_raw(&self, i: &Inode) -> Result<()> {
        let fs = self.fs();
        if fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        let _h = fs.handle();
        let m = i.meta.lock().clone();
        let raw = {
            let mut r = self.node.raw.lock();
            wr16(&mut r.0, 0, m.mode as u16);
            wr16(&mut r.0, 2, m.uid as u16); wr16(&mut r.0, 120, (m.uid >> 16) as u16);
            wr16(&mut r.0, 24, m.gid as u16); wr16(&mut r.0, 122, (m.gid >> 16) as u16);
            // A write grows the on-disk size first (`write_end`), the VFS's after: an
            // older, smaller VFS size must not shrink it (truncate sets both itself).
            let size = if fs.jnl.get().is_some() && r.is_reg() { m.size.max(r.size()) } else { m.size };
            if r.is_reg() || vfs::is_lnk(m.mode) { r.set_size(size); }
            r.set_time(8, 140, m.atime);
            r.set_time(12, 132, m.ctime);
            r.set_time(16, 136, m.mtime);
            wr16(&mut r.0, 26, m.nlink.min(65000) as u16);
            r.clone()
        };
        // Directories' sizes are the fs's business (blocks added), keep VFS in step.
        if raw.is_dir() { i.meta.lock().size = raw.size(); }
        i.meta.lock().blocks = raw.blocks512(fs.g.huge_file, fs.g.bs);
        fs.store_inode(self.node.ino, &raw)
    }

    fn link_into(&self, dir: &InodeRef, name: &str, child: &InodeRef) -> Result<()> {
        let fs = self.fs();
        let r = fs.add_entry(&self.node, name, child.ino as u32, ftype_of(child.mode()));
        dir.touch_mc();
        self.sync_raw(dir)?;
        r
    }
}

impl InodeOps for E2Ops {
    fn lookup(&self, dir: &InodeRef, name: &str) -> Result<Option<InodeRef>> {
        let fs = self.fs();
        match fs.find_entry(&self.node, name)? {
            Some((ino, _)) => fs.iget(&dir.sb, ino).map(Some),
            None => Ok(None),
        }
    }

    fn create(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        let _h = self.fs().handle();
        let i = self.fs().new_inode(&dir.sb, dir.ino as u32, vfs::S_IFREG | (mode & 0o7777), |_| {})?;
        if let Err(e) = self.link_into(dir, name, &i) { self.fs().abandon_inode(i); return Err(e); }
        Ok(i)
    }

    fn mknod(&self, dir: &InodeRef, name: &str, mode: u32, rdev: u64) -> Result<InodeRef> {
        let _h = self.fs().handle();
        let i = self.fs().new_inode(&dir.sb, dir.ino as u32, mode, |r| r.set_rdev(rdev))?;
        if let Err(e) = self.link_into(dir, name, &i) { self.fs().abandon_inode(i); return Err(e); }
        Ok(i)
    }

    fn symlink(&self, dir: &InodeRef, name: &str, target: &str) -> Result<InodeRef> {
        let _h = self.fs().handle();
        let fs = self.fs().clone();
        let bs = fs.bs();
        if target.len() >= bs { return Err(ENAMETOOLONG); }
        let mode = vfs::S_IFLNK | 0o777;
        let i = if target.len() < 60 {
            // Fast symlink: the target is stored in i_block.
            fs.new_inode(&dir.sb, dir.ino as u32, mode, |r| {
                r.0[40..40 + target.len()].copy_from_slice(target.as_bytes());
                r.set_size(target.len() as u64);
            })?
        } else {
            let i = fs.new_inode(&dir.sb, dir.ino as u32, mode, |r| r.set_size(target.len() as u64))?;
            let node = node_of(&i).clone();
            let res = (|| {
                let goal = (fs.g.first_data + ((node.ino - 1) / fs.g.ipg) * fs.g.bpg) as u64;
                let b = { let mut st = fs.st.lock(); let b = fs.bmap(&node, 0, Some((&mut st, goal)))?.0; fs.flush_meta(&mut st)?; b };
                fs.mzero(b)?;
                fs.modify_block(b, |blk| blk[..target.len()].copy_from_slice(target.as_bytes()))?;
                fs.store_inode(node.ino, &node.raw())
            })();
            if let Err(e) = res { fs.abandon_inode(i); return Err(e); }
            i.meta.lock().size = target.len() as u64;
            i
        };
        if let Err(e) = self.link_into(dir, name, &i) { fs.abandon_inode(i); return Err(e); }
        Ok(i)
    }

    fn readlink(&self, inode: &InodeRef) -> Result<String> {
        let fs = self.fs();
        let raw = self.node.raw();
        if raw.mode() as u32 & vfs::S_IFMT != vfs::S_IFLNK { return Err(EINVAL); }
        if raw.flags() & ENCRYPT_FL != 0 { return Err(ENOKEY); }
        let len = (raw.size() as usize).min(fs.bs());
        let bytes = if raw.inline_data() {
            let d = inline::data(fs, &raw)?;
            d[..len.min(d.len())].to_vec()
        } else if raw.fast_symlink(fs.bs()) {
            raw.0[40..40 + len.min(60)].to_vec()
        } else {
            let b = fs.map(&self.node, 0)?.phys;
            if b == 0 { return Err(EIO); }
            fs.read_block(b)?.data()[..len].to_vec()
        };
        let _ = inode;
        String::from_utf8(bytes).map_err(|_| EIO)
    }

    fn mkdir(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        let _h = self.fs().handle();
        let fs = self.fs().clone();
        let bs = fs.bs();
        let i = fs.new_inode(&dir.sb, dir.ino as u32, vfs::S_IFDIR | (mode & 0o7777), |r| wr16(&mut r.0, 26, 2))?;
        let node = node_of(&i).clone();
        let res = (|| {
            let goal = (fs.g.first_data + ((node.ino - 1) / fs.g.ipg) * fs.g.bpg) as u64;
            let b = { let mut st = fs.st.lock(); let b = fs.bmap(&node, 0, Some((&mut st, goal)))?.0; fs.flush_meta(&mut st)?; b };
            fs.mzero(b)?;
            let (me, parent) = (node.ino, dir.ino as u32);
            fs.modify_block(b, |blk| {
                fs.write_entry(blk, 0, 12, me, ".", 2);
                fs.write_entry(blk, 12, bs - 12, parent, "..", 2);
            })?;
            node.raw.lock().set_size(bs as u64);
            fs.store_inode(node.ino, &node.raw())
        })();
        if let Err(e) = res { fs.abandon_inode(i); return Err(e); }
        { let mut m = i.meta.lock(); m.nlink = 2; m.size = bs as u64; }
        if let Err(e) = self.link_into(dir, name, &i) { fs.abandon_inode(i); return Err(e); }
        dir.meta.lock().nlink += 1;
        self.sync_raw(dir)?;
        Ok(i)
    }

    fn unlink(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let _h = self.fs().handle();
        self.fs().remove_entry(&self.node, name)?;
        dir.touch_mc();
        self.sync_raw(dir)?;
        { let mut m = victim.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
        victim.touch_c();
        victim.write_back() // blocks are freed by evict when the last user is gone
    }

    fn rmdir(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let _h = self.fs().handle();
        let fs = self.fs();
        if !fs.dir_is_empty(node_of(victim))? { return Err(ENOTEMPTY); }
        fs.remove_entry(&self.node, name)?;
        { let mut m = dir.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
        dir.touch_mc();
        self.sync_raw(dir)?;
        victim.meta.lock().nlink = 0;
        victim.touch_c();
        victim.write_back()
    }

    fn link(&self, dir: &InodeRef, name: &str, target: &InodeRef) -> Result<()> {
        let _h = self.fs().handle();
        if target.nlink() >= 65000 { return Err(EMLINK); }
        self.link_into(dir, name, target)?;
        target.meta.lock().nlink += 1;
        target.touch_c();
        target.write_back()
    }

    fn rename(&self, odir: &InodeRef, oname: &str, ndir: &InodeRef, nname: &str, flags: u32) -> Result<()> {
        let _h = self.fs().handle();
        let fs = self.fs().clone();
        let nnode = node_of(ndir).clone();
        let (src_ino, src_t) = fs.find_entry(&self.node, oname)?.ok_or(ENOENT)?;
        let src = fs.iget(&odir.sb, src_ino)?;
        let same = Arc::ptr_eq(odir, ndir);
        if flags & vfs::namei::RENAME_EXCHANGE != 0 {
            let (dst_ino, dst_t) = fs.find_entry(&nnode, nname)?.ok_or(ENOENT)?;
            let dst = fs.iget(&odir.sb, dst_ino)?;
            fs.retarget_entry(&self.node, oname, dst_ino, dst_t)?;
            fs.retarget_entry(&nnode, nname, src_ino, src_t)?;
            if !same {
                if src.is_dir() { fs.set_dotdot(node_of(&src), ndir.ino as u32)?; }
                if dst.is_dir() { fs.set_dotdot(node_of(&dst), odir.ino as u32)?; }
                let delta = src.is_dir() as i32 - dst.is_dir() as i32;
                { let mut m = odir.meta.lock(); m.nlink = (m.nlink as i32 - delta) as u32; }
                { let mut m = ndir.meta.lock(); m.nlink = (m.nlink as i32 + delta) as u32; }
            }
            for i in [&src, &dst] { i.touch_c(); i.write_back()?; }
            for d in [odir, ndir] { d.touch_mc(); E2Ops::sync_dir(d)?; }
            return Ok(());
        }
        // Replace an existing target in place (atomic: the name always exists), or add.
        match fs.find_entry(&nnode, nname)? {
            Some((old_ino, _)) => {
                let old = fs.iget(&odir.sb, old_ino)?;
                if old.is_dir() {
                    if !fs.dir_is_empty(node_of(&old))? { return Err(ENOTEMPTY); }
                    old.meta.lock().nlink = 0;
                    let mut m = ndir.meta.lock(); m.nlink = m.nlink.saturating_sub(1);
                } else {
                    let mut m = old.meta.lock(); m.nlink = m.nlink.saturating_sub(1);
                }
                fs.retarget_entry(&nnode, nname, src_ino, src_t)?;
                old.touch_c();
                old.write_back()?;
            }
            None => fs.add_entry(&nnode, nname, src_ino, src_t)?,
        }
        fs.remove_entry(&self.node, oname)?;
        if src.is_dir() && !same {
            fs.set_dotdot(node_of(&src), ndir.ino as u32)?;
            { let mut m = odir.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
            ndir.meta.lock().nlink += 1;
        }
        src.touch_c();
        src.write_back()?;
        for d in [odir, ndir] { d.touch_mc(); E2Ops::sync_dir(d)?; }
        Ok(())
    }

    fn getattr(&self, inode: &InodeRef) -> Result<vfs::Stat> {
        let mut st = inode.stat_from_meta();
        st.blocks = self.node.raw.lock().blocks512(self.fs().g.huge_file, self.fs().bs());
        st.blksize = self.fs().bs() as u64;
        Ok(st)
    }

    fn truncate(&self, inode: &InodeRef, size: u64) -> Result<()> {
        let _h = self.fs().handle();
        let fs = self.fs();
        fs.ro_check()?;
        let bs = fs.bs() as u64;
        {
            let _io = self.node.io.lock();
            fs.truncate_blocks(&self.node, size.div_ceil(bs))?;
            self.node.raw.lock().set_size(size);
        }
        inode.meta.lock().size = size;
        self.sync_raw(inode)
    }

    fn write_inode(&self, inode: &Inode) -> Result<()> { self.sync_raw(inode) }

    fn readdir(&self, dir: &InodeRef, pos: u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> {
        let fs = self.fs();
        // Entries are read block by block; emit (which writes to user memory) runs
        // outside any lock.
        let mut list: Vec<(String, u32, u8, u64)> = Vec::new();
        fs.for_entries(&self.node, pos, |n, ino, t, at, rec| { list.push((String::from(n), ino, t, at + rec as u64)); list.len() < 64 })?;
        let more = list.len() == 64;
        let mut next = pos;
        for (n, ino, t, np) in &list {
            let dt = match t { 1 => 8, 2 => 4, 3 => 2, 4 => 6, 5 => 1, 6 => 12, 7 => 10, _ => 0 };
            if !emit(n, *ino as u64, dt, *np) { return Ok(()); }
            next = *np;
        }
        if more { return self.readdir(dir, next, emit); }
        Ok(())
    }

    fn evict(&self, inode: &Inode) -> Option<Box<dyn FnOnce() + Send>> {
        let nlink = inode.meta.lock().nlink;
        if nlink > 0 || self.fs().ro.load(Ordering::Relaxed) { return None; }
        let node = self.node.clone();
        let is_dir = inode.is_dir();
        Some(Box::new(move || {
            let fs = &node.fs;
            let _h = fs.handle();
            let _io = node.io.lock();
            // A fast symlink's target and an inline-data inode's bytes are in i_block:
            // no blocks to free (read as block pointers, they'd fail or free others').
            let blockless = {
                let r = node.raw.lock();
                r.inline_data() || (rd16(&r.0, 0) & 0xf000 == 0xa000 && r.fast_symlink(fs.bs()))
            };
            if !blockless && fs.truncate_blocks(&node, 0).is_err() { crate::serial_println!("[ext2] freeing inode {} failed", node.ino); return; }
            let raw = {
                let mut r = node.raw.lock();
                if blockless { for slot in 0..15 { r.set_ptr(slot, 0); } }
                wr16(&mut r.0, 26, 0);
                r.set_size(0);
                wr32(&mut r.0, 20, crate::time::unix_seconds() as u32); // dtime
                r.clone()
            };
            let _ = fs.store_inode(node.ino, &raw);
            let mut st = fs.st.lock();
            let _ = fs.free_inode(&mut st, node.ino, is_dir);
            let _ = fs.flush_meta(&mut st);
        }))
    }

    fn file_ops(&self, inode: &InodeRef) -> Arc<dyn FileOps> {
        if inode.is_dir() { Arc::new(DirFile) } else { Arc::new(RegularFile) }
    }

    fn bmap(&self, inode: &InodeRef, idx: u64) -> Result<Option<(Arc<BlockDevice>, u64)>> {
        let fs = self.fs();
        if !inode.is_reg() { return Err(EINVAL); }
        // Read-only mounts may shadow blocks with the journal (the disk copy is stale).
        if fs.ro.load(Ordering::Relaxed) { return Err(EROFS); }
        if self.node.raw.lock().inline_data() { return Err(EINVAL); }
        let m = fs.map(&self.node, idx)?;
        if m.phys == 0 { return Ok(None); }
        if m.phys >= fs.g.blocks_count { return Err(EIO); }
        Ok(Some((fs.bdev.dev.clone(), m.phys * (fs.bs() / 512) as u64)))
    }

    fn as_any(&self) -> &dyn core::any::Any { self }
}

impl E2Ops {
    fn sync_dir(d: &InodeRef) -> Result<()> { d.write_back() }
}

// ---------------- superblock ----------------

struct Ext2Sb { fs: Arc<Ext2Fs> }

impl FileSystem for Ext2Sb {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> {
        let st = self.fs.st.lock();
        let hi = |o: usize| if self.fs.g.desc_size >= 64 { (rd32(&st.sb, o) as u64) << 32 } else { 0 };
        let reserved = rd32(&st.sb, 8) as u64 | hi(0x154);
        let (free, ffree) = if self.fs.ro_only.is_some() {
            // ext4 keeps only the group descriptors' counts exact.
            (0..self.fs.g.groups).fold((0, 0), |(b, i), g| (b + Ext2Fs::gd_count(&st, g, 12), i + Ext2Fs::gd_count(&st, g, 14)))
        } else { (rd32(&st.sb, 12) as u64, rd32(&st.sb, 16) as u64) };
        Ok(StatFs {
            fs_type: EXT2_MAGIC as u64, bsize: self.fs.bs() as u64, blocks: self.fs.g.blocks_count,
            bfree: free, bavail: free.saturating_sub(reserved), files: self.fs.g.inodes_count as u64,
            ffree, namelen: 255, flags: 0,
        })
    }

    fn sync(&self, _sb: &SuperBlock, _wait: bool) -> Result<()> {
        if self.fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        {
            let _h = self.fs.handle();
            let mut st = self.fs.st.lock();
            self.fs.flush_meta(&mut st)?;
        }
        match self.fs.jnl.get() {
            // Committed is durable; writeback takes the blocks home in its own time.
            Some(j) => j.commit(&self.fs, false)?,
            None => self.fs.bdev.sync()?,
        }
        // Durable: also data written in place (no new blocks, so no commit) by fsync.
        // Free when the commit's own barrier already flushed.
        self.fs.bdev.flush()
    }

    fn umount(&self, sb: &SuperBlock) -> Result<()> {
        self.fs.stop_committer();
        self.sync(sb, true)?;
        self.fs.set_clean(true)
    }

    fn remount(&self, sb: &SuperBlock, flags: u64) -> Result<()> {
        let want_ro = flags & MS_RDONLY != 0;
        if want_ro == self.fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        if want_ro {
            self.fs.stop_committer();
            self.sync(sb, true)?;
            self.fs.set_clean(true)?;
            self.fs.ro.store(true, Ordering::Relaxed);
        } else {
            if let Some(why) = self.fs.ro_only { crate::serial_println!("[ext2] can't remount read-write: {}", why); return Err(EROFS); }
            if self.fs.bdev.dev.read_only() { return Err(EROFS); }
            if self.fs.has_journal() {
                if !self.fs.overlay.is_empty() {
                    crate::serial_println!("[ext3] can't remount read-write: the journal was replayed into memory only (mount it read-write afresh)");
                    return Err(EROFS);
                }
                if self.fs.jnl.get().is_none() {
                    let jino = rd32(&self.fs.st.lock().sb, 0xE0);
                    let j = journal::Journal::open(&self.fs, jino, None).map_err(|why| {
                        crate::serial_println!("[ext3] can't remount read-write: {}", why);
                        EROFS
                    })?;
                    self.fs.jnl.call_once(|| j);
                }
                self.fs.committer_on.store(false, Ordering::Relaxed);
            }
            self.fs.ro.store(false, Ordering::Relaxed);
            self.fs.set_clean(false)?;
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn core::any::Any { self }
}

impl Ext2Fs {
    /// Set (clean unmount) or clear (mounted read-write) the "cleanly unmounted" state.
    /// With a journal, `needs_recovery` goes with "not clean": set while mounted
    /// read-write, cleared after the last checkpoint. Written past the journal, which
    /// is empty then.
    fn set_clean(&self, clean: bool) -> Result<()> {
        if self.ro.load(Ordering::Relaxed) { return Ok(()); }
        if let Some(j) = self.jnl.get() { j.commit(self, true)?; }
        let mut st = self.st.lock();
        let s = rd16(&st.sb, 58);
        let s = if clean { s | STATE_VALID } else { s & !STATE_VALID };
        wr16(&mut st.sb, 58, s);
        if self.jnl.get().is_some() {
            let f = rd32(&st.sb, 96);
            wr32(&mut st.sb, 96, if clean { f & !INCOMPAT_RECOVER } else { f | INCOMPAT_RECOVER });
        }
        if !clean {
            let c = rd16(&st.sb, 52);
            wr16(&mut st.sb, 52, c.wrapping_add(1)); // s_mnt_count
            wr32(&mut st.sb, 44, crate::time::unix_seconds() as u32); // s_mtime
        }
        st.meta_dirty = true;
        self.flush_meta_to(&mut st, true)?;
        drop(st);
        self.bdev.sync()?;
        self.bdev.flush()
    }

    /// Commit every `COMMIT_INTERVAL_MS` from a thread of our own (the flusher only
    /// gets to filesystems after writing back all dirty file data, which can take long).
    fn start_committer(self: &Arc<Self>) {
        if self.committer_on.swap(true, Ordering::AcqRel) { return; }
        let weak = Arc::downgrade(self);
        let name = alloc::format!("jbd2/{}", self.bdev.dev.name());
        let t = Some(crate::kthread::spawn(&name, move || {
            loop {
                let q = crate::sync::WaitQueue::new();
                q.wait_event_timeout(crate::kthread::kthread_should_stop, journal::COMMIT_INTERVAL_MS * 1_000_000);
                if crate::kthread::kthread_should_stop() { return 0; }
                let Some(fs) = weak.upgrade() else { return 0 };
                if fs.ro.load(Ordering::Relaxed) { continue; }
                if let Some(j) = fs.jnl.get() {
                    if let Err(e) = j.commit(&fs, false) { crate::serial_println!("[ext3] commit failed: {:?}", e); }
                }
            }
        }));
        *self.committer.lock() = t;
    }

    fn stop_committer(&self) {
        let t = self.committer.lock().take();
        if let Some(t) = t { t.stop(); }
    }

    fn has_journal(&self) -> bool { rd32(&self.st.lock().sb, 92) & COMPAT_HAS_JOURNAL != 0 }
}

/// Whether block group `g` holds a superblock backup (and so a copy of the group
/// descriptors): all with no `sparse_super`; else 0, 1 and powers of 3, 5 and 7; with
/// `sparse_super2`, 0 and the (up to) two groups the superblock names.
fn group_has_super(sb: &[u8], g: u32) -> bool {
    if g == 0 { return true; }
    let (compat, ro_compat) = (rd32(sb, 92), rd32(sb, 100));
    if compat & COMPAT_SPARSE_SUPER2 != 0 { return g == rd32(sb, 0x24C) || g == rd32(sb, 0x250); }
    if ro_compat & RO_COMPAT_SPARSE_SUPER == 0 || g == 1 { return true; }
    [3u32, 5, 7].iter().any(|&b| { let mut p = b; while p < g { p = p.saturating_mul(b); } p == g })
}

/// Read the superblock and group descriptors (through `overlay`) and set up the
/// filesystem's geometry.
fn open_fs(bdev: Arc<Bdev>, overlay: Overlay, ro: bool, ro_only: Option<&'static str>) -> Result<Ext2Fs> {
    let disk_sb = bdev.read(1024, 1024)?.data().to_vec();
    let log = rd32(&disk_sb, 24);
    if log > 2 { return Err(EINVAL); } // 1, 2 or 4 KiB: a block never straddles a page
    let bs = 1024usize << log;
    let get = |pos: u64, len: usize| -> Result<Vec<u8>> {
        match overlay.get(&(pos / bs as u64)) {
            Some(d) => { let o = (pos % bs as u64) as usize; Ok(d[o..o + len].to_vec()) }
            None => Ok(bdev.read(pos, len)?.data().to_vec()),
        }
    };
    let sb = get(1024, 1024)?; // the journal may hold a newer superblock
    if rd16(&sb, 56) != EXT2_MAGIC || rd32(&sb, 24) != log { return Err(EINVAL); }
    let rev = rd32(&sb, 76);
    let incompat = if rev >= 1 { rd32(&sb, 96) } else { 0 };
    let is64 = incompat & INCOMPAT_64BIT != 0;
    let blocks_count = rd32(&sb, 4) as u64 | if is64 { (rd32(&sb, 0x150) as u64) << 32 } else { 0 };
    let first_data = rd32(&sb, 20);
    let bpg = rd32(&sb, 32);
    let ipg = rd32(&sb, 40);
    if bpg == 0 || ipg == 0 || bpg as usize > bs * 8 || blocks_count <= first_data as u64 { return Err(EINVAL); }
    if blocks_count > dev_blocks(&bdev, bs) {
        crate::serial_println!("[ext2] filesystem ({} blocks) is larger than its device", blocks_count);
        return Err(EINVAL);
    }
    let inode_size = if rev >= 1 { rd16(&sb, 88) as usize } else { 128 };
    if inode_size < 128 || inode_size > bs || !inode_size.is_power_of_two() { return Err(EINVAL); }
    let desc_size = if is64 { rd16(&sb, 0xFE) as usize } else { 32 };
    if desc_size < 32 || desc_size > bs || !desc_size.is_power_of_two() { return Err(EINVAL); }
    let groups = (blocks_count - first_data as u64).div_ceil(bpg as u64);
    if groups > u32::MAX as u64 || (groups as u64) * (ipg as u64) < rd32(&sb, 0) as u64 { return Err(EINVAL); }
    let groups = groups as u32;
    // Where the descriptor blocks are: after the superblock, or with meta_bg, from
    // block s_first_meta_bg on, each in the first group of its "meta group" (after
    // that group's superblock backup, if it has one).
    let per_block = (bs / desc_size) as u64;
    let first_meta_bg = if incompat & INCOMPAT_META_BG != 0 { rd32(&sb, 0x104) as u64 } else { u64::MAX };
    let gdt_locs: Vec<u64> = (0..(groups as u64).div_ceil(per_block)).map(|i| {
        if i < first_meta_bg { return first_data as u64 + 1 + i; }
        let g = i * per_block;
        first_data as u64 + g * bpg as u64 + group_has_super(&sb, g as u32) as u64
    }).collect();
    let mut gdt = Vec::with_capacity(gdt_locs.len() * bs);
    for &b in &gdt_locs {
        if b >= blocks_count { return Err(EINVAL); }
        gdt.extend_from_slice(&get(b * bs as u64, bs)?);
    }
    gdt.truncate(groups as usize * desc_size);
    let ro_compat = if rev >= 1 { rd32(&sb, 100) } else { 0 };
    let g = Geometry { bs, groups, ipg, bpg, first_data, blocks_count, inodes_count: rd32(&sb, 0), inode_size,
                       filetype: incompat & INCOMPAT_FILETYPE != 0, gdt_locs, desc_size,
                       huge_file: ro_compat & RO_COMPAT_HUGE_FILE != 0 };
    Ok(Ext2Fs {
        bdev, g, st: Mutex::new(State { sb, gdt, ds: desc_size, meta_dirty: false, last_dir_group: 0 }),
        ro: AtomicBool::new(ro), ro_only, overlay, jnl: spin::Once::new(), committer: SpinLockNoIrq::new(None), committer_on: AtomicBool::new(false), me: spin::Once::new(),
    })
}

fn dev_blocks(bdev: &Bdev, bs: usize) -> u64 { bdev.dev.sectors() * 512 / bs as u64 }

/// "ext2", "ext3" or "ext4", by the features the filesystem uses.
fn flavour(compat: u32, incompat: u32, ro_compat: u32) -> &'static str {
    if incompat & !(INCOMPAT_FILETYPE | INCOMPAT_RECOVER | INCOMPAT_META_BG) != 0
        || ro_compat & !(RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE | 0x4 /* btree_dir */) != 0 { "ext4" }
    else if compat & COMPAT_HAS_JOURNAL != 0 { "ext3" }
    else { "ext2" }
}

/// Mount the ext2/3/4 filesystem on `dev`. `MS_RDONLY` in `flags` mounts it read-only;
/// read-write fails with EROFS if the device is read-only or the filesystem has
/// features we can only read (anything ext3 or ext4).
pub fn mount_dev(dev: &Arc<BlockDevice>, flags: u64, source: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
    let bdev = bdev::get(dev);
    let sb = bdev.read(1024, 1024)?.data().to_vec();
    if rd16(&sb, 56) != EXT2_MAGIC { return Err(EINVAL); }
    let rev = rd32(&sb, 76);
    let (compat, incompat, ro_compat) = if rev >= 1 { (rd32(&sb, 92), rd32(&sb, 96), rd32(&sb, 100)) } else { (0, 0, 0) };
    if incompat & INCOMPAT_JOURNAL_DEV != 0 {
        crate::serial_println!("[ext2] {}: this is an external journal, not a filesystem", source);
        return Err(EINVAL);
    }
    if incompat & !INCOMPAT_READABLE != 0 {
        crate::serial_println!("[ext2] {}: unsupported incompatible features {:#x}", source, incompat & !INCOMPAT_READABLE);
        return Err(EINVAL);
    }
    if ro_compat & RO_COMPAT_METADATA_CSUM != 0 && crc32c::raw(!0, &sb[..0x3FC]) != rd32(&sb, 0x3FC) {
        crate::serial_println!("[ext2] {}: bad superblock checksum", source);
        return Err(EINVAL);
    }
    let has_journal = compat & COMPAT_HAS_JOURNAL != 0;
    let jino = if has_journal { rd32(&sb, 0xE0) } else { 0 };
    let ro_only = if incompat & !(INCOMPAT_FILETYPE | INCOMPAT_RECOVER) != 0 {
        Some("ext4 features (read-only here)")
    } else if ro_compat & !RO_COMPAT_SUPPORTED != 0 {
        Some("unsupported read-only-compatible features")
    } else if has_journal && jino == 0 {
        Some("external journal (not supported)")
    } else { None };
    let ro = flags & MS_RDONLY != 0;
    if !ro {
        if let Some(why) = ro_only {
            crate::serial_println!("[ext2] {}: refusing read-write mount: {} (INCOMPAT {:#x}, RO_COMPAT {:#x})", source, why, incompat, ro_compat);
            return Err(EROFS);
        }
        if dev.read_only() { return Err(EROFS); }
    }
    // A journal that needs recovery: replay it into memory, then read everything
    // (superblock included) through the replayed blocks.
    let mut overlay = Overlay::new();
    let mut next_seq = None;
    if incompat & INCOMPAT_RECOVER != 0 {
        if !has_journal || jino == 0 {
            crate::serial_println!("[ext2] {}: needs recovery from an external journal: not supported", source);
            return Err(EINVAL);
        }
        let plain = Arc::new(open_fs(bdev.clone(), Overlay::new(), true, ro_only)?);
        let (o, seq) = journal::replay(&plain, jino, source)?;
        if ro {
            overlay = o;
        } else {
            // Read-write: the replayed blocks go home (Journal::open below then marks
            // the journal empty). A crash in between just replays again.
            let bs = plain.bs();
            for (&b, d) in &o { bdev.modify(b * bs as u64, bs, |x| x.copy_from_slice(d))?; }
            bdev.sync()?;
            bdev.flush()?;
            next_seq = Some(seq);
            crate::serial_println!("[ext3] {}: journal recovered ({} blocks written)", source, o.len());
        }
    }
    let fs = Arc::new(open_fs(bdev, overlay, ro, ro_only)?);
    if !ro && has_journal {
        let j = journal::Journal::open(&fs, jino, next_seq).map_err(|why| {
            crate::serial_println!("[ext3] {}: refusing read-write mount: {}", source, why);
            EROFS
        })?;
        fs.jnl.call_once(|| j);
    }
    fs.me.call_once(|| Arc::downgrade(&fs));
    let kind = flavour(compat, incompat, ro_compat);
    let vsb = SuperBlock::new(bdev::devno_of(dev), kind, EXT2_MAGIC as u64, fs.g.bs as u32, flags & MS_RDONLY, source, Box::new(Ext2Sb { fs: fs.clone() }));
    let root = fs.iget(&vsb, ROOT_INO)?;
    if !root.is_dir() { return Err(EINVAL); }
    if !ro { fs.set_clean(false)?; }
    Ok((vsb, root))
}

/// The block device mount(2)'s source names.
pub fn source_device(source: &str) -> Result<Arc<BlockDevice>> {
    if source.starts_with('/') {
        let p = vfs::namei::lookup_path(&vfs::current_root(), &vfs::current_cwd(), source, vfs::namei::FOLLOW)?;
        let i = p.inode();
        if i.mode() & vfs::S_IFMT != vfs::S_IFBLK { return Err(ENOTBLK); }
        let rdev = i.meta.lock().rdev;
        bdev::device(rdev).ok_or(ENXIO)
    } else {
        crate::block::find(source).ok_or(ENOENT)
    }
}

/// The "ext2", "ext3" and "ext4" filesystem types for mount(2) (all the same driver,
/// which takes whichever of the three it finds): the source is a block device path
/// (/dev/sdb) or name (sdb).
pub struct Ext2Type(&'static str);

impl FileSystemType for Ext2Type {
    fn name(&self) -> &'static str { self.0 }
    fn device(&self, source: &str) -> Result<Option<u64>> { Ok(Some(bdev::devno_of(&source_device(source)?))) }
    fn mount(&self, source: &str, flags: u64, _data: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
        let dev = source_device(source)?;
        if !matches!(mount_source(&dev), Some(_)) && !dev.read_only() && !crate::block::under_hypervisor() && dev.role().is_none() && !dev.is_unlocked() {
            return Err(EPERM);
        }
        let name = alloc::format!("/dev/{}", dev.name());
        mount_dev(&dev, flags, &name)
    }
}

pub static EXT2_TYPE: Ext2Type = Ext2Type("ext2");
pub static EXT3_TYPE: Ext2Type = Ext2Type("ext3");
pub static EXT4_TYPE: Ext2Type = Ext2Type("ext4");

// ---------------- an inode-number API (tests, the kernel itself) ----------------

/// An ext2 filesystem addressed by inode numbers, for the kernel and tests. Goes
/// through the same inodes and page cache as the VFS (so both see the same data);
/// changes to directories here drop the filesystem's cached dentries.
pub struct Ext2 { sb: Arc<SuperBlock>, fs: Arc<Ext2Fs>, owned: bool }

pub struct Stat { pub ino: u32, pub mode: u16, pub size: u64, pub links: u16, pub mtime: u32 }

impl Ext2 {
    /// Mount `disk` outside the namespace (read-only if the device is).
    pub fn mount(disk: Arc<BlockDevice>) -> core::result::Result<Ext2, &'static str> {
        let flags = if disk.read_only() { MS_RDONLY } else { 0 };
        let (sb, root) = mount_dev(&disk, flags, &disk.name()).map_err(|e| match e {
            EINVAL => "no usable ext2 filesystem",
            EROFS => "filesystem can only be mounted read-only",
            _ => "cannot read the filesystem",
        })?;
        drop(root);
        Ok(Self::from_sb(sb, true))
    }

    fn from_sb(sb: Arc<SuperBlock>, owned: bool) -> Ext2 {
        let fs = sb.fs.as_any().downcast_ref::<Ext2Sb>().expect("not ext2").fs.clone();
        Ext2 { sb, fs, owned }
    }

    pub fn superblock(&self) -> &Arc<SuperBlock> { &self.sb }
    pub fn block_size(&self) -> usize { self.fs.bs() }
    pub fn read_only(&self) -> bool { self.fs.ro.load(Ordering::Relaxed) }
    pub fn free_blocks(&self) -> u32 { rd32(&self.fs.st.lock().sb, 12) }
    pub fn total_blocks(&self) -> u64 { self.fs.g.blocks_count }
    /// (inodes, free inodes)
    pub fn inodes(&self) -> (u32, u32) { let st = self.fs.st.lock(); (rd32(&st.sb, 0), rd32(&st.sb, 16)) }
    pub fn label(&self) -> String {
        let st = self.fs.st.lock();
        let raw = &st.sb[120..136];
        String::from_utf8_lossy(&raw[..raw.iter().position(|&b| b == 0).unwrap_or(16)]).into()
    }

    pub fn iget(&self, ino: u32) -> Result<InodeRef> { self.fs.iget(&self.sb, ino) }
    pub fn read_inode(&mut self, ino: u32) -> Result<RawInode> {
        let i = self.iget(ino)?;
        let r = node_of(&i).raw();
        Ok(r)
    }
    pub fn stat(&mut self, ino: u32) -> Result<Stat> {
        let i = self.iget(ino)?;
        let m = i.meta.lock().clone();
        Ok(Stat { ino, mode: m.mode as u16, size: m.size, links: m.nlink as u16, mtime: m.mtime.sec as u32 })
    }
    pub fn is_dir(&mut self, ino: u32) -> Result<bool> { Ok(self.iget(ino)?.is_dir()) }

    pub fn lookup(&mut self, dir: u32, name: &str) -> Result<u32> {
        let d = self.iget(dir)?;
        if !d.is_dir() { return Err(ENOTDIR); }
        self.fs.find_entry(node_of(&d), name)?.map(|e| e.0).ok_or(ENOENT)
    }

    /// Resolve path components from the filesystem root (no symlinks).
    pub fn walk(&mut self, parts: &[String]) -> Result<u32> {
        let mut ino = ROOT_INO;
        for p in parts { ino = self.lookup(ino, p)?; }
        Ok(ino)
    }

    /// (name, inode, file type) for every entry, including "." and "..".
    pub fn dir_entries(&mut self, dir: u32) -> Result<Vec<(String, u32, u8)>> {
        let d = self.iget(dir)?;
        if !d.is_dir() { return Err(ENOTDIR); }
        let mut v = Vec::new();
        self.fs.for_entries(node_of(&d), 0, |n, i, t, _, _| { v.push((String::from(n), i, t)); true })?;
        Ok(v)
    }

    pub fn read(&mut self, ino: u32, offset: u64, out: &mut [u8]) -> Result<usize> {
        let i = self.iget(ino)?;
        let m = i.mapping.as_ref().ok_or(EISDIR)?;
        m.read(i.size(), offset, out)
    }

    pub fn read_all(&mut self, ino: u32) -> Result<Vec<u8>> {
        let size = self.iget(ino)?.size() as usize;
        let mut v = vec![0u8; size];
        let n = self.read(ino, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }

    pub fn write(&mut self, ino: u32, offset: u64, data: &[u8]) -> Result<usize> {
        let i = self.iget(ino)?;
        self.sb.check_writable()?;
        let m = i.mapping.clone().ok_or(EISDIR)?;
        let _g = i.lock.lock();
        vfs::file::write_locked(&i, &m, offset, data)
    }

    /// Set a file's length.
    pub fn truncate_to(&mut self, ino: u32, len: u64) -> Result<()> {
        let i = self.iget(ino)?;
        vfs::namei::truncate(&i, len)
    }

    fn dir_changed(&self) { vfs::dentry::purge_sb(&self.sb); }

    pub fn create(&mut self, dir: u32, name: &str, perm: u16) -> Result<u32> {
        self.sb.check_writable()?;
        let d = self.iget(dir)?;
        if !d.is_dir() { return Err(ENOTDIR); }
        let _g = d.lock.lock();
        if self.fs.find_entry(node_of(&d), name)?.is_some() { return Err(EEXIST); }
        let i = d.ops.create(&d, name, perm as u32)?;
        self.dir_changed();
        Ok(i.ino as u32)
    }

    pub fn mkdir(&mut self, parent: u32, name: &str) -> Result<u32> {
        self.sb.check_writable()?;
        let d = self.iget(parent)?;
        if !d.is_dir() { return Err(ENOTDIR); }
        let _g = d.lock.lock();
        if self.fs.find_entry(node_of(&d), name)?.is_some() { return Err(EEXIST); }
        let i = d.ops.mkdir(&d, name, 0o755)?;
        self.dir_changed();
        Ok(i.ino as u32)
    }

    pub fn unlink(&mut self, dir: u32, name: &str) -> Result<()> {
        self.sb.check_writable()?;
        let d = self.iget(dir)?;
        let victim = {
            let _g = d.lock.lock();
            let ino = self.fs.find_entry(node_of(&d), name)?.ok_or(ENOENT)?.0;
            let v = self.iget(ino)?;
            if v.is_dir() { return Err(EISDIR); }
            d.ops.unlink(&d, name, &v)?;
            v
        };
        self.dir_changed();
        drop(victim); // frees it if nothing else uses it
        Ok(())
    }

    pub fn rmdir(&mut self, parent: u32, name: &str) -> Result<()> {
        self.sb.check_writable()?;
        if name == "." || name == ".." { return Err(EINVAL); }
        let d = self.iget(parent)?;
        let victim = {
            let _g = d.lock.lock();
            let ino = self.fs.find_entry(node_of(&d), name)?.ok_or(ENOENT)?.0;
            let v = self.iget(ino)?;
            if !v.is_dir() { return Err(ENOTDIR); }
            d.ops.rmdir(&d, name, &v)?;
            v
        };
        self.dir_changed();
        drop(victim);
        Ok(())
    }

    pub fn rename(&mut self, od: u32, oname: &str, nd: u32, nname: &str) -> Result<()> {
        self.sb.check_writable()?;
        let (o, n) = (self.iget(od)?, self.iget(nd)?);
        let _r = self.sb.rename_lock.lock();
        let _g1 = o.lock.lock();
        let _g2 = if Arc::ptr_eq(&o, &n) { None } else { Some(n.lock.lock()) };
        o.ops.rename(&o, oname, &n, nname, 0)?;
        self.dir_changed();
        Ok(())
    }

    /// Write everything back.
    pub fn sync(&self) -> Result<()> { self.sb.sync(true) }
}

impl Drop for Ext2 {
    fn drop(&mut self) {
        // A filesystem mounted by `Ext2::mount` alone: unmount it cleanly.
        if self.owned && self.sb.mounts.load(Ordering::Relaxed) == 0 {
            let _ = self.sb.sync(true);
            let _ = self.sb.fs.umount(&self.sb);
        }
    }
}

// ---------------- /disk ----------------

/// Where /disk may be mounted from. This is the safety rule for real hardware: the
/// machine's own disks hold another OS, so ext2 is only ever mounted from
///
/// 1. the RAM disk the bootloader loaded (`ram0`), or
/// 2. a GPT partition whose name is exactly `KELLOS` (read-only if its disk is, which
///    on real hardware it is unless built with `real-disk-writes`), or
/// 3. under a hypervisor only: a whole writable disk holding ext2 (QEMU's `disk.img`
///    and the test disk are image files). Never on bare metal.
///
/// Nothing else is mounted, read-write or otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MountSource { RamDisk, KellosPartition, EmulatedDisk }

pub fn mount_source(d: &BlockDevice) -> Option<MountSource> {
    match d.kind() {
        DiskKind::Ram => Some(MountSource::RamDisk),
        DiskKind::Partition if d.gpt_name().as_deref() == Some("KELLOS") => Some(MountSource::KellosPartition),
        DiskKind::Physical if crate::block::under_hypervisor() && !d.read_only() => Some(MountSource::EmulatedDisk),
        _ => None,
    }
}

fn has_ext2(d: &BlockDevice) -> bool {
    let mut sb = vec![0u8; 1024];
    d.read(2, &mut sb).is_ok() && rd16(&sb, 56) == EXT2_MAGIC
}

/// The device /disk should come from, by the rule above (first: RAM disk, then a
/// KELLOS partition, then an emulated whole disk).
pub fn choose_device(devs: &[Arc<BlockDevice>]) -> Option<(Arc<BlockDevice>, MountSource)> {
    let mut c: Vec<(MountSource, Arc<BlockDevice>)> = devs.iter()
        .filter_map(|d| mount_source(d).map(|s| (s, d.clone())))
        .filter(|(_, d)| has_ext2(d))
        .collect();
    c.sort_by_key(|(s, _)| *s);
    c.into_iter().next().map(|(s, d)| (d, s))
}

/// The filesystem mounted at /disk by `init`.
static DISK: SpinLockNoIrq<Option<Weak<SuperBlock>>> = SpinLockNoIrq::new(None);

/// Find the data disk and mount it at /disk (see `MountSource`). Returns a description
/// for the log. A filesystem we can only read is mounted read-only.
pub fn init() -> core::result::Result<String, &'static str> {
    crate::block::probe();
    vfs::devfs::add_block_devices();
    mount::register_fs(&EXT2_TYPE);
    mount::register_fs(&EXT3_TYPE);
    mount::register_fs(&EXT4_TYPE);
    let devs = crate::block::devices();
    for d in &devs {
        if mount_source(d).is_none() && has_ext2(d) {
            crate::serial_println!("[ext2] not mounting {}: not the RAM disk or a KELLOS partition", d.name());
        }
    }
    let (disk, src) = choose_device(&devs).ok_or("no RAM disk, KELLOS partition or emulated disk holds ext2")?;
    let source = alloc::format!("/dev/{}", disk.name());
    let flags = if disk.read_only() { MS_RDONLY } else { 0 };
    let (sb, root) = match mount_dev(&disk, flags, &source) {
        Err(EROFS) if flags == 0 => {
            crate::serial_println!("[ext2] {}: mounting read-only", source);
            mount_dev(&disk, MS_RDONLY, &source).map_err(|_| "cannot mount ext2")?
        }
        r => r.map_err(|_| "cannot mount ext2")?,
    };
    let fs = Ext2::from_sb(sb.clone(), false);
    let mb = disk.sectors() * 512 >> 20;
    let desc = alloc::format!("{} MiB {} \"{}\" on {} ({:?}{}), {} KiB blocks, {} of {} blocks free",
        mb, sb.fs_type, fs.label(), disk.name(), src, if fs.read_only() { ", read-only" } else { "" },
        fs.block_size() / 1024, fs.free_blocks(), fs.total_blocks());
    if vfs::mount::root_mounted() {
        let target = vfs::namei::lookup_path(&mount::root_path(), &mount::root_path(), "/disk", vfs::namei::FOLLOW)
            .map_err(|_| "no /disk directory")?;
        mount::mount_sb(sb.clone(), root, &target, sb.flags.load(Ordering::Relaxed)).map_err(|_| "cannot mount at /disk")?;
        vfs::rootfs::bind_from_disk();
    } else {
        // No namespace (some tests): keep it alive here.
        KEEP.lock().replace((sb.clone(), root));
    }
    *DISK.lock() = Some(Arc::downgrade(&sb));
    Ok(desc)
}

static KEEP: SpinLockNoIrq<Option<(Arc<SuperBlock>, InodeRef)>> = SpinLockNoIrq::new(None);

// ---------------- /root (the stick's data partition) ----------------

/// A partition that may be mounted at /data: one the block layer identified as
/// Kellos's data partition (`block::identify`: GPT `KELLOS-DATA` with our data type
/// GUID, or MBR type 0x7F holding ext2 labelled `KELLOS-DATA`), writable (on real
/// hardware only its own sectors are), holding ext2.
pub fn is_data_device(d: &BlockDevice) -> bool {
    d.kind() == DiskKind::Partition && d.role() == Some(crate::block::Role::KellosData) && !d.read_only() && has_ext2(d)
}

/// The filesystem UUID in `d`'s ext2 superblock, as the usual text form.
pub fn fs_uuid(d: &BlockDevice) -> Option<String> {
    let mut sb = vec![0u8; 1024];
    d.read(2, &mut sb).ok()?;
    if rd16(&sb, 56) != EXT2_MAGIC { return None; }
    let u = &sb[104..120];
    let mut s = String::new();
    for (i, b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) { s.push('-'); }
        s.push_str(&alloc::format!("{:02x}", b));
    }
    Some(s)
}

/// Where the boot image says its data partition is: /etc/kellos-data on the
/// filesystem at /disk (on real hardware the RAM disk, which came from the same EFI
/// partition as the kernel), holding the data filesystem's UUID. The installer writes
/// it, so with several data partitions attached (an internal install and a USB stick)
/// each boot image picks its own.
pub const DATA_HINT: &str = "/disk/etc/kellos-data";

fn data_hint() -> Option<String> {
    let buf = crate::persist::read(DATA_HINT)?;
    let text = core::str::from_utf8(&buf).ok()?;
    // "UUID=..." or the bare UUID; comments and blank lines ignored.
    text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.strip_prefix("UUID=").unwrap_or(l).to_ascii_lowercase()).next()
}

/// Pick the data partition among `cands`: the one whose UUID `hint` names, else the
/// only one, else the first (internal disks are found before USB ones), with a warning.
pub fn choose_data(cands: &[Arc<BlockDevice>], hint: Option<&str>) -> Option<Arc<BlockDevice>> {
    if let Some(h) = hint {
        if let Some(d) = cands.iter().find(|d| fs_uuid(d).as_deref() == Some(h)) { return Some(d.clone()); }
        crate::serial_println!("[ext2] {} names {}, which isn't attached", DATA_HINT, h);
    }
    if cands.len() > 1 {
        let names: Vec<String> = cands.iter().map(|d| d.name()).collect();
        crate::serial_println!("[ext2] several data partitions ({}): using {}", names.join(", "), names[0]);
    }
    cands.first().cloned()
}

/// Mount the data partition (`is_data_device`, chosen by `choose_data`) at `target`
/// (/data at boot, persist.rs), so the home directory and the rest survive a reboot.
/// `None` when there is no such partition.
pub fn mount_data(target: &str) -> Option<core::result::Result<String, &'static str>> {
    let cands: Vec<Arc<BlockDevice>> = crate::block::devices().into_iter().filter(|d| is_data_device(d)).collect();
    let disk = choose_data(&cands, data_hint().as_deref())?;
    Some((|| {
        let source = alloc::format!("/dev/{}", disk.name());
        let (sb, root) = mount_dev(&disk, 0, &source).map_err(|_| "cannot mount ext2")?;
        *DATA_DEVICE.lock() = Some(disk.name());
        let fs = Ext2::from_sb(sb.clone(), false);
        let desc = alloc::format!("{} MiB {} \"{}\" on {}, {} of {} blocks free",
            disk.sectors() * 512 >> 20, sb.fs_type, fs.label(), disk.name(), fs.free_blocks(), fs.total_blocks());
        let rp = mount::root_path();
        let at = vfs::namei::lookup_path(&rp, &rp, target, vfs::namei::FOLLOW).map_err(|_| "no mount point")?;
        mount::mount_sb(sb.clone(), root, &at, sb.flags.load(Ordering::Relaxed)).map_err(|_| "cannot mount")?;
        Ok(desc)
    })())
}

/// The name of the device `mount_data` mounted (persist.rs mounts the EFI partition of
/// the same disk at /boot).
pub static DATA_DEVICE: crate::sync::SpinLock<Option<String>> = crate::sync::SpinLock::new(None);

pub fn mounted() -> bool { DISK.lock().as_ref().and_then(|w| w.upgrade()).is_some() }

/// Run `f` on the filesystem mounted at /disk.
pub fn with<R>(f: impl FnOnce(&mut Ext2) -> Result<R>) -> Result<R> {
    let sb = DISK.lock().as_ref().and_then(|w| w.upgrade()).ok_or(ENOENT)?;
    let mut fs = Ext2::from_sb(sb, false);
    f(&mut fs)
}
