//! The kernel log on the boot USB stick, for bare-metal runs where the screen goes
//! dark (the NVIDIA driver takes the GPU) and nothing else is listening.
//!
//! tools/mkusb.sh gives the stick a small GPT partition named `RUSTOS-LOG` (type
//! `block::GUID_RUSTOS_LOG`); the block layer lets the kernel write that partition and
//! nothing else on the stick. At boot `start` finds it and claims the next of its slots,
//! one per boot, so the last few boots are kept. The log is written:
//!
//! - every second, by a delayed work item, from where the last write stopped;
//! - at a panic (`panic_flush`), synchronously, breaking whatever locks the dead
//!   kernel held (other CPUs are stopped by then).
//!
//! Read it back on Linux with tools/usblog.py.
//!
//! Layout (512-byte sectors, little endian):
//!
//! ```text
//!   sector 0           superblock: "RSLOGSB1", u32 version 1, u32 slots,
//!                      u64 sectors per slot, u64 boots so far
//!   1 + k*per_slot     slot k header: "RSLOGBT1", u64 boot number, u64 text bytes,
//!                      u64 boot time (Unix seconds, from the RTC), u32 flags
//!   ... + 1 ..         the text: exactly what /proc/kmsg shows, from boot on
//! ```
//!
//! Flags: 1 = the kernel panicked, 2 = the slot filled up (text cut), 4 = some text
//! was lost (more than the 128 KiB log ring arrived within one flush).
use crate::block::{self, BlockDevice, SECTOR};
use crate::sync::SpinLock;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

const SB_MAGIC: &[u8; 8] = b"RSLOGSB1";
const SLOT_MAGIC: &[u8; 8] = b"RSLOGBT1";
const SLOTS: u64 = 8;
/// Biggest write in one go (the USB driver's chunk size).
const MAX_WRITE: usize = 64 * 1024;
const FLUSH_MS: u64 = 1000;

pub const FLAG_PANIC: u32 = 1;
pub const FLAG_FULL: u32 = 2;
pub const FLAG_LOST: u32 = 4;

struct State {
    dev: Arc<BlockDevice>,
    /// First sector of this boot's slot (its header), and the slot's size in sectors.
    slot_lba: u64,
    slot_sectors: u64,
    boot: u64,
    boot_unix: u64,
    flags: u32,
    /// Text bytes in the slot so far, and the klog position they reach.
    written: u64,
    cursor: u64,
    /// Contents of the last, partly filled sector (rewritten with more text next time).
    tail: Vec<u8>,
}

static STATE: SpinLock<Option<State>> = SpinLock::new(None);

fn le64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }

/// The log partition, if a stick with one is attached.
pub fn find() -> Option<Arc<BlockDevice>> {
    block::devices().into_iter().find(|d| {
        d.gpt_name().as_deref() == Some(block::LOG_PARTITION_NAME) && d.gpt_type() == Some(block::GUID_RUSTOS_LOG) && !d.read_only()
    })
}

/// Claim a slot on `dev` for this boot and start writing the log there. Returns a
/// description for the boot log.
pub fn start_on(dev: Arc<BlockDevice>) -> Result<String, &'static str> {
    if x86_64::instructions::interrupts::without_interrupts(|| STATE.lock().is_some()) { return Err("already logging"); }
    let total = dev.sectors();
    if total < 1 + SLOTS * 64 { return Err("log partition too small (need 257 KiB)"); }
    let per = (total - 1) / SLOTS;
    // Superblock: format it if it isn't ours (a fresh stick has zeros there).
    let mut sb = alloc::vec![0u8; SECTOR];
    dev.read(0, &mut sb)?;
    let ours = &sb[0..8] == SB_MAGIC && le32(&sb, 8) == 1 && le32(&sb, 12) as u64 == SLOTS && le64(&sb, 16) == per;
    let boots = if ours { le64(&sb, 24) } else { 0 };
    let boot = boots + 1;
    sb.fill(0);
    sb[0..8].copy_from_slice(SB_MAGIC);
    sb[8..12].copy_from_slice(&1u32.to_le_bytes());
    sb[12..16].copy_from_slice(&(SLOTS as u32).to_le_bytes());
    sb[16..24].copy_from_slice(&per.to_le_bytes());
    sb[24..32].copy_from_slice(&boot.to_le_bytes());
    dev.write(0, &sb)?;
    let st = State {
        slot_lba: 1 + (boot % SLOTS) * per, slot_sectors: per, boot, boot_unix: crate::time::boot_unix(),
        flags: 0, written: 0, cursor: 0, tail: Vec::new(), dev: dev.clone(),
    };
    st.write_header()?;
    dev.sync();
    let desc = alloc::format!("{}, boot #{} in slot {} of {} ({} KiB each){}", dev.name(), boot, boot % SLOTS, SLOTS,
        per * SECTOR as u64 / 1024, if ours { "" } else { ", formatted" });
    x86_64::instructions::interrupts::without_interrupts(|| *STATE.lock() = Some(st));
    flush();
    Ok(desc)
}

/// Find the log partition and start logging to it, then every second. Returns what
/// happened, for the boot log; `None` when there is no stick with a log partition.
pub fn start() -> Option<String> {
    let dev = find()?;
    let r = match start_on(dev) {
        Ok(d) => d,
        Err(e) => return Some(alloc::format!("not started: {}", e)),
    };
    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    let w = WORK.call_once(|| crate::workqueue::DelayedWork::new("logdisk", || {
        flush();
        WORK.get().unwrap().queue(FLUSH_MS);
    }));
    w.queue(FLUSH_MS);
    Some(r)
}

/// Write out everything logged since the last flush. Errors are reported once per
/// flush on the serial port only (not into the log, which would feed itself).
pub fn flush() {
    let mut g = STATE.lock();
    let Some(st) = g.as_mut() else { return };
    if let Err(e) = st.flush() {
        crate::serial::print_bytes(alloc::format!("[logdisk] write failed: {}\n", e).as_bytes());
    }
}

/// Panic path: interrupts are off and the other CPUs are stopped. Break the locks the
/// write needs and write the rest of the log, panic message included.
pub fn panic_flush() {
    unsafe {
        if STATE.is_locked() { STATE.force_unlock(); }
        crate::drivers::usb::force_unlock();
    }
    let mut g = STATE.lock();
    let Some(st) = g.as_mut() else { return };
    st.flags |= FLAG_PANIC;
    let _ = st.flush();
}

/// Where this boot's log is going: (partition, boot number, text bytes written).
pub fn status() -> Option<(String, u64, u64)> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        STATE.lock().as_ref().map(|s| (s.dev.name(), s.boot, s.written))
    })
}

impl State {
    fn capacity(&self) -> u64 { (self.slot_sectors - 1) * SECTOR as u64 }

    fn write_header(&self) -> Result<(), &'static str> {
        let mut h = alloc::vec![0u8; SECTOR];
        h[0..8].copy_from_slice(SLOT_MAGIC);
        h[8..16].copy_from_slice(&self.boot.to_le_bytes());
        h[16..24].copy_from_slice(&self.written.to_le_bytes());
        h[24..32].copy_from_slice(&self.boot_unix.to_le_bytes());
        h[32..36].copy_from_slice(&self.flags.to_le_bytes());
        self.dev.write(self.slot_lba, &h)
    }

    fn flush(&mut self) -> Result<(), &'static str> {
        let flags_before = self.flags;
        let mut wrote = false;
        loop {
            let (mut text, end) = crate::klog::read_from(self.cursor, MAX_WRITE - SECTOR);
            let start = end - text.len() as u64;
            if start > self.cursor {
                // The ring wrapped past us: say so where the gap is.
                self.flags |= FLAG_LOST;
                let mut m = alloc::format!("\n[logdisk: {} bytes of log lost here]\n", start - self.cursor).into_bytes();
                m.extend_from_slice(&text);
                text = m;
            }
            self.cursor = end;
            if text.is_empty() { break; }
            self.append(&text)?;
            wrote = true;
            if self.flags & FLAG_FULL != 0 { break; }
        }
        if wrote || self.flags != flags_before {
            self.write_header()?;
            self.dev.sync();
        }
        Ok(())
    }

    /// Add text after what is in the slot: rewrite the partly filled last sector with
    /// the new text appended, in whole sectors.
    fn append(&mut self, text: &[u8]) -> Result<(), &'static str> {
        let room = self.capacity().saturating_sub(self.written) as usize;
        let text = if text.len() > room { self.flags |= FLAG_FULL; &text[..room] } else { text };
        if text.is_empty() { return Ok(()); }
        let first = self.written / SECTOR as u64;
        let mut buf = core::mem::take(&mut self.tail);
        buf.extend_from_slice(text);
        let used = buf.len();
        buf.resize(used.div_ceil(SECTOR) * SECTOR, 0);
        for (i, chunk) in buf.chunks(MAX_WRITE).enumerate() {
            self.dev.write(self.slot_lba + 1 + first + (i * MAX_WRITE / SECTOR) as u64, chunk)?;
        }
        self.written += text.len() as u64;
        let keep = used % SECTOR;
        self.tail = if keep == 0 { Vec::new() } else { buf[used - keep..used].to_vec() };
        Ok(())
    }
}
