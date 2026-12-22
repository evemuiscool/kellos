//! Character devices: a registry by major number, each driver with its own open hook
//! (which may look at the minor). Device nodes anywhere (devfs, tmpfs, ext2) open
//! through here.
//!
//! Registered here: mem (1: mem 1, null 3, zero 5, full 7, random 8, urandom 9, kmsg 11),
//! tty (4: tty0 0) and tty aux (5: tty 0, console 1, ptmx 2), pts (136; pty.rs), input (13: mice 63, eventN
//! 64 + N; drivers/input), fb (29), misc (10: net/tun 200, rfkill 242; drivers/net/tun.rs). C drivers register
//! through `register_dyn` (src/kc/chrdev.rs, dynamic majors from 254 down); future
//! /dev/nvidia* (major 195) will come that way.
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

/// An open hook that carries state (C drivers: their file_operations).
pub type DynOpenHook = Arc<dyn Fn(u32) -> Result<Arc<dyn FileOps>> + Send + Sync>;

static DRIVERS: SpinLockNoIrq<BTreeMap<u32, (&'static str, DynOpenHook)>> = SpinLockNoIrq::new(BTreeMap::new());

pub const MEM_MAJOR: u32 = 1;
pub const TTY_MAJOR: u32 = 4;
pub const TTYAUX_MAJOR: u32 = 5;

/// Register the driver for `major`. EBUSY if taken.
pub fn register(major: u32, name: &'static str, open: OpenHook) -> Result<()> {
    register_dyn(major, name, Arc::new(open))
}

/// `register` with a closure for the open hook.
pub fn register_dyn(major: u32, name: &'static str, open: DynOpenHook) -> Result<()> {
    let mut d = DRIVERS.lock();
    if d.contains_key(&major) { return Err(EBUSY); }
    d.insert(major, (name, open));
    Ok(())
}

/// The highest free major at or below `from` (dynamic allocation, like Linux's 254..234).
pub fn free_major(from: u32, down_to: u32) -> Option<u32> {
    let d = DRIVERS.lock();
    (down_to..=from).rev().find(|m| !d.contains_key(m))
}

pub fn unregister(major: u32) { DRIVERS.lock().remove(&major); }

/// (major, name) of every driver (/proc/devices).
pub fn drivers() -> Vec<(u32, &'static str)> { DRIVERS.lock().iter().map(|(&m, (n, _))| (m, *n)).collect() }

/// File operations for opening the character device `rdev`.
pub fn open_fops(rdev: u64) -> Result<Arc<dyn FileOps>> {
    let hook = DRIVERS.lock().get(&super::major(rdev)).map(|d| d.1.clone()).ok_or(ENXIO)?;
    hook(super::minor(rdev))
}

/// Register the built-in drivers.
pub fn init() {
    let _ = register(MEM_MAJOR, "mem", open_mem);
    let _ = register(TTY_MAJOR, "tty", open_tty_minor);
    let _ = register(TTYAUX_MAJOR, "/dev/tty", open_ttyaux);
    crate::pty::init();
    crate::fbdev::init();
    crate::drivers::input::init(); // input (13): /dev/input/mice, /dev/input/eventN
    crate::drivers::net::tun::init(); // misc (10): /dev/net/tun
    crate::drivers::rtc::dev::init(); // rtc (dynamic major): /dev/rtc0
}

// ---------------- mem ----------------

#[derive(Clone, Copy, PartialEq)]
enum Mem { Null, Zero, Full, Random, Phys }

struct MemDev(Mem);

impl FileOps for MemDev {
    fn read(&self, f: &File, out: &mut [u8], pos: &mut u64) -> Result<usize> {
        match self.0 {
            Mem::Phys => { let n = phys_read(*pos, out)?; *pos += n as u64; Ok(n) }
            Mem::Null => Ok(0),
            Mem::Zero | Mem::Full => { out.fill(0); Ok(out.len()) }
            Mem::Random => {
                crate::random::wait_ready(f.nonblock())?;
                crate::random::fill(out);
                Ok(out.len())
            }
        }
    }
    fn write(&self, _f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> {
        match self.0 {
            Mem::Full => Err(ENOSPC),
            Mem::Random => { crate::random::mix(data); Ok(data.len()) } // a saved seed, say
            Mem::Phys => Err(EPERM), // poking physical memory: not even in a VM
            _ => Ok(data.len()),
        }
    }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        const RNDGETENTCNT: u64 = 0x8004_5200;
        if self.0 != Mem::Random || cmd != RNDGETENTCNT { return Err(ENOTTY); }
        write_user(arg, if crate::random::ready() { 256u32 } else { 0 })?;
        Ok(0)
    }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        if self.0 != Mem::Phys { *pos = 0; return Ok(0); }
        let new = match whence {
            super::file::SEEK_SET => off,
            super::file::SEEK_CUR => (*pos as i64).checked_add(off).ok_or(EINVAL)?,
            _ => return Err(EINVAL),
        };
        if new < 0 { return Err(EINVAL); }
        let _ = f;
        *pos = new as u64;
        Ok(*pos)
    }
    fn mmap(&self, _f: &File, vma: &mut crate::mm::Vma) -> Result<()> {
        match self.0 {
            // /dev/zero: anonymous memory (shared: an anonymous shared object).
            Mem::Zero if vma.is_shared() => { crate::mm::make_shmem(vma); Ok(()) }
            Mem::Zero => { vma.file = None; vma.pgoff = 0; Ok(()) }
            Mem::Phys => mem_mmap(vma),
            _ => Err(ENODEV),
        }
    }
}

// ---------------- /dev/mem ----------------
//
// Physical memory. Policy (the bare-metal safety rule): device memory and firmware
// areas (anything the frame allocator doesn't manage: MMIO, ACPI tables, the BIOS
// area) may be read and mapped read-only; mapping them writable, or touching RAM the
// kernel manages, is only allowed under a hypervisor. Writing with write(2) never is.

/// Is any of `[phys, phys+len)` RAM the kernel manages?
fn is_managed_ram(phys: u64, len: u64) -> bool { crate::frame::overlaps_ram(phys, phys.saturating_add(len.max(1))) }

fn mem_mmap(vma: &mut crate::mm::Vma) -> Result<()> {
    let phys = vma.pgoff.checked_mul(4096).ok_or(EINVAL)?;
    let len = vma.len();
    phys.checked_add(len).ok_or(EINVAL)?;
    let vm_hyper = crate::block::under_hypervisor();
    if is_managed_ram(phys, len) && !vm_hyper { return Err(EPERM); }
    if vma.flags & crate::mm::VM_WRITE != 0 && !vm_hyper { return Err(EPERM); }
    if !vm_hyper { vma.flags &= !crate::mm::VM_MAYWRITE; }
    // RAM write-back (like the kernel's own mapping of it), everything else uncached.
    let cache = if is_managed_ram(phys, len) { crate::pat::CacheType::WriteBack } else { crate::pat::CacheType::UncachedMinus };
    crate::mm::remap_pfn_range(vma, phys, len, cache)?;
    vma.file = vma.file.take(); // keep the name in /proc/<pid>/maps
    Ok(())
}

/// read() of /dev/mem: through the physical-memory map where it reaches (firmware
/// tables, the BIOS area, RAM), else a temporary uncached mapping, a page at a time.
fn phys_read(pos: u64, out: &mut [u8]) -> Result<usize> {
    if out.is_empty() { return Ok(0); }
    let n = out.len().min((4096 - pos % 4096) as usize);
    if is_managed_ram(pos, n as u64) && !crate::block::under_hypervisor() { return Err(EPERM); }
    let (va, unmap) = if crate::memory::phys_range_mapped(pos, n as u64) {
        (crate::memory::phys_offset() + pos, None)
    } else {
        let page = pos & !0xFFF;
        let va = crate::vmm::ioremap(page, 4096, crate::pat::CacheType::UncachedMinus).map_err(|_| EFAULT)?;
        (va + (pos - page), Some(va))
    };
    for (i, b) in out[..n].iter_mut().enumerate() {
        *b = unsafe { core::ptr::read_volatile((va as usize + i) as *const u8) };
    }
    if let Some(v) = unmap { crate::vmm::iounmap(v); }
    Ok(n)
}

fn open_mem(minor: u32) -> Result<Arc<dyn FileOps>> {
    Ok(match minor {
        1 => Arc::new(MemDev(Mem::Phys)),
        3 => Arc::new(MemDev(Mem::Null)),
        5 => Arc::new(MemDev(Mem::Zero)),
        7 => Arc::new(MemDev(Mem::Full)),
        8 | 9 => Arc::new(MemDev(Mem::Random)),
        11 => Arc::new(KmsgFile),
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
const KDSETMODE: u64 = 0x4B3A;
const KDGETMODE: u64 = 0x4B3B;
const KD_TEXT: u64 = 0;
const KD_GRAPHICS: u64 = 1;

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
            TIOCGSID => { write_user(arg, crate::pidns::shown(process::INIT_PID.load(Ordering::Relaxed)) as u32)?; Ok(0) }
            TIOCGPGRP => { write_user(arg, crate::pidns::shown(tty::foreground()) as u32)?; Ok(0) }
            TIOCSPGRP => { let pg: u32 = read_user(arg)?; tty::set_foreground(crate::pidns::arg(pg as u64).ok_or(ESRCH)?); Ok(0) }
            KDSETMODE => match arg {
                KD_TEXT | KD_GRAPHICS => { crate::fbcon::set_graphics(arg == KD_GRAPHICS); Ok(0) }
                _ => Err(EINVAL),
            },
            KDGETMODE => { write_user(arg, crate::fbcon::graphics() as u32)?; Ok(0) }
            _ => Err(ENOTTY),
        }
    }
    fn poll(&self, _f: &File) -> PollState { (tty::available() > 0, true, false) }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> {
        crate::splash::end(); // waiting for console input (readline polls before it reads)
        alloc::vec![PollWait::Static(&tty::TTY_WQ)]
    }
    fn seekable(&self) -> bool { false }
    fn is_tty(&self) -> bool { true }
}

fn open_tty_minor(_minor: u32) -> Result<Arc<dyn FileOps>> { Ok(Arc::new(TtyDev)) }

/// Major 5: /dev/tty (0: the caller's controlling terminal: its pty, else the
/// console for processes of its session, 0), /dev/console (1), /dev/ptmx (2: a new pseudo-terminal).
fn open_ttyaux(minor: u32) -> Result<Arc<dyn FileOps>> {
    match minor {
        0 => match process::with_current(|p| p.ctty.clone()) {
            Some(pty) => Ok(crate::pty::slave_of(&pty)),
            // After setsid() there is none until TIOCSCTTY.
            None if process::with_current(|p| p.sid) != 0 => Err(ENXIO),
            None => Ok(Arc::new(TtyDev)),
        },
        1 => Ok(Arc::new(TtyDev)),
        crate::pty::PTMX_MINOR => crate::pty::open_master(),
        _ => Err(ENXIO),
    }
}

/// /proc/devices.
pub fn proc_devices() -> Vec<u8> {
    let mut s = String::from("Character devices:\n");
    for (m, n) in drivers() { s += &alloc::format!("{:>3} {}\n", m, n); }
    s += &alloc::format!("\nBlock devices:\n{:>3} sd\n", super::bdev::BLOCK_MAJOR);
    s.into_bytes()
}

/// /dev/kmsg: reads give the log in Linux's record format (a snapshot taken at open);
/// each write is one message logged as the kernel's own (Linux strips a leading
/// "<level>" and so do we). On bare metal this is how a user program's output reaches
/// the USB-stick log once the screen is gone.
struct KmsgFile;

impl FileOps for KmsgFile {
    fn open(&self, f: &File) -> Result<()> { SnapshotFile(crate::klog::kmsg_records).open(f) }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> {
        SnapshotFile(crate::klog::kmsg_records).read(f, buf, pos)
    }
    fn write(&self, _f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let mut msg = buf;
        if msg.first() == Some(&b'<') {
            if let Some(end) = msg.iter().take(5).position(|&b| b == b'>') {
                if msg[1..end].iter().all(u8::is_ascii_digit) { msg = &msg[end + 1..]; }
            }
        }
        let text = alloc::string::String::from_utf8_lossy(msg);
        let text = text.trim_end_matches('\n');
        crate::serial_println!("{}", text);
        Ok(buf.len())
    }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        SnapshotFile(crate::klog::kmsg_records).llseek(f, pos, off, whence)
    }
}
