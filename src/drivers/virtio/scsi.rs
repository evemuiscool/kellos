//! virtio-scsi (virtio 1.2 section 5.6): a SCSI host adapter; its disks are /dev/sda, ...
//!
//! Every target is asked for its LUNs at start, and each disk found is registered. (CD
//! drives and disks plugged in later are not used.) Requests go one at a time per
//! adapter.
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

const MAX_BYTES: usize = 512 * 1024;
const TIMEOUT_MS: u64 = 30_000;
const SENSE: usize = 96;
const CDB: usize = 32;
const REQ_LEN: usize = 19 + CDB;
const RESP_LEN: usize = 12 + SENSE;
// Places in the request page.
const REQ: u64 = 0;
const RESP: u64 = 256;
const DATA: u64 = 1024;
const DATA_LEN: usize = 3072;

const RESPONSE_OK: u8 = 0;
const GOOD: u8 = 0;
const CHECK_CONDITION: u8 = 2;

struct State { q: Queue, page: (u64, BusAddr), bounce: Option<(u64, BusAddr)>, tag: u64 }

struct Host { t: Transport, max_segs: usize, max_bytes: usize, st: Mutex<State> }

/// Why a command failed.
#[derive(Debug, PartialEq)]
enum Fail {
    /// No such target or LUN, or the adapter failed it.
    Response(u8),
    /// The device's status, with the sense key and additional sense code.
    Status(u8, u8, u8),
    Transport(&'static str),
}

/// Find every adapter and register its disks.
pub fn probe() {
    let mut n = 0;
    for d in pci::find_all(super::SCSI) {
        let h = match attach(d) { Ok(h) => Arc::new(h), Err(e) => { pci::failed("scsi", &d, e); continue } };
        let (targets, luns) = (h.t.cfg16(30).min(255), h.t.cfg32(32));
        serial_println!("[virtio] scsi host ({}): up to {} targets", h.t.describe(), targets + 1);
        for target in 0..=targets as u8 {
            for lun in h.luns(target, luns) {
                match h.disk(target, lun) {
                    Ok(Some(mut k)) => {
                        k.name = alloc::format!("sd{}", disk::letters(n));
                        n += 1;
                        serial_println!("[virtio] scsi {} is target {} LUN {}", k.name, target, lun);
                        block::register(Arc::new(Disk::new(k)));
                    }
                    Ok(None) => {}
                    Err(e) => serial_println!("[virtio] scsi target {} LUN {} skipped: {:?}", target, lun, e),
                }
            }
        }
    }
}

fn attach(d: crate::pci::Device) -> Result<Host, &'static str> {
    let mut t = Transport::open(d, "virtio-scsi", 0)?;
    t.enable_irq(queue::irq);
    // 0 is for task management, 1 for events; nothing is asked of either.
    for i in 0..2 { t.queue(i, 16)?; }
    let q = t.queue(2, 256)?;
    // Some devices want to be told the sizes the driver uses.
    t.set_cfg32(20, SENSE as u32);
    t.set_cfg32(24, CDB as u32);
    let max_segs = (t.cfg32(4).max(1) as usize).min(q.size() as usize - 2);
    let sectors = match t.cfg32(8) { 0 => MAX_BYTES / 512, n => n as usize };
    let pages = if max_segs > 2 { (max_segs - 1) * 4096 } else { max_segs * t.dma.max_segment as usize };
    let max_bytes = pages.min(sectors.saturating_mul(512)).min(MAX_BYTES);
    let page = dma::dma_alloc_coherent(&t.dma, 4096, false).map_err(|_| "no DMA memory")?;
    t.driver_ok();
    Ok(Host { t, max_segs, max_bytes, st: Mutex::new(State { q, page, bounce: None, tag: 0 }) })
}

/// The 8-byte LUN field: target, then the LUN in flat addressing.
fn lun_field(target: u8, lun: u16) -> [u8; 8] { [1, target, 0x40 | (lun >> 8) as u8, lun as u8, 0, 0, 0, 0] }

/// One entry of REPORT LUNS: peripheral (00) or flat (01) addressing.
fn parse_lun(e: &[u8]) -> Option<u16> {
    match e[0] >> 6 {
        0 if e[0] == 0 => Some(e[1] as u16),
        1 => Some(((e[0] & 0x3F) as u16) << 8 | e[1] as u16),
        _ => None,
    }
}

/// (sense key, additional sense code) from fixed or descriptor format sense data.
fn parse_sense(s: &[u8]) -> (u8, u8) {
    match s[0] & 0x7F {
        0x70 | 0x71 => (s[2] & 0xF, s[12]),
        0x72 | 0x73 => (s[1] & 0xF, s[2]),
        _ => (0, 0),
    }
}

fn be32(b: &[u8]) -> u32 { u32::from_be_bytes(b[..4].try_into().unwrap()) }

impl Host {
    fn command(&self, st: &mut State, lun: [u8; 8], cdb: &[u8], out: &[Buf], inp: &[Buf]) -> Result<(), Fail> {
        let (v, bus) = st.page;
        st.tag += 1;
        let mut req = [0u8; REQ_LEN];
        req[..8].copy_from_slice(&lun);
        req[8..16].copy_from_slice(&st.tag.to_le_bytes());
        req[19..19 + cdb.len()].copy_from_slice(cdb);
        unsafe {
            core::ptr::copy_nonoverlapping(req.as_ptr(), (v + REQ) as *mut u8, REQ_LEN);
            core::ptr::write_bytes((v + RESP) as *mut u8, 0xFF, RESP_LEN);
        }
        let mut bufs = Vec::with_capacity(out.len() + inp.len() + 2);
        bufs.push(Buf::to_device(bus + REQ, REQ_LEN));
        bufs.extend_from_slice(out);
        bufs.push(Buf::from_device(bus + RESP, RESP_LEN));
        bufs.extend_from_slice(inp);
        st.q.exec(&bufs, self.t.has_irq, TIMEOUT_MS).map_err(Fail::Transport)?;
        let r = unsafe { core::ptr::read_volatile((v + RESP) as *const [u8; RESP_LEN]) };
        let (status, response) = (r[10], r[11]);
        if response != RESPONSE_OK { return Err(Fail::Response(response)); }
        if status != GOOD {
            let (key, asc) = if status == CHECK_CONDITION { parse_sense(&r[12..]) } else { (0, 0) };
            return Err(Fail::Status(status, key, asc));
        }
        Ok(())
    }

    /// A command that returns up to `len` bytes of data.
    fn query(&self, target: u8, lun: u16, cdb: &[u8], len: usize) -> Result<Vec<u8>, Fail> {
        let mut st = self.st.lock();
        let (v, bus) = st.page;
        let len = len.min(DATA_LEN);
        unsafe { core::ptr::write_bytes((v + DATA) as *mut u8, 0, len) };
        let inp = [Buf::from_device(bus + DATA, len)];
        // A device says once (UNIT ATTENTION) that it was reset: ask again.
        for _ in 0..3 {
            match self.command(&mut st, lun_field(target, lun), cdb, &[], if len > 0 { &inp } else { &[] }) {
                Err(Fail::Status(CHECK_CONDITION, 6, _)) => continue,
                r => { r?; break }
            }
        }
        Ok(unsafe { core::slice::from_raw_parts((v + DATA) as *const u8, len) }.to_vec())
    }

    /// The LUNs of `target`; none if there is no such target.
    fn luns(&self, target: u8, max: u32) -> Vec<u16> {
        let mut cdb = [0u8; 12];
        cdb[0] = 0xA0; // REPORT LUNS
        cdb[6..10].copy_from_slice(&(DATA_LEN as u32).to_be_bytes());
        match self.query(target, 0, &cdb, DATA_LEN) {
            Ok(d) => {
                let n = (be32(&d) as usize / 8).min((DATA_LEN - 8) / 8);
                d[8..8 + 8 * n].chunks(8).filter_map(parse_lun).filter(|&l| l as u32 <= max).collect()
            }
            Err(Fail::Status(..)) => alloc::vec![0], // there, but too simple for the command
            Err(_) => Vec::new(),
        }
    }

    /// The disk at `target`/`lun`; None for other kinds of device.
    fn disk(self: &Arc<Self>, target: u8, lun: u16) -> Result<Option<ScsiDisk>, Fail> {
        let inq = self.query(target, lun, &[0x12, 0, 0, 0, 36, 0], 36)?;
        if inq[0] != 0 { return Ok(None); } // not a (connected) disk
        let text = |r: core::ops::Range<usize>| -> String { String::from_utf8_lossy(&inq[r]).trim().into() };
        let model = alloc::format!("{} {}", text(8..16), text(16..32));
        for _ in 0..10 { // becoming ready
            match self.query(target, lun, &[0; 6], 0) { Err(Fail::Status(_, 2, 4)) => crate::time::delay_ms(100), _ => break }
        }
        let mut cdb = [0u8; 16];
        cdb[0] = 0x25; // READ CAPACITY(10)
        let c = self.query(target, lun, &cdb[..10], 8)?;
        let (mut last, mut bs) = (be32(&c) as u64, be32(&c[4..]));
        if last == 0xFFFF_FFFF {
            cdb[0] = 0x9E; // SERVICE ACTION IN(16), READ CAPACITY(16)
            cdb[1] = 0x10;
            cdb[13] = 32;
            let c = self.query(target, lun, &cdb, 32)?;
            last = u64::from_be_bytes(c[..8].try_into().unwrap());
            bs = be32(&c[8..]);
        }
        if !bs.is_power_of_two() || !(512..=65536).contains(&bs) { return Err(Fail::Transport("unusable block size")); }
        // MODE SENSE(6), all pages, headers only: the write-protect bit.
        let wp = self.query(target, lun, &[0x1A, 0x08, 0x3F, 0, 4, 0], 4).is_ok_and(|m| m[2] & 0x80 != 0);
        Ok(Some(ScsiDisk {
            host: self.clone(), lun: lun_field(target, lun), name: String::new(), model,
            blocks: last.saturating_add(1), shift: bs.trailing_zeros(), wp,
        }))
    }
}

pub struct ScsiDisk { host: Arc<Host>, lun: [u8; 8], name: String, model: String, blocks: u64, shift: u32, wp: bool }

impl Raw for ScsiDisk {
    fn name(&self) -> String { self.name.clone() }
    fn model(&self) -> String { self.model.clone() }
    fn blocks(&self) -> u64 { self.blocks }
    fn shift(&self) -> u32 { self.shift }
    fn max_bytes(&self) -> usize { (self.host.max_bytes & !((1usize << self.shift) - 1)).max(1 << self.shift) }
    fn write_protected(&self) -> bool { self.wp }

    fn io(&self, write: bool, blk: u64, buf: *mut u8, len: usize) -> Result<(), &'static str> {
        let h = &*self.host;
        let mut cdb = [0u8; 16];
        cdb[0] = if write { 0x8A } else { 0x88 }; // WRITE(16), READ(16)
        cdb[2..10].copy_from_slice(&blk.to_be_bytes());
        cdb[10..14].copy_from_slice(&((len >> self.shift) as u32).to_be_bytes());
        let mut st = h.st.lock();
        let bounce_len = h.max_bytes.max(1 << self.shift);
        for attempt in 0.. {
            let m = disk::map(&h.t.dma, buf, len, write, h.max_segs, &mut st.bounce, bounce_len)?;
            let r = if write { h.command(&mut st, self.lun, &cdb, &m.bufs, &[]) } else { h.command(&mut st, self.lun, &cdb, &[], &m.bufs) };
            m.finish(&h.t.dma, buf, len, write, r.is_ok());
            match r {
                Ok(()) => break,
                Err(Fail::Status(CHECK_CONDITION, 6, _)) if attempt < 3 => {} // UNIT ATTENTION
                Err(Fail::Transport(e)) => return Err(e),
                Err(e) => {
                    serial_println!("[virtio] {}: {} of {} bytes at block {}: {:x?}", self.name, if write { "write" } else { "read" }, len, blk, e);
                    return Err("I/O error");
                }
            }
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), &'static str> {
        let mut st = self.host.st.lock();
        let mut cdb = [0u8; 10];
        cdb[0] = 0x35; // SYNCHRONIZE CACHE(10), the whole disk
        for _ in 0..3 {
            match self.host.command(&mut st, self.lun, &cdb, &[], &[]) {
                Ok(()) => return Ok(()),
                Err(Fail::Status(CHECK_CONDITION, 6, _)) => {}
                Err(Fail::Status(CHECK_CONDITION, 5, _)) => return Ok(()), // no such command: no cache
                Err(_) => break,
            }
        }
        Err("flush failed")
    }
}

#[test_case]
fn scsi_luns_and_sense() {
    assert_eq!(lun_field(3, 0x102), [1, 3, 0x41, 2, 0, 0, 0, 0]);
    assert_eq!(parse_lun(&[0, 7, 0, 0, 0, 0, 0, 0]), Some(7));
    assert_eq!(parse_lun(&lun_field(0, 0x102)[2..]), Some(0x102));
    assert_eq!(parse_lun(&[0xC1, 1, 0, 0, 0, 0, 0, 0]), None); // a well-known LUN
    let mut s = [0u8; 18];
    (s[0], s[2], s[12]) = (0x70, 6, 0x29);
    assert_eq!(parse_sense(&s), (6, 0x29));
    assert_eq!(parse_sense(&[0x72, 5, 0x20, 0]), (5, 0x20));
    assert_eq!(parse_sense(&[0xFF; 18]), (0, 0));
}
