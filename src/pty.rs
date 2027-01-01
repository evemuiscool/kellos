//! Pseudo-terminals (Unix98): opening /dev/ptmx makes a pty pair and its slave node
//! /dev/pts/N. What the master writes is the slave's keyboard: it goes through the line
//! discipline (termios: canonical editing or raw, echo, ^C/^\/^Z signals to the
//! foreground process group), and what the slave writes (with output processing,
//! ONLCR) is what the master reads. A terminal emulator holds the master; the shell
//! runs on the slave.
//!
//! Sessions: a session leader (setsid) makes a slave its controlling terminal with
//! TIOCSCTTY, or by opening it without O_NOCTTY; /dev/tty then opens it, and the
//! slave's foreground group (TIOCSPGRP) gets the signals. Reads by a background
//! process of the terminal's session stop it with SIGTTIN, and so do writes (SIGTTOU)
//! under TOSTOP. TIOCSWINSZ sends SIGWINCH to the foreground group.
//!
//! Hangup: when the master is closed the slave reads end of file, writes fail with
//! EIO, and the session leader and the foreground group get SIGHUP (and SIGCONT).
//! When every slave file is closed the master reads EIO (and poll says POLLHUP), which
//! is how the emulator learns the shell has gone.
use crate::process::{self, Pid};
use crate::signal;
use crate::sync::{SpinLockNoIrq, WaitOpts, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::tty::{self, Termios};
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// /dev/ptmx is (5, 2).
pub const PTMX_MINOR: u32 = 2;
/// /dev/pts/N is (136, N).
pub const PTS_MAJOR: u32 = 136;
pub const MAX_PTYS: u32 = 1024;
/// Bytes the slave may write before the master reads (then the writer sleeps).
const OUT_MAX: usize = 16 * 1024;
/// Input waiting for the slave's reader (then the master's writer sleeps).
const IN_MAX: usize = 16 * 1024;
/// Longest line in canonical mode (more is dropped, as on Linux).
const LINE_MAX: usize = 4095;

// termios bits not in tty.rs.
const OPOST: u32 = 0o1;
const ONLCR: u32 = 0o4;
const NOFLSH: u32 = 0o200;
const TOSTOP: u32 = 0o400;
const IUTF8: u32 = 0o40000;
// c_cc indices.
const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VSUSP: usize = 10;
const VEOL: usize = 11;
const VWERASE: usize = 14;
const VEOL2: usize = 16;

pub struct Pty {
    pub index: u32,
    st: SpinLockNoIrq<State>,
    /// The master's readers and pollers: output to read, the slaves all closing.
    mq: Arc<WaitQueue>,
    /// The slaves': input to read, room for output, the master closing.
    sq: Arc<WaitQueue>,
}

struct State {
    termios: Termios,
    /// rows, cols, xpixel, ypixel.
    winsize: [u16; 4],
    /// Input for the slave's readers: raw bytes (non-canonical mode, or left over from
    /// a switch out of it) come first, then completed lines (an empty one: end of file).
    raw: VecDeque<u8>,
    lines: VecDeque<Vec<u8>>,
    /// The line being edited (canonical mode).
    line: Vec<u8>,
    /// Output for the master's readers.
    out: VecDeque<u8>,
    /// Foreground process group, session (0: none).
    fg: Pid,
    session: Pid,
    master_open: bool,
    slaves: usize,
    slave_ever: bool,
    /// Slave opens fail until the master unlocks (TIOCSPTLCK 0, glibc's unlockpt).
    locked: bool,
    /// The master is the kernel (`Pty::for_host`): it stays when the slaves close.
    host: bool,
}

static PTYS: SpinLockNoIrq<BTreeMap<u32, Arc<Pty>>> = SpinLockNoIrq::new(BTreeMap::new());

/// Pairs in use (tests).
pub fn count() -> usize { PTYS.lock().len() }

fn is_ctl(b: u8) -> bool { (b < 0x20 && b != b'\t' && b != b'\n') || b == 0x7f }

impl State {
    fn input_bytes(&self) -> usize { self.raw.len() + self.lines.iter().map(|l| l.len()).sum::<usize>() }

    /// Output processing (OPOST: ONLCR turns \n into \r\n).
    fn emit(&mut self, bytes: &[u8]) {
        let t = self.termios;
        for &b in bytes {
            if b == b'\n' && t.oflag & (OPOST | ONLCR) == OPOST | ONLCR { self.out.push_back(b'\r'); }
            self.out.push_back(b);
        }
    }

    fn echo(&mut self, b: u8) {
        let t = self.termios;
        if t.lflag & tty::ECHO == 0 { return; }
        if is_ctl(b) && t.lflag & tty::ECHOCTL != 0 && b != b'\r' {
            self.emit(&[b'^', if b == 0x7f { b'?' } else { b + 0x40 }]);
        } else {
            self.emit(&[b]);
        }
    }

    /// Rub out the last character of the line (UTF-8 aware) and its echo.
    fn erase(&mut self) -> bool {
        let Some(mut c) = self.line.pop() else { return false };
        if self.termios.iflag & IUTF8 != 0 || c >= 0x80 {
            while c & 0xC0 == 0x80 {
                match self.line.pop() { Some(p) => c = p, None => break }
            }
        }
        let t = self.termios;
        if t.lflag & tty::ECHO != 0 && t.lflag & tty::ECHOE != 0 {
            let wide = is_ctl(c) && t.lflag & tty::ECHOCTL != 0;
            self.emit(if wide { b"\x08\x08  \x08\x08" } else { b"\x08 \x08" });
        }
        true
    }

    fn flush_input(&mut self) { self.raw.clear(); self.lines.clear(); self.line.clear(); }

    /// One byte from the master through the line discipline; a signal it raises is
    /// pushed on `sigs`.
    fn input(&mut self, mut b: u8, sigs: &mut Vec<u8>) {
        let t = self.termios;
        if b == b'\r' {
            if t.iflag & tty::IGNCR != 0 { return; }
            if t.iflag & tty::ICRNL != 0 { b = b'\n'; }
        } else if b == b'\n' && t.iflag & tty::INLCR != 0 {
            b = b'\r';
        }
        let cc = |i: usize| t.cc[i] != 0 && t.cc[i] == b;
        if t.lflag & tty::ISIG != 0 {
            let sig = if cc(VINTR) { Some(signal::SIGINT) } else if cc(VQUIT) { Some(signal::SIGQUIT) }
                else if cc(VSUSP) { Some(signal::SIGTSTP) } else { None };
            if let Some(s) = sig {
                if t.lflag & NOFLSH == 0 { self.flush_input(); }
                self.echo(b);
                sigs.push(s);
                return;
            }
        }
        if t.lflag & tty::ICANON == 0 {
            if self.input_bytes() < IN_MAX { self.raw.push_back(b); }
            self.echo(b);
            return;
        }
        if cc(VERASE) {
            self.erase();
        } else if cc(VKILL) {
            if t.lflag & tty::ECHOKE != 0 || t.lflag & tty::ECHOE != 0 {
                while self.erase() {}
            } else {
                self.line.clear();
                self.echo(b);
                if t.lflag & tty::ECHOK != 0 { self.emit(b"\n"); }
            }
        } else if cc(VWERASE) && t.lflag & tty::IEXTEN != 0 {
            while self.line.last().is_some_and(|c| c.is_ascii_whitespace()) { self.erase(); }
            while self.line.last().is_some_and(|c| !c.is_ascii_whitespace()) { self.erase(); }
        } else if cc(VEOF) {
            // The line so far becomes readable without a newline; on an empty line,
            // end of file.
            let l = core::mem::take(&mut self.line);
            self.lines.push_back(l);
        } else if b == b'\n' || cc(VEOL) || cc(VEOL2) {
            let mut l = core::mem::take(&mut self.line);
            l.push(b);
            if t.lflag & tty::ECHO != 0 || (b == b'\n' && t.lflag & tty::ECHONL != 0) { self.emit(&[b]); }
            self.lines.push_back(l);
        } else if self.line.len() < LINE_MAX {
            self.line.push(b);
            self.echo(b);
        }
    }

    fn set_termios(&mut self, t: Termios, flush: bool) {
        let was_canon = self.termios.lflag & tty::ICANON != 0;
        self.termios = t;
        if flush {
            self.flush_input();
        } else if was_canon && t.lflag & tty::ICANON == 0 {
            // Leaving canonical mode: everything typed becomes readable as is.
            for l in core::mem::take(&mut self.lines) { self.raw.extend(l); }
            let l = core::mem::take(&mut self.line);
            self.raw.extend(l);
        }
    }

    /// Take input for a slave read: Some(n) bytes (0: end of file), None if nothing.
    fn take(&mut self, out: &mut [u8]) -> Option<usize> {
        if !self.raw.is_empty() {
            let n = out.len().min(self.raw.len());
            for (o, b) in out.iter_mut().zip(self.raw.drain(..n)) { *o = b; }
            return Some(n);
        }
        let mut l = self.lines.pop_front()?;
        let n = out.len().min(l.len());
        out[..n].copy_from_slice(&l[..n]);
        if n < l.len() {
            l.drain(..n);
            self.lines.push_front(l);
        }
        Some(n)
    }

    fn slave_readable(&self) -> bool { !self.raw.is_empty() || !self.lines.is_empty() || !self.master_open }
    fn slaves_gone(&self) -> bool { !self.host && self.slave_ever && self.slaves == 0 }
}

impl Pty {
    fn deliver(&self, sigs: &[u8]) {
        if sigs.is_empty() { return; }
        let fg = self.st.lock().fg;
        if fg == 0 { return; }
        for &s in sigs { process::signal_where(s, |p| p.pgid == fg); }
    }

    /// A process of this terminal's session outside its foreground group touching it:
    /// stop it with `sig` (SIGTTIN / SIGTTOU), or EIO if it ignores or blocks that.
    fn job_control(self: &Arc<Self>, sig: u8) -> Result<()> {
        let fg = self.st.lock().fg;
        let (mine, pgid, ok) = process::with_current(|p| {
            let a = p.sig.action(sig);
            (p.ctty.as_ref().is_some_and(|c| Arc::ptr_eq(c, self)), p.pgid,
             a.handler != signal::SIG_IGN && p.sig.blocked & signal::bit(sig) == 0)
        });
        if !mine || fg == 0 || pgid == fg { return Ok(()); }
        if !ok { return if sig == signal::SIGTTOU { Ok(()) } else { Err(EIO) }; }
        process::signal_where(sig, |p| p.pgid == pgid);
        process::check_signals();
        Err(ERESTARTSYS)
    }

    // ---------- the slave ----------

    fn slave_read(self: &Arc<Self>, out: &mut [u8], nonblock: bool) -> Result<usize> {
        if out.is_empty() { return Ok(0); }
        self.job_control(signal::SIGTTIN)?;
        let (canon, vmin, vtime) = {
            let t = self.st.lock().termios;
            (t.lflag & tty::ICANON != 0, t.cc[VMIN] as usize, t.cc[VTIME] as u64)
        };
        let deadline = (!canon && vtime > 0).then(|| crate::time::monotonic_ns() + vtime * 100_000_000);
        let mut got = 0;
        loop {
            if got == 0 && process::signal_pending() { return Err(ERESTARTSYS); }
            {
                let mut st = self.st.lock();
                let n = if canon { st.take(out) } else { st.take(&mut out[got..]) };
                let hung = !st.master_open;
                drop(st);
                if let Some(n) = n {
                    self.mq.wake_all(); // room for the master's writer
                    if canon { return Ok(n); }
                    got += n;
                }
                if !canon {
                    if got >= vmin.max(1) || got == out.len() { return Ok(got); }
                    if vmin == 0 && (vtime == 0 || got > 0) { return Ok(got); }
                    if got > 0 && vtime > 0 { return Ok(got); }
                    if deadline.is_some_and(|d| crate::time::monotonic_ns() >= d) { return Ok(got); }
                }
                if hung { return Ok(got); }
            }
            if nonblock { return if got > 0 { Ok(got) } else { Err(EAGAIN) }; }
            let opts = WaitOpts::INTERRUPTIBLE.deadline(deadline);
            if crate::sync::wait_on(&[&self.sq], opts, || self.st.lock().slave_readable()).is_err() {
                return if got > 0 { Ok(got) } else { Err(ERESTARTSYS) };
            }
        }
    }

    fn slave_write(self: &Arc<Self>, data: &[u8], nonblock: bool) -> Result<usize> {
        if self.st.lock().termios.lflag & TOSTOP != 0 { self.job_control(signal::SIGTTOU)?; }
        let mut done = 0;
        while done < data.len() {
            {
                let mut st = self.st.lock();
                if !st.master_open { return if done > 0 { Ok(done) } else { Err(EIO) }; }
                let room = OUT_MAX.saturating_sub(st.out.len());
                if room > 0 {
                    // \n may double: take at most half the room, at least a byte.
                    let n = (room / 2).max(1).min(data.len() - done);
                    st.emit(&data[done..done + n]);
                    done += n;
                    drop(st);
                    self.mq.wake_all();
                    continue;
                }
            }
            if nonblock { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
            let r = self.sq.wait_event_interruptible(|| { let s = self.st.lock(); s.out.len() < OUT_MAX || !s.master_open });
            if r.is_err() { return if done > 0 { Ok(done) } else { Err(ERESTARTSYS) }; }
        }
        Ok(done)
    }

    // ---------- the master ----------

    fn master_read(&self, out: &mut [u8], nonblock: bool) -> Result<usize> {
        if out.is_empty() { return Ok(0); }
        loop {
            {
                let mut st = self.st.lock();
                if !st.out.is_empty() {
                    let n = out.len().min(st.out.len());
                    for (o, b) in out.iter_mut().zip(st.out.drain(..n)) { *o = b; }
                    drop(st);
                    self.sq.wake_all(); // room for the slave's writers
                    return Ok(n);
                }
                if st.slaves_gone() { return Err(EIO); }
            }
            if nonblock { return Err(EAGAIN); }
            self.mq.wait_event_interruptible(|| { let s = self.st.lock(); !s.out.is_empty() || s.slaves_gone() })
                .map_err(|_| ERESTARTSYS)?;
        }
    }

    fn master_write(&self, data: &[u8], nonblock: bool) -> Result<usize> {
        let mut done = 0;
        while done < data.len() {
            let mut sigs = Vec::new();
            let echoed;
            {
                let mut st = self.st.lock();
                if st.input_bytes() + st.line.len() < IN_MAX {
                    let before = st.out.len();
                    // A chunk at a time, so signals and wakeups aren't held up.
                    let end = (done + 256).min(data.len());
                    for &b in &data[done..end] { st.input(b, &mut sigs); }
                    done = end;
                    echoed = st.out.len() != before;
                } else {
                    drop(st);
                    if nonblock { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
                    let r = self.mq.wait_event_interruptible(|| {
                        let s = self.st.lock();
                        s.input_bytes() + s.line.len() < IN_MAX || s.slaves_gone()
                    });
                    if r.is_err() { return if done > 0 { Ok(done) } else { Err(ERESTARTSYS) }; }
                    if self.st.lock().slaves_gone() { return Ok(data.len()); } // nobody to read it
                    continue;
                }
            }
            self.sq.wake_all();
            if echoed { self.mq.wake_all(); }
            self.deliver(&sigs);
        }
        Ok(done)
    }

    // ---------- both ----------

    fn ioctl(self: &Arc<Self>, master: bool, req: u64, arg: u64) -> Result<u64> {
        match req {
            TCGETS => { let t = self.st.lock().termios; write_user(arg, t)?; Ok(0) }
            TCSETS | TCSETSW | TCSETSF => {
                let t: Termios = read_user(arg)?;
                self.st.lock().set_termios(t, req == TCSETSF);
                self.sq.wake_all();
                Ok(0)
            }
            TCFLSH => {
                let mut st = self.st.lock();
                if arg == 0 || arg == 2 { st.flush_input(); }
                if arg == 1 || arg == 2 { st.out.clear(); }
                drop(st);
                self.sq.wake_all();
                self.mq.wake_all();
                Ok(0)
            }
            FIONREAD => {
                let n = { let st = self.st.lock(); if master { st.out.len() } else { st.input_bytes() } };
                write_user(arg, n as u32)?;
                Ok(0)
            }
            TIOCGWINSZ => { let w = self.st.lock().winsize; write_user(arg, w)?; Ok(0) }
            TIOCSWINSZ => {
                let w: [u16; 4] = read_user(arg)?;
                let changed = core::mem::replace(&mut self.st.lock().winsize, w) != w;
                if changed { self.deliver(&[signal::SIGWINCH]); }
                Ok(0)
            }
            TIOCGPGRP => { let fg = self.st.lock().fg; write_user(arg, crate::pidns::shown(fg) as u32)?; Ok(0) }
            TIOCSPGRP => {
                let pg: i32 = read_user(arg)?;
                if pg <= 0 { return Err(EINVAL); }
                let pg = crate::pidns::arg(pg as u64).ok_or(ESRCH)?;
                self.st.lock().fg = pg;
                Ok(0)
            }
            TIOCGSID => {
                let s = self.st.lock().session;
                if s == 0 { return Err(ENOTTY); }
                write_user(arg, crate::pidns::shown(s) as u32)?;
                Ok(0)
            }
            TIOCSCTTY => self.make_controlling(),
            TIOCNOTTY => {
                let me = process::with_current(|p| p.tgid);
                process::with_sched(|s| {
                    for t in s.group_threads(me) {
                        let p = s.procs.get_mut(&t).unwrap();
                        if p.ctty.as_ref().is_some_and(|c| Arc::ptr_eq(c, self)) { p.ctty = None; }
                    }
                });
                Ok(0)
            }
            TCSBRK | TCSBRKP | TCXONC => Ok(0),
            TIOCGPTN if master => { write_user(arg, self.index)?; Ok(0) }
            TIOCSPTLCK if master => { let v: i32 = read_user(arg)?; self.st.lock().locked = v != 0; Ok(0) }
            TIOCGPTLCK if master => { let l = self.st.lock().locked as i32; write_user(arg, l)?; Ok(0) }
            // glibc's openpty tries this first and falls back to ptsname + open.
            TIOCGPTPEER => Err(EINVAL),
            _ => Err(ENOTTY),
        }
    }

    /// TIOCSCTTY: the calling session leader takes this as its controlling terminal.
    fn make_controlling(self: &Arc<Self>) -> Result<u64> {
        let (tgid, sid, pgid, has) = process::with_current(|p| (p.tgid, p.sid, p.pgid, p.ctty.is_some()));
        if sid != tgid { return Err(EPERM); }
        if has {
            return if process::with_current(|p| p.ctty.as_ref().is_some_and(|c| Arc::ptr_eq(c, self))) { Ok(0) } else { Err(EPERM) };
        }
        // A terminal another session holds is taken over, by anyone (Linux wants arg 1
        // and CAP_SYS_ADMIN for that; sessions here don't let go of it reliably yet).
        {
            let mut st = self.st.lock();
            st.session = sid;
            st.fg = pgid;
        }
        process::with_sched(|s| {
            for t in s.group_threads(tgid) { s.procs.get_mut(&t).unwrap().ctty = Some(self.clone()); }
        });
        Ok(0)
    }

    fn poll_master(&self) -> PollState {
        let st = self.st.lock();
        (!st.out.is_empty() || st.slaves_gone(), st.input_bytes() + st.line.len() < IN_MAX, st.slaves_gone())
    }

    fn poll_slave(&self) -> PollState {
        let st = self.st.lock();
        (st.slave_readable(), st.out.len() < OUT_MAX || !st.master_open, !st.master_open)
    }
}

// ioctl numbers (x86_64).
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
const TCSBRKP: u64 = 0x5425;
const TIOCGSID: u64 = 0x5429;
const TIOCGPTN: u64 = 0x8004_5430;
const TIOCSPTLCK: u64 = 0x4004_5431;
const TIOCGPTLCK: u64 = 0x8004_5439;
const TIOCGPTPEER: u64 = 0x5441;

/// The master side: one per /dev/ptmx open.
pub struct Master(Arc<Pty>);

impl FileOps for Master {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> { self.0.master_read(buf, f.nonblock()) }
    fn write(&self, f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> { self.0.master_write(buf, f.nonblock()) }
    fn ioctl(&self, _f: &File, req: u64, arg: u64) -> Result<u64> { self.0.ioctl(true, req, arg) }
    fn poll(&self, _f: &File) -> PollState { self.0.poll_master() }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.0.mq.clone())] }
    fn release(&self, _f: &File) {
        let p = &self.0;
        let (session, fg) = { let st = p.st.lock(); (st.session, st.fg) };
        // Hang up: the session leader and the foreground group get SIGHUP first, so a
        // reader woken below dies of it rather than seeing end of file.
        if session != 0 { process::signal_where(signal::SIGHUP, |q| q.tgid == session); }
        if fg != 0 {
            process::signal_where(signal::SIGHUP, |q| q.pgid == fg);
            process::signal_where(signal::SIGCONT, |q| q.pgid == fg);
        }
        p.st.lock().master_open = false;
        p.sq.wake_all();
        PTYS.lock().remove(&p.index);
        crate::vfs::devfs::remove_node(&format!("pts/{}", p.index));
    }
    fn seekable(&self) -> bool { false }
    fn is_tty(&self) -> bool { true }
}

/// The slave side: /dev/pts/N (and /dev/tty for a process it controls).
pub struct Slave(Arc<Pty>);

impl FileOps for Slave {
    fn open(&self, _f: &File) -> Result<()> {
        let mut st = self.0.st.lock();
        if !st.master_open { return Err(EIO); }
        st.slaves += 1;
        st.slave_ever = true;
        Ok(())
    }
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> { self.0.slave_read(buf, f.nonblock()) }
    fn write(&self, f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> { self.0.slave_write(buf, f.nonblock()) }
    fn ioctl(&self, _f: &File, req: u64, arg: u64) -> Result<u64> { self.0.ioctl(false, req, arg) }
    fn poll(&self, _f: &File) -> PollState { self.0.poll_slave() }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.0.sq.clone())] }
    fn release(&self, _f: &File) {
        let gone = {
            let mut st = self.0.st.lock();
            st.slaves = st.slaves.saturating_sub(1);
            st.slaves == 0
        };
        if gone { self.0.mq.wake_all(); }
    }
    fn seekable(&self) -> bool { false }
    fn is_tty(&self) -> bool { true }
}

/// Open /dev/ptmx: a new pair, its slave node made.
pub fn open_master() -> Result<Arc<dyn FileOps>> {
    let pty = {
        let mut t = PTYS.lock();
        let index = (0..MAX_PTYS).find(|i| !t.contains_key(i)).ok_or(ENOSPC)?;
        let p = Arc::new(Pty {
            index,
            st: SpinLockNoIrq::new(State {
                termios: Termios { iflag: Termios::default().iflag | IUTF8, ..Termios::default() },
                winsize: [24, 80, 0, 0],
                raw: VecDeque::new(), lines: VecDeque::new(), line: Vec::new(), out: VecDeque::new(),
                fg: 0, session: 0, master_open: true, slaves: 0, slave_ever: false, locked: true, host: false,
            }),
            mq: WaitQueue::new_arc(),
            sq: WaitQueue::new_arc(),
        });
        t.insert(index, p.clone());
        p
    };
    let (uid, gid) = crate::cred::with_current_cred(|c, _| (c.fsuid, c.fsgid));
    let _ = crate::vfs::devfs::add_char_node_owned(&format!("pts/{}", pty.index), 0o620, PTS_MAJOR, pty.index, uid, gid);
    Ok(Arc::new(Master(pty)))
}

/// Terminals whose other end is a driver's (virtio/console.rs), not a /dev/ptmx file.
impl Pty {
    /// A terminal for the driver's `n`th console, not under /dev/pts.
    pub fn for_host(n: u32) -> Arc<Pty> {
        Arc::new(Pty {
            index: n,
            st: SpinLockNoIrq::new(State {
                termios: Termios { iflag: Termios::default().iflag | IUTF8, ..Termios::default() },
                winsize: [24, 80, 0, 0],
                raw: VecDeque::new(), lines: VecDeque::new(), line: Vec::new(), out: VecDeque::new(),
                fg: 0, session: 0, master_open: true, slaves: 0, slave_ever: false, locked: false, host: true,
            }),
            mq: WaitQueue::new_arc(),
            sq: WaitQueue::new_arc(),
        })
    }
    /// Input from the other end (`input_room` said there is room).
    pub fn host_input(&self, data: &[u8]) { let _ = self.master_write(data, true); }
    pub fn input_room(&self) -> usize { let st = self.st.lock(); IN_MAX.saturating_sub(st.input_bytes() + st.line.len()) }
    pub fn has_output(&self) -> bool { !self.st.lock().out.is_empty() }
    /// Take output to send; `wake_writers` afterwards.
    pub fn host_take(&self, out: &mut [u8]) -> usize {
        let mut st = self.st.lock();
        let n = out.len().min(st.out.len());
        for (o, b) in out.iter_mut().zip(st.out.drain(..n)) { *o = b; }
        n
    }
    pub fn wake_writers(&self) { self.sq.wake_all(); }
    /// Woken when there is output to take, or more room for input.
    pub fn host_queue(&self) -> Arc<WaitQueue> { self.mq.clone() }
    pub fn resize(&self, rows: u16, cols: u16) {
        let w = [rows, cols, 0, 0];
        if core::mem::replace(&mut self.st.lock().winsize, w) != w { self.deliver(&[signal::SIGWINCH]); }
    }
}

/// Open /dev/pts/N.
pub fn open_slave(minor: u32) -> Result<Arc<dyn FileOps>> {
    let p = PTYS.lock().get(&minor).cloned().ok_or(EIO)?;
    if p.st.lock().locked { return Err(EIO); }
    Ok(Arc::new(Slave(p)))
}

/// Device `rdev` was opened, to read, without O_NOCTTY: a session leader that has no
/// controlling terminal gets it, if it is a terminal no session has.
pub fn opened(rdev: u64) {
    let (major, minor) = (crate::vfs::major(rdev), crate::vfs::minor(rdev));
    if major != PTS_MAJOR && major != crate::drivers::virtio::console::HVC_MAJOR { return; }
    if process::with_current(|p| p.sid != p.tgid || p.ctty.is_some()) { return; }
    let p = if major == PTS_MAJOR { PTYS.lock().get(&minor).cloned() } else { crate::drivers::virtio::console::pty_of(minor) };
    let Some(p) = p else { return };
    if p.st.lock().session == 0 { let _ = p.make_controlling(); }
}

/// The slave of `pty` (for /dev/tty).
pub fn slave_of(pty: &Arc<Pty>) -> Arc<dyn FileOps> { Arc::new(Slave(pty.clone())) }

/// Register /dev/pts/* (ptmx goes through the tty aux major).
pub fn init() {
    let _ = crate::vfs::chrdev::register(PTS_MAJOR, "pts", open_slave);
}
