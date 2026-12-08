//! Anonymous pipes: a 64 KiB byte queue with reader/writer reference counts.
//!
//! Blocking happens in the system call layer, never while holding a lock that
//! another process could need: readers and writers that can't make progress block
//! on `Wait::Pipe(gen)` and are woken by any pipe activity (`GEN` changing).
use crate::process;
use crate::syscall::errno::*;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::sync::SpinLockNoIrq;

pub const CAPACITY: usize = 64 * 1024;
/// Writes up to this size are atomic (never interleaved with other writers), like Linux.
pub const PIPE_BUF: usize = 4096;

pub struct Pipe { buf: VecDeque<u8>, readers: usize, writers: usize }
pub type PipeRef = Arc<SpinLockNoIrq<Pipe>>;

static GEN: AtomicU64 = AtomicU64::new(0);
fn bump() { GEN.fetch_add(1, Ordering::Relaxed); process::LEGACY_WQ.wake_all(); }
pub fn changed_since(gen: u64) -> bool { GEN.load(Ordering::Relaxed) != gen }
pub fn generation() -> u64 { GEN.load(Ordering::Relaxed) }
/// For poll(): (readable, writable, hung up) for one end.
pub fn poll_state(p: &PipeRef, writer: bool) -> (bool, bool, bool) {
    let p = p.lock();
    if writer { (false, p.buf.len() < CAPACITY || p.readers == 0, p.readers == 0) }
    else { (!p.buf.is_empty() || p.writers == 0, false, p.writers == 0) }
}

pub fn new() -> PipeRef {
    Arc::new(SpinLockNoIrq::new(Pipe { buf: VecDeque::new(), readers: 1, writers: 1 }))
}

/// One end's open-file object went away (last close of that end).
pub fn close_end(p: &PipeRef, writer: bool) {
    let mut p = p.lock();
    if writer { p.writers -= 1 } else { p.readers -= 1 }
    bump();
}

fn wait(gen: u64) -> Result<(), i64> {
    let _ = gen;
    process::block_legacy(None);
    crate::signal::interrupted()
}

/// Read what's available (at least one byte), 0 at end of file (no writers left).
pub fn read(p: &PipeRef, out: &mut [u8], nonblock: bool) -> Result<usize, i64> {
    if out.is_empty() { return Ok(0); }
    loop {
        let gen = GEN.load(Ordering::Relaxed);
        {
            let mut pipe = p.lock();
            if !pipe.buf.is_empty() {
                let n = out.len().min(pipe.buf.len());
                for (o, b) in out.iter_mut().zip(pipe.buf.drain(..n)) { *o = b; }
                bump();
                return Ok(n);
            }
            if pipe.writers == 0 { return Ok(0); }
        }
        if nonblock { return Err(EAGAIN); }
        wait(gen)?;
    }
}

/// Write everything (blocking while the pipe is full). Writing with no readers left
/// raises SIGPIPE and fails with EPIPE.
pub fn write(p: &PipeRef, data: &[u8], nonblock: bool) -> Result<usize, i64> {
    let mut done = 0;
    loop {
        let gen = GEN.load(Ordering::Relaxed);
        {
            let mut pipe = p.lock();
            if pipe.readers == 0 {
                drop(pipe);
                process::kill(process::current_pid(), process::SIGPIPE);
                return if done > 0 { Ok(done) } else { Err(EPIPE) };
            }
            let room = CAPACITY - pipe.buf.len();
            let left = data.len() - done;
            // Small writes go in whole or not at all.
            if room > 0 && (left > PIPE_BUF || room >= left) {
                let n = room.min(left);
                pipe.buf.extend(&data[done..done + n]);
                done += n;
                bump();
                if done == data.len() { return Ok(done); }
            }
        }
        if nonblock { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
        wait(gen)?;
    }
}

pub fn readable(p: &PipeRef) -> bool { let p = p.lock(); !p.buf.is_empty() || p.writers == 0 }
pub fn writable(p: &PipeRef) -> bool { let p = p.lock(); p.buf.len() < CAPACITY || p.readers == 0 }
