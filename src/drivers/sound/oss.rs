//! OSS: /dev/dsp (playback) and /dev/mixer, on top of a card's PCM stream.
//!
//! /dev/dsp takes any of U8, S8, S16_LE, S32_LE, mono or stereo, at any rate from 1 kHz
//! to 192 kHz (OSS's default is 8-bit unsigned mono at 8 kHz) and converts to what the
//! hardware plays (16-bit stereo at the nearest rate it has, linear interpolation in
//! between). The stream is configured at the first write; an underrun just restarts it.
//! SNDCTL_DSP_SYNC and close() wait until everything written has played.
//!
//! /dev/mixer: VOLUME and PCM (both the card's Master), in percent.
use super::params::{self, HwParams, Interval, Mask};
use super::pcm::{Substream, STATE_SETUP, STATE_XRUN};
use crate::sync::Mutex;
use crate::syscall::errno::*;
use crate::syscall::{read_user, write_user};
use crate::vfs::file::{File, FileOps, PollState, PollWait};
use crate::vfs::Result;
use alloc::sync::Arc;
use alloc::vec::Vec;

const SNDCTL_DSP_RESET: u64 = 0x5000;
const SNDCTL_DSP_SYNC: u64 = 0x5001;
const SNDCTL_DSP_SPEED: u64 = 0xc0045002;
const SNDCTL_DSP_STEREO: u64 = 0xc0045003;
const SNDCTL_DSP_GETBLKSIZE: u64 = 0xc0045004;
const SNDCTL_DSP_SETFMT: u64 = 0xc0045005;
const SNDCTL_DSP_CHANNELS: u64 = 0xc0045006;
const SNDCTL_DSP_POST: u64 = 0x5008;
const SNDCTL_DSP_SETFRAGMENT: u64 = 0xc004500a;
const SNDCTL_DSP_GETFMTS: u64 = 0x8004500b;
const SNDCTL_DSP_GETOSPACE: u64 = 0x8010500c;
const SNDCTL_DSP_NONBLOCK: u64 = 0x500e;
const SNDCTL_DSP_GETCAPS: u64 = 0x8004500f;
const SNDCTL_DSP_GETTRIGGER: u64 = 0x80045010;
const SNDCTL_DSP_SETTRIGGER: u64 = 0x40045010;
const SNDCTL_DSP_GETOPTR: u64 = 0x800c5012;
const SNDCTL_DSP_GETODELAY: u64 = 0x80045017;
const SOUND_PCM_READ_RATE: u64 = 0x80045002;
const SOUND_PCM_READ_CHANNELS: u64 = 0x80045006;
const SOUND_PCM_READ_BITS: u64 = 0x80045005;
const OSS_GETVERSION: u64 = 0x80044d76;
const SOUND_VERSION: i32 = 0x030802;

const AFMT_QUERY: i32 = 0;
const AFMT_U8: i32 = 0x08;
const AFMT_S16_LE: i32 = 0x10;
const AFMT_S8: i32 = 0x40;
const AFMT_S32_LE: i32 = 0x1000;
const PCM_ENABLE_OUTPUT: i32 = 2;
const DSP_CAP_REALTIME: i32 = 0x200;
const DSP_CAP_TRIGGER: i32 = 0x1000;

const ONE: u64 = 1 << 32;

struct Dsp {
    fmt: i32,
    channels: u32,
    rate: u32,
    configured: bool,
    hw_rate: u32,
    period_frames: usize,
    periods: usize,
    /// Resampler: position between `prev` and the next input frame (32.32), last frame.
    pos: u64,
    prev: Option<[i32; 2]>,
    nonblock: bool,
    /// User bytes taken in total (GETOPTR estimates from the hardware count instead).
    written: u64,
}

impl Dsp {
    fn sample_bytes(&self) -> usize { match self.fmt { AFMT_U8 | AFMT_S8 => 1, AFMT_S32_LE => 4, _ => 2 } }
    fn frame_bytes(&self) -> usize { self.sample_bytes() * self.channels as usize }
    /// Hardware frames -> user bytes.
    fn to_user(&self, hw_frames: u64) -> u64 {
        if self.hw_rate == 0 { return hw_frames * self.frame_bytes() as u64; }
        hw_frames * self.rate as u64 / self.hw_rate as u64 * self.frame_bytes() as u64
    }
    fn sample(&self, b: &[u8]) -> i32 {
        match self.fmt {
            AFMT_U8 => (b[0] as i32 - 128) << 8,
            AFMT_S8 => (b[0] as i8 as i32) << 8,
            AFMT_S32_LE => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 16,
            _ => i16::from_le_bytes([b[0], b[1]]) as i32,
        }
    }
}

pub struct DspFile { s: Arc<Substream>, st: Mutex<Dsp> }

pub fn open(minor: u32) -> Result<Arc<dyn FileOps>> {
    let card = super::card((minor / 16) as usize).ok_or(ENODEV)?;
    match minor % 16 {
        0 => Ok(Arc::new(MixerFile { card })),
        3 => {
            card.pcm.acquire()?;
            Ok(Arc::new(DspFile {
                s: card.pcm.clone(),
                st: Mutex::new(Dsp {
                    fmt: AFMT_U8, channels: 1, rate: 8000, configured: false, hw_rate: 0, period_frames: 1024, periods: 8,
                    pos: 0, prev: None, nonblock: false, written: 0,
                }),
            }))
        }
        _ => Err(ENODEV),
    }
}

impl DspFile {
    /// Set the hardware up for the current user format (once, at the first write).
    fn configure(&self, d: &mut Dsp) -> Result<()> {
        if d.configured { return Ok(()); }
        let caps = self.s.caps();
        let hw_rate = if caps.rates.contains(&d.rate) { d.rate } else {
            caps.rates.iter().copied().filter(|&r| r >= d.rate).min().or(caps.rates.iter().copied().max()).ok_or(EIO)?
        };
        let mut p = HwParams::any();
        *p.mask_mut(params::ACCESS) = Mask::of(&[params::ACCESS_RW_INTERLEAVED]);
        *p.mask_mut(params::FORMAT) = Mask::of(&[params::FORMAT_S16_LE]);
        *p.iv_mut(params::CHANNELS) = Interval::int_range(2, 2);
        *p.iv_mut(params::RATE) = Interval::int_range(hw_rate, hw_rate);
        *p.iv_mut(params::PERIOD_SIZE) = Interval::int_range(d.period_frames as u32, d.period_frames as u32);
        *p.iv_mut(params::PERIODS) = Interval::int_range(d.periods as u32, d.periods as u32);
        let cfg = self.s.hw_params(&mut p)?;
        let bs = cfg.buffer_frames() as u64;
        self.s.sw_params(cfg.period_frames as u64, bs / 2, bs)?;
        self.s.prepare()?;
        d.hw_rate = hw_rate;
        d.pos = 0;
        d.prev = None;
        d.configured = true;
        Ok(())
    }

    /// Play everything queued, then leave the stream ready for more.
    fn sync(&self, d: &mut Dsp) -> Result<()> {
        if !d.configured { return Ok(()); }
        let r = self.s.drain(false);
        if matches!(self.s.state(), STATE_SETUP | STATE_XRUN) { let _ = self.s.prepare(); }
        d.prev = None;
        d.pos = 0;
        r
    }

    /// Format/rate change: finish what is playing, reconfigure at the next write.
    fn reconfigure(&self, d: &mut Dsp) {
        if d.configured { let _ = self.sync(d); let _ = self.s.drop_stream(); d.configured = false; }
    }

    /// Convert whole user frames from `data` to 16-bit stereo at the hardware rate.
    fn convert(d: &mut Dsp, data: &[u8]) -> Vec<[i16; 2]> {
        let (fb, sb, ch) = (d.frame_bytes(), d.sample_bytes(), d.channels as usize);
        let step = ((d.rate as u64) << 32) / d.hw_rate.max(1) as u64;
        let mut out = Vec::with_capacity(data.len() / fb * d.hw_rate as usize / d.rate.max(1) as usize + 2);
        for f in data.chunks_exact(fb) {
            let l = d.sample(&f[..sb]);
            let r = if ch > 1 { d.sample(&f[sb..2 * sb]) } else { l };
            let cur = [l, r];
            if d.rate == d.hw_rate { out.push([l as i16, r as i16]); continue; }
            let Some(prev) = d.prev else { d.prev = Some(cur); continue; };
            while d.pos < ONE {
                let t = d.pos as i64;
                let lerp = |a: i32, b: i32| (a as i64 + (((b - a) as i64 * t) >> 32)) as i16;
                out.push([lerp(prev[0], cur[0]), lerp(prev[1], cur[1])]);
                d.pos += step;
            }
            d.pos -= ONE;
            d.prev = Some(cur);
        }
        out
    }
}

impl FileOps for DspFile {
    fn write(&self, f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let mut d = self.st.lock();
        self.configure(&mut d)?;
        let nonblock = f.nonblock() || d.nonblock;
        let fb = d.frame_bytes();
        let mut take = buf.len() / fb * fb;
        if take == 0 { return if buf.is_empty() { Ok(0) } else { Err(EINVAL) }; }
        if nonblock {
            // Only what fits now.
            let room = d.to_user(self.s.status(false).avail) as usize / fb * fb;
            if room == 0 { return Err(EAGAIN); }
            take = take.min(room);
        }
        let frames = Self::convert(&mut d, &buf[..take]);
        let mut done = 0;
        let mut retried = false;
        while done < frames.len() {
            let r = self.s.write(nonblock, frames.len() - done, |dst, k| {
                for (i, fr) in dst.chunks_exact_mut(4).enumerate() {
                    let s = frames[done + k + i];
                    fr[..2].copy_from_slice(&s[0].to_le_bytes());
                    fr[2..].copy_from_slice(&s[1].to_le_bytes());
                }
                Ok(())
            });
            match r {
                Ok(n) => done += n,
                Err(EPIPE) if !retried => { retried = true; self.s.prepare()?; } // underrun: carry on
                Err(EAGAIN) => break,
                Err(e) => return if done > 0 { Ok(take) } else { Err(e) },
            }
        }
        d.written += take as u64;
        Ok(take)
    }

    fn read(&self, _f: &File, _buf: &mut [u8], _pos: &mut u64) -> Result<usize> { Err(EINVAL) } // no capture

    fn ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let mut d = self.st.lock();
        let int = |v: i32| -> Result<u64> { write_user(arg, v)?; Ok(0) };
        match cmd {
            SNDCTL_DSP_RESET => { if d.configured { let _ = self.s.drop_stream(); let _ = self.s.prepare(); d.prev = None; } Ok(0) }
            SNDCTL_DSP_SYNC => { self.sync(&mut d)?; Ok(0) }
            SNDCTL_DSP_POST => { let _ = self.s.start(); Ok(0) }
            SNDCTL_DSP_SPEED => {
                let v: i32 = read_user(arg)?;
                if v > 0 { let r = (v as u32).clamp(1000, 192000); if r != d.rate { self.reconfigure(&mut d); d.rate = r; } }
                int(d.rate as i32)
            }
            SNDCTL_DSP_STEREO | SNDCTL_DSP_CHANNELS => {
                let v: i32 = read_user(arg)?;
                let ch = if cmd == SNDCTL_DSP_STEREO { if v != 0 { 2 } else { 1 } } else { (v.max(1) as u32).min(2) };
                if ch != d.channels { self.reconfigure(&mut d); d.channels = ch; }
                int(if cmd == SNDCTL_DSP_STEREO { (d.channels == 2) as i32 } else { d.channels as i32 })
            }
            SNDCTL_DSP_SETFMT => {
                let v: i32 = read_user(arg)?;
                if matches!(v, AFMT_U8 | AFMT_S8 | AFMT_S16_LE | AFMT_S32_LE) && v != d.fmt { self.reconfigure(&mut d); d.fmt = v; }
                let _ = AFMT_QUERY;
                int(d.fmt)
            }
            SNDCTL_DSP_GETFMTS => int(AFMT_U8 | AFMT_S8 | AFMT_S16_LE | AFMT_S32_LE),
            SNDCTL_DSP_SETFRAGMENT => {
                let v: i32 = read_user(arg)?;
                if !d.configured {
                    let size = 1u64 << (v & 0xFFFF).clamp(4, 17);
                    let count = ((v >> 16) & 0xFFFF).clamp(2, 32) as usize;
                    let hw_frames = size / d.frame_bytes() as u64 * 48000 / d.rate.max(1) as u64;
                    d.period_frames = ((hw_frames as usize).clamp(64, 16384) + 31) / 32 * 32;
                    d.periods = count.min(512 * 1024 / (d.period_frames * 4)).max(2);
                }
                Ok(0)
            }
            SNDCTL_DSP_GETBLKSIZE => { self.configure(&mut d)?; let v = d.to_user(d.period_frames as u64) as i32; int(v) }
            SNDCTL_DSP_GETOSPACE => {
                self.configure(&mut d)?;
                let st = self.s.status(false);
                let fragsize = d.to_user(d.period_frames as u64).max(1) as i32;
                let bytes = d.to_user(st.avail.min((d.period_frames * d.periods) as u64)) as i32;
                write_user(arg, [bytes / fragsize, d.periods as i32, fragsize, bytes])?;
                Ok(0)
            }
            SNDCTL_DSP_GETODELAY => {
                let delay = if d.configured { self.s.status(false).delay.max(0) as u64 } else { 0 };
                int(d.to_user(delay) as i32)
            }
            SNDCTL_DSP_GETOPTR => {
                let st = self.s.status(false);
                let bs = (d.period_frames * d.periods).max(1) as u64;
                write_user(arg, [d.to_user(st.played) as i32, (st.played / d.period_frames.max(1) as u64) as i32, d.to_user(st.hw_ptr % bs) as i32])?;
                Ok(0)
            }
            SNDCTL_DSP_NONBLOCK => { d.nonblock = true; Ok(0) }
            SNDCTL_DSP_GETCAPS => int(DSP_CAP_REALTIME | DSP_CAP_TRIGGER | 1),
            SNDCTL_DSP_GETTRIGGER => int(PCM_ENABLE_OUTPUT),
            SNDCTL_DSP_SETTRIGGER => Ok(0),
            SOUND_PCM_READ_RATE => int(d.rate as i32),
            SOUND_PCM_READ_CHANNELS => int(d.channels as i32),
            SOUND_PCM_READ_BITS => int(d.sample_bytes() as i32 * 8),
            OSS_GETVERSION => int(SOUND_VERSION),
            _ => { let _ = f; Err(EINVAL) }
        }
    }

    fn poll(&self, _f: &File) -> PollState {
        let configured = self.st.try_lock().map_or(true, |d| d.configured);
        if !configured { return (false, true, false); }
        let st = self.s.status(false);
        (false, st.avail >= st.avail_min || matches!(st.state, STATE_SETUP | STATE_XRUN), false)
    }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Shared(self.s.wq.clone())] }

    fn release(&self, _f: &File) {
        {
            let mut d = self.st.lock();
            if d.configured { let _ = self.s.drain(false); }
            d.configured = false;
        }
        self.s.release();
    }
    fn seekable(&self) -> bool { false }
}

// ---------------- /dev/mixer ----------------

const SOUND_MIXER_VOLUME: u64 = 0;
const SOUND_MIXER_PCM: u64 = 4;
const SOUND_MIXER_READ_DEVMASK: u64 = 0x80044dfe;
const SOUND_MIXER_READ_STEREODEVS: u64 = 0x80044dfb;
const SOUND_MIXER_READ_RECMASK: u64 = 0x80044dfd;
const SOUND_MIXER_READ_RECSRC: u64 = 0x80044dff;
const SOUND_MIXER_READ_CAPS: u64 = 0x80044dfc;
const SOUND_MIXER_INFO: u64 = 0x805c4d65;

struct MixerFile { card: Arc<super::Card> }

impl MixerFile {
    fn get(&self) -> i32 {
        let Some((steps, _, _)) = self.card.mixer.volume_range() else { return 100 | 100 << 8 };
        let (v, on) = self.card.mixer.volume();
        let pct = |ch: usize| if on[ch] { (v[ch] * 100 + steps / 2) / steps.max(1) } else { 0 } as i32;
        pct(0) | pct(1) << 8
    }
    fn set(&self, val: i32) {
        let Some((steps, _, _)) = self.card.mixer.volume_range() else { return };
        let pct = |p: i32| (p.clamp(0, 100) as u32 * steps + 50) / 100;
        let (l, r) = (val & 0xFF, (val >> 8) & 0xFF);
        self.card.mixer.set_volume([pct(l), pct(r)], [l > 0, r > 0]);
    }
}

impl FileOps for MixerFile {
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        let int = |v: i32| -> Result<u64> { write_user(arg, v)?; Ok(0) };
        let devs = (1 << SOUND_MIXER_VOLUME) | (1 << SOUND_MIXER_PCM);
        match cmd {
            SOUND_MIXER_READ_DEVMASK | SOUND_MIXER_READ_STEREODEVS => int(devs),
            SOUND_MIXER_READ_RECMASK | SOUND_MIXER_READ_RECSRC | SOUND_MIXER_READ_CAPS => int(0),
            OSS_GETVERSION => int(SOUND_VERSION),
            SOUND_MIXER_INFO => {
                let mut info = [0u8; 92];
                info[..16].copy_from_slice(&super::pcm::cstr::<16>(&self.card.id));
                info[16..48].copy_from_slice(&super::pcm::cstr::<32>(&self.card.mixername));
                crate::uaccess::copy_to_user(arg, &info)?;
                Ok(0)
            }
            _ if cmd & !0xFF == 0x80044d00 && matches!(cmd & 0xFF, SOUND_MIXER_VOLUME | SOUND_MIXER_PCM) => int(self.get()),
            _ if cmd & !0xFF == 0xc0044d00 && matches!(cmd & 0xFF, SOUND_MIXER_VOLUME | SOUND_MIXER_PCM) => {
                let v: i32 = read_user(arg)?;
                self.set(v);
                int(self.get())
            }
            _ => Err(EINVAL),
        }
    }
    fn seekable(&self) -> bool { false }
}
