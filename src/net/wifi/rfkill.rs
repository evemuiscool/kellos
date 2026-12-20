//! Radio kill switches and /dev/rfkill (misc 10:242), as Linux has them: every radio
//! registers a switch; reading the device gives an event per switch (RFKILL_OP_ADD for
//! each one there is when the file is opened, then ADD, DEL and CHANGE as they happen),
//! writing one blocks or unblocks a switch (RFKILL_OP_CHANGE) or every switch of a type
//! (RFKILL_OP_CHANGE_ALL). A soft-blocked WiFi radio leaves its network and its
//! interface goes down and stays down (ERFKILL) until unblocked.
//!
//! No hard (hardware button) blocks: no driver reports one.
use crate::sync::{wait_on, SpinLockNoIrq, WaitError, WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::read_user;
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

pub const MINOR: u32 = 242;

pub const TYPE_ALL: u8 = 0;
pub const TYPE_WLAN: u8 = 1;
const NUM_TYPES: u8 = 9;

const OP_ADD: u8 = 0;
const OP_DEL: u8 = 1;
const OP_CHANGE: u8 = 2;
const OP_CHANGE_ALL: u8 = 3;

/// struct rfkill_event (8 bytes, RFKILL_EVENT_SIZE_V1) and rfkill_event_ext (9).
const SIZE_V1: usize = 8;
const SIZE_EXT: usize = 9;

const RFKILL_IOCTL_NOINPUT: u64 = 0x5201;
const RFKILL_IOC_MAX_SIZE: u64 = 0x4004_5202;

/// Called with the new soft state when a switch changes, with no lock held.
pub type OnBlock = Arc<dyn Fn(bool) + Send + Sync>;

struct Switch {
    idx: u32,
    ty: u8,
    soft: bool,
    on_block: OnBlock,
}

static SWITCHES: SpinLockNoIrq<Vec<Switch>> = SpinLockNoIrq::new(Vec::new());
static NEXT_IDX: AtomicU32 = AtomicU32::new(0);
/// What a new switch of each type starts as (the last RFKILL_OP_CHANGE_ALL).
static GLOBAL_SOFT: SpinLockNoIrq<[bool; NUM_TYPES as usize]> = SpinLockNoIrq::new([false; NUM_TYPES as usize]);
static FILES: SpinLockNoIrq<Vec<Weak<RfkillFile>>> = SpinLockNoIrq::new(Vec::new());

fn event(idx: u32, ty: u8, op: u8, soft: bool) -> [u8; SIZE_EXT] {
    let mut e = [0; SIZE_EXT];
    e[..4].copy_from_slice(&idx.to_ne_bytes());
    e[4] = ty;
    e[5] = op;
    e[6] = soft as u8;
    e
}

fn broadcast(events: &[[u8; SIZE_EXT]]) {
    if events.is_empty() { return; }
    let files: Vec<Arc<RfkillFile>> = {
        let mut f = FILES.lock();
        f.retain(|w| w.strong_count() > 0);
        f.iter().filter_map(|w| w.upgrade()).collect()
    };
    for f in files {
        {
            let mut q = f.events.lock();
            for e in events { if q.len() < 1000 { q.push_back(*e); } }
        }
        f.wq.wake_all();
    }
}

/// Register a switch; returns its index and whether it starts blocked.
pub fn add(ty: u8, on_block: OnBlock) -> (u32, bool) {
    let idx = NEXT_IDX.fetch_add(1, Ordering::Relaxed);
    let soft = GLOBAL_SOFT.lock()[ty.min(NUM_TYPES - 1) as usize];
    SWITCHES.lock().push(Switch { idx, ty, soft, on_block });
    broadcast(&[event(idx, ty, OP_ADD, soft)]);
    (idx, soft)
}

pub fn remove(idx: u32) {
    let gone = {
        let mut s = SWITCHES.lock();
        let p = s.iter().position(|x| x.idx == idx);
        p.map(|p| s.remove(p))
    };
    if let Some(s) = gone { broadcast(&[event(s.idx, s.ty, OP_DEL, s.soft)]); }
}

pub fn blocked(idx: u32) -> bool { SWITCHES.lock().iter().any(|s| s.idx == idx && s.soft) }

/// Block or unblock the switches `pick` chooses.
fn set(pick: impl Fn(&Switch) -> bool, soft: bool) {
    let mut changed = Vec::new();
    let mut calls = Vec::new();
    for s in SWITCHES.lock().iter_mut().filter(|s| pick(s)) {
        if s.soft == soft { continue; }
        s.soft = soft;
        changed.push(event(s.idx, s.ty, OP_CHANGE, soft));
        calls.push(s.on_block.clone());
    }
    for c in calls { c(soft); }
    broadcast(&changed);
}

pub fn open() -> Result<Arc<dyn FileOps>> {
    let f = Arc::new(RfkillFile { events: SpinLockNoIrq::new(VecDeque::new()), wq: WaitQueue::new_arc(), max_size: AtomicUsize::new(SIZE_V1) });
    {
        let mut q = f.events.lock();
        for s in SWITCHES.lock().iter() { q.push_back(event(s.idx, s.ty, OP_ADD, s.soft)); }
    }
    FILES.lock().push(Arc::downgrade(&f));
    Ok(f)
}

struct RfkillFile {
    events: SpinLockNoIrq<VecDeque<[u8; SIZE_EXT]>>,
    wq: Arc<WaitQueue>,
    /// The biggest event read or written (RFKILL_IOC_MAX_SIZE).
    max_size: AtomicUsize,
}

impl FileOps for RfkillFile {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        loop {
            let e = self.events.lock().pop_front();
            if let Some(e) = e {
                let n = buf.len().min(SIZE_EXT).min(self.max_size.load(Ordering::Relaxed));
                buf[..n].copy_from_slice(&e[..n]);
                return Ok(n);
            }
            if f.nonblock() { return Err(EAGAIN); }
            if let Err(WaitError::Interrupted) = wait_on(&[&self.wq], WaitOpts::INTERRUPTIBLE, || !self.events.lock().is_empty()) {
                return Err(ERESTARTSYS);
            }
        }
    }

    fn write(&self, _f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        // The "hard" byte may be left out.
        if buf.len() < SIZE_V1 - 1 { return Err(EINVAL); }
        let n = buf.len().min(SIZE_EXT).min(self.max_size.load(Ordering::Relaxed));
        let mut e = [0u8; SIZE_EXT];
        e[..n].copy_from_slice(&buf[..n]);
        let (idx, ty, op, soft) = (u32::from_ne_bytes(e[..4].try_into().unwrap()), e[4], e[5], e[6] != 0);
        if ty >= NUM_TYPES { return Err(EINVAL); }
        match op {
            OP_CHANGE_ALL => {
                {
                    let mut g = GLOBAL_SOFT.lock();
                    if ty == TYPE_ALL { g.fill(soft); } else { g[ty as usize] = soft; }
                }
                set(|s| ty == TYPE_ALL || s.ty == ty, soft);
            }
            OP_CHANGE => set(|s| s.idx == idx && (ty == TYPE_ALL || s.ty == ty), soft),
            _ => return Err(EINVAL),
        }
        Ok(n)
    }

    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        match cmd {
            // Our switches aren't driven by input devices anyway.
            RFKILL_IOCTL_NOINPUT => Ok(0),
            RFKILL_IOC_MAX_SIZE => {
                let size: u32 = read_user(arg)?;
                if (size as usize) < SIZE_V1 || size > 255 { return Err(EINVAL); }
                self.max_size.store(size as usize, Ordering::Relaxed);
                Ok(0)
            }
            _ => Err(ENOTTY),
        }
    }

    fn poll(&self, _f: &File) -> PollState { (!self.events.lock().is_empty(), true, false) }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.wq.clone())] }
    fn seekable(&self) -> bool { false }
}

/// For /proc or the log: (index, type, soft-blocked) of every switch.
pub fn list() -> Vec<(u32, u8, bool)> { SWITCHES.lock().iter().map(|s| (s.idx, s.ty, s.soft)).collect() }
