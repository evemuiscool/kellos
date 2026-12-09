//! /dev/input/mice: every mouse merged into one PS/2 byte stream, like Linux's
//! mousedev "mixdev" (what gpm, BusyBox-era tools and simple programs read).
//!
//! Each open file is a client that accumulates motion from all mice. A read returns
//! (part of) one packet: 3 bytes in the default protocol
//!   byte 0: 1 << 3 | Y sign << 5 | X sign << 4 | middle << 2 | right << 1 | left
//!   bytes 1, 2: dx, dy (two's complement, +y up), clamped to +-127 a packet;
//! leftover motion makes further packets. Motion is kept apart per button state (up to
//! `MOTIONS` changes queued), so a click between two reads isn't lost.
//!
//! Writes are taken as PS/2 mouse commands, so drivers that talk to a "real" mouse
//! work: every byte is answered with ACK (0xFA), plus the answer to GET ID (0xF2),
//! STATUS (0xE9), RESET (0xFF) and POLL (0xEB); as in Linux only the answer to the last
//! byte of a write is kept. The sample-rate knocks switch the protocol: 200,100,80 gives
//! ImPS/2 (ID 3, 4-byte packets, byte 3 = wheel, +down), 200,200,80 IntelliMouse
//! Explorer (ID 4, byte 3 = wheel in bits 0-3, side/extra buttons in bits 4-5).
//!
//! Buttons are those held on any mouse. Reads block until there is something (the
//! node exists even with no mouse, as in Linux), O_NONBLOCK gives EAGAIN; poll works.
use super::STATE;
use crate::sync::{WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub static MICE_WQ: WaitQueue = WaitQueue::new();

/// Button-state changes a client keeps between reads.
const MOTIONS: usize = 16;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode { Ps2, ImPs2, Exps2 }

#[derive(Clone, Copy, Default)]
struct Motion { dx: i32, dy: i32, dz: i32, buttons: u8 }

const IMPS_SEQ: [u8; 6] = [0xf3, 200, 0xf3, 100, 0xf3, 80];
const IMEX_SEQ: [u8; 6] = [0xf3, 200, 0xf3, 200, 0xf3, 80];

pub(crate) struct Client {
    pub id: u64,
    /// Ring of motions: `head` is the oldest, `n` in use.
    q: [Motion; MOTIONS],
    head: usize,
    n: usize,
    /// Buttons of the last packet sent.
    last_buttons: u8,
    /// Bytes to read: `buf[pos..len]` (a packet, or the answer to a command).
    buf: [u8; 8],
    pos: usize,
    len: usize,
    pub mode: Mode,
    imps_seq: usize,
    imex_seq: usize,
}

impl Client {
    pub fn new(id: u64) -> Client {
        Client { id, q: [Motion::default(); MOTIONS], head: 0, n: 0, last_buttons: 0, buf: [0; 8], pos: 0, len: 0,
                 mode: Mode::Ps2, imps_seq: 0, imex_seq: 0 }
    }

    /// Motion in PS/2 directions (+dy up, +dz down) and the buttons now held.
    pub fn feed(&mut self, dx: i32, dy: i32, dz: i32, buttons: u8) {
        let last = if self.n > 0 { self.q[(self.head + self.n - 1) % MOTIONS].buttons } else { self.last_buttons };
        if self.n == 0 || (last != buttons && self.n < MOTIONS) {
            if self.n == 0 && dx == 0 && dy == 0 && dz == 0 && buttons == self.last_buttons { return; }
            self.q[(self.head + self.n) % MOTIONS] = Motion { buttons, ..Motion::default() };
            self.n += 1;
        }
        let m = &mut self.q[(self.head + self.n - 1) % MOTIONS];
        m.dx = m.dx.saturating_add(dx);
        m.dy = m.dy.saturating_add(dy);
        m.dz = m.dz.saturating_add(dz);
        m.buttons = buttons;
    }

    /// Motion or a button change is waiting.
    pub fn ready(&self) -> bool { self.n > 0 }

    /// Something to read.
    fn readable(&self) -> bool { self.pos < self.len || self.ready() }

    /// Build the next packet from the oldest motion into `out`; returns its length.
    fn packet(&mut self, out: &mut [u8; 8]) -> usize {
        let m = &mut self.q[self.head];
        let dx = m.dx.clamp(-127, 127);
        let dy = m.dy.clamp(-127, 127);
        m.dx -= dx;
        m.dy -= dy;
        let b = m.buttons;
        out[0] = 1 << 3 | ((dx < 0) as u8) << 4 | ((dy < 0) as u8) << 5 | b & 7;
        out[1] = dx as u8;
        out[2] = dy as u8;
        let len = match self.mode {
            Mode::Ps2 => { m.dz = 0; 3 }
            Mode::ImPs2 => {
                let dz = m.dz.clamp(-127, 127);
                m.dz -= dz;
                out[3] = dz as u8;
                4
            }
            Mode::Exps2 => {
                let dz = m.dz.clamp(-7, 7);
                m.dz -= dz;
                out[3] = (dz as u8 & 0x0f) | (b & 0x18) << 1;
                4
            }
        };
        if m.dx == 0 && m.dy == 0 && m.dz == 0 {
            self.last_buttons = b;
            self.head = (self.head + 1) % MOTIONS;
            self.n -= 1;
        }
        len
    }

    /// One byte written: a PS/2 command. Its answer replaces whatever was unread.
    fn command(&mut self, c: u8) {
        self.imps_seq = if c == IMPS_SEQ[self.imps_seq] { self.imps_seq + 1 } else if c == IMPS_SEQ[0] { 1 } else { 0 };
        if self.imps_seq == IMPS_SEQ.len() { self.imps_seq = 0; self.mode = Mode::ImPs2; }
        self.imex_seq = if c == IMEX_SEQ[self.imex_seq] { self.imex_seq + 1 } else if c == IMEX_SEQ[0] { 1 } else { 0 };
        if self.imex_seq == IMEX_SEQ.len() { self.imex_seq = 0; self.mode = Mode::Exps2; }
        self.buf[0] = 0xfa; // ACK
        self.pos = 0;
        self.len = match c {
            0xeb => { // poll: a packet even with nothing new
                if self.n == 0 { self.q[self.head] = Motion { buttons: self.last_buttons, ..Motion::default() }; self.n = 1; }
                let mut p = [0u8; 8];
                let n = self.packet(&mut p);
                self.buf[1..1 + n].copy_from_slice(&p[..n]);
                1 + n
            }
            0xf2 => { self.buf[1] = match self.mode { Mode::Ps2 => 0, Mode::ImPs2 => 3, Mode::Exps2 => 4 }; 2 }
            0xe9 => { self.buf[1..4].copy_from_slice(&[0x60, 3, 200]); 4 } // status: stream mode, 8 counts/mm, 200/s
            0xff => {
                self.mode = Mode::Ps2;
                self.imps_seq = 0;
                self.imex_seq = 0;
                self.buf[1] = 0xaa;
                self.buf[2] = 0x00;
                3
            }
            _ => 1,
        };
    }

    /// read(): pending answer bytes, else a new packet. At most one packet per call.
    fn take(&mut self, out: &mut [u8; 8], max: usize) -> usize {
        if self.pos >= self.len {
            if !self.ready() { return 0; }
            let mut p = [0u8; 8];
            self.len = self.packet(&mut p);
            self.buf = p;
            self.pos = 0;
        }
        let n = (self.len - self.pos).min(max);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        n
    }
}

/// An open /dev/input/mice.
pub struct MiceFile { id: u64 }

pub fn open() -> Result<Arc<dyn FileOps>> {
    let mut st = STATE.lock();
    let id = st.next_id();
    st.mice.push(Client::new(id));
    // A new reader starts with the buttons currently held.
    let b = st.mice_buttons();
    if let Some(c) = st.mice.last_mut() { c.last_buttons = b; }
    Ok(Arc::new(MiceFile { id }))
}

impl Drop for MiceFile {
    fn drop(&mut self) { STATE.lock().mice.retain(|c| c.id != self.id); }
}

impl MiceFile {
    fn with<R>(&self, f: impl FnOnce(&mut Client) -> R) -> Option<R> {
        STATE.lock().mice.iter_mut().find(|c| c.id == self.id).map(f)
    }
}

impl FileOps for MiceFile {
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if out.is_empty() { return Ok(0); }
        loop {
            let mut tmp = [0u8; 8];
            let n = self.with(|c| c.take(&mut tmp, out.len())).ok_or(ENODEV)?;
            if n > 0 { out[..n].copy_from_slice(&tmp[..n]); return Ok(n); }
            if f.nonblock() { return Err(EAGAIN); }
            let ready = || self.with(|c| c.readable()).unwrap_or(true);
            if let Err(crate::sync::WaitError::Interrupted) = crate::sync::wait_on(&[&MICE_WQ], WaitOpts::INTERRUPTIBLE, ready) {
                return Err(ERESTARTSYS);
            }
        }
    }

    fn write(&self, _f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> {
        // Copy first: user memory isn't touched under the lock.
        let data: Vec<u8> = data.to_vec();
        self.with(|c| for &b in &data { c.command(b); }).ok_or(ENODEV)?;
        MICE_WQ.wake_all();
        Ok(data.len())
    }

    fn poll(&self, _f: &File) -> PollState { (self.with(|c| c.readable()).unwrap_or(false), true, false) }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Static(&MICE_WQ)] }
    fn seekable(&self) -> bool { false }
}

#[test_case]
fn mice_packets_and_the_imps_knock() {
    let mut c = Client::new(1);
    let mut out = [0u8; 8];
    // Motion is clamped to +-127 a packet; the rest follows.
    c.feed(200, -3, 0, 0);
    assert_eq!(c.take(&mut out, 8), 3);
    assert_eq!(out[..3], [0x08 | 0x20, 127, (-3i8) as u8]);
    assert_eq!(c.take(&mut out, 8), 3);
    assert_eq!(out[..3], [0x08, 73, 0]);
    assert_eq!(c.take(&mut out, 8), 0);
    // A click between reads: press (with motion), release: two packets.
    c.feed(-5, 0, 0, 1);
    c.feed(0, 0, 0, 0);
    assert_eq!(c.take(&mut out, 8), 3);
    assert_eq!(out[..3], [0x08 | 0x10 | 1, (-5i8) as u8, 0]);
    assert_eq!(c.take(&mut out, 8), 3);
    assert_eq!(out[..3], [0x08, 0, 0]);
    // ImPS/2: written in one go, only the last ACK is read; GET ID says 3.
    for b in IMPS_SEQ { c.command(b); }
    assert_eq!(c.take(&mut out, 8), 1);
    assert_eq!(out[0], 0xfa);
    c.command(0xf2);
    assert_eq!(c.take(&mut out, 8), 2);
    assert_eq!(out[..2], [0xfa, 3]);
    c.feed(1, 0, -2, 0); // wheel up (PS/2: negative)
    assert_eq!(c.take(&mut out, 8), 4);
    assert_eq!(out[..4], [0x08, 1, 0, 0xfe]);
    // Reading byte by byte works too.
    c.feed(2, 2, 0, 4);
    assert_eq!(c.take(&mut out, 1), 1);
    assert_eq!(out[0], 0x08 | 4);
    assert_eq!(c.take(&mut out, 8), 3);
    assert_eq!(out[..3], [2, 2, 0]);
    c.command(0xff);
    assert_eq!(c.mode, Mode::Ps2);
}
