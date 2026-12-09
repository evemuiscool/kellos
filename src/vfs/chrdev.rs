//! Character devices: a registry by major number, each driver with its own open hook
//! (which may look at the minor). Device nodes anywhere (devfs, tmpfs, ext2) open
//! through here.
//!
//! Registered here: mem (1: null 3, zero 5, full 7, random 8, urandom 9, kmsg 11),
//! tty (4: tty0 0) and tty aux (5: tty 0, console 1). Future drivers (/dev/nvidia*,
//! major 195) call `register`.
use super::file::{File, FileOps, PollState, PollWait, SnapshotFile};
use super::Result;
use crate::process;
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::tty;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

/// A driver's open hook: file operations for minor number `minor`.
pub type OpenHook = fn(minor: u32) -> Result<Arc<dyn FileOps>>;

static DRIVERS: SpinLockNoIrq<BTreeMap<u32, (&'static str, OpenHook)>> = SpinLockNoIrq::new(BTreeMap::new());

pub const MEM_MAJOR: u32 = 1;
pub const TTY_MAJOR: u32 = 4;
pub const TTYAUX_MAJOR: u32 = 5;

/// Register the driver for `major`. EBUSY if taken.
pub fn register(major: u32, name: &'static str, open: OpenHook) -> Result<()> {
    let mut d = DRIVERS.lock();
    if d.contains_key(&major) { return Err(EBUSY); }
    d.insert(major, (name, open));
    Ok(())
}

pub fn unregister(major: u32) { DRIVERS.lock().remove(&major); }

/// (major, name) of every driver (/proc/devices).
pub fn drivers() -> Vec<(u32, &'static str)> { DRIVERS.lock().iter().map(|(&m, &(n, _))| (m, n)).collect() }

/// File operations for opening the character device `rdev`.
pub fn open_fops(rdev: u64) -> Result<Arc<dyn FileOps>> {
    let hook = DRIVERS.lock().get(&super::major(rdev)).map(|d| d.1).ok_or(ENXIO)?;
    hook(super::minor(rdev))
}

/// Register the built-in drivers.
pub fn init() {
    let _ = register(MEM_MAJOR, "mem", open_mem);
    let _ = register(TTY_MAJOR, "tty", open_tty_minor);
    let _ = register(TTYAUX_MAJOR, "/dev/tty", open_tty_minor);
}

// ---------------- mem ----------------

#[derive(Clone, Copy, PartialEq)]
enum Mem { Null, Zero, Full, Random }

struct MemDev(Mem);

impl FileOps for MemDev {
    fn read(&self, _f: &File, out: &mut [u8], _pos: &mut u64) -> Result<usize> {
        match self.0 {
            Mem::Null => Ok(0),
            Mem::Zero | Mem::Full => { out.fill(0); Ok(out.len()) }
            Mem::Random => {
                for chunk in out.chunks_mut(8) {
                    let r = crate::syscall::rand_u64().to_le_bytes();
                    chunk.copy_from_slice(&r[..chunk.len()]);
                }
                Ok(out.len())
            }
        }
    }
    fn write(&self, _f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> {
        if self.0 == Mem::Full { Err(ENOSPC) } else { Ok(data.len()) }
    }
    fn llseek(&self, _f: &File, pos: &mut u64, _off: i64, _whence: u32) -> Result<u64> { *pos = 0; Ok(0) }
}

fn open_mem(minor: u32) -> Result<Arc<dyn FileOps>> {
    Ok(match minor {
        3 => Arc::new(MemDev(Mem::Null)),
        5 => Arc::new(MemDev(Mem::Zero)),
        7 => Arc::new(MemDev(Mem::Full)),
        8 | 9 => Arc::new(MemDev(Mem::Random)),
        11 => Arc::new(SnapshotFile(crate::klog::kmsg_records)),
        _ => return Err(ENXIO),
    })
}

// ---------------- the terminal ----------------

const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TCSBRK: u64 = 0x5409;
const TCXONC: u64 = 0x540A;
const TCFLSH: u64 = 0x540B;
const TIOCSCTTY: u64 = 0x540E;
const TIOCGPGRP: u64 = 0x540F;
const TIOCSPGRP: u64 = 0x5410;
const TIOCGWINSZ: u64 = 0x5413;
const TIOCSWINSZ: u64 = 0x5414;
const FIONREAD: u64 = 0x541B;
const TIOCNOTTY: u64 = 0x5422;
const TIOCGSID: u64 = 0x5429;

/// The console terminal (keyboard + screen + serial).
pub struct TtyDev;

impl FileOps for TtyDev {
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> Result<usize> { tty::read(out, f.nonblock()) }
    fn write(&self, _f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> { tty::write(data); Ok(data.len()) }
    fn ioctl(&self, _f: &File, req: u64, arg: u64) -> Result<u64> {
        match req {
            TIOCGWINSZ => { let (w, h) = crate::vga::size(); write_user(arg, [h as u16 - 1, w as u16, 0u16, 0u16])?; Ok(0) }
            TCGETS => { write_user(arg, tty::termios())?; Ok(0) }
            TCSETS | TCSETSW | TCSETSF => { let t: tty::Termios = read_user(arg)?; tty::set_termios(t, req == TCSETSF); Ok(0) }
            TCFLSH => { if arg != 1 { tty::set_termios(tty::termios(), true); } Ok(0) }
            FIONREAD => { write_user(arg, tty::available() as u32)?; Ok(0) }
            TIOCSWINSZ | TIOCSCTTY | TIOCNOTTY | TCXONC | TCSBRK => Ok(0),
            TIOCGSID => { write_user(arg, process::INIT_PID.load(Ordering::Relaxed) as u32)?; Ok(0) }
            TIOCGPGRP => { write_user(arg, tty::foreground() as u32)?; Ok(0) }
            TIOCSPGRP => { let pg: u32 = read_user(arg)?; tty::set_foreground(pg as u64); Ok(0) }
            _ => Err(ENOTTY),
        }
    }
    fn poll(&self, _f: &File) -> PollState { (tty::available() > 0, true, false) }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Static(&tty::TTY_WQ)] }
    fn seekable(&self) -> bool { false }
    fn is_tty(&self) -> bool { true }
}

fn open_tty_minor(_minor: u32) -> Result<Arc<dyn FileOps>> { Ok(Arc::new(TtyDev)) }

/// /proc/devices.
pub fn proc_devices() -> Vec<u8> {
    let mut s = String::from("Character devices:\n");
    for (m, n) in drivers() { s += &alloc::format!("{:>3} {}\n", m, n); }
    s += &alloc::format!("\nBlock devices:\n{:>3} sd\n", super::bdev::BLOCK_MAJOR);
    s.into_bytes()
}
