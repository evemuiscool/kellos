//! ext2 filesystem, read/write, on any `BlockDevice`. Mounted at /disk.
//!
//! Supports what `mkfs.ext2` produces by default (revision 1, `filetype` feature, sparse
//! superblocks, any block size): files with direct/indirect/double/triple-indirect
//! blocks, linear directories, inode/block allocation with bitmaps and free counts kept
//! consistent so `e2fsck` is happy. Not supported (yet): hashed-directory indexes (we
//! clear the index flag when we modify a directory, like a non-htree kernel would),
//! symlinks, hard links via link(), journaling (that would be ext3).
use crate::block::{BlockDevice, DiskKind};
use alloc::sync::Arc;
use crate::syscall::errno::*;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use crate::sync::Mutex;
use spin::Once;

pub const ROOT_INO: u32 = 2;
pub const S_IFMT: u16 = 0xF000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;
const EIO: i64 = 5;

const INCOMPAT_FILETYPE: u32 = 0x2;
const INDEX_FL: u32 = 0x1000;

fn rd16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn rd32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn wr16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()) }
fn wr32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()) }

/// An on-disk inode (raw bytes) with accessors for the fields we use.
#[derive(Clone)]
pub struct Inode(Vec<u8>);

impl Inode {
    pub fn mode(&self) -> u16 { rd16(&self.0, 0) }
    pub fn size(&self) -> u64 {
        let lo = rd32(&self.0, 4) as u64;
        if self.is_dir() { lo } else { lo | (rd32(&self.0, 108) as u64) << 32 }
    }
    fn set_size(&mut self, s: u64) {
        wr32(&mut self.0, 4, s as u32);
        if !self.is_dir() { wr32(&mut self.0, 108, (s >> 32) as u32); }
    }
    pub fn mtime(&self) -> u32 { rd32(&self.0, 16) }
    pub fn links(&self) -> u16 { rd16(&self.0, 26) }
    fn set_links(&mut self, n: u16) { wr16(&mut self.0, 26, n) }
    fn sectors(&self) -> u32 { rd32(&self.0, 28) }
    fn set_sectors(&mut self, n: u32) { wr32(&mut self.0, 28, n) }
    fn ptr(&self, i: usize) -> u32 { rd32(&self.0, 40 + 4 * i) }
    fn set_ptr(&mut self, i: usize, v: u32) { wr32(&mut self.0, 40 + 4 * i, v) }
    pub fn is_dir(&self) -> bool { self.mode() & S_IFMT == S_IFDIR }
    fn touch(&mut self) {
        let now = crate::time::unix_seconds() as u32;
        wr32(&mut self.0, 12, now); // ctime
        wr32(&mut self.0, 16, now); // mtime
    }
}

pub struct Ext2 {
    disk: Arc<BlockDevice>,
    /// Mounted read-only (the device refuses writes): every change fails with EROFS.
    ro: bool,
    bs: usize,
    sb: Vec<u8>,
    gdt: Vec<u8>,
    groups: u32,
    ipg: u32,
    bpg: u32,
    first_data: u32,
    blocks_count: u32,
    inode_size: usize,
    cache: BTreeMap<u32, Vec<u8>>,
}

pub struct Stat { pub ino: u32, pub mode: u16, pub size: u64, pub links: u16, pub mtime: u32 }

impl Ext2 {
    pub fn mount(disk: Arc<BlockDevice>) -> Result<Ext2, &'static str> {
        let mut sb = vec![0u8; 1024];
        disk.read_checked(2, &mut sb)?; // superblock lives at byte 1024
        if rd16(&sb, 56) != 0xEF53 { return Err("no ext2 filesystem (bad magic)"); }
        let incompat = if rd32(&sb, 76) >= 1 { rd32(&sb, 96) } else { 0 };
        if incompat & !INCOMPAT_FILETYPE != 0 {
            return Err("filesystem uses unsupported features (ext3/ext4?)");
        }
        let bs = 1024usize << rd32(&sb, 24);
        let blocks_count = rd32(&sb, 4);
        let first_data = rd32(&sb, 20);
        let bpg = rd32(&sb, 32);
        let ipg = rd32(&sb, 40);
        let inode_size = if rd32(&sb, 76) >= 1 { rd16(&sb, 88) as usize } else { 128 };
        let groups = (blocks_count - first_data).div_ceil(bpg);
        let mut fs = Ext2 {
            ro: disk.read_only(), disk, bs, sb, gdt: Vec::new(), groups, ipg, bpg, first_data, blocks_count, inode_size,
            cache: BTreeMap::new(),
        };
        let gdt_blocks = (groups as usize * 32).div_ceil(bs);
        for i in 0..gdt_blocks {
            let b = fs.read_block(first_data + 1 + i as u32).map_err(|_| "cannot read group descriptors")?;
            fs.gdt.extend_from_slice(&b);
        }
        Ok(fs)
    }

    pub fn block_size(&self) -> usize { self.bs }
    pub fn read_only(&self) -> bool { self.ro }
    fn writable(&self) -> Result<(), i64> { if self.ro { Err(EROFS) } else { Ok(()) } }
    pub fn free_blocks(&self) -> u32 { rd32(&self.sb, 12) }
    pub fn total_blocks(&self) -> u32 { self.blocks_count }
    pub fn label(&self) -> String {
        let raw = &self.sb[120..136];
        String::from_utf8_lossy(&raw[..raw.iter().position(|&b| b == 0).unwrap_or(16)]).into()
    }

    // ---------------- block I/O ----------------

    fn read_block(&mut self, b: u32) -> Result<Vec<u8>, i64> {
        if let Some(d) = self.cache.get(&b) { return Ok(d.clone()); }
        let mut buf = vec![0u8; self.bs];
        let spb = (self.bs / 512) as u32;
        self.disk.read_checked(b as u64 * spb as u64, &mut buf).map_err(|_| EIO)?;
        if self.cache.len() > 2048 { self.cache.clear(); }
        self.cache.insert(b, buf.clone());
        Ok(buf)
    }

    /// Write-through: the disk is always up to date.
    fn write_block(&mut self, b: u32, data: &[u8]) -> Result<(), i64> {
        self.writable()?;
        let spb = (self.bs / 512) as u32;
        self.disk.write(b as u64 * spb as u64, data).map_err(|_| EIO)?;
        self.cache.insert(b, data.to_vec());
        Ok(())
    }

    fn flush_meta(&mut self) -> Result<(), i64> {
        wr32(&mut self.sb, 48, crate::time::unix_seconds() as u32); // s_wtime
        self.disk.write(2, &self.sb).map_err(|_| EIO)?;
        let gdt = self.gdt.clone();
        for (i, chunk) in gdt.chunks(self.bs).enumerate() {
            self.write_block(self.first_data + 1 + i as u32, chunk)?;
        }
        Ok(())
    }

    fn gd(&self, g: u32, off: usize) -> u32 { rd32(&self.gdt, g as usize * 32 + off) }
    fn gd16(&self, g: u32, off: usize) -> u16 { rd16(&self.gdt, g as usize * 32 + off) }
    fn set_gd16(&mut self, g: u32, off: usize, v: u16) { wr16(&mut self.gdt, g as usize * 32 + off, v) }

    // ---------------- inodes ----------------

    fn inode_loc(&self, ino: u32) -> (u32, usize) {
        let g = (ino - 1) / self.ipg;
        let idx = ((ino - 1) % self.ipg) as usize;
        let table = self.gd(g, 8);
        let byte = idx * self.inode_size;
        (table + (byte / self.bs) as u32, byte % self.bs)
    }

    pub fn read_inode(&mut self, ino: u32) -> Result<Inode, i64> {
        if ino == 0 || ino > self.ipg * self.groups { return Err(EIO); }
        let (b, off) = self.inode_loc(ino);
        let blk = self.read_block(b)?;
        Ok(Inode(blk[off..off + self.inode_size].to_vec()))
    }

    fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<(), i64> {
        crate::fs::exec_cache_forget(ino); // contents, size or existence may be changing
        let (b, off) = self.inode_loc(ino);
        let mut blk = self.read_block(b)?;
        blk[off..off + self.inode_size].copy_from_slice(&inode.0);
        self.write_block(b, &blk)
    }

    // ---------------- allocation ----------------

    fn alloc_bit(&mut self, inode_bitmap: bool, is_dir: bool) -> Result<u32, i64> {
        let (count_off, per_group, sb_off) = if inode_bitmap { (14, self.ipg, 16) } else { (12, self.bpg, 12) };
        for g in 0..self.groups {
            if self.gd16(g, count_off) == 0 { continue; }
            let bm_block = self.gd(g, if inode_bitmap { 4 } else { 0 });
            let mut bm = self.read_block(bm_block)?;
            let limit = if inode_bitmap { per_group } else { per_group.min(self.blocks_count - self.first_data - g * self.bpg) };
            let Some(bit) = (0..limit).find(|&i| bm[(i / 8) as usize] & (1 << (i % 8)) == 0) else { continue };
            bm[(bit / 8) as usize] |= 1 << (bit % 8);
            self.write_block(bm_block, &bm)?;
            let c = self.gd16(g, count_off);
            self.set_gd16(g, count_off, c - 1);
            if is_dir { let d = self.gd16(g, 16); self.set_gd16(g, 16, d + 1); }
            let total = rd32(&self.sb, sb_off);
            wr32(&mut self.sb, sb_off, total - 1);
            self.flush_meta()?;
            return Ok(if inode_bitmap { g * self.ipg + bit + 1 } else { self.first_data + g * self.bpg + bit });
        }
        Err(ENOSPC)
    }

    fn free_bit(&mut self, inode_bitmap: bool, n: u32, is_dir: bool) -> Result<(), i64> {
        let (g, bit) = if inode_bitmap { ((n - 1) / self.ipg, (n - 1) % self.ipg) }
                       else { ((n - self.first_data) / self.bpg, (n - self.first_data) % self.bpg) };
        let bm_block = self.gd(g, if inode_bitmap { 4 } else { 0 });
        let mut bm = self.read_block(bm_block)?;
        bm[(bit / 8) as usize] &= !(1 << (bit % 8));
        self.write_block(bm_block, &bm)?;
        let (count_off, sb_off) = if inode_bitmap { (14, 16) } else { (12, 12) };
        let c = self.gd16(g, count_off);
        self.set_gd16(g, count_off, c + 1);
        if is_dir { let d = self.gd16(g, 16); self.set_gd16(g, 16, d - 1); }
        let total = rd32(&self.sb, sb_off);
        wr32(&mut self.sb, sb_off, total + 1);
        self.flush_meta()
    }

    fn alloc_block(&mut self) -> Result<u32, i64> {
        let b = self.alloc_bit(false, false)?;
        let zero = vec![0u8; self.bs];
        self.write_block(b, &zero)?;
        Ok(b)
    }

    // ---------------- block mapping ----------------

    /// Physical block for file block `idx` (0 = hole). With `alloc`, fills holes,
    /// allocating indirect blocks as needed; the caller must write the inode back.
    fn bmap(&mut self, inode: &mut Inode, idx: u64, alloc: bool) -> Result<u32, i64> {
        let per = (self.bs / 4) as u64;
        let spb = (self.bs / 512) as u32;
        let (slot, depth, mut rel) = if idx < 12 {
            (idx as usize, 0, 0)
        } else if idx - 12 < per {
            (12, 1, idx - 12)
        } else if idx - 12 - per < per * per {
            (13, 2, idx - 12 - per)
        } else if idx - 12 - per - per * per < per * per * per {
            (14, 3, idx - 12 - per - per * per)
        } else {
            return Err(EINVAL); // beyond the largest ext2 file
        };
        let mut blk = inode.ptr(slot);
        if blk == 0 {
            if !alloc { return Ok(0); }
            blk = self.alloc_block()?;
            inode.set_ptr(slot, blk);
            inode.set_sectors(inode.sectors() + spb);
        }
        for level in (0..depth).rev() {
            let span = per.pow(level);
            let i = (rel / span) as usize;
            rel %= span;
            let mut table = self.read_block(blk)?;
            let mut next = rd32(&table, i * 4);
            if next == 0 {
                if !alloc { return Ok(0); }
                next = self.alloc_block()?;
                wr32(&mut table, i * 4, next);
                self.write_block(blk, &table)?;
                inode.set_sectors(inode.sectors() + spb);
            }
            blk = next;
        }
        Ok(blk)
    }

    fn free_tree(&mut self, blk: u32, depth: u32) -> Result<(), i64> {
        if blk == 0 { return Ok(()); }
        if depth > 0 {
            let table = self.read_block(blk)?;
            for i in 0..self.bs / 4 {
                let e = rd32(&table, i * 4);
                if e != 0 { self.free_tree(e, depth - 1)?; }
            }
        }
        self.free_bit(false, blk, false)
    }

    /// Free all of a file's blocks and set its size to 0.
    fn truncate_inode(&mut self, inode: &mut Inode) -> Result<(), i64> {
        for i in 0..15 {
            let depth = if i < 12 { 0 } else { i as u32 - 11 };
            let b = inode.ptr(i);
            self.free_tree(b, depth)?;
            inode.set_ptr(i, 0);
        }
        inode.set_sectors(0);
        inode.set_size(0);
        Ok(())
    }

    // ---------------- file data ----------------

    pub fn read(&mut self, ino: u32, offset: u64, out: &mut [u8]) -> Result<usize, i64> {
        let mut inode = self.read_inode(ino)?;
        let size = inode.size();
        if offset >= size { return Ok(0); }
        let n = (out.len() as u64).min(size - offset) as usize;
        let bs = self.bs as u64;
        let mut done = 0;
        while done < n {
            let pos = offset + done as u64;
            let in_block = (pos % bs) as usize;
            let len = (self.bs - in_block).min(n - done);
            let b = self.bmap(&mut inode, pos / bs, false)?;
            if b == 0 {
                out[done..done + len].fill(0); // hole
            } else if in_block == 0 && len == self.bs && n - done >= 2 * self.bs {
                // Bulk read (e.g. loading an executable): find the run of physically
                // contiguous blocks and read it straight into `out` with one disk
                // command, bypassing the block cache (the disk is always up to date:
                // writes go through).
                let max = ((n - done) / self.bs).min(64);
                let mut run = 1;
                while run < max && self.bmap(&mut inode, pos / bs + run as u64, false)? == b + run as u32 { run += 1; }
                let bytes = run * self.bs;
                let spb = (self.bs / 512) as u32;
                self.disk.read_checked(b as u64 * spb as u64, &mut out[done..done + bytes]).map_err(|_| EIO)?;
                done += bytes;
                continue;
            } else {
                let blk = self.read_block(b)?;
                out[done..done + len].copy_from_slice(&blk[in_block..in_block + len]);
            }
            done += len;
        }
        Ok(n)
    }

    pub fn write(&mut self, ino: u32, offset: u64, data: &[u8]) -> Result<usize, i64> {
        self.writable()?;
        let mut inode = self.read_inode(ino)?;
        let bs = self.bs as u64;
        let mut done = 0;
        let result = (|| {
            while done < data.len() {
                let pos = offset + done as u64;
                let in_block = (pos % bs) as usize;
                let len = (self.bs - in_block).min(data.len() - done);
                let b = self.bmap(&mut inode, pos / bs, true)?;
                let mut blk = if len == self.bs { vec![0u8; self.bs] } else { self.read_block(b)? };
                blk[in_block..in_block + len].copy_from_slice(&data[done..done + len]);
                self.write_block(b, &blk)?;
                done += len;
            }
            Ok(())
        })();
        // Even on ENOSPC, record what was written.
        let end = offset + done as u64;
        if end > inode.size() { inode.set_size(end); }
        inode.touch();
        self.write_inode(ino, &inode)?;
        result.map(|_| done)
    }

    pub fn truncate(&mut self, ino: u32) -> Result<(), i64> {
        self.writable()?;
        let mut inode = self.read_inode(ino)?;
        self.truncate_inode(&mut inode)?;
        inode.touch();
        self.write_inode(ino, &inode)
    }

    /// Set a file's length (shrinking keeps the first `len` bytes; growing leaves a hole).
    pub fn truncate_to(&mut self, ino: u32, len: u64) -> Result<(), i64> {
        self.writable()?;
        let size = self.read_inode(ino)?.size();
        if len == size { return Ok(()); }
        if len > size {
            let mut inode = self.read_inode(ino)?;
            inode.set_size(len);
            inode.touch();
            return self.write_inode(ino, &inode);
        }
        let mut keep = vec![0u8; len as usize];
        self.read(ino, 0, &mut keep)?;
        self.truncate(ino)?;
        if !keep.is_empty() { self.write(ino, 0, &keep)?; }
        Ok(())
    }

    pub fn read_all(&mut self, ino: u32) -> Result<Vec<u8>, i64> {
        let size = self.read_inode(ino)?.size() as usize;
        let mut v = vec![0u8; size];
        self.read(ino, 0, &mut v)?;
        Ok(v)
    }

    pub fn stat(&mut self, ino: u32) -> Result<Stat, i64> {
        let i = self.read_inode(ino)?;
        Ok(Stat { ino, mode: i.mode(), size: i.size(), links: i.links(), mtime: i.mtime() })
    }

    pub fn is_dir(&mut self, ino: u32) -> Result<bool, i64> { Ok(self.read_inode(ino)?.is_dir()) }

    // ---------------- directories ----------------

    /// (name, inode, file type) for every entry, including "." and "..".
    pub fn dir_entries(&mut self, dir: u32) -> Result<Vec<(String, u32, u8)>, i64> {
        let mut inode = self.read_inode(dir)?;
        if !inode.is_dir() { return Err(ENOTDIR); }
        let mut out = Vec::new();
        for bi in 0..inode.size().div_ceil(self.bs as u64) {
            let b = self.bmap(&mut inode, bi, false)?;
            if b == 0 { continue; }
            let blk = self.read_block(b)?;
            let mut pos = 0;
            while pos + 8 <= self.bs {
                let ino = rd32(&blk, pos);
                let rec = rd16(&blk, pos + 4) as usize;
                let nlen = blk[pos + 6] as usize;
                if rec < 8 || pos + rec > self.bs { break; } // corrupt: stop
                if ino != 0 && pos + 8 + nlen <= self.bs {
                    let name = String::from_utf8_lossy(&blk[pos + 8..pos + 8 + nlen]).into();
                    out.push((name, ino, blk[pos + 7]));
                }
                pos += rec;
            }
        }
        Ok(out)
    }

    pub fn lookup(&mut self, dir: u32, name: &str) -> Result<u32, i64> {
        self.dir_entries(dir)?.into_iter().find(|(n, _, _)| n == name).map(|(_, i, _)| i).ok_or(ENOENT)
    }

    /// Resolve path components from the filesystem root.
    pub fn walk(&mut self, parts: &[String]) -> Result<u32, i64> {
        let mut ino = ROOT_INO;
        for p in parts {
            if !self.is_dir(ino)? { return Err(ENOTDIR); }
            ino = self.lookup(ino, p)?;
        }
        Ok(ino)
    }

    fn add_entry(&mut self, dir: u32, name: &str, ino: u32, ftype: u8) -> Result<(), i64> {
        if name.is_empty() || name.len() > 255 { return Err(EINVAL); }
        let need = (8 + name.len() + 3) & !3;
        let mut dinode = self.read_inode(dir)?;
        let flags = rd32(&dinode.0, 32);
        if flags & INDEX_FL != 0 { wr32(&mut dinode.0, 32, flags & !INDEX_FL); }
        let write_entry = |blk: &mut [u8], pos: usize, rec: usize| {
            wr32(blk, pos, ino);
            wr16(blk, pos + 4, rec as u16);
            blk[pos + 6] = name.len() as u8;
            blk[pos + 7] = ftype;
            blk[pos + 8..pos + 8 + name.len()].copy_from_slice(name.as_bytes());
        };
        let nblocks = dinode.size().div_ceil(self.bs as u64);
        for bi in 0..nblocks {
            let b = self.bmap(&mut dinode, bi, false)?;
            if b == 0 { continue; }
            let mut blk = self.read_block(b)?;
            let mut pos = 0;
            while pos + 8 <= self.bs {
                let e_ino = rd32(&blk, pos);
                let rec = rd16(&blk, pos + 4) as usize;
                if rec < 8 || pos + rec > self.bs { break; }
                let used = if e_ino == 0 { 0 } else { (8 + blk[pos + 6] as usize + 3) & !3 };
                if rec - used >= need {
                    if e_ino == 0 {
                        write_entry(&mut blk, pos, rec);
                    } else {
                        wr16(&mut blk, pos + 4, used as u16);
                        write_entry(&mut blk, pos + used, rec - used);
                    }
                    self.write_block(b, &blk)?;
                    dinode.touch();
                    return self.write_inode(dir, &dinode);
                }
                pos += rec;
            }
        }
        // No room: append a block to the directory.
        let b = self.bmap(&mut dinode, nblocks, true)?;
        let mut blk = vec![0u8; self.bs];
        write_entry(&mut blk, 0, self.bs);
        self.write_block(b, &blk)?;
        dinode.set_size((nblocks + 1) * self.bs as u64);
        dinode.touch();
        self.write_inode(dir, &dinode)
    }

    fn remove_entry(&mut self, dir: u32, name: &str) -> Result<u32, i64> {
        let mut dinode = self.read_inode(dir)?;
        let flags = rd32(&dinode.0, 32);
        if flags & INDEX_FL != 0 { wr32(&mut dinode.0, 32, flags & !INDEX_FL); }
        for bi in 0..dinode.size().div_ceil(self.bs as u64) {
            let b = self.bmap(&mut dinode, bi, false)?;
            if b == 0 { continue; }
            let mut blk = self.read_block(b)?;
            let (mut pos, mut prev) = (0usize, None::<usize>);
            while pos + 8 <= self.bs {
                let e_ino = rd32(&blk, pos);
                let rec = rd16(&blk, pos + 4) as usize;
                if rec < 8 || pos + rec > self.bs { break; }
                let nlen = blk[pos + 6] as usize;
                if e_ino != 0 && &blk[pos + 8..pos + 8 + nlen] == name.as_bytes() {
                    match prev {
                        Some(p) => { let pr = rd16(&blk, p + 4) as usize; wr16(&mut blk, p + 4, (pr + rec) as u16); }
                        None => wr32(&mut blk, pos, 0),
                    }
                    self.write_block(b, &blk)?;
                    dinode.touch();
                    self.write_inode(dir, &dinode)?;
                    return Ok(e_ino);
                }
                prev = Some(pos);
                pos += rec;
            }
        }
        Err(ENOENT)
    }

    fn new_inode(mode: u16, links: u16, size: usize) -> Inode {
        let mut i = Inode(vec![0u8; size]);
        wr16(&mut i.0, 0, mode);
        let now = crate::time::unix_seconds() as u32;
        wr32(&mut i.0, 8, now);
        i.touch();
        i.set_links(links);
        i
    }

    pub fn create(&mut self, dir: u32, name: &str, perm: u16) -> Result<u32, i64> {
        self.writable()?;
        if !self.is_dir(dir)? { return Err(ENOTDIR); }
        if self.lookup(dir, name).is_ok() { return Err(EEXIST); }
        let ino = self.alloc_bit(true, false)?;
        self.write_inode(ino, &Self::new_inode(S_IFREG | (perm & 0o7777), 1, self.inode_size))?;
        if let Err(e) = self.add_entry(dir, name, ino, 1) {
            self.free_bit(true, ino, false)?;
            return Err(e);
        }
        Ok(ino)
    }

    pub fn mkdir(&mut self, parent: u32, name: &str) -> Result<u32, i64> {
        self.writable()?;
        if !self.is_dir(parent)? { return Err(ENOTDIR); }
        if self.lookup(parent, name).is_ok() { return Err(EEXIST); }
        let ino = self.alloc_bit(true, true)?;
        let b = self.alloc_block()?;
        let mut blk = vec![0u8; self.bs];
        wr32(&mut blk, 0, ino); wr16(&mut blk, 4, 12); blk[6] = 1; blk[7] = 2; blk[8] = b'.';
        wr32(&mut blk, 12, parent); wr16(&mut blk, 16, (self.bs - 12) as u16); blk[18] = 2; blk[19] = 2;
        blk[20] = b'.'; blk[21] = b'.';
        self.write_block(b, &blk)?;
        let mut inode = Self::new_inode(S_IFDIR | 0o755, 2, self.inode_size);
        inode.set_ptr(0, b);
        inode.set_sectors((self.bs / 512) as u32);
        inode.set_size(self.bs as u64);
        self.write_inode(ino, &inode)?;
        self.add_entry(parent, name, ino, 2)?;
        let mut p = self.read_inode(parent)?;
        p.set_links(p.links() + 1);
        self.write_inode(parent, &p)?;
        Ok(ino)
    }

    pub fn unlink(&mut self, dir: u32, name: &str) -> Result<(), i64> {
        self.writable()?;
        let ino = self.lookup(dir, name)?;
        let mut inode = self.read_inode(ino)?;
        if inode.is_dir() { return Err(EISDIR); }
        self.remove_entry(dir, name)?;
        inode.set_links(inode.links().saturating_sub(1));
        if inode.links() == 0 {
            self.truncate_inode(&mut inode)?;
            wr32(&mut inode.0, 20, crate::time::unix_seconds() as u32); // dtime
            self.write_inode(ino, &inode)?;
            self.free_bit(true, ino, false)?;
        } else {
            self.write_inode(ino, &inode)?;
        }
        Ok(())
    }

    pub fn inodes(&self) -> (u32, u32) { (rd32(&self.sb, 0), rd32(&self.sb, 16)) }

    /// Point a directory's ".." entry at `parent`.
    fn set_dotdot(&mut self, dir: u32, parent: u32) -> Result<(), i64> {
        let mut inode = self.read_inode(dir)?;
        let b = self.bmap(&mut inode, 0, false)?;
        if b == 0 { return Err(EIO); }
        let mut blk = self.read_block(b)?;
        let mut pos = 0;
        while pos + 8 <= self.bs {
            let rec = rd16(&blk, pos + 4) as usize;
            if rec < 8 { break; }
            if blk[pos + 6] == 2 && &blk[pos + 8..pos + 10] == b".." {
                wr32(&mut blk, pos, parent);
                return self.write_block(b, &blk);
            }
            pos += rec;
        }
        Err(EIO)
    }

    pub fn rename(&mut self, od: u32, oname: &str, nd: u32, nname: &str) -> Result<(), i64> {
        self.writable()?;
        if oname == "." || oname == ".." || nname == "." || nname == ".." { return Err(EINVAL); }
        let ino = self.lookup(od, oname)?;
        let is_dir = self.is_dir(ino)?;
        if is_dir {
            // Refuse to move a directory inside itself: walk up from the new parent.
            let mut up = nd;
            for _ in 0..256 {
                if up == ino { return Err(EINVAL); }
                if up == ROOT_INO { break; }
                up = self.lookup(up, "..")?;
            }
        }
        if let Ok(existing) = self.lookup(nd, nname) {
            if existing == ino { return Ok(()); }
            match (is_dir, self.is_dir(existing)?) {
                (true, true) => self.rmdir(nd, nname)?,
                (false, false) => self.unlink(nd, nname)?,
                (true, false) => return Err(ENOTDIR),
                (false, true) => return Err(EISDIR),
            }
        }
        self.add_entry(nd, nname, ino, if is_dir { 2 } else { 1 })?;
        self.remove_entry(od, oname)?;
        if is_dir && od != nd {
            self.set_dotdot(ino, nd)?;
            let mut o = self.read_inode(od)?; o.set_links(o.links() - 1); self.write_inode(od, &o)?;
            let mut n = self.read_inode(nd)?; n.set_links(n.links() + 1); self.write_inode(nd, &n)?;
        }
        Ok(())
    }

    pub fn rmdir(&mut self, parent: u32, name: &str) -> Result<(), i64> {
        self.writable()?;
        if name == "." || name == ".." { return Err(EINVAL); }
        let ino = self.lookup(parent, name)?;
        let mut inode = self.read_inode(ino)?;
        if !inode.is_dir() { return Err(ENOTDIR); }
        if self.dir_entries(ino)?.iter().any(|(n, _, _)| n != "." && n != "..") { return Err(ENOTEMPTY); }
        self.remove_entry(parent, name)?;
        self.truncate_inode(&mut inode)?;
        inode.set_links(0);
        wr32(&mut inode.0, 20, crate::time::unix_seconds() as u32);
        self.write_inode(ino, &inode)?;
        self.free_bit(true, ino, true)?;
        let mut p = self.read_inode(parent)?;
        p.set_links(p.links() - 1);
        self.write_inode(parent, &p)
    }
}

static DISK: Once<Mutex<Ext2>> = Once::new();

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
    d.read(2, &mut sb).is_ok() && rd16(&sb, 56) == 0xEF53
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

static MOUNTED: Once<(String, bool)> = Once::new();

/// Find the data disk and mount it at /disk (see `MountSource`). Returns a description
/// for the log.
pub fn init() -> Result<String, &'static str> {
    crate::block::probe();
    let devs = crate::block::devices();
    for d in &devs {
        if mount_source(d).is_none() && has_ext2(d) {
            crate::serial_println!("[ext2] not mounting {}: not the RAM disk or a RUSTOS partition", d.name());
        }
    }
    let (disk, src) = choose_device(&devs).ok_or("no RAM disk, RUSTOS partition or emulated disk holds ext2")?;
    let fs = Ext2::mount(disk.clone())?;
    let mb = disk.sectors() * 512 >> 20;
    let desc = alloc::format!("{} MiB ext2 \"{}\" on {} ({:?}{}), {} KiB blocks, {} of {} blocks free",
        mb, fs.label(), disk.name(), src, if fs.read_only() { ", read-only" } else { "" },
        fs.block_size() / 1024, fs.free_blocks(), fs.total_blocks());
    MOUNTED.call_once(|| (disk.name(), fs.read_only()));
    DISK.call_once(|| Mutex::new(fs));
    Ok(desc)
}

/// (device name, read-only) of /disk.
pub fn mount_info() -> Option<(String, bool)> { MOUNTED.get().cloned() }

pub fn mounted() -> bool { DISK.get().is_some() }

pub fn with<R>(f: impl FnOnce(&mut Ext2) -> Result<R, i64>) -> Result<R, i64> {
    let disk = DISK.get().ok_or(ENOENT)?;
    let mut fs = disk.lock();
    f(&mut fs)
}
