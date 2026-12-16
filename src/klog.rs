//! Kernel log: a ring buffer of everything the kernel prints to the serial port
//! (`serial_println!`), each line stamped with the time since boot like Linux's printk.
//!
//! Readers:
//! - `/proc/kmsg` and `/dev/kmsg` (whole buffer, `/dev/kmsg` in Linux's record format),
//! - the `syslog` system call (`klogctl`), which is what BusyBox `dmesg` uses,
//! - netconsole (`net::netconsole`), which sends each line as a UDP datagram,
//! - the serial port itself still gets every byte as it is printed.
//!
//! The buffer is a static array (works before the heap exists) behind a spin lock taken
//! with interrupts off; writers never allocate, so logging from interrupt handlers is
//! fine. Old text is overwritten once the buffer is full; `READ_CLEAR`/`CLEAR` only move
//! the start of what `dmesg` shows.
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::sync::SpinLock;

const SIZE: usize = 128 * 1024;

struct Ring {
    buf: [u8; SIZE],
    /// Bytes ever written (the next byte goes to `head % SIZE`).
    head: u64,
    /// Start of the current line has been stamped already.
    mid_line: bool,
    /// Lines ever started (record sequence numbers for /dev/kmsg).
    lines: u64,
}

static RING: SpinLock<Ring> = SpinLock::new(Ring { buf: [0; SIZE], head: 0, mid_line: false, lines: 0 });
/// Position `syslog(CLEAR)` moved the start of `dmesg` output to.
static CLEARED: AtomicU64 = AtomicU64::new(0);
/// Position up to which `syslog(READ)` (destructive read) has consumed.
static READ_POS: AtomicU64 = AtomicU64::new(0);

impl Ring {
    fn push(&mut self, b: u8) {
        self.buf[(self.head % SIZE as u64) as usize] = b;
        self.head += 1;
    }
    fn oldest(&self) -> u64 { self.head.saturating_sub(SIZE as u64) }
    fn copy(&self, from: u64, to: u64, out: &mut Vec<u8>) {
        for p in from.max(self.oldest())..to { out.push(self.buf[(p % SIZE as u64) as usize]); }
    }
}

/// Append text printed by the kernel. Called from `serial::_print` (interrupts off).
/// Break the ring's lock (panic paths only).
pub unsafe fn force_unlock() { if RING.is_locked() { unsafe { RING.force_unlock() } } }

pub fn write(s: &str) {
    // Re-entered on this CPU (an NMI landed in a write): this text stays out of the log
    // rather than wait for ourselves. The serial port still gets it.
    if RING.held_here() { return; }
    let mut r = RING.lock();
    for &b in s.as_bytes() {
        if !r.mid_line {
            if b == b'\n' { r.push(b'\n'); continue; } // keep blank lines blank
            r.lines += 1;
            let mut stamp = [0u8; 16];
            let n = stamp_into(&mut stamp);
            for &c in &stamp[..n] { r.push(c); }
            r.mid_line = true;
        }
        r.push(b);
        if b == b'\n' { r.mid_line = false; }
    }
}

/// "[%5u.%06u] " from the monotonic clock (works before the TSC is calibrated).
fn stamp_into(out: &mut [u8; 16]) -> usize {
    let us = crate::time::monotonic_ns() / 1000;
    let (s, frac) = (us / 1_000_000, us % 1_000_000);
    let mut tmp = [0u8; 20];
    let mut n = 0;
    let mut v = s;
    loop { tmp[n] = b'0' + (v % 10) as u8; n += 1; v /= 10; if v == 0 { break; } }
    while n < 5 { tmp[n] = b' '; n += 1; }
    let mut o = 0;
    out[o] = b'['; o += 1;
    for i in (0..n).rev() { if o < 7 { out[o] = tmp[i]; o += 1; } }
    out[o] = b'.'; o += 1;
    let mut f = [0u8; 6];
    let mut v = frac;
    for i in (0..6).rev() { f[i] = b'0' + (v % 10) as u8; v /= 10; }
    for c in f { out[o] = c; o += 1; }
    out[o] = b']'; o += 1;
    out[o] = b' '; o += 1;
    o
}

/// Total bytes ever logged (a cursor for incremental readers such as netconsole).
pub fn head() -> u64 { x86_64::instructions::interrupts::without_interrupts(|| RING.lock().head) }

/// Text between `from` and the current end, and the new cursor. If `from` fell out of
/// the buffer, reading resumes at the oldest byte still there.
pub fn read_from(from: u64, max: usize) -> (Vec<u8>, u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let r = RING.lock();
        let start = from.max(r.oldest());
        let end = r.head.min(start + max as u64);
        let mut v = Vec::with_capacity((end - start) as usize);
        r.copy(start, end, &mut v);
        (v, end)
    })
}

/// Everything still in the buffer (what `dmesg` shows), from the last `CLEAR`.
pub fn snapshot() -> Vec<u8> {
    let from = CLEARED.load(Ordering::Relaxed);
    x86_64::instructions::interrupts::without_interrupts(|| {
        let r = RING.lock();
        let mut v = Vec::new();
        r.copy(from, r.head, &mut v);
        v
    })
}

/// The buffer in Linux's /dev/kmsg record format: "6,<seq>,<usec>,-;<text>".
pub fn kmsg_records() -> Vec<u8> {
    let text = snapshot();
    let mut out = Vec::with_capacity(text.len() + text.len() / 8);
    let mut seq = 0u64;
    for line in text.split(|&b| b == b'\n') {
        if line.is_empty() { continue; }
        // "[    1.234567] msg"
        let (usec, msg) = match (line.first(), line.iter().position(|&b| b == b']')) {
            (Some(b'['), Some(close)) => {
                let ts = core::str::from_utf8(&line[1..close]).unwrap_or("0").trim();
                let (s, f) = ts.split_once('.').unwrap_or((ts, "0"));
                let usec = s.parse::<u64>().unwrap_or(0) * 1_000_000 + f.parse::<u64>().unwrap_or(0);
                (usec, line.get(close + 2..).unwrap_or(&[]))
            }
            _ => (0, line),
        };
        out.extend_from_slice(alloc::format!("6,{},{},-;", seq, usec).as_bytes());
        out.extend_from_slice(msg);
        out.push(b'\n');
        seq += 1;
    }
    out
}

// ---------- syslog(2) / klogctl ----------

pub const SYSLOG_ACTION_CLOSE: u64 = 0;
pub const SYSLOG_ACTION_OPEN: u64 = 1;
pub const SYSLOG_ACTION_READ: u64 = 2;
pub const SYSLOG_ACTION_READ_ALL: u64 = 3;
pub const SYSLOG_ACTION_READ_CLEAR: u64 = 4;
pub const SYSLOG_ACTION_CLEAR: u64 = 5;
pub const SYSLOG_ACTION_SIZE_UNREAD: u64 = 9;
pub const SYSLOG_ACTION_SIZE_BUFFER: u64 = 10;

/// Text for `syslog(READ_ALL)`: like Linux, every line carries a "<6>" level prefix
/// (dmesg strips it unless run with -r).
pub fn syslog_text(from: u64) -> Vec<u8> {
    let text = x86_64::instructions::interrupts::without_interrupts(|| {
        let r = RING.lock();
        let mut v = Vec::new();
        r.copy(from, r.head, &mut v);
        v
    });
    let mut out = Vec::with_capacity(text.len() + text.len() / 16);
    let mut start = true;
    for b in text {
        if start && b != b'\n' { out.extend_from_slice(b"<6>"); }
        out.push(b);
        start = b == b'\n';
    }
    out
}

/// The syslog system call, minus the copy to user space: returns the bytes to copy
/// (for read actions) or a plain result.
pub enum SyslogResult { Data(Vec<u8>), Value(i64) }

pub fn syslog(action: u64, len: usize) -> Result<SyslogResult, i64> {
    use crate::syscall::errno::EINVAL;
    match action {
        SYSLOG_ACTION_CLOSE | SYSLOG_ACTION_OPEN => Ok(SyslogResult::Value(0)),
        SYSLOG_ACTION_READ => {
            let from = READ_POS.load(Ordering::Relaxed).max(CLEARED.load(Ordering::Relaxed));
            let mut v = syslog_text(from);
            v.truncate(len);
            READ_POS.store(head(), Ordering::Relaxed);
            Ok(SyslogResult::Data(v))
        }
        SYSLOG_ACTION_READ_ALL | SYSLOG_ACTION_READ_CLEAR => {
            let v = syslog_text(CLEARED.load(Ordering::Relaxed));
            // The newest `len` bytes, like Linux.
            let v = if v.len() > len { v[v.len() - len..].to_vec() } else { v };
            if action == SYSLOG_ACTION_READ_CLEAR { CLEARED.store(head(), Ordering::Relaxed); }
            Ok(SyslogResult::Data(v))
        }
        SYSLOG_ACTION_CLEAR => { CLEARED.store(head(), Ordering::Relaxed); Ok(SyslogResult::Value(0)) }
        6..=8 => Ok(SyslogResult::Value(0)), // console log level: nothing to change
        SYSLOG_ACTION_SIZE_UNREAD => {
            let from = READ_POS.load(Ordering::Relaxed).max(CLEARED.load(Ordering::Relaxed));
            Ok(SyslogResult::Value((head() - from.min(head())) as i64))
        }
        SYSLOG_ACTION_SIZE_BUFFER => Ok(SyslogResult::Value(SIZE as i64)),
        _ => Err(EINVAL),
    }
}

#[test_case]
fn klog_stamps_lines_and_wraps() {
    crate::serial_println!(); // the test harness left its "name..." line open
    let before = head();
    crate::serial_println!("klog test line one");
    crate::serial_println!("klog test line two");
    let (text, end) = read_from(before, 1 << 20);
    let s = core::str::from_utf8(&text).unwrap();
    assert!(end > before);
    let lines: Vec<&str> = s.lines().collect();
    assert_eq!(lines.len(), 2, "{:?}", s);
    assert!(lines[0].starts_with('[') && lines[0].ends_with("] klog test line one"), "{:?}", lines[0]);
    assert!(lines[1].ends_with("klog test line two"));
    let recs = kmsg_records();
    assert!(core::str::from_utf8(&recs).unwrap().lines().any(|l| l.starts_with("6,") && l.ends_with(",-;klog test line two")));
    let sys = syslog_text(before);
    assert!(sys.starts_with(b"<6>["), "{:?}", core::str::from_utf8(&sys));
}
