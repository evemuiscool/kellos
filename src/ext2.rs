//! ext2, read/write, as a VFS filesystem on any `BlockDevice`.
//!
//! Supports what `mke2fs -t ext2` makes (revision 0 or 1, `filetype`, sparse
//! superblocks, large files, any block size up to 4 KiB): direct to triple-indirect
//! blocks, linear directories (an htree index is dropped when we change a directory,
//! as a non-htree kernel does), hard links, fast and slow symlinks, device nodes,
//! FIFOs and sockets. No journal (ext3 mounts read-only), no extents (ext4 refused).
//!
//! Where things live:
//! - Metadata (superblock, group descriptors, bitmaps, inode tables, directory and
//!   indirect blocks, symlink blocks) goes through the block device's buffer cache
//!   (`vfs::bdev`): changes mark only the sectors they touch dirty, written back by
//!   sync/the flusher/umount.
//! - File data goes through each file's page cache and straight to the disk on
//!   writeback (contiguous blocks in one command).
//! - Blocks are allocated when a write is accepted (`prepare_write`), so ENOSPC is
//!   reported by write(); near the file's previous block (or its inode's group).
//! - An unlinked inode keeps its blocks until the last reference goes (`evict`).
//!
//! Features: INCOMPAT must be at most `filetype`. RO_COMPAT bits other than
//! `sparse_super` and `large_file` (e.g. `dir_nlink`, `huge_file`, `metadata_csum`)
//! and a journal (`has_journal`) make the filesystem mountable read-only only.
//!
//! Locks, in order (see sync/mod.rs): the VFS inode lock; page locks of the file;
//! `E2Node::io` (one file's block map: held across mapping and doing data I/O, and
//! while blocks are freed); `Ext2Fs::st` (allocation, superblock and group
//! descriptors); buffer-cache page locks (short, inside `Bdev::modify`). Node `raw`
//! spinlocks are held only to copy fields in or out.
use crate::block::{BlockDevice, DiskKind};
use crate::sync::{Mutex, SpinLockNoIrq};
use crate::syscall::errno::*;
use crate::vfs::bdev::{self, Bdev};
use crate::vfs::file::{DirFile, RegularFile};
use crate::vfs::inode::{InodeMeta, InodeOps};
use crate::vfs::mount::{self, FileSystem, FileSystemType, SuperBlock, MS_RDONLY};
use crate::vfs::pagecache::{AddressSpace, AddressSpaceOps, PAGE};
use crate::vfs::{self, FileOps, Inode, InodeRef, Result, StatFs, Timespec};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub const ROOT_INO: u32 = 2;
pub const EXT2_MAGIC: u16 = 0xEF53;
pub const S_IFMT: u16 = 0xF000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;

const INCOMPAT_FILETYPE: u32 = 0x2;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_LARGE_FILE: u32 = 0x2;
const RO_COMPAT_SUPPORTED: u32 = RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE;
const COMPAT_HAS_JOURNAL: u32 = 0x4;
const INDEX_FL: u32 = 0x1000;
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
    pub fn size(&self) -> u64 {
        let lo = rd32(&self.0, 4) as u64;
        if self.is_reg() { lo | (rd32(&self.0, 108) as u64) << 32 } else { lo }
    }
    fn set_size(&mut self, s: u64) {
        wr32(&mut self.0, 4, s as u32);
        if self.is_reg() { wr32(&mut self.0, 108, (s >> 32) as u32); }
    }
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
    blocks_count: u32,
    inodes_count: u32,
    inode_size: usize,
    filetype: bool,
    gdt_block: u32,
}

struct State {
    /// The superblock (1024 bytes) and the group descriptor table, written to the
    /// buffer cache by `flush_meta`.
    sb: Vec<u8>,
    gdt: Vec<u8>,
    meta_dirty: bool,
    /// Group the last directory went to (spreading directories out).
    last_dir_group: u32,
}

/// One mounted ext2 filesystem.
pub struct Ext2Fs {
    bdev: Arc<Bdev>,
    g: Geometry,
    st: Mutex<State>,
    ro: AtomicBool,
    /// Can't be mounted read-write (unsupported RO_COMPAT features, a journal).
    ro_only: Option<&'static str>,
}

/// Per-inode ext2 state, shared by the inode's operations and its page cache.
pub struct E2Node {
    fs: Arc<Ext2Fs>,
    ino: u32,
    raw: SpinLockNoIrq<RawInode>,
    io: Mutex<()>,
}

impl E2Node {
    fn raw(&self) -> RawInode { self.raw.lock().clone() }
}

// ---------------- superblock, groups, allocation ----------------

impl Ext2Fs {
    fn bs(&self) -> usize { self.g.bs }
    fn block_pos(&self, b: u32) -> u64 { b as u64 * self.g.bs as u64 }

    fn read_block(&self, b: u32) -> Result<bdev::Buf> {
        if b == 0 || b >= self.g.blocks_count { return Err(EIO); }
        self.bdev.read(self.block_pos(b), self.g.bs)
    }
    fn modify_block<R>(&self, b: u32, f: impl FnOnce(&mut [u8]) -> R) -> Result<R> {
        if b == 0 || b >= self.g.blocks_count { return Err(EIO); }
        self.ro_check()?;
        self.bdev.modify(self.block_pos(b), self.g.bs, f)
    }
    fn ro_check(&self) -> Result<()> { if self.ro.load(Ordering::Relaxed) { Err(EROFS) } else { Ok(()) } }

    fn gd(st: &State, g: u32, off: usize) -> u32 { rd32(&st.gdt, g as usize * 32 + off) }
    fn gd16(st: &State, g: u32, off: usize) -> u16 { rd16(&st.gdt, g as usize * 32 + off) }
    fn add_gd16(st: &mut State, g: u32, off: usize, d: i32) {
        let v = (Self::gd16(st, g, off) as i32 + d) as u16;
        wr16(&mut st.gdt, g as usize * 32 + off, v);
        st.meta_dirty = true;
    }
    fn add_sb32(st: &mut State, off: usize, d: i64) {
        let v = (rd32(&st.sb, off) as i64 + d) as u32;
        wr32(&mut st.sb, off, v);
        st.meta_dirty = true;
    }

    /// Write the superblock and group descriptors into the buffer cache.
    fn flush_meta(&self, st: &mut State) -> Result<()> {
        if !st.meta_dirty || self.ro.load(Ordering::Relaxed) { return Ok(()); }
        wr32(&mut st.sb, 48, crate::time::unix_seconds() as u32); // s_wtime
        let sb = st.sb.clone();
        self.bdev.modify(1024, 1024, |b| b.copy_from_slice(&sb))?;
        for (i, chunk) in st.gdt.clone().chunks(self.g.bs).enumerate() {
            self.bdev.modify(self.block_pos(self.g.gdt_block + i as u32), chunk.len(), |b| b.copy_from_slice(chunk))?;
        }
        st.meta_dirty = false;
        Ok(())
    }

    /// Find and set a clear bit in a group's bitmap, starting at `start`. Skips full
    /// bytes, so a mostly-full bitmap is scanned 8 bits at a time.
    fn take_bit(&self, bitmap: u32, start: u32, limit: u32) -> Result<Option<u32>> {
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

    fn clear_bit(&self, bitmap: u32, bit: u32) -> Result<bool> {
        self.modify_block(bitmap, |b| {
            let was = b[(bit / 8) as usize] & (1 << (bit % 8)) != 0;
            b[(bit / 8) as usize] &= !(1 << (bit % 8));
            was
        })
    }

    /// Allocate a block, as close after `goal` as possible. `meta`: it will hold
    /// metadata (initialised to zeros in the buffer cache).
    fn alloc_block(&self, st: &mut State, goal: u32, meta: bool) -> Result<u32> {
        self.ro_check()?;
        let g = &self.g;
        let goal = if goal < g.first_data || goal >= g.blocks_count { g.first_data } else { goal };
        let g0 = (goal - g.first_data) / g.bpg;
        for k in 0..g.groups {
            let grp = (g0 + k) % g.groups;
            if Self::gd16(st, grp, 12) == 0 { continue; }
            let limit = g.bpg.min(g.blocks_count - g.first_data - grp * g.bpg);
            let start = if k == 0 { (goal - g.first_data) % g.bpg } else { 0 };
            let Some(bit) = self.take_bit(Self::gd(st, grp, 0), start, limit)? else { continue };
            Self::add_gd16(st, grp, 12, -1);
            Self::add_sb32(st, 12, -1);
            let b = g.first_data + grp * g.bpg + bit;
            if meta { self.bdev.zero(self.block_pos(b), g.bs)?; }
            return Ok(b);
        }
        Err(ENOSPC)
    }

    fn free_block(&self, st: &mut State, b: u32) -> Result<()> {
        let g = &self.g;
        if b < g.first_data || b >= g.blocks_count { return Err(EIO); }
        let (grp, bit) = ((b - g.first_data) / g.bpg, (b - g.first_data) % g.bpg);
        // Pending writes of whatever the block held as metadata must not land later.
        self.bdev.discard(self.block_pos(b), g.bs);
        if self.clear_bit(Self::gd(st, grp, 0), bit)? {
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
            let Some(bit) = self.take_bit(Self::gd(st, grp, 4), 0, g.ipg)? else { continue };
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
        if self.clear_bit(Self::gd(st, grp, 4), (ino - 1) % self.g.ipg)? {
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
        let table = { let st = self.st.lock(); Self::gd(&st, grp, 8) };
        Ok(self.block_pos(table) + idx * self.g.inode_size as u64)
    }

    pub fn load_inode(&self, ino: u32) -> Result<RawInode> {
        let pos = self.inode_pos(ino)?;
        let b = self.bdev.read(pos, self.g.inode_size)?;
        Ok(RawInode(b.data().to_vec()))
    }

    fn store_inode(&self, ino: u32, raw: &RawInode) -> Result<()> {
        self.ro_check()?;
        let pos = self.inode_pos(ino)?;
        self.bdev.modify(pos, self.g.inode_size, |b| b.copy_from_slice(&raw.0))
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

    /// Physical block of file block `idx` (0: a hole). With `alloc`, fills the hole
    /// (allocating indirect blocks as needed) near `goal` and returns (block, new).
    fn bmap(&self, node: &E2Node, idx: u64, alloc: Option<(&mut State, u32)>) -> Result<(u32, bool)> {
        let (slot, depth, mut rel) = self.path(idx)?;
        let per = (self.g.bs / 4) as u64;
        let spb = (self.g.bs / 512) as i64;
        let mut blk = node.raw.lock().ptr(slot);
        let mut alloc = alloc;
        let mut fresh = false;
        if blk == 0 {
            let Some((st, goal)) = alloc.as_mut() else { return Ok((0, false)) };
            blk = self.alloc_block(st, *goal, depth > 0)?;
            { let mut r = node.raw.lock(); r.set_ptr(slot, blk); r.add_sectors(spb); }
            fresh = depth == 0;
        }
        for level in (0..depth).rev() {
            let span = per.pow(level);
            let i = (rel / span) as usize;
            rel %= span;
            let next = rd32(self.read_block(blk)?.data(), i * 4);
            if next != 0 { blk = next; continue; }
            let Some((st, goal)) = alloc.as_mut() else { return Ok((0, false)) };
            let nb = self.alloc_block(st, *goal, level > 0)?;
            self.modify_block(blk, |t| wr32(t, i * 4, nb))?;
            node.raw.lock().add_sectors(spb);
            blk = nb;
            fresh = level == 0;
        }
        Ok((blk, fresh))
    }

    /// Free the blocks of the subtree rooted at `blk` (depth levels of indirection)
    /// that map file blocks >= `first` (relative to the subtree's first block).
    /// Returns (sectors freed, subtree now empty).
    fn free_from(&self, st: &mut State, blk: u32, depth: u32, first: u64) -> Result<(i64, bool)> {
        let spb = (self.g.bs / 512) as i64;
        if depth == 0 {
            if first == 0 { self.free_block(st, blk)?; return Ok((spb, true)); }
            return Ok((0, false));
        }
        let per = (self.g.bs / 4) as u64;
        let span = per.pow(depth - 1);
        let table: Vec<u32> = { let b = self.read_block(blk)?; (0..per as usize).map(|i| rd32(b.data(), i * 4)).collect() };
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
            let b = node.raw.lock().ptr(slot);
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
    fn dir_blocks(&self, node: &E2Node) -> Result<Vec<u32>> {
        let n = node.raw().size().div_ceil(self.g.bs as u64);
        (0..n).map(|i| self.bmap(node, i, None).map(|r| r.0)).collect()
    }

    fn entry_name_len(&self, blk: &[u8], pos: usize) -> usize {
        if self.g.filetype { blk[pos + 6] as usize } else { rd16(blk, pos + 6) as usize }
    }

    /// Every entry: (name, inode, type, byte position in the directory, record length).
    fn for_entries(&self, node: &E2Node, from: u64, mut f: impl FnMut(&str, u32, u8, u64, usize) -> bool) -> Result<()> {
        let bs = self.g.bs;
        for (bi, b) in self.dir_blocks(node)?.into_iter().enumerate() {
            if ((bi + 1) * bs) as u64 <= from || b == 0 { continue; }
            let buf = self.read_block(b)?;
            let blk = buf.data();
            let mut pos = 0;
            while pos + 8 <= bs {
                let ino = rd32(blk, pos);
                let rec = rd16(blk, pos + 4) as usize;
                if rec < 8 || pos + rec > bs { break; } // corrupt: stop here
                let nlen = self.entry_name_len(blk, pos);
                let at = (bi * bs + pos) as u64;
                if ino != 0 && at >= from && pos + 8 + nlen <= bs {
                    let name = core::str::from_utf8(&blk[pos + 8..pos + 8 + nlen]).unwrap_or("?");
                    let t = if self.g.filetype { blk[pos + 7] } else { 0 };
                    if !f(name, ino, t, at, rec) { return Ok(()); }
                }
                pos += rec;
            }
        }
        Ok(())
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
        self.bdev.zero(self.block_pos(b), bs)?;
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

impl AddressSpaceOps for E2Aops {
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()> {
        let node = &self.node;
        let fs = &node.fs;
        let bs = fs.bs();
        let bpp = PAGE / bs;
        let _io = node.io.lock();
        // (file block, physical block) for every block of these pages.
        let mut map: Vec<u32> = Vec::with_capacity(bufs.len() * bpp);
        for i in 0..bufs.len() * bpp {
            map.push(fs.bmap(node, start * bpp as u64 + i as u64, None)?.0);
        }
        // Runs of physically contiguous blocks: one disk read each.
        let spb = (bs / 512) as u64;
        let mut i = 0;
        let mut tmp: Vec<u8> = Vec::new();
        while i < map.len() {
            if map[i] == 0 {
                let (p, o) = (i / bpp, (i % bpp) * bs);
                bufs[p][o..o + bs].fill(0);
                i += 1;
                continue;
            }
            let mut n = 1;
            while i + n < map.len() && map[i + n] == map[i] + n as u32 && n < 256 { n += 1; }
            tmp.resize(n * bs, 0);
            fs.bdev.dev.read(map[i] as u64 * spb, &mut tmp[..n * bs]).map_err(|_| EIO)?;
            for k in 0..n {
                let (p, o) = ((i + k) / bpp, ((i + k) % bpp) * bs);
                bufs[p][o..o + bs].copy_from_slice(&tmp[k * bs..(k + 1) * bs]);
            }
            i += n;
        }
        Ok(())
    }

    fn writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        let node = &self.node;
        let fs = &node.fs;
        if fs.ro.load(Ordering::Relaxed) { return Err(EROFS); }
        let bs = fs.bs();
        let bpp = PAGE / bs;
        let spb = bs / 512;
        let _io = node.io.lock();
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

    fn prepare_write(&self, pos: u64, len: u64) -> Result<u8> {
        let node = &self.node;
        let fs = &node.fs;
        fs.ro_check()?;
        let bs = fs.bs() as u64;
        let _io = node.io.lock();
        let mut st = fs.st.lock();
        let mut fresh = 0u8;
        let (first, last) = (pos / bs, (pos + len - 1) / bs);
        for idx in first..=last {
            if fs.bmap(node, idx, None)?.0 != 0 { continue; }
            // Goal: right after the previous block of the file, else the inode's group.
            let prev = if idx > 0 { fs.bmap(node, idx - 1, None)?.0 } else { 0 };
            let goal = if prev != 0 { prev + 1 } else { fs.g.first_data + ((node.ino - 1) / fs.g.ipg) * fs.g.bpg };
            let (_, new) = fs.bmap(node, idx, Some((&mut st, goal)))?;
            if new {
                let off = ((idx * bs) % PAGE as u64) as usize;
                fresh |= crate::page::sectors_for(off, off + bs as usize);
            }
        }
        fs.flush_meta(&mut st)?;
        drop(st);
        let raw = node.raw();
        fs.store_inode(node.ino, &raw)?;
        Ok(fresh)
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
        let t = |o: usize| Timespec::from_secs(rd32(&raw.0, o) as i64);
        let meta = InodeMeta {
            mode, uid: raw.uid(), gid: raw.gid(), nlink: raw.links() as u32, size: raw.size(),
            blocks: raw.sectors() as u64, atime: t(8), ctime: t(12), mtime: t(16),
            rdev: if matches!(mode & vfs::S_IFMT, vfs::S_IFCHR | vfs::S_IFBLK) { raw.rdev() } else { 0 },
        };
        let node = Arc::new(E2Node { fs: self.clone(), ino, raw: SpinLockNoIrq::new(raw), io: Mutex::new(()) });
        let mapping = vfs::is_reg(mode).then(|| AddressSpace::new(sb, Box::new(E2Aops { node: node.clone() })));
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
        let m = i.meta.lock().clone();
        let raw = {
            let mut r = self.node.raw.lock();
            wr16(&mut r.0, 0, m.mode as u16);
            wr16(&mut r.0, 2, m.uid as u16); wr16(&mut r.0, 120, (m.uid >> 16) as u16);
            wr16(&mut r.0, 24, m.gid as u16); wr16(&mut r.0, 122, (m.gid >> 16) as u16);
            if r.is_reg() || vfs::is_lnk(m.mode) { r.set_size(m.size); }
            wr32(&mut r.0, 8, m.atime.sec as u32);
            wr32(&mut r.0, 12, m.ctime.sec as u32);
            wr32(&mut r.0, 16, m.mtime.sec as u32);
            wr16(&mut r.0, 26, m.nlink.min(65000) as u16);
            r.clone()
        };
        // Directories' sizes are the fs's business (blocks added), keep VFS in step.
        if raw.is_dir() { i.meta.lock().size = raw.size(); }
        i.meta.lock().blocks = raw.sectors() as u64;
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
        let i = self.fs().new_inode(&dir.sb, dir.ino as u32, vfs::S_IFREG | (mode & 0o7777), |_| {})?;
        if let Err(e) = self.link_into(dir, name, &i) { self.fs().abandon_inode(i); return Err(e); }
        Ok(i)
    }

    fn mknod(&self, dir: &InodeRef, name: &str, mode: u32, rdev: u64) -> Result<InodeRef> {
        let i = self.fs().new_inode(&dir.sb, dir.ino as u32, mode, |r| r.set_rdev(rdev))?;
        if let Err(e) = self.link_into(dir, name, &i) { self.fs().abandon_inode(i); return Err(e); }
        Ok(i)
    }

    fn symlink(&self, dir: &InodeRef, name: &str, target: &str) -> Result<InodeRef> {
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
                let goal = fs.g.first_data + ((node.ino - 1) / fs.g.ipg) * fs.g.bpg;
                let b = { let mut st = fs.st.lock(); let b = fs.bmap(&node, 0, Some((&mut st, goal)))?.0; fs.flush_meta(&mut st)?; b };
                fs.bdev.zero(fs.block_pos(b), bs)?;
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
        let len = (raw.size() as usize).min(fs.bs());
        let bytes = if raw.fast_symlink(fs.bs()) {
            raw.0[40..40 + len.min(60)].to_vec()
        } else {
            let b = fs.bmap(&self.node, 0, None)?.0;
            if b == 0 { return Err(EIO); }
            fs.read_block(b)?.data()[..len].to_vec()
        };
        let _ = inode;
        String::from_utf8(bytes).map_err(|_| EIO)
    }

    fn mkdir(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        let fs = self.fs().clone();
        let bs = fs.bs();
        let i = fs.new_inode(&dir.sb, dir.ino as u32, vfs::S_IFDIR | (mode & 0o7777), |r| wr16(&mut r.0, 26, 2))?;
        let node = node_of(&i).clone();
        let res = (|| {
            let goal = fs.g.first_data + ((node.ino - 1) / fs.g.ipg) * fs.g.bpg;
            let b = { let mut st = fs.st.lock(); let b = fs.bmap(&node, 0, Some((&mut st, goal)))?.0; fs.flush_meta(&mut st)?; b };
            fs.bdev.zero(fs.block_pos(b), bs)?;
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
        self.fs().remove_entry(&self.node, name)?;
        dir.touch_mc();
        self.sync_raw(dir)?;
        { let mut m = victim.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
        victim.touch_c();
        victim.write_back() // blocks are freed by evict when the last user is gone
    }

    fn rmdir(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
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
        if target.nlink() >= 65000 { return Err(EMLINK); }
        self.link_into(dir, name, target)?;
        target.meta.lock().nlink += 1;
        target.touch_c();
        target.write_back()
    }

    fn rename(&self, odir: &InodeRef, oname: &str, ndir: &InodeRef, nname: &str, flags: u32) -> Result<()> {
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
        st.blocks = self.node.raw.lock().sectors() as u64;
        st.blksize = self.fs().bs() as u64;
        Ok(st)
    }

    fn truncate(&self, inode: &InodeRef, size: u64) -> Result<()> {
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
            let _io = node.io.lock();
            if fs.truncate_blocks(&node, 0).is_err() { crate::serial_println!("[ext2] freeing inode {} failed", node.ino); return; }
            let raw = {
                let mut r = node.raw.lock();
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
        let reserved = rd32(&st.sb, 8) as u64;
        let free = rd32(&st.sb, 12) as u64;
        Ok(StatFs {
            fs_type: EXT2_MAGIC as u64, bsize: self.fs.bs() as u64, blocks: self.fs.g.blocks_count as u64,
            bfree: free, bavail: free.saturating_sub(reserved), files: self.fs.g.inodes_count as u64,
            ffree: rd32(&st.sb, 16) as u64, namelen: 255, flags: 0,
        })
    }

    fn sync(&self, _sb: &SuperBlock, _wait: bool) -> Result<()> {
        if self.fs.ro.load(Ordering::Relaxed) { return Ok(()); }
        { let mut st = self.fs.st.lock(); self.fs.flush_meta(&mut st)?; }
        self.fs.bdev.sync()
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
            if let Some(why) = self.fs.ro_only { crate::serial_println!("[ext2] can't remount read-write: {}", why); return Err(EROFS); }
            if self.fs.bdev.dev.read_only() { return Err(EROFS); }
            self.fs.ro.store(false, Ordering::Relaxed);
            self.fs.set_clean(false)?;
        }
        Ok(())
    }

    fn as_any(&self) -> &dyn core::any::Any { self }
}

impl Ext2Fs {
    /// Set (clean unmount) or clear (mounted read-write) the "cleanly unmounted" state.
    fn set_clean(&self, clean: bool) -> Result<()> {
        if self.ro.load(Ordering::Relaxed) { return Ok(()); }
        let mut st = self.st.lock();
        let s = rd16(&st.sb, 58);
        let s = if clean { s | STATE_VALID } else { s & !STATE_VALID };
        wr16(&mut st.sb, 58, s);
        if !clean {
            let c = rd16(&st.sb, 52);
            wr16(&mut st.sb, 52, c.wrapping_add(1)); // s_mnt_count
            wr32(&mut st.sb, 44, crate::time::unix_seconds() as u32); // s_mtime
        }
        st.meta_dirty = true;
        self.flush_meta(&mut st)?;
        drop(st);
        self.bdev.sync()
    }
}

/// Mount the ext2 filesystem on `dev`. `MS_RDONLY` in `flags` mounts it read-only;
/// read-write fails with EROFS if the device is read-only or the filesystem has
/// features we can only read.
pub fn mount_dev(dev: &Arc<BlockDevice>, flags: u64, source: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
    let bdev = bdev::get(dev);
    let sb = bdev.read(1024, 1024)?.data().to_vec();
    if rd16(&sb, 56) != EXT2_MAGIC { return Err(EINVAL); }
    let rev = rd32(&sb, 76);
    let (compat, incompat, ro_compat) = if rev >= 1 { (rd32(&sb, 92), rd32(&sb, 96), rd32(&sb, 100)) } else { (0, 0, 0) };
    if incompat & !INCOMPAT_FILETYPE != 0 {
        crate::serial_println!("[ext2] {}: unsupported incompatible features {:#x} (ext3 needing recovery / ext4?)", source, incompat);
        return Err(EINVAL);
    }
    let ro_only = if ro_compat & !RO_COMPAT_SUPPORTED != 0 {
        Some("unsupported read-only-compatible features")
    } else if compat & COMPAT_HAS_JOURNAL != 0 {
        Some("has a journal (ext3): no journalling here")
    } else { None };
    let ro = flags & MS_RDONLY != 0;
    if !ro {
        if let Some(why) = ro_only {
            crate::serial_println!("[ext2] {}: refusing read-write mount: {} (RO_COMPAT {:#x})", source, why, ro_compat);
            return Err(EROFS);
        }
        if dev.read_only() { return Err(EROFS); }
    }
    let bs = 1024usize << rd32(&sb, 24);
    if bs > PAGE { return Err(EINVAL); }
    let blocks_count = rd32(&sb, 4);
    let first_data = rd32(&sb, 20);
    let bpg = rd32(&sb, 32);
    let ipg = rd32(&sb, 40);
    if bpg == 0 || ipg == 0 || blocks_count <= first_data { return Err(EINVAL); }
    let inode_size = if rev >= 1 { rd16(&sb, 88) as usize } else { 128 };
    let groups = (blocks_count - first_data).div_ceil(bpg);
    let gdt_block = first_data + 1;
    let mut gdt = Vec::new();
    for i in 0..(groups as usize * 32).div_ceil(bs) {
        gdt.extend_from_slice(bdev.read((gdt_block as u64 + i as u64) * bs as u64, bs)?.data());
    }
    gdt.truncate(groups as usize * 32);
    let g = Geometry { bs, groups, ipg, bpg, first_data, blocks_count, inodes_count: rd32(&sb, 0), inode_size,
                       filetype: incompat & INCOMPAT_FILETYPE != 0, gdt_block };
    let fs = Arc::new(Ext2Fs {
        bdev, g, st: Mutex::new(State { sb, gdt, meta_dirty: false, last_dir_group: 0 }),
        ro: AtomicBool::new(ro), ro_only,
    });
    let vsb = SuperBlock::new(bdev::devno_of(dev), "ext2", EXT2_MAGIC as u64, bs as u32, flags & MS_RDONLY, source, Box::new(Ext2Sb { fs: fs.clone() }));
    let root = fs.iget(&vsb, ROOT_INO)?;
    if !root.is_dir() { return Err(EINVAL); }
    if !ro { fs.set_clean(false)?; }
    Ok((vsb, root))
}

/// The "ext2" filesystem type for mount(2): the source is a block device path
/// (/dev/sdb) or name (sdb).
pub struct Ext2Type;

impl FileSystemType for Ext2Type {
    fn name(&self) -> &'static str { "ext2" }
    fn mount(&self, source: &str, flags: u64, _data: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
        let dev = if source.starts_with('/') {
            let p = vfs::namei::lookup_path(&vfs::current_root(), &vfs::current_cwd(), source, vfs::namei::FOLLOW)?;
            let i = p.inode();
            if i.mode() & vfs::S_IFMT != vfs::S_IFBLK { return Err(ENOTBLK); }
            let rdev = i.meta.lock().rdev;
            bdev::device(rdev).ok_or(ENXIO)?
        } else {
            crate::block::find(source).ok_or(ENOENT)?
        };
        if !matches!(mount_source(&dev), Some(_)) && !dev.read_only() && !crate::block::under_hypervisor() {
            return Err(EPERM);
        }
        let name = alloc::format!("/dev/{}", dev.name());
        mount_dev(&dev, flags, &name)
    }
}

pub static EXT2_TYPE: Ext2Type = Ext2Type;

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
    pub fn total_blocks(&self) -> u32 { self.fs.g.blocks_count }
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
/// 2. a GPT partition whose name is exactly `RUSTOS` (read-only if its disk is, which
///    on real hardware it is unless built with `real-disk-writes`), or
/// 3. under a hypervisor only: a whole writable disk holding ext2 (QEMU's `disk.img`
///    and the test disk are image files). Never on bare metal.
///
/// Nothing else is mounted, read-write or otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MountSource { RamDisk, RustosPartition, EmulatedDisk }

pub fn mount_source(d: &BlockDevice) -> Option<MountSource> {
    match d.kind() {
        DiskKind::Ram => Some(MountSource::RamDisk),
        DiskKind::Partition if d.gpt_name().as_deref() == Some("RUSTOS") => Some(MountSource::RustosPartition),
        DiskKind::Physical if crate::block::under_hypervisor() && !d.read_only() => Some(MountSource::EmulatedDisk),
        _ => None,
    }
}

fn has_ext2(d: &BlockDevice) -> bool {
    let mut sb = vec![0u8; 1024];
    d.read(2, &mut sb).is_ok() && rd16(&sb, 56) == EXT2_MAGIC
}

/// The device /disk should come from, by the rule above (first: RAM disk, then a
/// RUSTOS partition, then an emulated whole disk).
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
    let devs = crate::block::devices();
    for d in &devs {
        if mount_source(d).is_none() && has_ext2(d) {
            crate::serial_println!("[ext2] not mounting {}: not the RAM disk or a RUSTOS partition", d.name());
        }
    }
    let (disk, src) = choose_device(&devs).ok_or("no RAM disk, RUSTOS partition or emulated disk holds ext2")?;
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
    let desc = alloc::format!("{} MiB ext2 \"{}\" on {} ({:?}{}), {} KiB blocks, {} of {} blocks free",
        mb, fs.label(), disk.name(), src, if fs.read_only() { ", read-only" } else { "" },
        fs.block_size() / 1024, fs.free_blocks(), fs.total_blocks());
    if vfs::mount::root_mounted() {
        let target = vfs::namei::lookup_path(&mount::root_path(), &mount::root_path(), "/disk", vfs::namei::FOLLOW)
            .map_err(|_| "no /disk directory")?;
        mount::mount_sb(sb.clone(), root, &target, sb.flags.load(Ordering::Relaxed)).map_err(|_| "cannot mount at /disk")?;
    } else {
        // No namespace (some tests): keep it alive here.
        KEEP.lock().replace((sb.clone(), root));
    }
    *DISK.lock() = Some(Arc::downgrade(&sb));
    Ok(desc)
}

static KEEP: SpinLockNoIrq<Option<(Arc<SuperBlock>, InodeRef)>> = SpinLockNoIrq::new(None);

pub fn mounted() -> bool { DISK.lock().as_ref().and_then(|w| w.upgrade()).is_some() }

/// Run `f` on the filesystem mounted at /disk.
pub fn with<R>(f: impl FnOnce(&mut Ext2) -> Result<R>) -> Result<R> {
    let sb = DISK.lock().as_ref().and_then(|w| w.upgrade()).ok_or(ENOENT)?;
    let mut fs = Ext2::from_sb(sb, false);
    f(&mut fs)
}
