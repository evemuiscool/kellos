//! The console tty: VGA + serial output, keyboard input through a Linux-style line
//! discipline driven by `termios` (canonical line editing or raw mode, echo, signals),
//! and the foreground process group that gets Ctrl+C.
use crate::process;
use crate::syscall::errno::*;
use crate::task::keyboard;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::sync::SpinLock;
use x86_64::instructions::interrupts::without_interrupts;

/// Output from user processes is also appended here when capture is on (for tests).
pub static CAPTURE: SpinLock<Option<Vec<u8>>> = SpinLock::new(None);
/// Keystrokes injected by tests instead of the keyboard.
pub static SCRIPT: SpinLock<VecDeque<u8>> = SpinLock::new(VecDeque::new());
/// Raw input bytes not yet run through the line discipline (decoded keys, terminal replies).
static INPUT: SpinLock<VecDeque<u8>> = SpinLock::new(VecDeque::new());
/// Input ready for read(): completed lines (canonical mode) or raw bytes.
static READY: SpinLock<VecDeque<u8>> = SpinLock::new(VecDeque::new());
/// The line being edited (canonical mode).
static LINE: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());
/// Readers (and pollers) of the terminal sleep here; woken by any new input.
pub static TTY_WQ: crate::sync::WaitQueue = crate::sync::WaitQueue::new();

/// Queue scripted keystrokes (tests) and wake readers.
pub fn inject(bytes: &[u8]) {
    SCRIPT.lock().extend(bytes.iter().copied());
    TTY_WQ.wake_all();
}

/// Process group that receives Ctrl+C (set with ioctl TIOCSPGRP).
static FOREGROUND: AtomicU64 = AtomicU64::new(0);

// termios flag bits (Linux values)
pub const ICRNL: u32 = 0o400;
pub const IGNCR: u32 = 0o200;
pub const INLCR: u32 = 0o100;
pub const ISIG: u32 = 0o1;
pub const ICANON: u32 = 0o2;
pub const ECHO: u32 = 0o10;
pub const ECHOE: u32 = 0o20;
pub const ECHOK: u32 = 0o40;
pub const ECHONL: u32 = 0o100;
pub const ECHOCTL: u32 = 0o1000;
pub const ECHOKE: u32 = 0o4000;
pub const IEXTEN: u32 = 0o100000;
const VINTR: usize = 0;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VWERASE: usize = 14;

/// Kernel `struct termios` (what TCGETS/TCSETS transfer): 36 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Termios { pub iflag: u32, pub oflag: u32, pub cflag: u32, pub lflag: u32, pub line: u8, pub cc: [u8; 19] }

impl Termios {
    pub const fn default() -> Termios {
        let mut cc = [0u8; 19];
        cc[VINTR] = 3; cc[1] = 0x1c; cc[VERASE] = 0x7f; cc[VKILL] = 0x15; cc[VEOF] = 4;
        cc[VTIME] = 0; cc[VMIN] = 1; cc[8] = 0x11; cc[9] = 0x13; cc[10] = 0x1a;
        cc[12] = 0x12; cc[13] = 0x0f; cc[VWERASE] = 0x17; cc[15] = 0x16;
        Termios {
            iflag: ICRNL | 0o2000 /* IXON */,
            oflag: 0o5, // OPOST | ONLCR
            cflag: 0o277, // B38400 | CS8 | CREAD
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            cc,
        }
    }
}

static TERMIOS: SpinLock<Termios> = SpinLock::new(Termios::default());
/// Copy of lflag readable from the keyboard IRQ without locking.
static LFLAG: AtomicU32 = AtomicU32::new(Termios::default().lflag);

pub fn termios() -> Termios { without_interrupts(|| *TERMIOS.lock()) }

/// TCSETS. `flush` (TCSETSF) discards pending input.
pub fn set_termios(t: Termios, flush: bool) {
    without_interrupts(|| {
        let was_canon = TERMIOS.lock().lflag & ICANON != 0;
        *TERMIOS.lock() = t;
        LFLAG.store(t.lflag, Ordering::Relaxed);
        if flush {
            INPUT.lock().clear();
            READY.lock().clear();
            LINE.lock().clear();
        } else if was_canon && t.lflag & ICANON == 0 {
            // Leaving canonical mode: a half-typed line becomes readable as is.
            let mut line = LINE.lock();
            READY.lock().extend(line.drain(..));
        }
    });
    TTY_WQ.wake_all();
}

pub fn set_foreground(pgid: u64) { FOREGROUND.store(pgid, Ordering::SeqCst); }
pub fn foreground() -> u64 { FOREGROUND.load(Ordering::SeqCst) }

fn output(bytes: &[u8]) {
    let replies = crate::vga::print_bytes(bytes);
    crate::serial::print_bytes(bytes);
    if !replies.is_empty() {
        INPUT.lock().extend(replies);
        TTY_WQ.wake_all();
    }
}

pub fn write(bytes: &[u8]) {
    output(bytes);
    without_interrupts(|| {
        if let Some(buf) = CAPTURE.lock().as_mut() { buf.extend_from_slice(bytes); }
    });
}

fn echo(b: &[u8]) { output(b) }

/// Could a blocked reader make progress?
pub fn has_input() -> bool {
    !SCRIPT.lock().is_empty() || !INPUT.lock().is_empty() || !READY.lock().is_empty()
        || keyboard::has_scancodes()
}

/// Bytes a read() would return right now (FIONREAD).
pub fn available() -> usize {
    pump();
    without_interrupts(|| READY.lock().len())
}

/// The signal a control byte generates under ISIG: ^C SIGINT, ^\ SIGQUIT, ^Z SIGTSTP
/// (the default VINTR / VQUIT / VSUSP characters).
fn isig_signal(b: u8) -> Option<u8> {
    match b {
        0x03 => Some(crate::signal::SIGINT),
        0x1c => Some(crate::signal::SIGQUIT),
        0x1a => Some(crate::signal::SIGTSTP),
        _ => None,
    }
}

/// Ctrl+C / Ctrl+Z / Ctrl+\ (as the byte typed): signal the foreground group (if ISIG).
/// Returns true if some process will act on it; otherwise the byte goes to the reader.
/// Called from the keyboard IRQ and from the line discipline (scripted input).
pub fn interrupt(b: u8) -> bool {
    if LFLAG.load(Ordering::Relaxed) & ISIG == 0 { return false; }
    let Some(sig) = isig_signal(b) else { return false };
    let fg = foreground();
    // Stopping counts as acting on it even if the process has no handler.
    let delivered = process::signal_where(sig, |p| p.pgid == fg).1 > 0;
    if delivered {
        LINE.lock().clear(); // like Linux: the signal flushes the line being typed
        if LFLAG.load(Ordering::Relaxed) & (ECHO | ECHOCTL) == ECHO | ECHOCTL { output(&[b'^', b + 0x40]); }
    }
    delivered
}

/// Job control: a process outside the foreground group that touches the terminal gets
/// SIGTTIN (reads) and stops, like on Linux. If it ignores or blocks the signal the read
/// fails with EIO instead. The kernel's own spawns (pgid 0) are exempt.
fn background_check(sig: u8) -> Result<(), i64> {
    let fg = foreground();
    let (pgid, disposition_ok) = process::with_current(|p| {
        let a = p.sig.action(sig);
        (p.pgid, a.handler != crate::signal::SIG_IGN && p.sig.blocked & crate::signal::bit(sig) == 0)
    });
    if fg == 0 || pgid == 0 || pgid == fg { return Ok(()); }
    if !disposition_ok { return Err(crate::syscall::errno::EIO); }
    process::signal_where(sig, |p| p.pgid == pgid);
    process::check_signals(); // stops here; on SIGCONT the read is retried by the caller
    Err(crate::syscall::errno::EINTR)
}

/// Move bytes from the keyboard / test script into INPUT, then run the line discipline.
fn pump() {
    let mut fresh = Vec::new();
    // Scripted input (tests) is "typed" a line at a time: the next line, or control
    // character such as ^C/^Z/^D, is released only once the previous input has been
    // read. Otherwise a ^Z meant for a program would be processed while the shell is
    // still reading the line that starts it.
    without_interrupts(|| {
        if !READY.lock().is_empty() || !INPUT.lock().is_empty() { return; }
        let mut sc = SCRIPT.lock();
        let n = sc.iter().position(|&b| b == b'\n' || b == 0x03 || b == 0x04 || b == 0x1a || b == 0x1c)
            .map(|i| i + 1).unwrap_or(sc.len());
        fresh.extend(sc.drain(..n));
    });
    keyboard::read_bytes(&mut fresh);
    let mut raw: Vec<u8> = without_interrupts(|| {
        let mut i = INPUT.lock();
        let mut v: Vec<u8> = i.drain(..).collect();
        v.extend(fresh);
        v
    });
    if raw.is_empty() { return; }
    let t = termios();
    for b in raw.drain(..) { discipline(&t, b); }
}

fn is_ctl_echo(b: u8) -> bool { b < 0x20 && b != b'\t' && b != b'\n' }

/// One input byte through the line discipline.
fn discipline(t: &Termios, mut b: u8) {
    if b == b'\r' {
        if t.iflag & IGNCR != 0 { return; }
        if t.iflag & ICRNL != 0 { b = b'\n'; }
    } else if b == b'\n' && t.iflag & INLCR != 0 {
        b = b'\r';
    }
    let echo_on = t.lflag & ECHO != 0;
    if t.lflag & ISIG != 0 && isig_signal(b).is_some() && interrupt(b) { return; }
    if t.lflag & ICANON == 0 {
        without_interrupts(|| READY.lock().push_back(b));
        if echo_on {
            if is_ctl_echo(b) && t.lflag & ECHOCTL != 0 { echo(&[b'^', b + 0x40]) } else { echo(&[b]) }
        }
        return;
    }
    let mut line = without_interrupts(|| core::mem::take(&mut *LINE.lock()));
    let erase_one = |line: &mut Vec<u8>| {
        if let Some(c) = line.pop() {
            if echo_on && t.lflag & ECHOE != 0 {
                echo(if is_ctl_echo(c) && t.lflag & ECHOCTL != 0 { b"\x08\x08  \x08\x08" } else { b"\x08 \x08" });
            }
        }
    };
    let finish = |line: &mut Vec<u8>| without_interrupts(|| READY.lock().extend(line.drain(..)));
    if b == t.cc[VERASE] || b == 0x08 {
        erase_one(&mut line);
    } else if b == t.cc[VKILL] {
        while !line.is_empty() { erase_one(&mut line); }
    } else if b == t.cc[VWERASE] {
        while line.last() == Some(&b' ') { erase_one(&mut line); }
        while line.last().is_some_and(|&c| c != b' ') { erase_one(&mut line); }
    } else if b == t.cc[VEOF] {
        // EOF: hand over what's typed; on an empty line read() then returns 0.
        if line.is_empty() { without_interrupts(|| EOF_PENDING.store(1, Ordering::Relaxed)); }
        finish(&mut line);
    } else if b == t.cc[VINTR] && t.lflag & ISIG != 0 {
        // Reaches here only if nobody acted on the SIGINT: just cancel the line.
        if echo_on { echo(b"^C\n"); }
        line.clear();
    } else if b == b'\n' {
        line.push(b'\n');
        if echo_on || t.lflag & ECHONL != 0 { echo(b"\n"); }
        finish(&mut line);
    } else {
        line.push(b);
        if echo_on {
            if is_ctl_echo(b) && t.lflag & ECHOCTL != 0 { echo(&[b'^', b + 0x40]) } else { echo(&[b]) }
        }
    }
    without_interrupts(|| *LINE.lock() = line);
}

static EOF_PENDING: AtomicU32 = AtomicU32::new(0);

fn take_ready(out: &mut [u8], upto_newline: bool) -> usize {
    without_interrupts(|| {
        let mut r = READY.lock();
        let mut n = 0;
        while n < out.len() {
            let Some(b) = r.pop_front() else { break };
            out[n] = b;
            n += 1;
            if upto_newline && b == b'\n' { break; } // canonical: one line per read
        }
        n
    })
}

/// read() on the terminal.
pub fn read(out: &mut [u8], nonblock: bool) -> Result<usize, i64> {
    if out.is_empty() { return Ok(0); }
    background_check(crate::signal::SIGTTIN)?;
    crate::splash::end(); // someone wants console input: show them the console
    let t = termios();
    let canon = t.lflag & ICANON != 0;
    let (vmin, vtime) = (t.cc[VMIN] as usize, t.cc[VTIME] as u64);
    // VTIME: tenths of a second.
    let deadline = if !canon && vtime > 0 { Some(crate::time::monotonic_ns() + vtime * 100_000_000) } else { None };
    let mut got = 0;
    loop {
        // A signal (say ^Z for this very reader) is acted on before taking more input.
        if got == 0 && process::signal_pending() { return Err(ERESTARTSYS); }
        pump();
        if canon {
            let n = take_ready(out, true);
            if n > 0 { return Ok(n); }
            if EOF_PENDING.swap(0, Ordering::Relaxed) != 0 { return Ok(0); }
        } else {
            got += take_ready(&mut out[got..], false);
            if got >= vmin.max(1) || got == out.len() { return Ok(got); }
            if vmin == 0 && (vtime == 0 || got > 0) { return Ok(got); }
            if got > 0 && vtime > 0 { return Ok(got); } // inter-byte timer, approximately
            if deadline.is_some_and(|d| crate::time::monotonic_ns() >= d) { return Ok(got); }
        }
        if nonblock { return if got > 0 { Ok(got) } else { Err(EAGAIN) }; }
        let opts = crate::sync::WaitOpts::INTERRUPTIBLE.deadline(deadline);
        match crate::sync::wait_on(&[&TTY_WQ], opts, has_input) {
            Err(crate::sync::WaitError::Interrupted) => return if got > 0 { Ok(got) } else { Err(ERESTARTSYS) },
            _ => {} // input, or VTIME expired: the loop sorts it out
        }
    }
}
