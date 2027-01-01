//! virtio-blk (virtio 1.2 section 5.2): disks /dev/vda, /dev/vdb, ...
//!
//! One request at a time per disk, like the other disk drivers: a header, the data and a
//! status byte in one descriptor chain.
use super::disk::{self, Disk, Raw};
use super::pci::{self, Transport};
use super::queue::{self, Buf, Queue};
use crate::block;
use crate::dma::{self, BusAddr};
use crate::serial_println;
use crate::sync::Mutex;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

const F_SIZE_MAX: u64 = 1 << 1;
const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;

const S_OK: u8 = 0;
const S_UNSUPP: u8 = 2;

const MAX_BYTES: usize = 512 * 1024;
const TIMEOUT_MS: u64 = 30_000;

// The request page: header, status byte, and room for the disk's serial number.
const HDR: u64 = 0;
const STATUS: u64 = 16;
const ID: u64 = 32;
const ID_LEN: usize = 20;

struct State { q: Queue, page: (u64, BusAddr), bounce: Option<(u64, BusAddr)> }

pub struct Blk {
    t: Transport,
    name: String,
    serial: String,
    blocks: u64,
    shift: u32,
    max_segs: usize,
    st: Mutex<State>,
}

/// Find and register every virtio-blk disk.
pub fn probe() {
    for (i, d) in pci::find_all(super::BLOCK).into_iter().enumerate() {
        match attach(d, alloc::format!("vd{}", disk::letters(i))) {
            Ok(b) => {
                serial_println!("[virtio] blk {} ({}): {}-byte blocks, serial \"{}\"{}", b.name, b.t.describe(), 1 << b.shift,
                    b.serial, if b.t.has(F_RO) { ", read-only" } else { "" });
                block::register(Arc::new(Disk::new(b)));
            }
            Err(e) => pci::failed("blk", &d, e),
        }
    }
}

fn attach(d: crate::pci::Device, name: String) -> Result<Blk, &'static str> {
    let mut t = Transport::open(d, "virtio-blk", F_SIZE_MAX | F_SEG_MAX | F_RO | F_BLK_SIZE | F_FLUSH)?;
    t.enable_irq(queue::irq);
    let q = t.queue(0, 256)?;
    let bs = if t.has(F_BLK_SIZE) { t.cfg32(20) } else { 512 };
    if !bs.is_power_of_two() || !(512..=65536).contains(&bs) { return Err("unusable block size"); }
    let shift = bs.trailing_zeros();
    if t.has(F_SIZE_MAX) {
        let m = t.cfg32(8) as u64;
        if m < 4096 { return Err("segments shorter than a page"); }
        t.dma = t.dma.with_max_segment(m.min(64 * 1024));
    }
    // Header and status take a descriptor each. SEG_MAX 0 or missing: Linux assumes 1.
    let segs = if t.has(F_SEG_MAX) { t.cfg32(12).max(1) as usize } else { 1 };
    let max_segs = segs.min(q.size() as usize - 2);
    let page = dma::dma_alloc_coherent(&t.dma, 4096, false).map_err(|_| "no DMA memory")?;
    t.driver_ok();
    let blocks = t.cfg64(0) >> (shift - 9);
    let mut b = Blk { t, name, serial: String::new(), blocks, shift, max_segs, st: Mutex::new(State { q, page, bounce: None }) };
    b.serial = b.read_id();
    Ok(b)
}

impl Blk {
    /// Send one request; its status byte.
    fn request(&self, st: &mut State, ty: u32, sector: u64, data: &[Buf]) -> Result<u8, &'static str> {
        let (v, bus) = st.page;
        unsafe {
            core::ptr::write_volatile((v + HDR) as *mut u32, ty);
            core::ptr::write_volatile((v + HDR + 4) as *mut u32, 0);
            core::ptr::write_volatile((v + HDR + 8) as *mut u64, sector);
            core::ptr::write_volatile((v + STATUS) as *mut u8, 0xFF);
        }
        let mut bufs = Vec::with_capacity(data.len() + 2);
        bufs.push(Buf::to_device(bus + HDR, 16));
        bufs.extend_from_slice(data);
        bufs.push(Buf::from_device(bus + STATUS, 1));
        st.q.exec(&bufs, self.t.has_irq, TIMEOUT_MS)?;
        Ok(unsafe { core::ptr::read_volatile((v + STATUS) as *const u8) })
    }

    fn read_id(&self) -> String {
        let mut st = self.st.lock();
        let (v, bus) = st.page;
        match self.request(&mut st, T_GET_ID, 0, &[Buf::from_device(bus + ID, ID_LEN)]) {
            Ok(S_OK) => {
                let id = unsafe { core::ptr::read_volatile((v + ID) as *const [u8; ID_LEN]) };
                let n = id.iter().position(|&b| b == 0).unwrap_or(ID_LEN);
                String::from_utf8_lossy(&id[..n]).trim().into()
            }
            _ => String::new(),
        }
    }
}

/// How long a transfer `segs` pieces can always describe, whatever the pages: each page
/// may be a piece of its own, and the buffer may start and end inside one.
fn max_transfer(segs: usize, max_segment: u64, shift: u32) -> usize {
    let pages = if segs > 2 { (segs - 1) * 4096 } else { segs * max_segment as usize };
    (pages.min(MAX_BYTES) & !((1usize << shift) - 1)).max(1 << shift)
}

impl Raw for Blk {
    fn name(&self) -> String { self.name.clone() }
    fn model(&self) -> String {
        if self.serial.is_empty() { String::from("virtio disk") } else { alloc::format!("virtio disk {}", self.serial) }
    }
    fn blocks(&self) -> u64 { self.blocks }
    fn shift(&self) -> u32 { self.shift }
    fn max_bytes(&self) -> usize { max_transfer(self.max_segs, self.t.dma.max_segment, self.shift) }
    fn write_protected(&self) -> bool { self.t.has(F_RO) }

    fn io(&self, write: bool, blk: u64, buf: *mut u8, len: usize) -> Result<(), &'static str> {
        let mut st = self.st.lock();
        let m = disk::map(&self.t.dma, buf, len, write, self.max_segs, &mut st.bounce, self.max_bytes())?;
        let r = self.request(&mut st, if write { T_OUT } else { T_IN }, blk << (self.shift - 9), &m.bufs);
        let ok = r == Ok(S_OK);
        m.finish(&self.t.dma, buf, len, write, ok);
        match r? {
            S_OK => Ok(()),
            s => {
                serial_println!("[virtio] {}: {} of {} bytes at block {}: status {}", self.name, if write { "write" } else { "read" }, len, blk, s);
                Err(if s == S_UNSUPP { "the disk doesn't support the request" } else { "I/O error" })
            }
        }
    }

    /// Without the FLUSH feature the device has no volatile cache to flush.
    fn flush(&self) -> Result<(), &'static str> {
        if !self.t.has(F_FLUSH) { return Ok(()); }
        match self.request(&mut self.st.lock(), T_FLUSH, 0, &[])? { S_OK => Ok(()), _ => Err("flush failed") }
    }
}

#[test_case]
fn transfers_fit_their_segments() {
    assert_eq!(max_transfer(254, 65536, 9), MAX_BYTES);
    assert_eq!(max_transfer(126, 65536, 12), 125 * 4096);
    assert_eq!(max_transfer(1, 65536, 9), 65536); // one piece: the bounce buffer
    assert_eq!(max_transfer(3, 65536, 16), 65536); // never under a block
}
