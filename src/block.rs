//! Block devices.
//!
//! Drivers (ATA, AHCI, NVMe, the RAM disk, partitions) implement `BlockDriver`. They
//! hand the driver to `register`, which wraps it in a `BlockDevice`: the only handle
//! the rest of the kernel ever gets (`devices()`). Filesystems see `BlockDevice` alone.
//!
//! ## Safety policy for real hardware (enforced here, not in the drivers)
//!
//! The machine's own disks may hold another OS (the development machine's NVMe and
//! SATA disks hold its Linux install). So:
//!
//! - A `DiskKind::Physical` device (ATA, AHCI, NVMe) is **read-only** unless
//!   `real_disk_writes_allowed()`: under a hypervisor (QEMU disks are image files) or
//!   when the kernel was built with the `real-disk-writes` feature (off by default).
//! - `register` decides that flag; the driver's `write_sectors` is only reachable
//!   through `BlockDevice::write`, which refuses before any driver code runs. (The
//!   AHCI/NVMe drivers check a copy of the flag as well, as a second line of defence.)
//! - A USB disk (`DiskKind::Usb`) is read-only the same way, with two exceptions, both
//!   GPT partitions matched by name *and* our own type GUID:
//!   - `KELLOS-LOG` (`GUID_KELLOS_LOG`), which tools/mkusb.sh puts on the boot stick
//!     for the kernel log (logdisk.rs), and
//!   - `KELLOS-DATA` (`GUID_KELLOS_DATA`), which tools/flashusb.sh adds to the stick:
//!     the ext2 filesystem that keeps /root between boots (ext2::mount_data).
//!   Their sectors become the disk's *write windows*; nothing outside them is ever
//!   written. Only the first partition of each kind on a disk counts.
//! - Partitions inherit their disk's flag and write through the disk's `BlockDevice`.
//! - The RAM disk (`DiskKind::Ram`) is always writable: it is a copy in memory.
//!
//! Which devices may be *mounted* is the filesystem's policy: see `ext2::init`.
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::sync::SpinLock;

pub const SECTOR: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskKind {
    /// A disk behind a real storage controller (ATA, AHCI, NVMe).
    Physical,
    /// Memory (the bootloader-loaded RAM disk).
    Ram,
    /// A GPT/MBR partition of another device.
    Partition,
    /// A USB mass-storage device (a stick: maybe the one we booted from).
    Usb,
}

/// What a disk driver provides. Only the block layer calls these.
pub trait BlockDriver: Send + Sync {
    /// Short name for logs and /proc ("ata0s", "ahci0p1", "nvme0n1", ...).
    fn name(&self) -> String;
    /// Size in 512-byte sectors.
    fn sectors(&self) -> u64;
    /// Read `buf.len() / 512` sectors starting at `lba` (bounds already checked).
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str>;
    /// Write `data.len() / 512` sectors at `lba` (bounds and read-only already checked).
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str>;
    /// Model string from IDENTIFY, if the device has one.
    fn model(&self) -> String { String::new() }
    fn kind(&self) -> DiskKind { DiskKind::Physical }
    /// Partition name (GPT) or type (MBR), for partitions.
    fn label(&self) -> Option<String> { None }
    /// For partitions: the GPT partition name, exactly as stored.
    fn gpt_name(&self) -> Option<String> { None }
    /// For partitions: the GPT partition type GUID (as stored).
    fn gpt_type(&self) -> Option<[u8; 16]> { None }
    /// Make completed writes durable: flush the device's volatile write cache (ATA
    /// FLUSH CACHE, NVMe FLUSH, SCSI SYNCHRONIZE CACHE). Writes themselves don't
    /// flush; the block layer calls this only where durability is promised (fsync,
    /// sync, unmount, shutdown, journal commit barriers).
    fn flush(&self) -> Result<(), &'static str> { Ok(()) }
}

/// A registered block device. Every read and write goes through here.
pub struct BlockDevice {
    drv: Arc<dyn BlockDriver>,
    read_only: bool,
    kind: DiskKind,
    /// Sectors writable even though the device is read-only: (first, count) each. Set
    /// once, by `wrap`, for a USB disk's log and data partitions.
    write_windows: spin::Once<Vec<(u64, u64)>>,
    /// Written to since the last flush began: a flush of a clean device is skipped.
    dirty: AtomicBool,
}

impl BlockDevice {
    /// Wrap a driver, deciding its read-only flag from the policy above.
    /// `parent_ro` is the disk's flag, for partitions.
    pub fn new(drv: Arc<dyn BlockDriver>, parent_ro: bool) -> BlockDevice {
        let kind = drv.kind();
        let read_only = match kind {
            DiskKind::Physical | DiskKind::Usb => !real_disk_writes_allowed(),
            DiskKind::Ram => false,
            DiskKind::Partition => parent_ro,
        };
        BlockDevice { drv, read_only, kind, write_windows: spin::Once::new(), dirty: AtomicBool::new(false) }
    }

    pub fn name(&self) -> String { self.drv.name() }
    pub fn sectors(&self) -> u64 { self.drv.sectors() }
    pub fn model(&self) -> String { self.drv.model() }
    pub fn kind(&self) -> DiskKind { self.kind }
    pub fn label(&self) -> Option<String> { self.drv.label() }
    pub fn gpt_name(&self) -> Option<String> { self.drv.gpt_name() }
    pub fn gpt_type(&self) -> Option<[u8; 16]> { self.drv.gpt_type() }
    /// Writes refused (see the module docs), apart from the write window.
    pub fn read_only(&self) -> bool { self.read_only }
    /// The write windows of a read-only disk (empty for most).
    pub fn write_windows(&self) -> &[(u64, u64)] { self.write_windows.get().map(|v| v.as_slice()).unwrap_or(&[]) }
    /// Flush the device's write cache if anything was written since the last flush.
    /// Every write before this call is durable when it returns Ok. (Writes are
    /// synchronous: a write that has returned is in the device, maybe in its cache.)
    pub fn flush(&self) -> Result<(), &'static str> {
        if self.read_only && self.write_windows().is_empty() { return Ok(()); }
        // Cleared before the command: a write racing with it marks the device again.
        if !self.dirty.swap(false, Ordering::AcqRel) { return Ok(()); }
        FLUSHES.fetch_add(1, Ordering::Relaxed);
        trace(self, Event::Flush);
        let r = self.drv.flush();
        if r.is_err() { self.dirty.store(true, Ordering::Release); }
        r
    }

    /// `flush`, logging (rather than returning) a failure.
    pub fn sync(&self) {
        if let Err(e) = self.flush() { crate::serial_println!("[block] {}: cache flush failed: {}", self.name(), e); }
    }

    /// Read `buf.len() / 512` sectors at `lba`.
    pub fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> {
        check(self.sectors(), lba, buf.len())?;
        self.drv.read(lba, buf)
    }

    /// Same as `read` (kept for callers that want to say so).
    pub fn read_checked(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> { self.read(lba, buf) }

    /// Write `data.len() / 512` sectors at `lba`, unless the device is read-only.
    pub fn write(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> {
        let n = (data.len() / SECTOR) as u64;
        let in_window = self.write_windows().iter().any(|&(first, count)| {
            lba >= first && lba.checked_add(n).is_some_and(|end| end <= first + count)
        });
        if self.read_only && !in_window {
            WRITES_REFUSED.fetch_add(1, Ordering::Relaxed);
            return Err("device is read-only");
        }
        check(self.sectors(), lba, data.len())?;
        WRITES.fetch_add(1, Ordering::Relaxed);
        let r = self.drv.write_sectors(lba, data);
        if TRACING.load(Ordering::Relaxed) {
            for (i, s) in data.chunks(SECTOR).enumerate() {
                let mut head = [0u8; 32];
                head.copy_from_slice(&s[..32]);
                trace(self, Event::Write { lba: lba + i as u64, head });
            }
        }
        // Marked after the write: a flush that began before it finished needn't cover it.
        self.dirty.store(true, Ordering::Release);
        r
    }
}

/// Write calls and cache flushes passed to drivers, all devices (tests compare them).
/// A partition's write or flush counts twice: once for it, once for its disk.
pub static WRITES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static FLUSHES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A write (one per sector, with its first 32 bytes) or a cache flush, as passed to
/// a device's driver: tests check the order of barriers against the data (`trace_*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event { Write { lba: u64, head: [u8; 32] }, Flush }

static TRACING: AtomicBool = AtomicBool::new(false);
static TRACE: SpinLock<Vec<(String, Event)>> = SpinLock::new(Vec::new());

fn trace(d: &BlockDevice, e: Event) {
    if TRACING.load(Ordering::Relaxed) {
        let name = d.name();
        x86_64::instructions::interrupts::without_interrupts(|| { let mut t = TRACE.lock(); if t.len() < 1 << 18 { t.push((name, e)) } });
    }
}

/// Tests: start recording every device's writes and flushes (from empty).
pub fn trace_start() {
    x86_64::instructions::interrupts::without_interrupts(|| TRACE.lock().clear());
    TRACING.store(true, Ordering::Relaxed);
}

/// Tests: stop recording; the events of device `name`, in order.
pub fn trace_stop(name: &str) -> Vec<Event> {
    TRACING.store(false, Ordering::Relaxed);
    let all = x86_64::instructions::interrupts::without_interrupts(|| core::mem::take(&mut *TRACE.lock()));
    all.into_iter().filter(|(n, _)| n == name).map(|(_, e)| e).collect()
}

/// Flush every registered device (sync(2) and shutdown, after the filesystems).
pub fn flush_all() {
    let devs: Vec<Arc<BlockDevice>> = DEVICES.lock().clone();
    for d in devs { d.sync(); }
}

/// Writes refused by the read-only policy (tests check it).
pub static WRITES_REFUSED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn check(sectors: u64, lba: u64, len: usize) -> Result<(), &'static str> {
    if len % SECTOR != 0 { return Err("length is not a multiple of 512"); }
    let end = lba.checked_add((len / SECTOR) as u64).ok_or("LBA overflow")?;
    if end > sectors { return Err("access past the end of the device"); }
    Ok(())
}

/// CPUID.1:ECX bit 31: we run under a hypervisor.
pub fn under_hypervisor() -> bool {
    !SIMULATE_BARE_METAL.load(Ordering::Relaxed) && core::arch::x86_64::__cpuid(1).ecx >> 31 & 1 == 1
}

/// Tests only: behave as on bare metal (`under_hypervisor()` false) so the read-only
/// and mount policies can be exercised in QEMU. Affects devices registered afterwards.
pub static SIMULATE_BARE_METAL: AtomicBool = AtomicBool::new(false);

/// May drivers of real disks (ATA, AHCI, NVMe) write? See the module docs.
pub fn real_disk_writes_allowed() -> bool { cfg!(feature = "real-disk-writes") || under_hypervisor() }

static DEVICES: SpinLock<Vec<Arc<BlockDevice>>> = SpinLock::new(Vec::new());

/// Register a disk (and, if it has a partition table, its partitions).
pub fn register(drv: Arc<dyn BlockDriver>) -> Arc<BlockDevice> {
    let (d, parts) = wrap(drv);
    add(d.clone());
    for p in parts { add(p); }
    d
}

/// The `BlockDevice` for a disk and its partitions, with the policy applied, without
/// registering them (tests use this to check the policy).
pub fn wrap(drv: Arc<dyn BlockDriver>) -> (Arc<BlockDevice>, Vec<Arc<BlockDevice>>) {
    let d = Arc::new(BlockDevice::new(drv, false));
    let mut out = Vec::new();
    if d.kind() != DiskKind::Partition {
        match scan_partitions(&d) {
            Ok(parts) => {
                let (mut log, mut data) = (false, false);
                let mut windows = Vec::new();
                for p in parts {
                    let usb = d.kind() == DiskKind::Usb;
                    let w = if usb && !log && is_log_partition(&p.scheme) { log = true; true }
                        else if usb && !data && is_data_partition(&p.scheme) { data = true; true }
                        else { false };
                    if w { windows.push((p.start, p.count)); }
                    out.push(Arc::new(BlockDevice::new(Arc::new(p), d.read_only() && !w)));
                }
                if !windows.is_empty() { d.write_windows.call_once(|| windows); }
            }
            Err(e) => crate::serial_println!("[block] {}: partition table unreadable ({})", d.name(), e),
        }
    }
    (d, out)
}

/// The kernel-log partition tools/mkusb.sh makes: name and type must both match.
pub fn is_log_partition(s: &Scheme) -> bool {
    matches!(s, Scheme::Gpt { type_guid, name } if *type_guid == GUID_KELLOS_LOG && name == LOG_PARTITION_NAME)
}

pub const LOG_PARTITION_NAME: &str = "KELLOS-LOG";

/// The data partition tools/flashusb.sh adds to the stick: name and type must both match.
pub fn is_data_partition(s: &Scheme) -> bool {
    matches!(s, Scheme::Gpt { type_guid, name } if *type_guid == GUID_KELLOS_DATA && name == DATA_PARTITION_NAME)
}

pub const DATA_PARTITION_NAME: &str = "KELLOS-DATA";

fn add(d: Arc<BlockDevice>) {
    crate::serial_println!("[block] {}: {} MiB{}{}{}", d.name(), d.sectors() * SECTOR as u64 >> 20,
        if d.model().is_empty() { String::new() } else { alloc::format!(" \"{}\"", d.model()) },
        d.label().map(|l| alloc::format!(" {}", l)).unwrap_or_default(),
        if d.read_only() && !d.write_windows().is_empty() { " (read-only except its kellos partitions)" }
        else if d.read_only() { " (read-only)" } else { "" });
    x86_64::instructions::interrupts::without_interrupts(|| DEVICES.lock().push(d));
}

pub fn devices() -> Vec<Arc<BlockDevice>> {
    x86_64::instructions::interrupts::without_interrupts(|| DEVICES.lock().clone())
}

pub fn find(name: &str) -> Option<Arc<BlockDevice>> { devices().into_iter().find(|d| d.name() == name) }

/// Find every disk: the bootloader's RAM disk, AHCI and NVMe controllers, then the
/// legacy IDE primary slave (the ATA driver's only position, where QEMU's i440fx puts
/// `-drive if=ide,index=1`). Idempotent.
pub fn probe() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(|| {
        crate::ramdisk::probe();
        crate::drivers::block::ahci::probe();
        crate::drivers::block::nvme::probe();
        match crate::drivers::block::ata::Ata::primary_slave() {
            Some(d) => { register(Arc::new(d)); }
            None => crate::hw::skipped("ata", "no legacy IDE controller/disk at 0x1F0"),
        }
    });
}

// ---------- partition tables ----------

/// One partition: a window onto its disk. Reads and writes go through the disk's
/// `BlockDevice`, so the disk's read-only flag applies.
pub struct Partition {
    pub disk: Arc<BlockDevice>,
    pub index: u32,
    pub start: u64,
    pub count: u64,
    pub scheme: Scheme,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scheme {
    /// GPT: type GUID (mixed-endian as stored) and the UTF-16 name.
    Gpt { type_guid: [u8; 16], name: String },
    /// MBR: partition type byte.
    Mbr { ty: u8 },
}

impl BlockDriver for Partition {
    fn name(&self) -> String { alloc::format!("{}-part{}", self.disk.name(), self.index) }
    fn sectors(&self) -> u64 { self.count }
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<(), &'static str> { self.disk.read(self.start + lba, buf) }
    fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<(), &'static str> { self.disk.write(self.start + lba, data) }
    fn kind(&self) -> DiskKind { DiskKind::Partition }
    fn label(&self) -> Option<String> {
        Some(match &self.scheme {
            Scheme::Gpt { type_guid, name } => alloc::format!("gpt \"{}\" {}", name, guid_type_name(type_guid)),
            Scheme::Mbr { ty } => alloc::format!("mbr type {:#04x}", ty),
        })
    }
    fn gpt_name(&self) -> Option<String> {
        match &self.scheme { Scheme::Gpt { name, .. } => Some(name.clone()), _ => None }
    }
    fn gpt_type(&self) -> Option<[u8; 16]> {
        match &self.scheme { Scheme::Gpt { type_guid, .. } => Some(*type_guid), _ => None }
    }
    fn flush(&self) -> Result<(), &'static str> { self.disk.flush() }
}

/// EFI System Partition: C12A7328-F81F-11D2-BA4B-00A0C93EC93B (as stored on disk).
pub const GUID_ESP: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
/// Linux filesystem data: 0FC63DAF-8483-4772-8E79-3D69D8477DE4.
pub const GUID_LINUX: [u8; 16] = [0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4];

/// kellos kernel log: 20F8B975-F1C5-438A-8C6F-F1ED4FC691A0 (our own, random).
pub const GUID_KELLOS_LOG: [u8; 16] = [0x75, 0xB9, 0xF8, 0x20, 0xC5, 0xF1, 0x8A, 0x43, 0x8C, 0x6F, 0xF1, 0xED, 0x4F, 0xC6, 0x91, 0xA0];
/// kellos data (/root): 326B31F5-4C58-4EE9-806B-4EBBC6B98DDC (our own, random).
pub const GUID_KELLOS_DATA: [u8; 16] = [0xF5, 0x31, 0x6B, 0x32, 0x58, 0x4C, 0xE9, 0x4E, 0x80, 0x6B, 0x4E, 0xBB, 0xC6, 0xB9, 0x8D, 0xDC];

fn guid_type_name(g: &[u8; 16]) -> &'static str {
    if *g == GUID_ESP { "(EFI system)" } else if *g == GUID_LINUX { "(Linux data)" } else if *g == GUID_KELLOS_LOG { "(kellos log)" } else if *g == GUID_KELLOS_DATA { "(kellos data)" } else { "" }
}

/// CRC-32 (IEEE, reflected), as GPT uses.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 { c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 }; }
    }
    !c
}

fn le16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn le64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// A partition table entry found by `parse_table` (before it becomes a device).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry { pub index: u32, pub start: u64, pub count: u64, pub scheme: Scheme }

/// Read and parse `d`'s partition table: GPT (header CRC and entry-array CRC checked,
/// backup header if the primary is bad), else MBR primary partitions. A disk with no
/// table (a bare filesystem) gives an empty list.
pub fn scan_partitions(d: &Arc<BlockDevice>) -> Result<Vec<Partition>, &'static str> {
    if d.sectors() < 2 { return Ok(Vec::new()); }
    let mut read = |lba: u64, n: usize| -> Result<Vec<u8>, &'static str> {
        let mut v = alloc::vec![0u8; n * SECTOR];
        d.read(lba, &mut v)?;
        Ok(v)
    };
    let entries = parse_table(d.sectors(), &mut read)?;
    Ok(entries.into_iter().map(|e| Partition { disk: d.clone(), index: e.index, start: e.start, count: e.count, scheme: e.scheme }).collect())
}

/// The parser behind `scan_partitions`, over any sector reader (unit-testable).
pub fn parse_table(sectors: u64, read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>, &'static str>) -> Result<Vec<Entry>, &'static str> {
    let mbr = read(0, 1)?;
    let has_sig = mbr[510] == 0x55 && mbr[511] == 0xAA;
    let protective = has_sig && (0..4).any(|i| mbr[446 + 16 * i + 4] == 0xEE);
    // GPT: try the primary header, then the backup at the last sector.
    if protective || !has_sig {
        for hdr_lba in [1, sectors - 1] {
            if let Some(v) = parse_gpt(hdr_lba, sectors, read)? { return Ok(v); }
        }
        if protective { return Err("protective MBR but no valid GPT header"); }
        return Ok(Vec::new());
    }
    // MBR primaries (extended partitions are listed but not followed).
    let mut v = Vec::new();
    for i in 0..4 {
        let e = &mbr[446 + 16 * i..446 + 16 * i + 16];
        let (ty, start, count) = (e[4], le32(e, 8) as u64, le32(e, 12) as u64);
        if ty == 0 || count == 0 { continue; }
        if e[0] & 0x7F != 0 { return Ok(Vec::new()); } // boot flag must be 0x00/0x80: not an MBR (a VBR/filesystem)
        if start + count > sectors { continue; }
        v.push(Entry { index: i as u32 + 1, start, count, scheme: Scheme::Mbr { ty } });
    }
    Ok(v)
}

fn parse_gpt(hdr_lba: u64, sectors: u64, read: &mut dyn FnMut(u64, usize) -> Result<Vec<u8>, &'static str>) -> Result<Option<Vec<Entry>>, &'static str> {
    let h = read(hdr_lba, 1)?;
    if &h[0..8] != b"EFI PART" { return Ok(None); }
    let hsize = le32(&h, 12) as usize;
    if !(92..=SECTOR).contains(&hsize) { return Ok(None); }
    let mut hc = h[..hsize].to_vec();
    hc[16..20].fill(0);
    if crc32(&hc) != le32(&h, 16) { crate::serial_println!("[block] GPT header at LBA {} fails its CRC", hdr_lba); return Ok(None); }
    let (array_lba, n, esize, array_crc) = (le64(&h, 72), le32(&h, 80) as usize, le32(&h, 84) as usize, le32(&h, 88));
    if esize < 128 || esize % 8 != 0 || n == 0 || n > 1024 { return Ok(None); }
    let bytes = n * esize;
    let secs = bytes.div_ceil(SECTOR);
    if array_lba + secs as u64 > sectors { return Ok(None); }
    let arr = read(array_lba, secs)?;
    if crc32(&arr[..bytes]) != array_crc { crate::serial_println!("[block] GPT entry array fails its CRC"); return Ok(None); }
    let mut v = Vec::new();
    for i in 0..n {
        let e = &arr[i * esize..(i + 1) * esize];
        let type_guid: [u8; 16] = e[0..16].try_into().unwrap();
        if type_guid == [0; 16] { continue; }
        let (first, last) = (le64(e, 32), le64(e, 40));
        if last < first || last >= sectors { continue; }
        let units: Vec<u16> = (0..36).map(|k| le16(e, 56 + 2 * k)).take_while(|&u| u != 0).collect();
        let name = String::from_utf16_lossy(&units);
        v.push(Entry { index: i as u32 + 1, start: first, count: last - first + 1, scheme: Scheme::Gpt { type_guid, name } });
    }
    Ok(Some(v))
}

#[test_case]
fn crc32_matches_the_reference() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

/// Build a small GPT disk in memory (what sgdisk would write) and parse it back.
#[cfg(test)]
pub fn make_gpt_image(sectors: u64, parts: &[(u64, u64, [u8; 16], &str)]) -> Vec<u8> {
    let mut img = alloc::vec![0u8; sectors as usize * SECTOR];
    // protective MBR
    img[446 + 4] = 0xEE;
    img[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    img[446 + 12..446 + 16].copy_from_slice(&((sectors - 1).min(0xFFFF_FFFF) as u32).to_le_bytes());
    img[510] = 0x55; img[511] = 0xAA;
    let mut arr = alloc::vec![0u8; 128 * 128];
    for (i, (first, last, ty, name)) in parts.iter().enumerate() {
        let e = &mut arr[i * 128..(i + 1) * 128];
        e[0..16].copy_from_slice(ty);
        e[16] = i as u8 + 1; // unique GUID: anything non-zero
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (k, u) in name.encode_utf16().enumerate() { e[56 + 2 * k..58 + 2 * k].copy_from_slice(&u.to_le_bytes()); }
    }
    img[2 * SECTOR..2 * SECTOR + arr.len()].copy_from_slice(&arr);
    let mut h = alloc::vec![0u8; 92];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&1u64.to_le_bytes());
    h[32..40].copy_from_slice(&(sectors - 1).to_le_bytes());
    h[40..48].copy_from_slice(&34u64.to_le_bytes());
    h[48..56].copy_from_slice(&(sectors - 34).to_le_bytes());
    h[72..80].copy_from_slice(&2u64.to_le_bytes());
    h[80..84].copy_from_slice(&128u32.to_le_bytes());
    h[84..88].copy_from_slice(&128u32.to_le_bytes());
    h[88..92].copy_from_slice(&crc32(&arr).to_le_bytes());
    let c = crc32(&h);
    h[16..20].copy_from_slice(&c.to_le_bytes());
    img[SECTOR..SECTOR + 92].copy_from_slice(&h);
    img
}

#[test_case]
fn gpt_and_mbr_tables_parse() {
    let img = make_gpt_image(4096, &[(64, 1087, GUID_ESP, "EFI"), (1088, 4000, GUID_LINUX, "KELLOS")]);
    let mut rd = |lba: u64, n: usize| Ok(img[lba as usize * SECTOR..(lba as usize + n) * SECTOR].to_vec());
    let v = parse_table(4096, &mut rd).unwrap();
    assert_eq!(v.len(), 2);
    assert_eq!((v[0].start, v[0].count), (64, 1024));
    assert_eq!(v[1].scheme, Scheme::Gpt { type_guid: GUID_LINUX, name: "KELLOS".into() });
    // Corrupt the primary header: the backup is missing too, so it's an error.
    let mut bad = img.clone();
    bad[SECTOR + 30] ^= 1;
    let mut rd = |lba: u64, n: usize| Ok(bad[lba as usize * SECTOR..(lba as usize + n) * SECTOR].to_vec());
    assert!(parse_table(4096, &mut rd).is_err());
    // MBR with one Linux partition.
    let mut m = alloc::vec![0u8; 4096 * SECTOR];
    m[446] = 0x80; m[446 + 4] = 0x83;
    m[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    m[446 + 12..446 + 16].copy_from_slice(&1000u32.to_le_bytes());
    m[510] = 0x55; m[511] = 0xAA;
    let mut rd = |lba: u64, n: usize| Ok(m[lba as usize * SECTOR..(lba as usize + n) * SECTOR].to_vec());
    assert_eq!(parse_table(4096, &mut rd).unwrap(), alloc::vec![Entry { index: 1, start: 2048, count: 1000, scheme: Scheme::Mbr { ty: 0x83 } }]);
    // A bare ext2 filesystem (no 55AA at 510): no partitions.
    let z = alloc::vec![0u8; 4096 * SECTOR];
    let mut rd = |lba: u64, n: usize| Ok(z[lba as usize * SECTOR..(lba as usize + n) * SECTOR].to_vec());
    assert!(parse_table(4096, &mut rd).unwrap().is_empty());
}
