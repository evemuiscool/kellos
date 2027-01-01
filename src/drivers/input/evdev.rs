//! /dev/input/eventN: Linux's evdev interface to one input device.
//!
//! Every open file is a client with its own queue (`Client`, in the input layer's
//! `STATE`). A read returns whole `struct input_event` records (24 bytes on x86_64:
//! struct timeval, u16 type, u16 code, s32 value), at least one: it blocks until a
//! frame arrives, or fails with EAGAIN under O_NONBLOCK, and EINVAL if the buffer can't
//! hold one record. Frames are queued whole (events + SYN_REPORT) so a reader never sees
//! half a frame. A queue that would overflow is emptied and gets SYN_DROPPED, as in
//! Linux: the reader should drop events up to the next SYN_REPORT and resync its state
//! (EVIOCGKEY).
//!
//! Writes inject events into the device (all its readers see them, /dev/input/mice too
//! for a mouse), a frame being sent at each SYN_REPORT and at the end of the write.
//!
//! ioctls: EVIOCGVERSION, EVIOCGID, EVIOCGNAME, EVIOCGPHYS, EVIOCGUNIQ (ENOENT: no
//! serial numbers), EVIOCGPROP, EVIOCGKEY/LED/SND/SW (state bitmaps), EVIOCGBIT for
//! every event type (bitmap sizes as on 64-bit Linux), EVIOCGABS, EVIOCGRAB, EVIOCREVOKE and
//! EVIOCSCLOCKID (realtime by default; monotonic and boottime, which are the same here).
//! EVIOCGREP/EVIOCSREP: ENOSYS (no autorepeat on these devices). Anything else: EINVAL.
use super::{Event, EV_ABS, EV_FF, EV_KEY, EV_LED, EV_MSC, EV_REL, EV_SND, EV_SW, EV_SYN, KEY_MAX, REL_MAX, STATE, SYN_DROPPED, SYN_REPORT};
use crate::sync::{WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::uaccess::copy_to_user;
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Events a client can hold (Linux sizes it per device; 8 packets of a mouse would be
/// ~64). Plenty for mice: a frame is at most 9 events.
const QUEUE_EVENTS: usize = 256;
/// sizeof(struct input_event) on x86_64.
pub const EVENT_SIZE: usize = 24;

const CLOCK_REALTIME: u32 = 0;
const CLOCK_MONOTONIC: u32 = 1;
const CLOCK_BOOTTIME: u32 = 7;

pub(crate) struct Client {
    pub id: u64,
    pub dev_uid: u64,
    /// Allocated with room for `cap` events at open, never grown (filled from interrupts).
    queue: VecDeque<Event>,
    cap: usize,
    clock: u32,
    /// EVIOCREVOKE: reads fail with ENODEV from now on.
    revoked: bool,
}

impl Client {
    pub fn new(id: u64, dev_uid: u64, cap: usize) -> Client {
        Client { id, dev_uid, queue: VecDeque::with_capacity(cap), cap, clock: CLOCK_REALTIME, revoked: false }
    }

    /// Queue a frame (its last event is the SYN_REPORT). On overflow everything queued
    /// is dropped for a SYN_DROPPED, like Linux.
    pub fn push_frame(&mut self, f: &[Event]) {
        if self.revoked { return; }
        if self.queue.len() + f.len() > self.cap {
            self.queue.clear();
            self.queue.push_back(Event { time_ns: f[0].time_ns, ty: EV_SYN, code: SYN_DROPPED, value: 0 });
        }
        for e in f { if self.queue.len() < self.cap { self.queue.push_back(*e); } }
    }

    pub fn pop(&mut self) -> Option<Event> { self.queue.pop_front() }
}

/// An open /dev/input/eventN.
pub struct EvdevFile { id: u64, dev_uid: u64, wq: Arc<WaitQueue> }

/// Open /dev/input/event`n`: a new client of that device.
pub fn open(n: u32) -> Result<Arc<dyn FileOps>> {
    let mut client = Client::new(0, 0, QUEUE_EVENTS); // allocated outside the lock
    let mut st = STATE.lock();
    let d = st.devs.get(n as usize).and_then(|d| d.as_ref()).ok_or(ENODEV)?;
    let (uid, wq) = (d.uid, d.wq.clone());
    let id = st.next_id();
    client.id = id;
    client.dev_uid = uid;
    st.clients.push(client);
    Ok(Arc::new(EvdevFile { id, dev_uid: uid, wq }))
}

impl Drop for EvdevFile {
    fn drop(&mut self) {
        let mut st = STATE.lock();
        st.clients.retain(|c| c.id != self.id);
        // A grab ends with the file that made it.
        for d in st.devs.iter_mut().flatten() { if d.grab == Some(self.id) { d.grab = None; } }
    }
}

/// Encode a record: struct timeval in the client's clock, type, code, value.
fn encode(e: &Event, clock: u32, out: &mut [u8]) {
    let ns = match clock {
        CLOCK_REALTIME => e.time_ns + crate::time::boot_unix() * 1_000_000_000,
        _ => e.time_ns,
    };
    out[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
    out[8..16].copy_from_slice(&((ns % 1_000_000_000 / 1000) as i64).to_le_bytes());
    out[16..18].copy_from_slice(&e.ty.to_le_bytes());
    out[18..20].copy_from_slice(&e.code.to_le_bytes());
    out[20..24].copy_from_slice(&e.value.to_le_bytes());
}

/// The event size the caller uses: 32-bit Linux programs have 32-bit times in them.
fn event_size() -> usize { if crate::compat::current_is_linux32() { 16 } else { EVENT_SIZE } }

impl EvdevFile {
    /// (events waiting, device gone or file revoked).
    fn status(&self) -> (bool, bool) {
        let st = STATE.lock();
        let c = st.clients.iter().find(|c| c.id == self.id);
        let gone = st.dev_by_uid(self.dev_uid).is_none() || c.is_none_or(|c| c.revoked);
        (c.is_some_and(|c| !c.queue.is_empty()), gone)
    }

    /// ioctls that read a variable-length string or bitmap: the bytes, which are cut to
    /// the caller's length.
    fn var_data(&self, nr: u64) -> Result<Vec<u8>> {
        let st = STATE.lock();
        let d = st.dev_by_uid(self.dev_uid).ok_or(ENODEV)?;
        let words = |w: &[u64]| w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        // Bitmap sizes: BITS_TO_LONGS(TYPE_MAX) longs, as Linux copies them.
        let zero = |max: usize| alloc::vec![0u8; max.div_ceil(64) * 8];
        Ok(match nr {
            0x06 => { let mut v = d.info.name.as_bytes().to_vec(); v.push(0); v }
            0x07 => { let mut v = d.info.phys.as_bytes().to_vec(); v.push(0); v }
            0x08 => return Err(ENOENT), // EVIOCGUNIQ: no unique id
            0x09 => zero(0x1f), // EVIOCGPROP: no properties
            0x18 => words(&d.keystate), // EVIOCGKEY
            0x19 | 0x1a | 0x1b => zero(match nr { 0x19 => 0x0f, 0x1a => 0x07, _ => 0x10 }), // LED, SND, SW
            // EVIOCGBIT(type)
            0x20 => words(&[d.evbits()]),
            n if n == 0x20 + EV_KEY as u64 => words(&d.keybits[..(KEY_MAX as usize).div_ceil(64)]),
            n if n == 0x20 + EV_REL as u64 => words(&[d.relbits & ((1 << (REL_MAX + 1)) - 1)]),
            n if n == 0x20 + EV_ABS as u64 => words(&[d.absbits()]),
            n if n == 0x20 + EV_MSC as u64 => zero(0x07),
            n if n == 0x20 + EV_LED as u64 => zero(0x0f),
            n if n == 0x20 + EV_SND as u64 => zero(0x07),
            n if n == 0x20 + EV_FF as u64 => zero(0x7f),
            n if n == 0x20 + EV_SW as u64 => zero(0x10),
            // EVIOCGABS(axis): struct input_absinfo.
            n @ 0x40..=0x7f => {
                let a = d.info.abs.iter().find(|a| a.code as u64 == n - 0x40).ok_or(EINVAL)?;
                [a.value, a.min, a.max, a.fuzz, a.flat, a.res].iter().flat_map(|v| v.to_le_bytes()).collect()
            }
            _ => return Err(EINVAL),
        })
    }
}

// ioctl numbers: _IOC(dir, 'E', nr, size).
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
const fn ioc(dir: u64, nr: u64, size: u64) -> u64 { dir << 30 | size << 16 | (b'E' as u64) << 8 | nr }
pub const EVIOCGVERSION: u64 = ioc(IOC_READ, 0x01, 4);
pub const EVIOCGID: u64 = ioc(IOC_READ, 0x02, 8);
pub const EVIOCGREP: u64 = ioc(IOC_READ, 0x03, 8);
pub const EVIOCSREP: u64 = ioc(IOC_WRITE, 0x03, 8);
pub const EVIOCGRAB: u64 = ioc(IOC_WRITE, 0x90, 4);
pub const EVIOCREVOKE: u64 = ioc(IOC_WRITE, 0x91, 4);
pub const EVIOCSCLOCKID: u64 = ioc(IOC_WRITE, 0xa0, 4);
/// Linux's EV_VERSION.
const EV_VERSION: i32 = 0x010001;

impl FileOps for EvdevFile {
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> Result<usize> {
        let size = event_size();
        if out.len() < size { return Err(EINVAL); }
        const BATCH: usize = 64;
        let want = (out.len() / size).min(BATCH);
        loop {
            let mut got = [Event::default(); BATCH];
            let mut n = 0;
            let clock;
            {
                let mut st = STATE.lock();
                if st.dev_by_uid(self.dev_uid).is_none() { return Err(ENODEV); }
                let c = st.clients.iter_mut().find(|c| c.id == self.id).ok_or(ENODEV)?;
                if c.revoked { return Err(ENODEV); }
                while n < want {
                    let Some(e) = c.pop() else { break };
                    got[n] = e;
                    n += 1;
                }
                clock = c.clock;
            }
            if n > 0 {
                // User memory is written with no lock held (it may fault).
                for (e, o) in got[..n].iter().zip(out.chunks_exact_mut(size)) {
                    let mut b = [0u8; EVENT_SIZE];
                    encode(e, clock, &mut b);
                    if size != EVENT_SIZE { b.copy_within(8..12, 4); b.copy_within(16..24, 8); }
                    o.copy_from_slice(&b[..size]);
                }
                return Ok(n * size);
            }
            if f.nonblock() { return Err(EAGAIN); }
            let ready = || { let (r, gone) = self.status(); r || gone };
            if let Err(crate::sync::WaitError::Interrupted) = crate::sync::wait_on(&[&self.wq], WaitOpts::INTERRUPTIBLE, ready) {
                return Err(ERESTARTSYS);
            }
        }
    }

    fn write(&self, _f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> {
        let size = event_size();
        if data.len() < size { return Err(EINVAL); }
        let h = {
            let st = STATE.lock();
            let minor = st.devs.iter().position(|d| d.as_ref().is_some_and(|d| d.uid == self.dev_uid)).ok_or(ENODEV)?;
            super::Handle { uid: self.dev_uid, minor: minor as u32 }
        };
        let mut frame: Vec<(u16, u16, i32)> = Vec::new();
        let n = data.len() / size;
        for r in data[..n * size].chunks(size) {
            let r = &r[size - 8..]; // past the time
            let ty = u16::from_le_bytes([r[0], r[1]]);
            let code = u16::from_le_bytes([r[2], r[3]]);
            let value = i32::from_le_bytes([r[4], r[5], r[6], r[7]]);
            if ty == EV_SYN && code == SYN_REPORT {
                h.report(&frame);
                frame.clear();
            } else if ty != EV_SYN {
                frame.push((ty, code, value));
            }
        }
        if !frame.is_empty() { h.report(&frame); }
        Ok(n * size)
    }

    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        match cmd {
            EVIOCGVERSION => { write_user(arg, EV_VERSION)?; return Ok(0); }
            EVIOCGID => {
                let id = STATE.lock().dev_by_uid(self.dev_uid).ok_or(ENODEV)?.info.id;
                write_user(arg, id)?;
                return Ok(0);
            }
            EVIOCGREP | EVIOCSREP => return Err(ENOSYS),
            EVIOCGRAB => {
                let mut st = STATE.lock();
                let id = self.id;
                let d = st.devs.iter_mut().flatten().find(|d| d.uid == self.dev_uid).ok_or(ENODEV)?;
                return if arg != 0 {
                    if d.grab.is_some() { return Err(EBUSY); }
                    d.grab = Some(id);
                    Ok(0)
                } else {
                    if d.grab != Some(id) { return Err(EINVAL); }
                    d.grab = None;
                    Ok(0)
                };
            }
            EVIOCREVOKE => {
                if arg != 0 { return Err(EINVAL); }
                {
                    let mut st = STATE.lock();
                    if let Some(c) = st.clients.iter_mut().find(|c| c.id == self.id) { c.revoked = true; c.queue.clear(); }
                    for d in st.devs.iter_mut().flatten() { if d.grab == Some(self.id) { d.grab = None; } }
                }
                self.wq.wake_all();
                return Ok(0);
            }
            EVIOCSCLOCKID => {
                let clk: i32 = read_user(arg)?;
                let clk = match clk as u32 { c @ (CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME) => c, _ => return Err(EINVAL) };
                let mut st = STATE.lock();
                let c = st.clients.iter_mut().find(|c| c.id == self.id).ok_or(ENODEV)?;
                // Events queued in the old clock's terms are dropped, as Linux does.
                c.clock = clk;
                c.queue.clear();
                return Ok(0);
            }
            _ => {}
        }
        // Variable-length reads: _IOC(_IOC_READ, 'E', nr, len).
        let (dir, ty, nr, len) = (cmd >> 30, (cmd >> 8) & 0xff, cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize);
        if ty != b'E' as u64 || dir != IOC_READ { return Err(EINVAL); }
        if !matches!(nr, 0x06..=0x09 | 0x18..=0x1b | 0x20..=0x7f) { return Err(EINVAL); }
        let data = self.var_data(nr)?;
        let n = data.len().min(len);
        copy_to_user(arg, &data[..n])?;
        Ok(n as u64)
    }

    fn poll(&self, _f: &File) -> PollState {
        let (ready, gone) = self.status();
        // Gone: POLLHUP (Linux adds POLLERR; PollState has no error bit).
        (ready && !gone, !gone, gone)
    }

    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.wq.clone())] }

    fn seekable(&self) -> bool { false }
}
