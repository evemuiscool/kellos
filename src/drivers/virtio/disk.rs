//! What virtio-blk and virtio-scsi disks share: splitting requests to what the device
//! takes, sectors smaller than the disk's blocks, mapping the caller's memory for DMA,
//! and the read-only policy.
use super::queue::Buf;
use crate::block::{self, BlockDriver, DriverWindows, SECTOR};
use crate::dma::{self, BusAddr, Direction, DmaDevice, SgList};
use crate::sync::Mutex;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// Requests sent to virtio disks, and those that went through a bounce buffer (tests).
pub static COMMANDS: AtomicU64 = AtomicU64::new(0);
pub static BOUNCED: AtomicU64 = AtomicU64::new(0);

/// A device's own part: transfers of whole blocks.
pub trait Raw: Send + Sync {
    fn name(&self) -> String;
    fn model(&self) -> String;
    /// Size in blocks of `1 << shift()` bytes.
    fn blocks(&self) -> u64;
    fn shift(&self) -> u32;
    /// Longest transfer in bytes (a multiple of the block size).
    fn max_bytes(&self) -> usize;
    fn write_protected(&self) -> bool;
    /// Move `len` bytes between `buf` and the blocks from `blk` on.
    fn io(&self, write: bool, blk: u64, buf: *mut u8, len: usize) -> Result<(), &'static str>;
    fn flush(&self) -> Result<(), &'static str>;
}

pub struct Disk<R: Raw> {
    raw: R,
    writes_allowed: bool,
    windows: DriverWindows,
    /// Held by writes to a disk with blocks over 512 bytes: a partial block is read,
    /// changed and written back.
    rmw: Mutex<()>,
}

impl<R: Raw> Disk<R> {
    pub fn new(raw: R) -> Disk<R> {
        Disk { raw, writes_allowed: block::real_disk_writes_allowed(), windows: DriverWindows::new(), rmw: Mutex::new(()) }
    }

    /// Whole blocks, in pieces the device takes.
    fn blocks(&self, write: bool, mut blk: u64, mut buf: *mut u8, mut len: usize) -> Result<(), &'static str> {
        let (max, shift) = (self.raw.max_bytes(), self.raw.shift());
        while len > 0 {
            let n = len.min(max);
            self.raw.io(write, blk, buf, n)?;
            blk += (n >> shift) as u64;
            buf = unsafe { buf.add(n) };
            len -= n;
        }
        Ok(())
    }

    fn rw(&self, write: bool, lba: u64, buf: *mut u8, len: usize) -> Result<(), &'static str> {
        let shift = self.raw.shift();
        if shift == 9 { return self.blocks(write, lba, buf, len); }
        let _g = write.then(|| self.rmw.lock());
        let bs = 1usize << shift;
        let (mut at, end) = (lba * SECTOR as u64, lba * SECTOR as u64 + len as u64);
        let mut p = buf;
        let mut tmp: Vec<u8> = Vec::new();
        while at < end {
            let off = (at % bs as u64) as usize;
            let left = (end - at) as usize;
            let n = if off == 0 && left >= bs {
                let n = left & !(bs - 1);
                self.blocks(write, at >> shift, p, n)?;
                n
            } else {
                let n = left.min(bs - off);
                tmp.resize(bs, 0);
                self.raw.io(false, at >> shift, tmp.as_mut_ptr(), bs)?;
                unsafe {
                    if write { core::ptr::copy_nonoverlapping(p, tmp.as_mut_ptr().add(off), n); }
                    else { core::ptr::copy_nonoverlapping(tmp.as_ptr().add(off), p, n); }
                }
                if write { self.raw.io(true, at >> shift, tmp.as_mut_ptr(), bs)?; }
                n
            };
            at += n as u64;
            p = unsafe { p.add(n) };
        }
        Ok(())
    }
}

impl<R: Raw> BlockDriver for Disk<R> {
    fn name(&self) -> String { self.raw.name() }
    fn sectors(&self) -> u64 { self.raw.blocks() << (self.raw.shift() - 9) }
    fn model(&self) -> String { self.raw.model() }
    fn write_protected(&self) -> bool { self.raw.write_protected() }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> { self.rw(false, lba, buf.as_mut_ptr(), buf.len()) }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        if self.raw.write_protected() { return Err("the disk is write-protected"); }
        // Second line of defence: block.rs refuses writes to read-only disks first.
        if !self.writes_allowed && !self.windows.allows(lba, (data.len() / SECTOR) as u64) { return Err("device is read-only"); }
        self.rw(true, lba, data.as_ptr() as *mut u8, data.len())
    }
    fn set_write_windows(&self, w: &[(u64, u64)]) { self.windows.set(w) }
    fn flush(&self) -> Result<(), &'static str> {
        if self.raw.write_protected() || (!self.writes_allowed && !self.windows.any()) { return Ok(()); }
        self.raw.flush()
    }
}

/// The data part of a request, mapped for the device.
pub struct Mapped { pub bufs: Vec<Buf>, sg: Option<SgList>, bounce: Option<u64> }

/// Map `len` bytes at `buf` (kernel or user memory) in at most `max_segs` pieces; what
/// can't be goes through `bounce`, a buffer of `bounce_len` bytes made the first time.
pub fn map(dev: &DmaDevice, buf: *mut u8, len: usize, write: bool, max_segs: usize, bounce: &mut Option<(u64, BusAddr)>, bounce_len: usize) -> Result<Mapped, &'static str> {
    COMMANDS.fetch_add(1, Ordering::Relaxed);
    let dir = if write { Direction::ToDevice } else { Direction::FromDevice };
    let user = (crate::process::USER_START..crate::process::USER_END).contains(&(buf as u64));
    let sg = if user {
        dma::dma_map_user_sg(dev, x86_64::registers::control::Cr3::read().0, buf as u64, len, dir)
    } else {
        dma::dma_map_sg(dev, buf as u64, len, dir)
    };
    if let Ok(sg) = sg {
        if sg.entries.len() <= max_segs {
            return Ok(Mapped { bufs: sg.entries.iter().map(|e| Buf::sg(e, !write)).collect(), sg: Some(sg), bounce: None });
        }
        dma::dma_unmap_sg(dev, &sg, dir);
    }
    if bounce.is_none() { *bounce = Some(dma::dma_alloc_coherent(dev, bounce_len, false).map_err(|_| "no bounce buffer")?); }
    let (v, bus) = bounce.unwrap();
    BOUNCED.fetch_add(1, Ordering::Relaxed);
    if write { unsafe { core::ptr::copy_nonoverlapping(buf, v as *mut u8, len) }; }
    // Contiguous, but still in segments the device takes.
    let max = dev.max_segment as usize;
    let bufs = (0..len).step_by(max).map(|o| Buf { bus: bus + o as u64, len: (len - o).min(max) as u32, write: !write }).collect();
    Ok(Mapped { bufs, sg: None, bounce: Some(v) })
}

impl Mapped {
    /// The request is over: unmap, and hand over what was read if it went well.
    pub fn finish(self, dev: &DmaDevice, buf: *mut u8, len: usize, write: bool, ok: bool) {
        if let Some(sg) = &self.sg { dma::dma_unmap_sg(dev, sg, if write { Direction::ToDevice } else { Direction::FromDevice }); }
        if let Some(v) = self.bounce {
            if ok && !write { unsafe { core::ptr::copy_nonoverlapping(v as *const u8, buf, len) }; }
        }
    }
}

/// "a", "b", ..., "z", "aa": the letters of the `n`th disk, as Linux names them.
pub fn letters(mut n: usize) -> String {
    let mut s = Vec::new();
    loop {
        s.push(b'a' + (n % 26) as u8);
        if n < 26 { break; }
        n = n / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

#[test_case]
fn disk_letters() {
    let l: Vec<String> = [0, 25, 26, 51, 52, 701, 702].into_iter().map(letters).collect();
    assert_eq!(l, ["a", "z", "aa", "az", "ba", "zz", "aaa"]);
}
