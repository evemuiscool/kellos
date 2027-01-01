//! PCM streams: the runtime every playback stream shares (state machine, ring buffer,
//! hardware and application pointers), and /dev/snd/pcmCxDyp, Linux's ALSA PCM
//! interface on top of it (what alsa-lib's "hw" plugin talks to).
//!
//! The ring buffer is the DMA buffer itself: the application writes frames at
//! `appl_ptr`, the device plays from `hw_ptr`. Pointers count frames since prepare and
//! never wrap (ALSA's boundary is reported as the largest buffer multiple, ~2^62, so the
//! two agree; 32-bit programs are shown them modulo a boundary of their own, `Wrap`). Each period the device interrupts; `period_elapsed` reads the DMA
//! position, advances `hw_ptr`, zeroes what was just played (so an underrun plays
//! silence, not the old buffer again), and stops the stream on an underrun (XRUN) or at
//! the end of a drain.
//!
//! Supported: interleaved access, read/write (WRITEI_FRAMES, write(2)) and mmap of the
//! buffer (the application pointer then moves with SYNC_PTR: mapping the status and
//! control pages fails, and alsa-lib falls back to SYNC_PTR for those). HW_REFINE /
//! HW_PARAMS, SW_PARAMS, PREPARE, START, DROP, DRAIN, PAUSE, RESET, REWIND, FORWARD,
//! STATUS(_EXT), DELAY, HWSYNC, SYNC_PTR, INFO, CHANNEL_INFO, TTSTAMP. Playback only.
use super::params::{self, HwCaps, HwParams};
use crate::sync::{Mutex, SpinLock, WaitError, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::uaccess::copy_from_user;
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub const EBADFD: i64 = 77;

pub const STATE_OPEN: i32 = 0;
pub const STATE_SETUP: i32 = 1;
pub const STATE_PREPARED: i32 = 2;
pub const STATE_RUNNING: i32 = 3;
pub const STATE_XRUN: i32 = 4;
pub const STATE_DRAINING: i32 = 5;
pub const STATE_PAUSED: i32 = 6;

/// The configuration hw_params settled on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Config {
    pub access: u32,
    pub format: u32,
    pub channels: u32,
    pub rate: u32,
    pub sample_bits: u32,
    pub period_frames: usize,
    pub periods: usize,
    pub frame_bytes: usize,
}

impl Config {
    pub fn buffer_frames(&self) -> usize { self.period_frames * self.periods }
    pub fn period_bytes(&self) -> usize { self.period_frames * self.frame_bytes }
    pub fn buffer_bytes(&self) -> usize { self.buffer_frames() * self.frame_bytes }
}

/// What a sound driver does for one stream.
pub trait PcmOps: Send + Sync {
    fn caps(&self) -> HwCaps;
    /// Program the stream for `cfg`, playing the buffer at bus address `buf` (process
    /// context: may talk to the codec).
    fn prepare(&self, cfg: &Config, buf: u64) -> Result<()>;
    /// Start or stop the DMA engine (any context, with the runtime lock held).
    fn trigger(&self, start: bool);
    /// The DMA position: bytes into the buffer.
    fn pointer(&self) -> usize;
    /// The program has written `bytes` since prepare (any context, runtime lock held), and
    /// if `last` no more will come: for devices that are handed the data instead of reading
    /// the ring by themselves.
    fn written(&self, _bytes: u64, _last: bool) {}
    /// `pointer` counts finished periods: it can't be wrong, and may jump.
    fn exact(&self) -> bool { false }
}

struct Runtime {
    state: i32,
    cfg: Config,
    hw_ptr: u64,
    appl_ptr: u64,
    /// The DMA position (frames into the buffer) at the last update.
    hw_pos: usize,
    avail_min: u64,
    start_threshold: u64,
    stop_threshold: u64,
    boundary: u64,
    avail_max: u64,
    trigger_ns: u64,
    /// When `hw_ptr` was last brought up to date (to reject impossible jumps).
    update_ns: u64,
    /// Frames played in total (OSS's GETOPTR), and underruns.
    played: u64,
    xruns: u64,
}

impl Runtime {
    fn buffer(&self) -> u64 { self.cfg.buffer_frames() as u64 }
    /// Free space for the application.
    fn avail(&self) -> u64 { (self.hw_ptr + self.buffer()).saturating_sub(self.appl_ptr) }
    fn delay(&self) -> i64 { self.appl_ptr as i64 - self.hw_ptr as i64 }
}

pub struct Substream {
    pub card: usize,
    pub device: u32,
    /// Shown in snd_pcm_info (and /proc/asound/pcm).
    pub id: String,
    pub ops: Arc<dyn PcmOps>,
    buf: u64,
    buf_bus: u64,
    buf_size: usize,
    rt: SpinLock<Runtime>,
    pub wq: Arc<WaitQueue>,
    busy: AtomicBool,
    /// Serializes the operations that change the configuration or move data.
    op: Mutex<()>,
}

impl Substream {
    /// A stream whose ring buffer is the coherent DMA buffer `(virt, bus)` of `size` bytes.
    pub fn new(card: usize, device: u32, id: String, ops: Arc<dyn PcmOps>, buf: (u64, u64), size: usize) -> Substream {
        Substream {
            card, device, id, ops, buf: buf.0, buf_bus: buf.1, buf_size: size,
            rt: SpinLock::new(Runtime {
                state: STATE_OPEN, cfg: Config::default(), hw_ptr: 0, appl_ptr: 0, hw_pos: 0, avail_min: 1,
                start_threshold: 1, stop_threshold: 0, boundary: 0, avail_max: 0, trigger_ns: 0, update_ns: 0, played: 0, xruns: 0,
            }),
            wq: WaitQueue::new_arc(),
            busy: AtomicBool::new(false),
            op: Mutex::new(()),
        }
    }

    /// Claim the stream (one opener at a time: ALSA's hw device or OSS's /dev/dsp).
    pub fn acquire(&self) -> Result<()> {
        if self.busy.swap(true, Ordering::AcqRel) { return Err(EBUSY); }
        let mut rt = self.rt.lock();
        rt.state = STATE_OPEN;
        rt.xruns = 0;
        Ok(())
    }

    pub fn release(&self) {
        {
            let _g = self.op.lock();
            let mut rt = self.rt.lock();
            self.stop_locked(&mut rt, STATE_OPEN);
        }
        self.wq.wake_all();
        self.busy.store(false, Ordering::Release);
    }

    pub fn is_busy(&self) -> bool { self.busy.load(Ordering::Acquire) }
    pub fn state(&self) -> i32 { self.rt.lock().state }
    pub fn config(&self) -> Config { self.rt.lock().cfg }
    pub fn caps(&self) -> HwCaps {
        let mut c = self.ops.caps();
        c.buffer_bytes_max = c.buffer_bytes_max.min(self.buf_size as u32);
        c.period_bytes.1 = c.period_bytes.1.min(c.buffer_bytes_max / c.periods.0.max(1));
        c
    }

    fn stop_locked(&self, rt: &mut Runtime, new_state: i32) {
        if matches!(rt.state, STATE_RUNNING | STATE_DRAINING | STATE_PAUSED) { self.ops.trigger(false); }
        rt.state = new_state;
    }

    /// Start (or resume) the DMA engine. `hw_pos` is where it starts: 0 after prepare,
    /// where it stopped after a pause (the position register can be stale until then).
    /// The application pointer moved (or playback only drains now).
    fn written(&self, rt: &Runtime) {
        // Playing on without regard to the program (stop_threshold at the boundary).
        let free = rt.stop_threshold >= rt.boundary && rt.state != STATE_DRAINING;
        self.ops.written(if free { u64::MAX } else { rt.appl_ptr * rt.cfg.frame_bytes as u64 }, rt.state == STATE_DRAINING);
    }

    fn start_locked(&self, rt: &mut Runtime) {
        self.written(rt);
        self.ops.trigger(true);
        rt.state = STATE_RUNNING;
        rt.trigger_ns = crate::time::monotonic_ns();
        rt.update_ns = rt.trigger_ns;
    }

    /// Bring `hw_ptr` up to the DMA position; zero what was played; detect the end of
    /// a drain and underruns. Returns whether the state changed.
    fn update_locked(&self, rt: &mut Runtime) -> bool {
        if !matches!(rt.state, STATE_RUNNING | STATE_DRAINING) { return false; }
        let fb = rt.cfg.frame_bytes;
        let bs = rt.cfg.buffer_frames();
        if fb == 0 || bs == 0 { return false; }
        let pos = (self.ops.pointer() / fb) % bs;
        let delta = (pos + bs - rt.hw_pos) % bs;
        let now = crate::time::monotonic_ns();
        // More than the time since the last update allows (twice the rate, plus a period
        // of slack): a bogus position, not playback. Skip it.
        let possible = (now - rt.update_ns) as u128 * rt.cfg.rate as u128 * 2 / 1_000_000_000 + rt.cfg.period_frames as u128;
        if delta as u128 > possible && !self.ops.exact() {
            crate::serial_println!("[sound] pcmC{}D{}: DMA position jumped {} frames in {} us, ignored", self.card, self.device, delta, (now - rt.update_ns) / 1000);
            rt.hw_pos = pos;
            rt.update_ns = now;
            return false;
        }
        rt.update_ns = now;
        if delta > 0 {
            // Zero [hw_pos, pos), wrapping.
            let (a, n1) = (rt.hw_pos, delta.min(bs - rt.hw_pos));
            unsafe {
                core::ptr::write_bytes((self.buf + (a * fb) as u64) as *mut u8, 0, n1 * fb);
                if delta > n1 { core::ptr::write_bytes(self.buf as *mut u8, 0, (delta - n1) * fb); }
            }
            rt.hw_pos = pos;
            rt.hw_ptr += delta as u64;
            rt.played += delta as u64;
        }
        let before = rt.state;
        if rt.state == STATE_DRAINING && rt.hw_ptr >= rt.appl_ptr {
            self.stop_locked(rt, STATE_SETUP);
        } else if rt.state == STATE_RUNNING && rt.stop_threshold < rt.boundary && rt.avail() >= rt.stop_threshold {
            self.stop_locked(rt, STATE_XRUN);
            rt.xruns += 1;
        }
        rt.avail_max = rt.avail_max.max(rt.avail().min(rt.buffer()));
        rt.state != before
    }

    /// The device finished a period (interrupt context).
    pub fn period_elapsed(&self) {
        {
            let mut rt = self.rt.lock();
            self.update_locked(&mut rt);
        }
        self.wq.wake_all();
    }

    // ---------------- configuration ----------------

    /// HW_PARAMS: settle on one configuration.
    pub fn hw_params(&self, p: &mut HwParams) -> Result<Config> {
        let _g = self.op.lock();
        {
            let rt = self.rt.lock();
            if !matches!(rt.state, STATE_OPEN | STATE_SETUP | STATE_PREPARED) { return Err(EBADFD); }
        }
        let caps = self.caps();
        params::choose(p, &caps)?;
        let sample_bits = p.iv(params::SAMPLE_BITS).value();
        let channels = p.iv(params::CHANNELS).value();
        let cfg = Config {
            access: p.mask(params::ACCESS).single().ok_or(EINVAL)?,
            format: p.mask(params::FORMAT).single().ok_or(EINVAL)?,
            channels,
            rate: p.iv(params::RATE).value(),
            sample_bits,
            period_frames: p.iv(params::PERIOD_SIZE).value() as usize,
            periods: p.iv(params::PERIODS).value() as usize,
            frame_bytes: (sample_bits * channels / 8) as usize,
        };
        if cfg.period_frames == 0 || cfg.periods < 2 || cfg.buffer_bytes() > self.buf_size || cfg.frame_bytes == 0
            || cfg.period_bytes() % caps.byte_step as usize != 0 {
            crate::serial_println!("[sound] hw_params: unusable result {:?}", cfg);
            return Err(EINVAL);
        }
        let mut rt = self.rt.lock();
        rt.cfg = cfg;
        rt.state = STATE_SETUP;
        rt.hw_ptr = 0;
        rt.appl_ptr = 0;
        rt.avail_min = cfg.period_frames as u64;
        rt.start_threshold = 1;
        rt.stop_threshold = cfg.buffer_frames() as u64;
        let bs = cfg.buffer_frames() as u64;
        rt.boundary = boundary(bs, i64::MAX as u64);
        Ok(cfg)
    }

    pub fn hw_free(&self) -> Result<()> {
        let _g = self.op.lock();
        let mut rt = self.rt.lock();
        if matches!(rt.state, STATE_RUNNING | STATE_DRAINING | STATE_PAUSED) { return Err(EBADFD); }
        rt.state = STATE_OPEN;
        Ok(())
    }

    /// How the calling program sees the pointers.
    fn wrap(&self) -> Wrap {
        let bs = self.rt.lock().buffer();
        Wrap(if crate::compat::current_is_linux32() && bs != 0 { boundary(bs, i32::MAX as u64) } else { 0 })
    }

    /// SW_PARAMS: (avail_min, start_threshold, stop_threshold); returns the boundary.
    pub fn sw_params(&self, avail_min: u64, start: u64, stop: u64) -> Result<u64> {
        let mut rt = self.rt.lock();
        if rt.state == STATE_OPEN { return Err(EBADFD); }
        rt.avail_min = avail_min.max(1);
        rt.start_threshold = start;
        rt.stop_threshold = stop;
        Ok(rt.boundary)
    }

    pub fn prepare(&self) -> Result<()> {
        let _g = self.op.lock();
        let cfg = {
            let mut rt = self.rt.lock();
            match rt.state {
                STATE_OPEN => return Err(EBADFD),
                STATE_RUNNING | STATE_DRAINING => return Err(EBUSY),
                STATE_PAUSED => self.stop_locked(&mut rt, STATE_SETUP),
                _ => {}
            }
            rt.cfg
        };
        unsafe { core::ptr::write_bytes(self.buf as *mut u8, 0, cfg.buffer_bytes()) };
        self.ops.prepare(&cfg, self.buf_bus)?;
        let mut rt = self.rt.lock();
        rt.hw_ptr = 0;
        rt.appl_ptr = 0;
        rt.hw_pos = 0;
        rt.avail_max = 0;
        rt.state = STATE_PREPARED;
        Ok(())
    }

    pub fn start(&self) -> Result<()> {
        let mut rt = self.rt.lock();
        if rt.state != STATE_PREPARED { return Err(EBADFD); }
        if rt.appl_ptr == 0 { return Err(EPIPE); } // nothing to play: Linux's playback rule
        self.start_locked(&mut rt);
        Ok(())
    }

    /// DROP: stop now, back to SETUP.
    pub fn drop_stream(&self) -> Result<()> {
        {
            let mut rt = self.rt.lock();
            if rt.state == STATE_OPEN { return Err(EBADFD); }
            self.stop_locked(&mut rt, STATE_SETUP);
        }
        self.wq.wake_all();
        Ok(())
    }

    /// DRAIN: play what was written, then stop.
    pub fn drain(&self, nonblock: bool) -> Result<()> {
        {
            let mut rt = self.rt.lock();
            match rt.state {
                STATE_OPEN => return Err(EBADFD),
                STATE_SETUP => return Ok(()),
                STATE_XRUN => { rt.state = STATE_SETUP; return Ok(()); }
                STATE_PREPARED => {
                    if rt.appl_ptr == 0 { rt.state = STATE_SETUP; return Ok(()); }
                    self.start_locked(&mut rt);
                    rt.state = STATE_DRAINING;
                }
                STATE_PAUSED => { self.start_locked(&mut rt); rt.state = STATE_DRAINING; }
                STATE_RUNNING => rt.state = STATE_DRAINING,
                _ => {}
            }
            self.written(&rt);
            self.update_locked(&mut rt);
            if rt.state != STATE_DRAINING { return Ok(()); }
        }
        if nonblock { return Err(EAGAIN); }
        self.wait_while(|rt| rt.state == STATE_DRAINING, true)
    }

    /// Sleep while `busy(runtime)` holds. Fails with EIO if the hardware stops moving.
    fn wait_while(&self, mut busy: impl FnMut(&Runtime) -> bool, interruptible: bool) -> Result<()> {
        loop {
            let hw0 = self.rt.lock().hw_ptr;
            let cond = || { let mut rt = self.rt.lock(); self.update_locked(&mut rt); !busy(&rt) };
            let r = if interruptible { self.wq.wait_event_interruptible_timeout(cond, 2_000_000_000) }
                else if self.wq.wait_event_timeout(cond, 2_000_000_000) { Ok(()) } else { Err(WaitError::TimedOut) };
            match r {
                Ok(()) => return Ok(()),
                Err(WaitError::Interrupted) => return Err(ERESTARTSYS),
                Err(WaitError::TimedOut) => {
                    let mut rt = self.rt.lock();
                    if busy(&rt) && rt.state != STATE_PAUSED && rt.hw_ptr == hw0 {
                        crate::serial_println!("[sound] pcmC{}D{}: DMA position stuck (state {}), stopping", self.card, self.device, rt.state);
                        self.stop_locked(&mut rt, STATE_XRUN);
                        return Err(EIO);
                    }
                }
            }
        }
    }

    pub fn pause(&self, on: bool) -> Result<()> {
        let mut rt = self.rt.lock();
        match (on, rt.state) {
            (true, STATE_RUNNING) => { self.update_locked(&mut rt); if rt.state == STATE_RUNNING { self.ops.trigger(false); rt.state = STATE_PAUSED; } Ok(()) }
            (false, STATE_PAUSED) => { self.start_locked(&mut rt); Ok(()) }
            _ => Err(EBADFD),
        }
    }

    pub fn reset(&self) -> Result<()> {
        let mut rt = self.rt.lock();
        match rt.state {
            STATE_RUNNING | STATE_PREPARED | STATE_PAUSED => { self.update_locked(&mut rt); rt.appl_ptr = rt.hw_ptr; self.written(&rt); Ok(()) }
            _ => Err(EBADFD),
        }
    }

    pub fn rewind(&self, frames: u64) -> Result<u64> {
        let mut rt = self.rt.lock();
        if !matches!(rt.state, STATE_RUNNING | STATE_PREPARED | STATE_PAUSED) { return Err(EBADFD); }
        self.update_locked(&mut rt);
        let n = frames.min(rt.appl_ptr.saturating_sub(rt.hw_ptr));
        rt.appl_ptr -= n;
        self.written(&rt);
        Ok(n)
    }

    pub fn forward(&self, frames: u64) -> Result<u64> {
        let mut rt = self.rt.lock();
        if !matches!(rt.state, STATE_RUNNING | STATE_PREPARED | STATE_PAUSED) { return Err(EBADFD); }
        self.update_locked(&mut rt);
        let n = frames.min(rt.avail());
        rt.appl_ptr += n;
        self.written(&rt);
        Ok(n)
    }

    /// HWSYNC / DELAY: frames queued (EPIPE after an underrun).
    pub fn delay(&self) -> Result<i64> {
        let mut rt = self.rt.lock();
        self.update_locked(&mut rt);
        match rt.state {
            STATE_XRUN => Err(EPIPE),
            STATE_OPEN | STATE_SETUP => Err(EBADFD),
            STATE_PREPARED => Ok(rt.delay()),
            _ => Ok(rt.delay().max(0)),
        }
    }

    /// (state, hw_ptr, appl_ptr, avail, delay, avail_max, trigger_ns, played, xruns), up to date.
    pub fn status(&self, reset_avail_max: bool) -> Status {
        let mut rt = self.rt.lock();
        self.update_locked(&mut rt);
        let s = Status {
            state: rt.state, hw_ptr: rt.hw_ptr, appl_ptr: rt.appl_ptr, avail: rt.avail(),
            delay: if matches!(rt.state, STATE_RUNNING | STATE_DRAINING | STATE_PREPARED | STATE_PAUSED) { rt.delay().max(0) } else { 0 },
            avail_max: rt.avail_max, trigger_ns: rt.trigger_ns, played: rt.played, xruns: rt.xruns,
            avail_min: rt.avail_min, boundary: rt.boundary,
        };
        if reset_avail_max { rt.avail_max = 0; }
        s
    }

    /// SYNC_PTR: take the application pointer (and avail_min) unless the caller only
    /// reads them.
    fn sync_ptr(&self, appl: Option<u64>, avail_min: Option<u64>) -> Status {
        {
            let mut rt = self.rt.lock();
            if let Some(a) = appl {
                // Only forward within the buffer (alsa-lib's mmap commits).
                if matches!(rt.state, STATE_PREPARED | STATE_RUNNING | STATE_PAUSED | STATE_DRAINING)
                    && a >= rt.hw_ptr.min(rt.appl_ptr) && a <= rt.hw_ptr + rt.buffer() {
                    rt.appl_ptr = a;
                    self.written(&rt);
                }
            }
            if let Some(m) = avail_min { rt.avail_min = m.max(1); }
        }
        self.status(false)
    }

    // ---------------- data ----------------

    /// Write up to `frames` frames, `fill(dst, frames_done)` copying the next ones into
    /// the ring (`dst` holds whole frames). Blocks for room unless `nonblock`. Starts the
    /// stream at the start threshold.
    pub fn write(&self, nonblock: bool, frames: usize, mut fill: impl FnMut(&mut [u8], usize) -> Result<()>) -> Result<usize> {
        let _g = self.op.lock();
        let mut done = 0usize;
        while done < frames {
            let chunk = {
                let mut rt = self.rt.lock();
                self.update_locked(&mut rt);
                match rt.state {
                    STATE_PREPARED | STATE_RUNNING | STATE_PAUSED => {}
                    STATE_XRUN => return if done > 0 { Ok(done) } else { Err(EPIPE) },
                    _ => return if done > 0 { Ok(done) } else { Err(EBADFD) },
                }
                let avail = rt.avail() as usize;
                if rt.state == STATE_PREPARED && avail == 0 { self.start_locked(&mut rt); } // full, below the threshold
                if avail == 0 || rt.state == STATE_PAUSED {
                    None
                } else {
                    let bs = rt.cfg.buffer_frames();
                    let off = (rt.appl_ptr % bs as u64) as usize;
                    Some((off, avail.min(frames - done).min(bs - off), rt.cfg.frame_bytes))
                }
            };
            let Some((off, n, fb)) = chunk else {
                if nonblock { return if done > 0 { Ok(done) } else { Err(EAGAIN) }; }
                match self.wait_while(|rt| matches!(rt.state, STATE_RUNNING | STATE_PREPARED | STATE_PAUSED) && rt.avail() == 0 || rt.state == STATE_PAUSED, true) {
                    Ok(()) => continue,
                    Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
                }
            };
            let dst = unsafe { core::slice::from_raw_parts_mut((self.buf + (off * fb) as u64) as *mut u8, n * fb) };
            if let Err(e) = fill(dst, done) { return if done > 0 { Ok(done) } else { Err(e) }; }
            let mut rt = self.rt.lock();
            rt.appl_ptr += n as u64;
            self.written(&rt);
            done += n;
            if rt.state == STATE_PREPARED && rt.appl_ptr - rt.hw_ptr >= rt.start_threshold { self.start_locked(&mut rt); }
        }
        Ok(done)
    }

    fn poll_state(&self) -> PollState {
        let mut rt = self.rt.lock();
        self.update_locked(&mut rt);
        let writable = match rt.state {
            STATE_RUNNING | STATE_PREPARED => rt.avail() >= rt.avail_min,
            STATE_DRAINING | STATE_PAUSED => false,
            _ => true, // XRUN, SETUP: the next write reports it
        };
        (false, writable, false)
    }

    pub fn mmap(&self, vma: &mut crate::mm::Vma) -> Result<()> {
        if vma.pgoff != 0 { return Err(ENXIO); } // status/control pages: use SYNC_PTR
        if vma.len() > (self.buf_size as u64).div_ceil(4096) * 4096 { return Err(EINVAL); }
        crate::dma::dma_mmap_coherent(vma, self.buf, self.buf_size, 0)
    }
}

/// ALSA's boundary for a buffer of `bs` frames: its largest multiple by a power of two
/// that leaves room for a buffer below `max`.
fn boundary(bs: u64, max: u64) -> u64 {
    let mut b = bs;
    while b * 2 <= max - bs { b *= 2; }
    b
}

/// The pointers as a program sees them: modulo a boundary that fits its `long`, or (0)
/// as they are.
#[derive(Clone, Copy)]
struct Wrap(u64);

impl Wrap {
    fn shown(self, ptr: u64) -> u64 { if self.0 == 0 { ptr } else { ptr % self.0 } }

    /// The pointer a program means by `ptr`: the one nearest to `near`.
    fn meant(self, ptr: u64, near: u64) -> u64 {
        if self.0 == 0 || ptr >= self.0 { return ptr; }
        let v = near - near % self.0 + ptr;
        if v > near + self.0 / 2 && v >= self.0 { v - self.0 } else if v + self.0 / 2 < near { v + self.0 } else { v }
    }
}

#[test_case]
fn pointers_wrap_for_32_bit_programs() {
    let b = boundary(4096, i32::MAX as u64);
    assert_eq!(b, 1 << 30);
    assert_eq!(boundary(3 * 1024, i32::MAX as u64), 3 << 29);
    let w = Wrap(b);
    for near in [0, 100, b - 1, b, b + 5000, 7 * b - 3, 7 * b + 3] {
        for ptr in [near, near + 4096, near.saturating_sub(4096)] { assert_eq!(w.meant(w.shown(ptr), near), ptr); }
    }
    assert_eq!(Wrap(0).meant(5 * b, 0), 5 * b);
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Status {
    pub state: i32,
    pub hw_ptr: u64,
    pub appl_ptr: u64,
    pub avail: u64,
    pub delay: i64,
    pub avail_max: u64,
    pub trigger_ns: u64,
    pub played: u64,
    pub xruns: u64,
    pub avail_min: u64,
    pub boundary: u64,
}

// ---------------- the ALSA interface ----------------

const PCM_VERSION: u32 = 0x0002_000F; // 2.0.15

const IOCTL_PVERSION: u64 = 0x80044100;
const IOCTL_INFO: u64 = 0x81204101;
const IOCTL_TSTAMP: u64 = 0x40044102;
const IOCTL_TTSTAMP: u64 = 0x40044103;
const IOCTL_USER_PVERSION: u64 = 0x40044104;
const IOCTL_HW_REFINE: u64 = 0xc2604110;
const IOCTL_HW_PARAMS: u64 = 0xc2604111;
const IOCTL_HW_FREE: u64 = 0x4112;
const IOCTL_SW_PARAMS: u64 = 0xc0884113;
const IOCTL_STATUS: u64 = 0x80984120;
const IOCTL_STATUS_EXT: u64 = 0xc0984124;
const IOCTL_DELAY: u64 = 0x80084121;
const IOCTL_HWSYNC: u64 = 0x4122;
const IOCTL_SYNC_PTR: u64 = 0xc0884123;
const IOCTL_CHANNEL_INFO: u64 = 0x80184132;
const IOCTL_PREPARE: u64 = 0x4140;
const IOCTL_RESET: u64 = 0x4141;
const IOCTL_START: u64 = 0x4142;
const IOCTL_DROP: u64 = 0x4143;
const IOCTL_DRAIN: u64 = 0x4144;
const IOCTL_PAUSE: u64 = 0x40044145;
const IOCTL_REWIND: u64 = 0x40084146;
const IOCTL_RESUME: u64 = 0x4147;
const IOCTL_XRUN: u64 = 0x4148;
const IOCTL_FORWARD: u64 = 0x40084149;
const IOCTL_WRITEI_FRAMES: u64 = 0x40184150;
const IOCTL_READI_FRAMES: u64 = 0x80184151;
const IOCTL_LINK: u64 = 0x40044160;
const IOCTL_UNLINK: u64 = 0x4161;

/// struct snd_pcm_info (288 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PcmInfo {
    pub device: u32,
    pub subdevice: u32,
    pub stream: i32,
    pub card: i32,
    pub id: [u8; 64],
    pub name: [u8; 80],
    pub subname: [u8; 32],
    pub dev_class: i32,
    pub dev_subclass: i32,
    pub subdevices_count: u32,
    pub subdevices_avail: u32,
    pub sync: [u8; 16],
    pub reserved: [u8; 64],
}
const _: () = assert!(core::mem::size_of::<PcmInfo>() == 288);

pub fn cstr<const N: usize>(s: &str) -> [u8; N] {
    let mut a = [0u8; N];
    let n = s.len().min(N - 1);
    a[..n].copy_from_slice(&s.as_bytes()[..n]);
    a
}

impl Substream {
    pub fn info(&self) -> PcmInfo {
        PcmInfo {
            device: self.device, subdevice: 0, stream: 0, card: self.card as i32,
            id: cstr(&self.id), name: cstr(&self.id), subname: cstr("subdevice #0"),
            dev_class: 0, dev_subclass: 0, subdevices_count: 1, subdevices_avail: (!self.is_busy()) as u32,
            sync: [0; 16], reserved: [0; 64],
        }
    }
}

/// struct snd_pcm_sw_params (136 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct SwParams {
    tstamp_mode: i32,
    period_step: u32,
    sleep_min: u32,
    _pad: u32,
    avail_min: u64,
    xfer_align: u64,
    start_threshold: u64,
    stop_threshold: u64,
    silence_threshold: u64,
    silence_size: u64,
    boundary: u64,
    proto: u32,
    tstamp_type: u32,
    reserved: [u8; 56],
}
const _: () = assert!(core::mem::size_of::<SwParams>() == 136);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timespec { sec: i64, nsec: i64 }
fn ts(ns: u64) -> Timespec { Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 } }

/// struct snd_pcm_status (152 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct PcmStatus {
    state: i32,
    _pad: i32,
    trigger_tstamp: Timespec,
    tstamp: Timespec,
    appl_ptr: u64,
    hw_ptr: u64,
    delay: i64,
    avail: u64,
    avail_max: u64,
    overrange: u64,
    suspended_state: i32,
    audio_tstamp_data: u32,
    audio_tstamp: Timespec,
    driver_tstamp: Timespec,
    audio_tstamp_accuracy: u32,
    reserved: [u8; 20],
}
const _: () = assert!(core::mem::size_of::<PcmStatus>() == 152);

/// struct snd_pcm_sync_ptr (136 bytes): flags, the status union (64), the control union (64).
#[repr(C)]
#[derive(Clone, Copy)]
struct SyncPtr {
    flags: u32,
    _pad: u32,
    state: i32,
    _pad1: i32,
    hw_ptr: u64,
    tstamp: Timespec,
    suspended_state: i32,
    _pad2: i32,
    audio_tstamp: Timespec,
    _s_rest: [u8; 8],
    appl_ptr: u64,
    avail_min: u64,
    _c_rest: [u8; 48],
}
const _: () = assert!(core::mem::size_of::<SyncPtr>() == 136);
const _: () = assert!(core::mem::offset_of!(SyncPtr, appl_ptr) == 72);

const SYNC_PTR_HWSYNC: u32 = 1;
const SYNC_PTR_APPL: u32 = 2;
const SYNC_PTR_AVAIL_MIN: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct Xferi { result: i64, buf: u64, frames: u64 }

#[repr(C)]
#[derive(Clone, Copy)]
struct ChannelInfo { channel: u32, _pad: u32, offset: i64, first: u32, step: u32 }

/// An open /dev/snd/pcmCxDyp.
pub struct PcmFile { pub s: Arc<Substream> }

pub fn open(s: Arc<Substream>) -> Result<Arc<dyn FileOps>> {
    s.acquire()?;
    Ok(Arc::new(PcmFile { s }))
}

impl PcmFile {
    fn writei_user(&self, nonblock: bool, ubuf: u64, frames: usize) -> Result<usize> {
        let fb = self.s.config().frame_bytes;
        if fb == 0 { return Err(EBADFD); }
        self.s.write(nonblock, frames, |dst, done| copy_from_user(dst, ubuf + (done * fb) as u64))
    }
}

impl FileOps for PcmFile {
    fn write(&self, f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let fb = self.s.config().frame_bytes;
        if fb == 0 { return Err(EBADFD); }
        let frames = buf.len() / fb;
        let n = self.s.write(f.nonblock(), frames, |dst, done| {
            dst.copy_from_slice(&buf[done * fb..done * fb + dst.len()]);
            Ok(())
        })?;
        Ok(n * fb)
    }

    fn ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> {
        self.do_ioctl(f, cmd, arg)
    }
    fn poll(&self, _f: &File) -> PollState { self.s.poll_state() }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.s.wq.clone())] }
    fn mmap(&self, _f: &File, vma: &mut crate::mm::Vma) -> Result<()> { self.s.mmap(vma) }
    fn release(&self, _f: &File) { self.s.release(); }
    fn seekable(&self) -> bool { false }
}

impl PcmFile {
    /// The ALSA PCM ioctls (include/uapi/sound/asound.h).
    fn do_ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let s = &self.s;
        match cmd {
            IOCTL_PVERSION => { write_user(arg, PCM_VERSION)?; Ok(0) }
            IOCTL_INFO => { write_user(arg, s.info())?; Ok(0) }
            IOCTL_TSTAMP | IOCTL_TTSTAMP | IOCTL_USER_PVERSION => Ok(0),
            IOCTL_HW_REFINE => {
                let mut p: HwParams = read_user(arg)?;
                params::refine(&mut p, &s.caps())?;
                write_user(arg, p)?;
                Ok(0)
            }
            IOCTL_HW_PARAMS => {
                let mut p: HwParams = read_user(arg)?;
                s.hw_params(&mut p)?;
                write_user(arg, p)?;
                Ok(0)
            }
            IOCTL_HW_FREE => { s.hw_free()?; Ok(0) }
            IOCTL_SW_PARAMS => {
                let mut p: SwParams = read_user(arg)?;
                let w = s.wrap();
                // A threshold at the program's boundary means "never".
                let stop = if w.0 != 0 && p.stop_threshold >= w.0 { u64::MAX } else { p.stop_threshold };
                p.boundary = s.sw_params(p.avail_min, p.start_threshold, stop)?;
                if w.0 != 0 { p.boundary = w.0; }
                write_user(arg, p)?;
                Ok(0)
            }
            IOCTL_STATUS | IOCTL_STATUS_EXT => {
                let st = s.status(true);
                let w = s.wrap();
                let now = crate::time::monotonic_ns();
                let mut out = PcmStatus {
                    state: st.state, _pad: 0, trigger_tstamp: ts(st.trigger_ns), tstamp: ts(now),
                    appl_ptr: w.shown(st.appl_ptr), hw_ptr: w.shown(st.hw_ptr), delay: st.delay, avail: st.avail, avail_max: st.avail_max,
                    overrange: 0, suspended_state: 0, audio_tstamp_data: 0, audio_tstamp: Timespec::default(),
                    driver_tstamp: ts(now), audio_tstamp_accuracy: 0, reserved: [0; 20],
                };
                if cmd == IOCTL_STATUS_EXT { out.audio_tstamp_data = 0; }
                write_user(arg, out)?;
                Ok(0)
            }
            IOCTL_DELAY => { let d = s.delay()?; write_user(arg, d)?; Ok(0) }
            IOCTL_HWSYNC => { s.delay()?; Ok(0) }
            IOCTL_SYNC_PTR => {
                let mut p: SyncPtr = read_user(arg)?;
                if p.flags & SYNC_PTR_HWSYNC != 0 { let _ = s.delay(); }
                let appl = (p.flags & SYNC_PTR_APPL == 0).then_some(p.appl_ptr);
                let w = s.wrap();
                let appl = appl.map(|a| w.meant(a, s.status(false).appl_ptr));
                let am = (p.flags & SYNC_PTR_AVAIL_MIN == 0).then_some(p.avail_min);
                let st = s.sync_ptr(appl, am);
                p.state = st.state;
                p.hw_ptr = w.shown(st.hw_ptr);
                p.tstamp = ts(crate::time::monotonic_ns());
                p.suspended_state = 0;
                p.appl_ptr = w.shown(st.appl_ptr);
                p.avail_min = st.avail_min;
                write_user(arg, p)?;
                Ok(0)
            }
            IOCTL_CHANNEL_INFO => {
                let mut ci: ChannelInfo = read_user(arg)?;
                let cfg = s.config();
                if s.state() == STATE_OPEN { return Err(EBADFD); }
                if ci.channel >= cfg.channels { return Err(EINVAL); }
                ci.offset = 0;
                ci.first = ci.channel * cfg.sample_bits;
                ci.step = cfg.frame_bytes as u32 * 8;
                write_user(arg, ci)?;
                Ok(0)
            }
            IOCTL_PREPARE => { s.prepare()?; Ok(0) }
            IOCTL_RESET => { s.reset()?; Ok(0) }
            IOCTL_START => { s.start()?; Ok(0) }
            IOCTL_DROP => { s.drop_stream()?; Ok(0) }
            IOCTL_DRAIN => { s.drain(f.nonblock())?; Ok(0) }
            IOCTL_PAUSE => { s.pause(arg != 0)?; Ok(0) }
            IOCTL_RESUME => Err(ENOSYS),
            IOCTL_XRUN => {
                let mut rt = s.rt.lock();
                if !matches!(rt.state, STATE_RUNNING | STATE_PREPARED | STATE_PAUSED | STATE_DRAINING) { return Err(EBADFD); }
                s.stop_locked(&mut rt, STATE_XRUN);
                Ok(0)
            }
            IOCTL_REWIND => { let n: u64 = read_user(arg)?; s.rewind(n) }
            IOCTL_FORWARD => { let n: u64 = read_user(arg)?; s.forward(n) }
            IOCTL_WRITEI_FRAMES => {
                let mut x: Xferi = read_user(arg)?;
                let r = self.writei_user(f.nonblock(), x.buf, x.frames as usize);
                x.result = match r { Ok(n) => n as i64, Err(e) => -e };
                write_user(arg, x)?;
                r.map(|_| 0)
            }
            IOCTL_READI_FRAMES => Err(EBADFD),
            IOCTL_LINK | IOCTL_UNLINK => Err(EOPNOTSUPP),
            _ => Err(ENOTTY),
        }
    }

}
