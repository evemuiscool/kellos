//! USB mass storage: SCSI over bulk-only transport (USB MSC BOT 1.0), what practically
//! every USB stick speaks.
//!
//! A command is three bulk transfers: a 31-byte Command Block Wrapper on the OUT
//! endpoint (the SCSI command), the data (either direction, or none), and a 13-byte
//! Command Status Wrapper on the IN endpoint. A STALL on a data or status stage is
//! normal protocol (the device has less data, or failed the command): clear the halt
//! and read the status. Anything worse gets the BOT "reset recovery": the class
//! request Bulk-Only Mass Storage Reset, then clear both endpoints' halts.
//!
//! Each bulk transfer is one Normal TRB over a DMA bounce buffer that never crosses a
//! 64 KiB boundary (a TRB may not), so reads and writes go in chunks of at most 64 KiB.
//! Only 512-byte logical blocks are supported (every stick we know of), LUN 0 only.
//!
//! Everything runs under the controller lock, polling the event ring like the rest of
//! the driver: a 64 KiB transfer keeps it for a few milliseconds.
use super::*;
use crate::block::{BlockDriver, DiskKind, SECTOR};
use crate::sync::mutex::Mutex;
use alloc::sync::Arc;

/// Bounce buffer size: the most one TRB can move.
const CHUNK: usize = 64 * 1024;
/// Timeouts: a command, and a data stage (cheap sticks can take a while to write).
const CMD_MS: u64 = 2000;
const DATA_MS: u64 = 10_000;

const CBW_SIG: u32 = 0x4342_5355; // "USBC"
const CSW_SIG: u32 = 0x5342_5355; // "USBS"

// Completion codes beyond the ones xhci.rs names.
const CC_BABBLE: u32 = 3;

/// What the configuration descriptor said about a mass-storage interface:
/// endpoints as (address, max packet, max burst).
#[derive(Default)]
pub(super) struct MscDesc {
    pub iface: Option<u8>,
    pub bulk_in: Option<(u8, u16, u8)>,
    pub bulk_out: Option<(u8, u16, u8)>,
    /// The last endpoint descriptor was IN (a SuperSpeed companion follows its endpoint).
    pub last_in: bool,
}

/// A configured mass-storage interface.
pub(super) struct Msc {
    iface: u8,
    in_ep: u8,
    out_ep: u8,
    in_dci: u8,
    out_dci: u8,
    in_ring: Ring,
    out_ring: Ring,
    /// Data bounce buffer (CHUNK bytes, or one page if no 64 KiB-aligned block came).
    data: (u64, BusAddr),
    data_len: usize,
    /// CBW at offset 0, CSW at offset 64.
    cmd: (u64, BusAddr),
    tag: u32,
    sectors: u64,
    model: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Xfer { Stall, Timeout, Error(u32) }

/// What a BOT command ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    /// Status "passed": bytes moved in the data stage.
    Ok(usize),
    /// Status "failed": REQUEST SENSE says why.
    Failed,
    /// Transport trouble (recovered with a reset).
    Broken(&'static str),
}

fn alloc_buf(dev: &DmaDevice, n: usize) -> Result<(u64, BusAddr), &'static str> {
    dma::dma_alloc_coherent(dev, n, false).map_err(|_| "out of DMA memory")
}

impl Xhci {
    /// Configure the bulk endpoints of a mass-storage interface and bring up its SCSI
    /// disk. On success the slot is queued in `new_disks`.
    pub(super) fn setup_storage(&mut self, di: usize, m: &MscDesc) -> Result<(), &'static str> {
        let (iface, (in_ep, in_mps, in_burst), (out_ep, out_mps, out_burst)) =
            (m.iface.unwrap(), m.bulk_in.unwrap(), m.bulk_out.unwrap());
        let in_dci = (in_ep & 0xF) * 2 + 1;
        let out_dci = (out_ep & 0xF) * 2;
        let in_ring = Ring::new(&self.dev)?;
        let out_ring = Ring::new(&self.dev)?;
        // A 64 KiB block from the buddy allocator is 64 KiB-aligned; if not, fall back
        // to one page, which never crosses a 64 KiB boundary.
        let (data, data_len) = match alloc_buf(&self.dev, CHUNK) {
            Ok(b) if b.1 % CHUNK as u64 == 0 => (b, CHUNK),
            Ok(b) => { dma::dma_free_coherent(&self.dev, b.0, b.1, CHUNK); (alloc_buf(&self.dev, 4096)?, 4096) }
            Err(e) => return Err(e),
        };
        let cmd = alloc_buf(&self.dev, 4096)?;

        let d = &self.devices[di];
        self.input_reset(d, 1 | 1 << in_dci | 1 << out_dci);
        let s = self.in_ctx(d, 1);
        let out_s = self.out_ctx(d, 0);
        unsafe {
            for i in 0..4 { write_volatile(s.add(i), read_volatile(out_s.add(i))); }
            let entries = in_dci.max(out_dci) as u32;
            write_volatile(s, (read_volatile(s) & !(0x1F << 27)) | entries << 27);
            write_volatile(s.add(3), 0);
            for (dci, ep_type, mps, burst, ring) in [(in_dci, 6u32, in_mps, in_burst, &in_ring), (out_dci, 2u32, out_mps, out_burst, &out_ring)] {
                let e = self.in_ctx(d, 1 + dci as u64);
                write_volatile(e, 0);
                // CErr 3, bulk IN (6) / OUT (2), max burst, max packet.
                write_volatile(e.add(1), 3 << 1 | ep_type << 3 | (burst as u32) << 8 | (mps as u32) << 16);
                let dq = ring.dequeue_ptr();
                write_volatile(e.add(2), dq as u32);
                write_volatile(e.add(3), (dq >> 32) as u32);
                write_volatile(e.add(4), 3072); // average TRB length (xHCI 4.14.1.1: bulk)
            }
        }
        let (input, slot) = (d.input.1, d.slot);
        self.command([input as u32, (input >> 32) as u32, 0, TRB_CONFIGURE_EP << 10 | (slot as u32) << 24])
            .map_err(|_| "Configure Endpoint (bulk) failed")?;
        self.devices[di].msc = Some(Msc {
            iface, in_ep, out_ep, in_dci, out_dci, in_ring, out_ring, data, data_len, cmd, tag: 0, sectors: 0, model: String::new(),
        });
        self.scsi_init(di)?;
        let m = self.devices[di].msc.as_ref().unwrap();
        serial_println!("[usb] {}: slot {}: disk \"{}\", {} MiB, bulk IN {:#x} OUT {:#x}", self.index, slot, m.model,
            m.sectors * SECTOR as u64 >> 20, in_ep, out_ep);
        self.new_disks.push(slot);
        Ok(())
    }

    fn msc(&mut self, di: usize) -> &mut Msc { self.devices[di].msc.as_mut().unwrap() }

    // ---------- bulk transfers ----------

    /// One bulk transfer of `len` bytes at bus address `bus`; Ok(bytes moved).
    fn bulk(&mut self, di: usize, dir_in: bool, bus: BusAddr, len: usize, ms: u64) -> Result<usize, Xfer> {
        let slot = self.devices[di].slot;
        let m = self.msc(di);
        let (ring, dci) = if dir_in { (&mut m.in_ring, m.in_dci) } else { (&mut m.out_ring, m.out_dci) };
        // IOC; ISP so a short IN packet completes the transfer with the residue.
        ring.push([bus as u32, (bus >> 32) as u32, len as u32, TRB_NORMAL << 10 | 1 << 5 | (dir_in as u32) << 2]);
        self.ring_doorbell(slot, dci as u32);
        match self.wait_event(ms, |e| e.ty == EV_TRANSFER && e.slot == slot && e.ep == dci) {
            None => { self.unstick(di, dir_in, false); Err(Xfer::Timeout) }
            Some(e) => match e.code {
                CC_SUCCESS | CC_SHORT_PACKET => Ok(len - (e.len as usize).min(len)),
                CC_STALL => Err(Xfer::Stall),
                c => { self.unstick(di, dir_in, c == CC_BABBLE); Err(Xfer::Error(c)) }
            },
        }
    }

    /// Get an endpoint going again after a STALL (`halted`), an error, or a timeout:
    /// stop it if it may still be running, Reset Endpoint if the controller halted it,
    /// then point it past whatever is left on its ring.
    fn unstick(&mut self, di: usize, dir_in: bool, halted: bool) {
        let slot = self.devices[di].slot;
        let dci = { let m = self.msc(di); if dir_in { m.in_dci } else { m.out_dci } };
        let id = (dci as u32) << 16 | (slot as u32) << 24;
        // Endpoint state from the output context: 1 running, 2 halted, 3 stopped.
        let state = unsafe { read_volatile(self.out_ctx(&self.devices[di], dci as u64)) } & 7;
        if state == 1 { let _ = self.command([0, 0, 0, TRB_STOP_EP << 10 | id]); }
        if state == 2 || halted { let _ = self.command([0, 0, 0, TRB_RESET_EP << 10 | id]); }
        let m = self.msc(di);
        let dq = if dir_in { m.in_ring.dequeue_ptr() } else { m.out_ring.dequeue_ptr() };
        let _ = self.command([dq as u32, (dq >> 32) as u32, 0, TRB_SET_TR_DEQUEUE << 10 | id]);
    }

    /// A STALLed endpoint: reset it on the controller, then CLEAR_FEATURE(ENDPOINT_HALT)
    /// on the device so its data toggle starts over too.
    fn clear_halt(&mut self, di: usize, dir_in: bool) {
        self.unstick(di, dir_in, true);
        let ep = { let m = self.msc(di); if dir_in { m.in_ep } else { m.out_ep } };
        let _ = self.control(di, 0x02, 1, 0, ep as u16, &mut []);
    }

    /// BOT reset recovery (5.3.4): Bulk-Only Mass Storage Reset, clear both halts.
    fn reset_recovery(&mut self, di: usize) {
        let iface = self.msc(di).iface;
        let _ = self.control(di, 0x21, 0xFF, 0, iface as u16, &mut []);
        self.clear_halt(di, true);
        self.clear_halt(di, false);
    }

    // ---------- bulk-only transport ----------

    /// Run SCSI command `cdb` with a data stage of `len` bytes in the bounce buffer.
    fn bot(&mut self, di: usize, cdb: &[u8], dir_in: bool, len: usize) -> Cmd {
        let m = self.msc(di);
        debug_assert!(len <= m.data_len && cdb.len() <= 16);
        m.tag = m.tag.wrapping_add(1);
        let tag = m.tag;
        let mut cbw = [0u8; 31];
        cbw[0..4].copy_from_slice(&CBW_SIG.to_le_bytes());
        cbw[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        cbw[12] = if dir_in { 0x80 } else { 0 };
        cbw[13] = 0; // LUN
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        let (cmd, data) = (m.cmd, m.data.1);
        unsafe {
            core::ptr::copy_nonoverlapping(cbw.as_ptr(), cmd.0 as *mut u8, 31);
            core::ptr::write_bytes((cmd.0 + 64) as *mut u8, 0, 13);
        }
        // Command.
        if let Err(e) = self.bulk(di, false, cmd.1, 31, CMD_MS) {
            if e == Xfer::Stall { self.clear_halt(di, false); }
            self.reset_recovery(di);
            return Cmd::Broken("CBW not accepted");
        }
        // Data.
        let mut moved = 0;
        if len > 0 {
            match self.bulk(di, dir_in, data, len, DATA_MS) {
                Ok(n) => moved = n,
                Err(Xfer::Stall) => self.clear_halt(di, dir_in), // then read the status
                Err(_) => { self.reset_recovery(di); return Cmd::Broken("data stage failed"); }
            }
        }
        // Status (a STALL here: clear it and try once more).
        let mut got = self.bulk(di, true, cmd.1 + 64, 13, CMD_MS);
        if got == Err(Xfer::Stall) {
            self.clear_halt(di, true);
            got = self.bulk(di, true, cmd.1 + 64, 13, CMD_MS);
        }
        if got != Ok(13) { self.reset_recovery(di); return Cmd::Broken("no command status"); }
        let mut csw = [0u8; 13];
        unsafe { core::ptr::copy_nonoverlapping((cmd.0 + 64) as *const u8, csw.as_mut_ptr(), 13) };
        let sig = u32::from_le_bytes(csw[0..4].try_into().unwrap());
        let ctag = u32::from_le_bytes(csw[4..8].try_into().unwrap());
        if sig != CSW_SIG || ctag != tag { self.reset_recovery(di); return Cmd::Broken("bad command status"); }
        match csw[12] {
            0 => Cmd::Ok(moved),
            1 => Cmd::Failed,
            _ => { self.reset_recovery(di); Cmd::Broken("phase error") }
        }
    }

    /// REQUEST SENSE: (sense key, additional sense code, qualifier).
    fn request_sense(&mut self, di: usize) -> (u8, u8, u8) {
        match self.bot(di, &[0x03, 0, 0, 0, 18, 0], true, 18) {
            Cmd::Ok(n) if n >= 14 => {
                let b = self.msc(di).data.0 as *const u8;
                unsafe { (*b.add(2) & 0xF, *b.add(12), *b.add(13)) }
            }
            _ => (0xFF, 0, 0),
        }
    }

    /// A command with no data to keep, retried after a "failed" status with sense data
    /// read (which clears unit attentions).
    fn bot_retry(&mut self, di: usize, cdb: &[u8], dir_in: bool, len: usize) -> Result<usize, &'static str> {
        for attempt in 0..3 {
            match self.bot(di, cdb, dir_in, len) {
                Cmd::Ok(n) => return Ok(n),
                Cmd::Failed => {
                    let (key, asc, ascq) = self.request_sense(di);
                    if attempt == 2 {
                        serial_println!("[usb] SCSI {:#04x} failed: sense key {:#x} ASC {:#04x}/{:#04x}", cdb[0], key, asc, ascq);
                    }
                }
                Cmd::Broken(e) => if attempt == 2 { return Err(e) },
            }
        }
        Err("SCSI command failed")
    }

    // ---------- SCSI ----------

    fn scsi_init(&mut self, di: usize) -> Result<(), &'static str> {
        // INQUIRY: a direct-access block device, and its name.
        let n = self.bot_retry(di, &[0x12, 0, 0, 0, 36, 0], true, 36)?;
        if n < 32 { return Err("short INQUIRY data"); }
        let mut inq = [0u8; 36];
        unsafe { core::ptr::copy_nonoverlapping(self.msc(di).data.0 as *const u8, inq.as_mut_ptr(), 36) };
        if inq[0] & 0x1F != 0 { return Err("not a direct-access block device"); }
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim().into();
        let (vendor, product): (String, String) = (text(&inq[8..16]), text(&inq[16..32]));
        // TEST UNIT READY until the medium is ready (sticks report "power on" first).
        let mut ready = false;
        for _ in 0..20 {
            match self.bot(di, &[0; 6], false, 0) {
                Cmd::Ok(_) => { ready = true; break; }
                Cmd::Failed => { self.request_sense(di); }
                Cmd::Broken(_) => {}
            }
            crate::time::delay_ms(100);
        }
        if !ready { return Err("medium never became ready"); }
        // READ CAPACITY(10), or (16) for disks of 2 TiB and more.
        self.bot_retry(di, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], true, 8)?;
        let mut cap = [0u8; 32];
        unsafe { core::ptr::copy_nonoverlapping(self.msc(di).data.0 as *const u8, cap.as_mut_ptr(), 8) };
        let mut last = u32::from_be_bytes(cap[0..4].try_into().unwrap()) as u64;
        let mut block = u32::from_be_bytes(cap[4..8].try_into().unwrap());
        if last == 0xFFFF_FFFF {
            let mut cdb = [0u8; 16];
            cdb[0] = 0x9E; cdb[1] = 0x10; cdb[13] = 32;
            self.bot_retry(di, &cdb, true, 32)?;
            unsafe { core::ptr::copy_nonoverlapping(self.msc(di).data.0 as *const u8, cap.as_mut_ptr(), 32) };
            last = u64::from_be_bytes(cap[0..8].try_into().unwrap());
            block = u32::from_be_bytes(cap[8..12].try_into().unwrap());
        }
        if block != SECTOR as u32 { return Err("logical block size is not 512 bytes"); }
        let m = self.msc(di);
        m.sectors = last + 1;
        m.model = if product.is_empty() { vendor } else { alloc::format!("{} {}", vendor, product) };
        Ok(())
    }

    /// Read or write `n` sectors at `lba` through the bounce buffer, at most one chunk.
    fn rw_chunk(&mut self, di: usize, lba: u64, n: usize, write: bool) -> Result<(), &'static str> {
        let len = n * SECTOR;
        let mut cdb = [0u8; 16];
        let cdb_len = if lba + n as u64 > u32::MAX as u64 {
            cdb[0] = if write { 0x8A } else { 0x88 };
            cdb[2..10].copy_from_slice(&lba.to_be_bytes());
            cdb[10..14].copy_from_slice(&(n as u32).to_be_bytes());
            16
        } else {
            cdb[0] = if write { 0x2A } else { 0x28 };
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&(n as u16).to_be_bytes());
            10
        };
        let moved = self.bot_retry(di, &cdb[..cdb_len], !write, len)?;
        if moved != len { return Err("short transfer"); }
        Ok(())
    }

    /// Sector I/O for `UsbDisk`. `buf` is `sectors * 512` bytes.
    fn disk_io(&mut self, slot: u8, lba: u64, buf: *mut u8, sectors: usize, write: bool) -> Result<(), &'static str> {
        let di = self.device_index(slot).ok_or("USB disk was unplugged")?;
        if self.devices[di].msc.is_none() { return Err("not a USB disk"); }
        let per = self.msc(di).data_len / SECTOR;
        let mut done = 0;
        while done < sectors {
            let n = (sectors - done).min(per);
            let bounce = self.msc(di).data.0 as *mut u8;
            let p = unsafe { buf.add(done * SECTOR) };
            if write { unsafe { core::ptr::copy_nonoverlapping(p, bounce, n * SECTOR) }; }
            self.rw_chunk(di, lba + done as u64, n, write)?;
            if !write { unsafe { core::ptr::copy_nonoverlapping(bounce, p, n * SECTOR) }; }
            done += n;
        }
        Ok(())
    }

    /// SYNCHRONIZE CACHE(10): push the device's write cache to flash. Devices without a
    /// cache may refuse it, which is fine.
    fn disk_sync(&mut self, slot: u8) -> Result<(), &'static str> {
        if let Some(di) = self.device_index(slot) {
            if self.devices[di].msc.is_some() { let _ = self.bot(di, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], false, 0); }
        }
        Ok(())
    }

    /// (sectors, model) of the disk in `slot`.
    pub fn disk_info(&self, slot: u8) -> Option<(u64, String)> {
        let d = self.devices.iter().find(|d| d.slot == slot)?;
        d.msc.as_ref().map(|m| (m.sectors, m.model.clone()))
    }
}

/// A USB disk as the block layer sees it ("usb0", ...). Every call takes the
/// controller lock for the whole transfer.
pub struct UsbDisk {
    pub ctrl: Arc<Mutex<Xhci>>,
    pub slot: u8,
    pub name: String,
    pub sectors: u64,
    pub model: String,
}

impl BlockDriver for UsbDisk {
    fn name(&self) -> String { self.name.clone() }
    fn sectors(&self) -> u64 { self.sectors }
    fn model(&self) -> String { self.model.clone() }
    fn kind(&self) -> DiskKind { DiskKind::Usb }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        self.ctrl.lock().disk_io(self.slot, lba, buf.as_mut_ptr(), buf.len() / SECTOR, false)
    }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        self.ctrl.lock().disk_io(self.slot, lba, data.as_ptr() as *mut u8, data.len() / SECTOR, true)
    }
    fn flush(&self) -> Result<(), &'static str> { self.ctrl.lock().disk_sync(self.slot) }
}
