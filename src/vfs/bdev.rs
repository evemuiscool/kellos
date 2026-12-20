//! Block devices in the VFS: the buffer cache (each block device's page cache, used by
//! filesystems for their metadata) and block-device files (/dev/sda, read-only).
//!
//! The buffer cache is a page cache like any file's: page `i` holds device bytes
//! `[4096 i, 4096 (i+1))`. Filesystem blocks (512 B .. 4 KiB, aligned) never straddle a
//! page. Changes mark only the 512-byte sectors they touch dirty, and writeback writes
//! only those, so a 1 KiB bitmap block change writes 1 KiB, not the page.
//!
//! Block-device files (/dev/ahci0p2) read through here too, and may be written when the
//! device is writable, not mounted and not in use as swap (mkswap, dd to a raw disk).
//!
//! File data does not go through here: filesystems read and write it directly from the
//! file's own page cache. A block that stops being metadata (freed) must have its
//! dirty sectors here dropped (`discard`), or a late writeback would overwrite whatever
//! the block holds next; a block that becomes metadata is initialised here (`zero`), so
//! a stale cached copy is never read.
use super::file::{File, FileOps};
use super::pagecache::{AddressSpace, AddressSpaceOps, PageRef, PAGE};
use super::Result;
use crate::block::BlockDevice;
use crate::page;
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

pub const BLOCK_MAJOR: u32 = 8;

pub struct Bdev {
    pub dev: Arc<BlockDevice>,
    pub mapping: Arc<AddressSpace>,
}

struct BdevAops { dev: Arc<BlockDevice> }

impl AddressSpaceOps for BdevAops {
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()> {
        let total = self.dev.sectors();
        for (i, b) in bufs.iter_mut().enumerate() {
            let lba = (start + i as u64) * 8;
            b.fill(0);
            if lba >= total { continue; }
            let n = (total - lba).min(8) as usize;
            self.dev.read(lba, &mut b[..n * 512]).map_err(|_| EIO)?;
        }
        Ok(())
    }

    fn writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        // Runs of dirty sectors, merged across page boundaries.
        let mut run: Option<(u64, Vec<u8>)> = None;
        let mut res = Ok(());
        let mut flush = |run: &mut Option<(u64, Vec<u8>)>| {
            if let Some((lba, data)) = run.take() {
                if self.dev.write(lba, &data).is_err() { res = Err(EIO); }
            }
        };
        for (i, (b, &m)) in bufs.iter().zip(masks).enumerate() {
            for s in 0..8u64 {
                let lba = (start + i as u64) * 8 + s;
                if m & (1 << s) == 0 || lba >= self.dev.sectors() { flush(&mut run); continue; }
                let bytes = &b[s as usize * 512..(s as usize + 1) * 512];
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

/// One `Bdev` per block device, shared by everyone using it.
static BDEVS: SpinLockNoIrq<Vec<(usize, Weak<Bdev>)>> = SpinLockNoIrq::new(Vec::new());

/// The buffer cache of `dev`.
pub fn get(dev: &Arc<BlockDevice>) -> Arc<Bdev> {
    let key = Arc::as_ptr(dev) as usize;
    let mut l = BDEVS.lock();
    l.retain(|(_, w)| w.strong_count() > 0);
    if let Some(b) = l.iter().find(|(k, _)| *k == key).and_then(|(_, w)| w.upgrade()) { return b; }
    let b = Arc::new(Bdev { dev: dev.clone(), mapping: AddressSpace::new_raw(key, alloc::boxed::Box::new(BdevAops { dev: dev.clone() })) });
    l.push((key, Arc::downgrade(&b)));
    b
}

/// A cached block: `len` bytes at `off` in a buffer-cache page.
pub struct Buf { page: PageRef, off: usize, len: usize }

impl Buf {
    pub fn data(&self) -> &[u8] { &self.page.bytes()[self.off..self.off + self.len] }
}

impl Bdev {
    fn split(pos: u64, len: usize) -> (u64, usize) {
        let off = (pos % PAGE as u64) as usize;
        assert!(off + len <= PAGE, "buffer straddles a page");
        (pos / PAGE as u64, off)
    }

    /// The `len` bytes at device byte `pos` (read from disk if not cached).
    pub fn read(&self, pos: u64, len: usize) -> Result<Buf> {
        let (idx, off) = Self::split(pos, len);
        let page = self.mapping.read_page(idx, false)?;
        Ok(Buf { page, off, len })
    }

    /// Change the `len` bytes at `pos` with `f`, marking them dirty.
    pub fn modify<R>(&self, pos: u64, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Result<R> {
        let (idx, off) = Self::split(pos, len);
        let page = self.mapping.read_page(idx, false)?;
        page.page().lock();
        let r = f(&mut page.bytes()[off..off + len]);
        self.mapping.set_dirty(&page, page::sectors_for(off, off + len));
        page.page().unlock();
        Ok(r)
    }

    /// Fill the `len` bytes at `pos` with zeros (a block becoming metadata): no read if
    /// the block covers the page.
    pub fn zero(&self, pos: u64, len: usize) -> Result<()> {
        let (idx, off) = Self::split(pos, len);
        let page = self.mapping.grab_for_write(idx, off, off + len, false)?;
        page.bytes()[off..off + len].fill(0);
        self.mapping.set_dirty(&page, page::sectors_for(off, off + len));
        page.page().unlock();
        Ok(())
    }

    /// Like `modify`, but nothing is marked dirty: a journalled change, which must not
    /// reach its home before its transaction commits. The block comes back with it:
    /// the caller keeps it until then, which keeps the (clean) page in the cache.
    pub fn modify_held<R>(&self, pos: u64, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> Result<(R, Buf)> {
        let (idx, off) = Self::split(pos, len);
        let page = self.mapping.read_page(idx, false)?;
        page.page().lock();
        let r = f(&mut page.bytes()[off..off + len]);
        page.page().unlock();
        Ok((r, Buf { page, off, len }))
    }

    /// `zero` for a journalled block: not marked dirty, and returned to be held (as in
    /// `modify_held`).
    pub fn zero_held(&self, pos: u64, len: usize) -> Result<Buf> {
        let (idx, off) = Self::split(pos, len);
        let page = self.mapping.grab_for_write(idx, off, off + len, false)?;
        page.bytes()[off..off + len].fill(0);
        page.page().set(page::PG_UPTODATE);
        page.page().unlock();
        Ok(Buf { page, off, len })
    }

    /// Mark the `len` bytes at `pos` dirty (a committed journalled change: writeback
    /// takes it home).
    pub fn mark_dirty(&self, pos: u64, len: usize) -> Result<()> {
        let (idx, off) = Self::split(pos, len);
        let page = self.mapping.read_page(idx, false)?;
        page.page().lock();
        self.mapping.set_dirty(&page, page::sectors_for(off, off + len));
        page.page().unlock();
        Ok(())
    }

    /// Bytes written to the device behind the cache's back (the journal): a cached copy
    /// is updated (not dirtied), so later reads see them.
    pub fn update_cached(&self, pos: u64, data: &[u8]) {
        let (idx, off) = Self::split(pos, data.len());
        let Some(page) = self.mapping.find_get_page(idx) else { return };
        page.page().lock();
        if page.page().test(page::PG_UPTODATE) { page.bytes()[off..off + data.len()].copy_from_slice(data); }
        page.page().unlock();
    }

    /// Forget unwritten changes to the `len` bytes at `pos` (the block was freed).
    pub fn discard(&self, pos: u64, len: usize) {
        let (idx, off) = Self::split(pos, len);
        self.mapping.discard_sectors(idx, page::sectors_for(off, off + len));
    }

    /// Write back every dirty buffer.
    pub fn sync(&self) -> Result<()> { self.mapping.writeback() }

    /// Flush the device's write cache: every write that has completed is durable.
    /// (Not the buffers: `sync` first for those.)
    pub fn flush(&self) -> Result<()> { self.dev.flush().map_err(|_| EIO) }
}

// ---------------- block device files ----------------

const BLKROGET: u64 = 0x125E;
const BLKRRPART: u64 = 0x125F;
const BLKGETSIZE: u64 = 0x1260;
const BLKFLSBUF: u64 = 0x1261;
const BLKSSZGET: u64 = 0x1268;
const BLKIOMIN: u64 = 0x1278;
const BLKIOOPT: u64 = 0x1279;
const BLKALIGNOFF: u64 = 0x127A;
const BLKPBSZGET: u64 = 0x127B;
const BLKDISCARDZEROES: u64 = 0x127C;
const BLKGETSIZE64: u64 = 0x80081272;
const HDIO_GETGEO: u64 = 0x0301;
/// Kellos's own: make this whole disk writable (`BlockDevice::unlock`; only on an
/// installer boot image). _IO('K', 0x01).
pub const KELLOS_BLKUNLOCK: u64 = 0x4B01;

/// A partition's first sector on its disk (from the device name's index and the table).
fn partition_start(dev: &Arc<BlockDevice>) -> Option<u64> {
    let disk = dev.disk()?;
    let idx: u32 = dev.name().rsplit_once("-part")?.1.parse().ok()?;
    crate::block::scan_partitions(disk).ok()?.into_iter().find(|p| p.index == idx).map(|p| p.start)
}

/// /dev/sda etc.: the device's bytes, through the buffer cache. Writable only if the
/// device is (block.rs's policy), nothing is mounted from it and it isn't swap.
struct BdevFile(Arc<Bdev>);

impl FileOps for BdevFile {
    fn read(&self, _f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> {
        let size = self.0.dev.sectors() * 512;
        let n = self.0.mapping.read(size, *pos, buf)?;
        *pos += n as u64;
        Ok(n)
    }
    fn write(&self, _f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> {
        let dev = &self.0.dev;
        if dev.read_only() { return Err(EROFS); }
        let devno = devno_of(dev);
        if super::mount::mounts().iter().any(|m| m.sb.dev == devno) { return Err(EBUSY); }
        if crate::mm::swap::is_swap_device(dev) { return Err(ETXTBSY); }
        let size = dev.sectors() * 512;
        if buf.is_empty() { return Ok(0); }
        if *pos >= size { return Err(ENOSPC); }
        let mut done = 0;
        while done < buf.len() && *pos < size {
            let off = (*pos % PAGE as u64) as usize;
            let n = (PAGE - off).min(buf.len() - done).min((size - *pos) as usize);
            if let Err(e) = self.0.modify(*pos, n, |b| b.copy_from_slice(&buf[done..done + n])) {
                if done == 0 { return Err(e); }
                break;
            }
            done += n;
            *pos += n as u64;
        }
        super::pagecache::balance_dirty(&self.0.mapping);
        Ok(done)
    }
    fn fsync(&self, _f: &File, _datasync: bool) -> Result<()> {
        self.0.sync()?;
        self.0.flush()
    }
    fn llseek(&self, _f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        let size = (self.0.dev.sectors() * 512) as i64;
        let new = match whence {
            super::file::SEEK_SET => off,
            super::file::SEEK_CUR => (*pos as i64).checked_add(off).ok_or(EINVAL)?,
            super::file::SEEK_END => size.checked_add(off).ok_or(EINVAL)?,
            _ => return Err(EINVAL),
        };
        if new < 0 { return Err(EINVAL); }
        *pos = new as u64;
        Ok(*pos)
    }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let dev = &self.0.dev;
        match cmd {
            BLKGETSIZE64 => { crate::syscall::write_user(arg, dev.sectors() * 512)?; Ok(0) }
            BLKGETSIZE => { crate::syscall::write_user(arg, dev.sectors())?; Ok(0) }
            BLKSSZGET | BLKPBSZGET | BLKIOMIN => { crate::syscall::write_user(arg, 512u32)?; Ok(0) }
            BLKIOOPT | BLKALIGNOFF => { crate::syscall::write_user(arg, 0u32)?; Ok(0) }
            BLKROGET => { crate::syscall::write_user(arg, dev.read_only() as u32)?; Ok(0) }
            BLKDISCARDZEROES => { crate::syscall::write_user(arg, 0u32)?; Ok(0) }
            HDIO_GETGEO => {
                // struct hd_geometry { u8 heads, sectors; u16 cylinders; unsigned long start }
                let start = match dev.disk() { Some(_) => partition_start(dev).unwrap_or(0), None => 0 };
                let cyl = (dev.sectors() / (255 * 63)).min(0xFFFF) as u16;
                let mut g = [0u8; 16];
                g[0] = 255; g[1] = 63;
                g[2..4].copy_from_slice(&cyl.to_le_bytes());
                g[8..16].copy_from_slice(&start.to_le_bytes());
                crate::syscall::write_user(arg, g)?;
                Ok(0)
            }
            BLKFLSBUF => {
                if !crate::cred::capable(crate::cred::CAP_SYS_ADMIN) { return Err(EACCES); }
                self.0.sync()?;
                self.0.flush()?;
                self.0.mapping.invalidate_clean();
                Ok(0)
            }
            BLKRRPART => {
                if !crate::cred::capable(crate::cred::CAP_SYS_ADMIN) { return Err(EACCES); }
                if dev.disk().is_some() { return Err(EINVAL); }
                self.0.sync()?;
                let mounts = super::mount::mounts();
                let busy = |p: &Arc<BlockDevice>| {
                    let n = devno_of(p);
                    mounts.iter().any(|m| m.sb.dev == n) || crate::mm::swap::is_swap_device(p)
                };
                let old: Vec<alloc::string::String> = dev.partitions().iter().map(|p| p.name()).collect();
                dev.rescan(busy).map_err(|e| if e == "a partition is in use" { EBUSY } else { EINVAL })?;
                // The whole disk's cached sectors may hold the old table.
                self.0.mapping.invalidate_clean();
                for n in &old { super::devfs::remove_block_node(n); }
                super::devfs::add_block_devices();
                Ok(0)
            }
            KELLOS_BLKUNLOCK => {
                if !crate::cred::capable(crate::cred::CAP_SYS_ADMIN) { return Err(EACCES); }
                dev.unlock().map_err(|e| { crate::serial_println!("[block] unlock {}: {}", dev.name(), e); EPERM })?;
                super::devfs::refresh_block_modes();
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }
}

/// Device number of the `i`th registered block device.
pub fn devno(i: usize) -> u64 { super::makedev(BLOCK_MAJOR, i as u32) }

/// The block device with number `rdev`.
pub fn device(rdev: u64) -> Option<Arc<BlockDevice>> {
    if super::major(rdev) != BLOCK_MAJOR { return None; }
    crate::block::devices().get(super::minor(rdev) as usize).cloned()
}

/// File operations for opening the block device `rdev`.
pub fn open_fops(rdev: u64) -> Result<Arc<dyn FileOps>> {
    let dev = device(rdev).ok_or(ENXIO)?;
    Ok(Arc::new(BdevFile(get(&dev))))
}

/// The device number of `dev` (for stat's st_dev of filesystems on it).
pub fn devno_of(dev: &Arc<BlockDevice>) -> u64 {
    crate::block::devices().iter().position(|d| Arc::ptr_eq(d, dev)).map(devno).unwrap_or(super::makedev(BLOCK_MAJOR, 255))
}
