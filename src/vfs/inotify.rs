//! inotify, as a stub: the descriptor and watches are real enough for programs that
//! set them up (GLib's file monitors, Firefox), but no events are ever reported, so
//! they never see a change. Watches are checked (the path must exist) and numbered.
use super::eventfd::new_anon_file;
use super::file::{File, FileOps, PollState};
use super::{FileRef, Result, O_NONBLOCK, O_RDONLY};
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::sync::Arc;

pub struct Inotify { next_wd: SpinLockNoIrq<i32> }

struct InotifyFile;

pub fn ino(f: &File) -> Result<Arc<Inotify>> {
    let p = f.private.lock();
    p.as_ref().and_then(|b| b.downcast_ref::<Arc<Inotify>>()).cloned().ok_or(EINVAL)
}

impl Inotify {
    pub fn add_watch(&self) -> i32 {
        let mut n = self.next_wd.lock();
        *n += 1;
        *n
    }
}

impl FileOps for InotifyFile {
    fn read(&self, f: &File, _buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if f.nonblock() { return Err(EAGAIN); }
        // Nothing ever happens: wait for a signal.
        let never = crate::sync::WaitQueue::new();
        never.wait_event_interruptible(|| false).map_err(|_| ERESTARTSYS)?;
        Err(EINTR)
    }
    fn poll(&self, _f: &File) -> PollState { (false, false, false) }
    fn seekable(&self) -> bool { false }
}

pub fn new_inotify(flags: u32) -> FileRef {
    let i = Arc::new(Inotify { next_wd: SpinLockNoIrq::new(0) });
    new_anon_file("inotify", (flags & O_NONBLOCK) | O_RDONLY, Arc::new(InotifyFile), Box::new(i))
}
