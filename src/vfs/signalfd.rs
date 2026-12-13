//! signalfd: take signals by reading a file descriptor (Linux's fs/signalfd.c).
//!
//! The program blocks the signals (sigprocmask) so they stay pending instead of being
//! delivered, and reads them here: each read takes pending signals in the file's mask
//! (the reading thread's own first, then the process's) and returns one 128-byte
//! `signalfd_siginfo` each, sleeping while there are none. Like Linux, the signals are
//! the *reader's*: after fork the child reads its own. GLib watches SIGCHLD this way.
//!
//! Only the signal number (and SI_USER) is known: pending signals are a bit mask here,
//! without the sender's details.
use super::eventfd::new_anon_file;
use super::file::{File, FileOps, PollState, PollWait};
use super::{FileRef, Result, O_NONBLOCK, O_RDWR};
use crate::process;
use crate::signal::UNBLOCKABLE;
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const SIGINFO_SIZE: usize = 128;

pub struct SignalFd { pub mask: SpinLockNoIrq<u64> }

struct SignalFdFile;

pub fn sfd(f: &File) -> Result<Arc<SignalFd>> {
    let p = f.private.lock();
    p.as_ref().and_then(|b| b.downcast_ref::<Arc<SignalFd>>()).cloned().ok_or(EINVAL)
}

/// Take one pending signal in `mask` from the current thread: its own first, then its process's.
fn take(mask: u64) -> Option<u8> {
    process::with_current(|p| {
        let own = p.sig.pending & mask;
        if own != 0 {
            let sig = own.trailing_zeros() as u8 + 1;
            p.sig.pending &= !crate::signal::bit(sig);
            return Some((sig, None));
        }
        let mut g = p.sig.group.lock();
        let grp = g.pending & mask;
        if grp == 0 { return None; }
        let sig = grp.trailing_zeros() as u8 + 1;
        g.pending &= !crate::signal::bit(sig);
        Some((sig, if sig == crate::signal::SIGALRM { crate::signal::alarm_dequeued(&mut g) } else { None }))
    })
    .map(|(sig, rearm)| { if let Some(at) = rearm { crate::signal::arm_alarm(at); } sig })
}

fn pending(mask: u64) -> bool { process::with_current(|p| (p.sig.pending | p.sig.group.lock().pending) & mask != 0) }

fn queue() -> Arc<WaitQueue> { process::with_current(|p| p.sig.group.lock().sfd_wq.clone()) }

fn siginfo(sig: u8) -> [u8; SIGINFO_SIZE] {
    let mut b = [0u8; SIGINFO_SIZE];
    b[0..4].copy_from_slice(&(sig as u32).to_ne_bytes()); // ssi_signo; ssi_code 0 = SI_USER
    b
}

impl FileOps for SignalFdFile {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if buf.len() < SIGINFO_SIZE { return Err(EINVAL); }
        let s = sfd(f)?;
        let mask = *s.mask.lock();
        let mut n = 0;
        while n + SIGINFO_SIZE <= buf.len() {
            let mut got = take(mask);
            if got.is_none() {
                if n > 0 { break; }
                if f.nonblock() { return Err(EAGAIN); }
                queue().wait_event_interruptible(|| { got = take(mask); got.is_some() }).map_err(|_| ERESTARTSYS)?;
            }
            buf[n..n + SIGINFO_SIZE].copy_from_slice(&siginfo(got.unwrap()));
            n += SIGINFO_SIZE;
        }
        Ok(n)
    }
    fn poll(&self, f: &File) -> PollState {
        let Ok(s) = sfd(f) else { return (false, false, true) };
        let mask = *s.mask.lock();
        (pending(mask), false, false)
    }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(queue())] }
    fn seekable(&self) -> bool { false }
}

/// A new signalfd for the signals in `mask`. `flags`: O_NONBLOCK (O_CLOEXEC is the caller's).
pub fn new_signalfd(mask: u64, flags: u32) -> FileRef {
    let s = Arc::new(SignalFd { mask: SpinLockNoIrq::new(mask & !UNBLOCKABLE) });
    new_anon_file("[signalfd]", (flags & O_NONBLOCK) | O_RDWR, Arc::new(SignalFdFile), Box::new(s))
}
