//! Anonymous pipes: a 64 KiB byte queue with reader/writer reference counts.
//!
//! Readers sleep on `readq` (woken by writes and by the last writer closing), writers on
//! `writeq` (woken by reads and by the last reader closing). Sleeps are interruptible:
//! a signal with a handler ends them with ERESTARTSYS (restarted under SA_RESTART).
//!
//! In packet mode (the writer has O_DIRECT) each write of up to PIPE_BUF bytes is a packet
//! (a longer one is several): a read takes at most one, and drops what of it doesn't fit.
use crate::process;
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use alloc::collections::VecDeque;
use alloc::sync::Arc;

pub const CAPACITY: usize = 64 * 1024;
/// Writes up to this size are atomic (never interleaved with other writers), like Linux.
pub const PIPE_BUF: usize = 4096;

pub struct PipeBuf {
    buf: VecDeque<u8>,
    /// What `buf` holds, in order: (length, whether it is one packet). Bytes written
    /// outside packet mode are one run up to the next packet.
    runs: VecDeque<(usize, bool)>,
    readers: usize,
    writers: usize,
    /// Opens of each end so far (a FIFO opener waits for the other end to have been
    /// opened, even if it was closed again since).
    reader_opens: u64,
    writer_opens: u64,
}

pub struct Pipe {
    inner: SpinLockNoIrq<PipeBuf>,
    pub readq: Arc<WaitQueue>,
    pub writeq: Arc<WaitQueue>,
}
pub type PipeRef = Arc<Pipe>;

/// For poll(): (readable, writable, hung up) for one end.
pub fn poll_state(p: &PipeRef, writer: bool) -> (bool, bool, bool) {
    let p = p.inner.lock();
    if writer { (false, p.buf.len() < CAPACITY || p.readers == 0, p.readers == 0) }
    else { (!p.buf.is_empty() || p.writers == 0, false, p.writers == 0) }
}

/// An anonymous pipe: one reader and one writer.
pub fn new() -> PipeRef {
    Arc::new(Pipe {
        inner: SpinLockNoIrq::new(PipeBuf { buf: VecDeque::new(), runs: VecDeque::new(), readers: 1, writers: 1, reader_opens: 1, writer_opens: 1 }),
        readq: WaitQueue::new_arc(),
        writeq: WaitQueue::new_arc(),
    })
}

/// A pipe with no ends open yet (a FIFO's).
pub fn new_unopened() -> PipeRef {
    Arc::new(Pipe {
        inner: SpinLockNoIrq::new(PipeBuf { buf: VecDeque::new(), runs: VecDeque::new(), readers: 0, writers: 0, reader_opens: 0, writer_opens: 0 }),
        readq: WaitQueue::new_arc(),
        writeq: WaitQueue::new_arc(),
    })
}

/// Open one more end (a FIFO open).
pub fn open_end(p: &PipeRef, writer: bool) {
    {
        let mut b = p.inner.lock();
        if writer { b.writers += 1; b.writer_opens += 1; } else { b.readers += 1; b.reader_opens += 1; }
    }
    p.readq.wake_all();
    p.writeq.wake_all();
}

/// (readers, writers, reader opens, writer opens).
pub fn counts(p: &PipeRef) -> (usize, usize, u64, u64) {
    let b = p.inner.lock();
    (b.readers, b.writers, b.reader_opens, b.writer_opens)
}

/// Bytes waiting (FIONREAD).
pub fn queued(p: &PipeRef) -> usize { p.inner.lock().buf.len() }

/// One end's open-file object went away (last close of that end).
pub fn close_end(p: &PipeRef, writer: bool) {
    {
        let mut b = p.inner.lock();
        if writer { b.writers -= 1 } else { b.readers -= 1 }
        // A FIFO with nobody left: its data goes (Linux drops it too).
        if b.readers == 0 && b.writers == 0 { b.buf.clear(); b.runs.clear(); }
    }
    // EOF for readers / EPIPE for writers.
    p.readq.wake_all();
    p.writeq.wake_all();
}

impl PipeBuf {
    fn push(&mut self, data: &[u8], packet: bool) {
        self.buf.extend(data);
        match self.runs.back_mut() {
            Some((n, false)) if !packet => *n += data.len(),
            _ => self.runs.push_back((data.len(), packet)),
        }
    }

    /// Take bytes up to and including the first packet, whose unread rest is dropped.
    fn take(&mut self, out: &mut [u8]) -> usize {
        let mut done = 0;
        while done < out.len() {
            let Some((len, packet)) = self.runs.pop_front() else { break };
            let n = len.min(out.len() - done);
            for (o, x) in out[done..done + n].iter_mut().zip(self.buf.drain(..n)) { *o = x; }
            done += n;
            if packet { self.buf.drain(..len - n); break; }
            if n < len { self.runs.push_front((len - n, false)); }
        }
        done
    }
}

/// Read what's available (at least one byte), 0 at end of file (no writers left).
pub fn read(p: &PipeRef, out: &mut [u8], nonblock: bool) -> Result<usize, i64> {
    if out.is_empty() { return Ok(0); }
    loop {
        {
            let mut b = p.inner.lock();
            if !b.buf.is_empty() {
                let n = b.take(out);
                drop(b);
                p.writeq.wake_all();
                return Ok(n);
            }
            if b.writers == 0 { return Ok(0); }
        }
        if nonblock { return Err(EAGAIN); }
        p.readq.wait_event_interruptible(|| readable(p)).map_err(|_| ERESTARTSYS)?;
    }
}

/// Write everything (blocking while the pipe is full). Writing with no readers left
/// raises SIGPIPE and fails with EPIPE. A signal after some bytes went in returns the
/// count written so far. An empty write does nothing and succeeds, like Linux: it must not
/// wait for room in a full pipe (it would spin, needing none).
pub fn write(p: &PipeRef, data: &[u8], nonblock: bool) -> Result<usize, i64> { write_mode(p, data, nonblock, false) }

/// `write`, in packet mode if `packet`.
pub fn write_mode(p: &PipeRef, data: &[u8], nonblock: bool, packet: bool) -> Result<usize, i64> {
    if data.is_empty() { return Ok(0); }
    let mut done = 0;
    loop {
        {
            let mut b = p.inner.lock();
            if b.readers == 0 {
                drop(b);
                process::kill_thread(process::current_pid(), process::SIGPIPE);
                return if done > 0 { Ok(done) } else { Err(EPIPE) };
            }
            let room = CAPACITY - b.buf.len();
            let left = data.len() - done;
            // Small writes go in whole or not at all.
            let least = if packet { left.min(PIPE_BUF) } else if left > PIPE_BUF { 1 } else { left };
            if room >= least {
                let n = if packet { least } else { room.min(left) };
                b.push(&data[done..done + n], packet);
                done += n;
                drop(b);
                p.readq.wake_all();
                if done == data.len() { return Ok(done); }
                continue;
            }
        }
        if nonblock { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
        let need = (data.len() - done).min(PIPE_BUF);
        let r = p.writeq.wait_event_interruptible(|| {
            let b = p.inner.lock();
            b.readers == 0 || CAPACITY - b.buf.len() >= need
        });
        if r.is_err() { return if done > 0 { Ok(done) } else { Err(ERESTARTSYS) }; }
    }
}

pub fn readable(p: &PipeRef) -> bool { let b = p.inner.lock(); !b.buf.is_empty() || b.writers == 0 }
pub fn writable(p: &PipeRef) -> bool { let b = p.inner.lock(); b.buf.len() < CAPACITY || b.readers == 0 }
