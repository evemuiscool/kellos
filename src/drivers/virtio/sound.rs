//! virtio-sound (virtio 1.2 section 5.14): playback, as an ALSA card like the others
//! (drivers/sound).
//!
//! The ring buffer programs write to stays ours. A period goes to the device once the
//! program has filled it: copied to the place the device reads it from, with the volume
//! applied (the device has none). Devices may read a period long before they play it, so
//! handing over the ring itself would lose what is written later.
//!
//! Only the first output stream is used; no recording, like the rest of the sound code.
use super::pci::{self, Transport};
use super::queue::{Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::drivers::sound::params::{self, HwCaps, Mask};
use crate::drivers::sound::pcm::{Config, PcmOps, Substream};
use crate::drivers::sound::Mixer;
use crate::sync::{SpinLock, SpinLockNoIrq};
use crate::syscall::errno::*;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

const R_PCM_INFO: u32 = 0x100;
const R_PCM_SET_PARAMS: u32 = 0x101;
const R_PCM_PREPARE: u32 = 0x102;
const R_PCM_RELEASE: u32 = 0x103;
const R_PCM_START: u32 = 0x104;
const R_PCM_STOP: u32 = 0x105;
const S_OK: u32 = 0x8000;
const FMT_S16: u32 = 5;
const FMT_S32: u32 = 17;
/// The rates by their number in the protocol.
const RATES: [u32; 14] = [5512, 8000, 11025, 16000, 22050, 32000, 44100, 48000, 64000, 88200, 96000, 176400, 192000, 384000];

const MAX_BUFFER: usize = 128 * 1024;
const MAX_PERIODS: usize = 32;
/// Control requests: 16 places of a request (64 bytes) and its answer (64), then the big
/// answer to R_PCM_INFO.
const SLOTS: usize = 16;
const INFO_AT: usize = 2048;
/// Volume steps of 1 dB; 0 is silence.
const STEPS: u32 = 60;

struct State {
    ctl: Queue,
    /// Which control places are busy, and which one each chain (by head) is.
    busy: [bool; SLOTS],
    ctl_slot: Vec<u8>,
    tx: Queue,
    /// Periods on the device.
    on_device: usize,
    prepared: bool,
    running: bool,
    cfg: Config,
    /// Periods given to the device and played since prepare.
    fed: u64,
    done: u64,
    /// Bytes the program has written since prepare, and whether those are the last.
    appl: u64,
    draining: bool,
    vol: ([u32; 2], [bool; 2]),
}

pub struct Snd {
    t: Transport,
    stream: u32,
    caps: HwCaps,
    ctl_mem: (u64, BusAddr),
    /// The ring programs write to, and what the device plays from, as large; after that a
    /// header (4 bytes) and status (8, at 8) of 16 bytes per period.
    ring: (u64, BusAddr),
    out: (u64, BusAddr),
    st: SpinLock<State>,
    pcm: spin::Once<Arc<Substream>>,
}

static CARDS: SpinLockNoIrq<Vec<Arc<Snd>>> = SpinLockNoIrq::new(Vec::new());
static TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio-sound", || {
    let cards: Vec<Arc<Snd>> = CARDS.lock().clone();
    for c in cards { c.service(); }
});

fn irq() -> u8 {
    pci::IRQS.fetch_add(1, Ordering::Relaxed);
    TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

pub fn probe_all() -> Vec<Arc<Snd>> {
    pci::find_all(super::SOUND).into_iter().filter_map(|d| match Snd::attach(d) {
        Ok(s) => Some(s),
        Err(e) => { pci::failed("sound", &d, e); None }
    }).collect()
}

fn sample_format(f: u32) -> Option<u32> {
    match f { params::FORMAT_S16_LE => Some(FMT_S16), params::FORMAT_S32_LE => Some(FMT_S32), _ => None }
}

impl Snd {
    fn attach(d: crate::pci::Device) -> Result<Arc<Snd>, &'static str> {
        let mut t = Transport::open(d, "virtio-sound", 0)?;
        t.enable_irq(irq);
        let streams = t.cfg32(4);
        let (ctl, tx) = (t.queue(0, 64)?, t.queue(2, 128)?);
        let mem = |n| dma::dma_alloc_coherent(&t.dma, n, false).map_err(|_| "no DMA memory");
        let (ctl_mem, ring, out) = (mem(4096)?, mem(MAX_BUFFER)?, mem(MAX_BUFFER + 16 * MAX_PERIODS)?);
        t.driver_ok();
        let periods = MAX_PERIODS.min(tx.size() as usize / 3) as u32;
        if periods < 3 { return Err("queue too short"); }
        let mut s = Snd {
            stream: 0, ctl_mem, ring, out, pcm: spin::Once::new(),
            caps: HwCaps {
                access: Mask::of(&[params::ACCESS_MMAP_INTERLEAVED, params::ACCESS_RW_INTERLEAVED]),
                formats: Mask::of(&[params::FORMAT_S16_LE]), channels: (2, 2), rates: Vec::new(),
                // Three periods at least: two with the device while the program writes one.
                period_bytes: (128, (MAX_BUFFER / 3) as u32), periods: (3, periods), buffer_bytes_max: MAX_BUFFER as u32, byte_step: 128,
                info: params::INFO_MMAP | params::INFO_MMAP_VALID | params::INFO_INTERLEAVED | params::INFO_BLOCK_TRANSFER | params::INFO_PAUSE,
            },
            st: SpinLock::new(State {
                busy: [false; SLOTS], ctl_slot: alloc::vec![0; ctl.size() as usize], ctl, tx, on_device: 0, prepared: false, running: false,
                cfg: Config::default(), fed: 0, done: 0, appl: 0, draining: false, vol: ([STEPS; 2], [true; 2]),
            }),
            t,
        };
        s.find_stream(streams)?;
        let s = Arc::new(s);
        CARDS.lock().push(s.clone());
        Ok(s)
    }

    /// The first output stream that plays what we can send.
    fn find_stream(&mut self, streams: u32) -> Result<(), &'static str> {
        let n = streams.min(((4096 - INFO_AT - 4) / 32) as u32);
        if n == 0 { return Err("no streams"); }
        let mut q = [0u8; 16];
        for (i, v) in [R_PCM_INFO, 0, n, 32].iter().enumerate() { q[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes()); }
        self.control(&q, 4 + 32 * n as usize).map_err(|_| "no list of streams")?;
        for i in 0..n {
            let p = (self.ctl_mem.0 + INFO_AT as u64 + 4 + 32 * i as u64) as *const u8;
            let b: [u8; 32] = unsafe { core::ptr::read_volatile(p as *const [u8; 32]) };
            let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
            let (formats, rates, output, min, max) = (u64_at(8), u64_at(16), b[24] == 0, b[25] as u32, b[26] as u32);
            if !output || formats & 1 << FMT_S16 == 0 || min > 2 || max == 0 { continue; }
            self.stream = i;
            let mut f = alloc::vec![params::FORMAT_S16_LE];
            if formats & 1 << FMT_S32 != 0 { f.push(params::FORMAT_S32_LE); }
            self.caps.formats = Mask::of(&f);
            self.caps.channels = (min.max(1), max.min(2));
            self.caps.rates = RATES.iter().enumerate().filter(|(i, _)| rates & 1 << i != 0).map(|(_, &r)| r).collect();
            if self.caps.rates.is_empty() { continue; }
            return Ok(());
        }
        Err("no output stream")
    }

    pub fn describe(&self) -> String { self.t.describe() }
    pub fn buffer(&self) -> ((u64, u64), usize) { ((self.ring.0, self.ring.1), MAX_BUFFER) }
    /// Tell `s` when periods are played.
    pub fn attach_pcm(&self, s: &Arc<Substream>) { self.pcm.call_once(|| s.clone()); }

    // ---------------- control requests ----------------

    fn answer_at(&self, slot: usize) -> u64 { self.ctl_mem.0 + slot as u64 * 128 + 64 }

    /// Queue a request with an answer of `answer` bytes. Returns its place.
    fn post(&self, st: &mut State, req: &[u8], answer: usize) -> Option<usize> {
        self.reap_control(st);
        // The last place is for the answer that isn't small.
        let big = answer > 64;
        let slot = if big { SLOTS - 1 } else { (0..SLOTS - 1).find(|&i| !st.busy[i])? };
        if st.busy[slot] { return None; }
        let at = slot as u64 * 128;
        unsafe {
            core::ptr::copy_nonoverlapping(req.as_ptr(), (self.ctl_mem.0 + at) as *mut u8, req.len());
            core::ptr::write_volatile((if big { self.ctl_mem.0 + INFO_AT as u64 } else { self.answer_at(slot) }) as *mut u32, 0);
        }
        let bus = self.ctl_mem.1;
        let to = if big { bus + INFO_AT as u64 } else { bus + at + 64 };
        let h = st.ctl.add(&[Buf::to_device(bus + at, req.len()), Buf::from_device(to, answer)])?;
        st.ctl_slot[h as usize] = slot as u8;
        st.busy[slot] = true;
        st.ctl.kick();
        Some(slot)
    }

    fn reap_control(&self, st: &mut State) {
        while let Some((h, _)) = st.ctl.pop() { let s = st.ctl_slot[h as usize] as usize; st.busy[s] = false; }
    }

    /// Do a request and wait for its answer.
    fn control(&self, req: &[u8], answer: usize) -> Result<(), i64> {
        let slot = { let mut st = self.st.lock(); self.post(&mut st, req, answer).ok_or(EIO)? };
        if !wait_for(1000, || { let mut st = self.st.lock(); self.reap_control(&mut st); !st.busy[slot] }) { return Err(EIO); }
        let at = if answer > 64 { self.ctl_mem.0 + INFO_AT as u64 } else { self.answer_at(slot) };
        if unsafe { core::ptr::read_volatile(at as *const u32) } == S_OK { Ok(()) } else { Err(EIO) }
    }

    fn request(&self, code: u32) -> [u8; 8] {
        let mut q = [0u8; 8];
        q[..4].copy_from_slice(&code.to_le_bytes());
        q[4..].copy_from_slice(&self.stream.to_le_bytes());
        q
    }

    // ---------------- data ----------------

    /// Give the device every period the program has filled. All but one of the buffer's at
    /// most: with all of them played at once the position would seem not to have moved.
    fn feed(&self, st: &mut State) {
        let pb = st.cfg.period_bytes();
        if !st.running || pb == 0 { return; }
        let n = st.cfg.periods as u64;
        let mut added = false;
        while st.on_device as u64 + 1 < n && (st.appl / pb as u64 > st.fed || st.draining && st.appl > st.fed * pb as u64) {
            let slot = (st.fed % n) as usize;
            let (off, hdr) = ((slot * pb) as u64, (MAX_BUFFER + 16 * slot) as u64);
            unsafe {
                let src = core::slice::from_raw_parts((self.ring.0 + off) as *const u8, pb);
                let dst = core::slice::from_raw_parts_mut((self.out.0 + off) as *mut u8, pb);
                copy_scaled(src, dst, &st.cfg, st.vol);
                core::ptr::write_volatile((self.out.0 + hdr) as *mut u32, self.stream);
            }
            let bufs = [Buf::to_device(self.out.1 + hdr, 4), Buf::to_device(self.out.1 + off, pb), Buf::from_device(self.out.1 + hdr + 8, 8)];
            if st.tx.add(&bufs).is_none() { break; }
            st.fed += 1;
            st.on_device += 1;
            added = true;
        }
        if added { st.tx.kick(); }
    }

    /// Collect the periods the device has played.
    fn reap(&self, st: &mut State) -> bool {
        let mut any = false;
        while st.tx.pop().is_some() {
            st.done += 1;
            st.on_device = st.on_device.saturating_sub(1);
            any = true;
        }
        any
    }

    fn service(&self) {
        let played = {
            let mut st = self.st.lock();
            self.reap_control(&mut st);
            let p = self.reap(&mut st);
            self.feed(&mut st);
            p
        };
        // (Takes the runtime lock, which comes before ours.)
        if played { if let Some(p) = self.pcm.get() { p.period_elapsed(); } }
    }
}

fn wait_for(ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let (end, spin) = (crate::time::tsc_deadline_ms(ms), crate::time::tsc_deadline_us(50));
    loop {
        if f() { return true; }
        if crate::time::tsc_passed(end) { return false; }
        if crate::time::tsc_passed(spin) && crate::process::can_sleep() { crate::timer::msleep(1); } else { crate::sync::cpu_relax(); }
    }
}

/// The factor (of 65536) for volume step `v`: 1 dB less for each step below the top.
fn gain(v: u32, on: bool) -> i64 {
    if !on || v == 0 { return 0; }
    (v..STEPS).fold(65536, |g, _| g * 58409 >> 16)
}

fn copy_scaled(src: &[u8], dst: &mut [u8], cfg: &Config, (vol, on): ([u32; 2], [bool; 2])) {
    let g = [gain(vol[0], on[0]), gain(vol[1], on[1])];
    if g == [65536; 2] { dst.copy_from_slice(src); return; }
    let ch = cfg.channels.max(1) as usize;
    if cfg.sample_bits == 32 {
        for (i, (s, d)) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)).enumerate() {
            let v = i32::from_le_bytes(s.try_into().unwrap()) as i64 * g[i % ch & 1] >> 16;
            d.copy_from_slice(&(v as i32).to_le_bytes());
        }
    } else {
        for (i, (s, d)) in src.chunks_exact(2).zip(dst.chunks_exact_mut(2)).enumerate() {
            let v = i16::from_le_bytes(s.try_into().unwrap()) as i64 * g[i % ch & 1] >> 16;
            d.copy_from_slice(&(v as i16).to_le_bytes());
        }
    }
}

impl PcmOps for Snd {
    fn caps(&self) -> HwCaps { self.caps.clone() }

    fn prepare(&self, cfg: &Config, _buf: u64) -> crate::vfs::Result<()> {
        let format = sample_format(cfg.format).ok_or(EINVAL)?;
        let rate = RATES.iter().position(|&r| r == cfg.rate).ok_or(EINVAL)?;
        let was = { let mut st = self.st.lock(); st.running = false; core::mem::replace(&mut st.prepared, false) };
        if was {
            // The device gives back the periods it still has.
            self.control(&self.request(R_PCM_RELEASE), 4)?;
            if !wait_for(1000, || { let mut st = self.st.lock(); self.reap(&mut st); st.on_device == 0 }) { return Err(EIO); }
        }
        let mut q = [0u8; 24];
        q[..8].copy_from_slice(&self.request(R_PCM_SET_PARAMS));
        q[8..12].copy_from_slice(&(cfg.buffer_bytes() as u32).to_le_bytes());
        q[12..16].copy_from_slice(&(cfg.period_bytes() as u32).to_le_bytes());
        (q[20], q[21], q[22]) = (cfg.channels as u8, format as u8, rate as u8);
        self.control(&q, 4)?;
        self.control(&self.request(R_PCM_PREPARE), 4)?;
        let mut st = self.st.lock();
        (st.cfg, st.fed, st.done, st.appl, st.draining, st.prepared) = (*cfg, 0, 0, 0, false, true);
        Ok(())
    }

    fn trigger(&self, start: bool) {
        let mut st = self.st.lock();
        if st.running == start { return; }
        st.running = start;
        // Some periods first, so that the device has something to start with.
        if start { self.feed(&mut st); }
        if self.post(&mut st, &self.request(if start { R_PCM_START } else { R_PCM_STOP }), 4).is_none() {
            crate::serial_println!("[virtio] sound: the device doesn't take requests");
        }
    }

    fn pointer(&self) -> usize {
        let st = self.st.lock();
        (st.done % st.cfg.periods.max(1) as u64) as usize * st.cfg.period_bytes()
    }

    fn written(&self, bytes: u64, last: bool) {
        let mut st = self.st.lock();
        (st.appl, st.draining) = (bytes, last);
        self.feed(&mut st);
    }

    fn exact(&self) -> bool { true }
}

impl Mixer for Snd {
    fn volume_range(&self) -> Option<(u32, i32, i32)> { Some((STEPS, -(STEPS as i32) * 100, 100)) }
    fn volume(&self) -> ([u32; 2], [bool; 2]) { self.st.lock().vol }
    fn set_volume(&self, v: [u32; 2], on: [bool; 2]) { self.st.lock().vol = (v.map(|v| v.min(STEPS)), on); }
}

#[test_case]
fn volume_steps() {
    assert_eq!((gain(STEPS, true), gain(0, true), gain(STEPS, false)), (65536, 0, 0));
    let half = gain(STEPS - 6, true); // 6 dB: half
    assert!((32700..33000).contains(&half), "{}", half);
    let cfg = Config { channels: 2, sample_bits: 16, ..Default::default() };
    let src: Vec<u8> = [1000i16, -1000, i16::MAX, i16::MIN].iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut dst = alloc::vec![0u8; 8];
    copy_scaled(&src, &mut dst, &cfg, ([STEPS, 0], [true; 2]));
    assert_eq!(dst, [1000i16, 0, i16::MAX, 0].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
}
