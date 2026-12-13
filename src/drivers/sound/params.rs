//! ALSA hardware parameters (`struct snd_pcm_hw_params`) and their refinement: the
//! interval/mask arithmetic and dependency rules of Linux's pcm_lib.c / pcm_native.c,
//! which alsa-lib relies on to negotiate a configuration (HW_REFINE, HW_PARAMS).
//!
//! A driver states its limits (`HwCaps`); `refine` narrows the caller's parameter
//! space to what the hardware can do, applying the rules between parameters (bytes =
//! frames * frame_bits / 8, time = frames * 1e6 / rate, ...) until nothing changes;
//! `choose` then picks one value for each (Linux's order: lowest except the largest
//! buffer).
use crate::syscall::errno::EINVAL;

pub const ACCESS: usize = 0;
pub const FORMAT: usize = 1;
pub const SUBFORMAT: usize = 2;
pub const SAMPLE_BITS: usize = 8;
pub const FRAME_BITS: usize = 9;
pub const CHANNELS: usize = 10;
pub const RATE: usize = 11;
pub const PERIOD_TIME: usize = 12;
pub const PERIOD_SIZE: usize = 13;
pub const PERIOD_BYTES: usize = 14;
pub const PERIODS: usize = 15;
pub const BUFFER_TIME: usize = 16;
pub const BUFFER_SIZE: usize = 17;
pub const BUFFER_BYTES: usize = 18;
pub const TICK_TIME: usize = 19;

pub const ACCESS_MMAP_INTERLEAVED: u32 = 0;
pub const ACCESS_RW_INTERLEAVED: u32 = 3;

pub const FORMAT_S8: u32 = 0;
pub const FORMAT_U8: u32 = 1;
pub const FORMAT_S16_LE: u32 = 2;
pub const FORMAT_S32_LE: u32 = 10;

pub const INFO_MMAP: u32 = 0x1;
pub const INFO_MMAP_VALID: u32 = 0x2;
pub const INFO_INTERLEAVED: u32 = 0x100;
pub const INFO_BLOCK_TRANSFER: u32 = 0x10000;
pub const INFO_PAUSE: u32 = 0x80000;

/// Bits per sample in memory, for the formats whose width we know.
pub fn physical_width(format: u32) -> Option<u32> {
    match format {
        0 | 1 => Some(8),             // S8, U8
        2..=5 => Some(16),            // S16/U16 LE/BE
        6..=13 => Some(32),           // S24 (in 32), U24, S32, U32
        14 | 15 => Some(32),          // FLOAT
        16 | 17 => Some(64),          // FLOAT64
        _ => None,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Mask { pub bits: [u32; 8] }

impl Mask {
    pub fn of(values: &[u32]) -> Mask {
        let mut m = Mask::default();
        for &v in values { m.set(v); }
        m
    }
    pub fn set(&mut self, v: u32) { if v < 256 { self.bits[(v / 32) as usize] |= 1 << (v % 32); } }
    pub fn test(&self, v: u32) -> bool { v < 256 && self.bits[(v / 32) as usize] & (1 << (v % 32)) != 0 }
    pub fn reset(&mut self, v: u32) { if v < 256 { self.bits[(v / 32) as usize] &= !(1 << (v % 32)); } }
    pub fn is_empty(&self) -> bool { self.bits.iter().all(|&b| b == 0) }
    pub fn min(&self) -> Option<u32> { (0..256).find(|&v| self.test(v)) }
    pub fn values(&self) -> impl Iterator<Item = u32> + '_ { (0..256).filter(|&v| self.test(v)) }
    pub fn single(&self) -> Option<u32> {
        let mut it = self.values();
        let v = it.next()?;
        it.next().is_none().then_some(v)
    }
    /// Intersect with `v`: Ok(changed), EINVAL if nothing is left.
    fn refine(&mut self, v: &Mask) -> Result<bool, i64> {
        let old = *self;
        for (a, b) in self.bits.iter_mut().zip(v.bits.iter()) { *a &= b; }
        if self.is_empty() { return Err(EINVAL); }
        Ok(*self != old)
    }
}

const OPENMIN: u32 = 1;
const OPENMAX: u32 = 2;
const INTEGER: u32 = 4;
const EMPTY: u32 = 8;

/// struct snd_interval: [min, max], each end open or closed, optionally integers only.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Interval { pub min: u32, pub max: u32, pub flags: u32 }

impl Interval {
    pub const ANY: Interval = Interval { min: 0, max: u32::MAX, flags: 0 };
    pub fn range(min: u32, max: u32) -> Interval { Interval { min, max, flags: 0 } }
    pub fn int_range(min: u32, max: u32) -> Interval { Interval { min, max, flags: INTEGER } }
    fn openmin(&self) -> bool { self.flags & OPENMIN != 0 }
    fn openmax(&self) -> bool { self.flags & OPENMAX != 0 }
    fn integer(&self) -> bool { self.flags & INTEGER != 0 }
    pub fn empty(&self) -> bool { self.flags & EMPTY != 0 }
    fn set(&mut self, bit: u32, on: bool) { if on { self.flags |= bit } else { self.flags &= !bit } }
    fn none() -> Interval { Interval { min: 0, max: 0, flags: EMPTY } }
    fn checkempty(&self) -> bool { self.min > self.max || (self.min == self.max && (self.openmin() || self.openmax())) }
    pub fn single(&self) -> bool {
        !self.empty() && (self.min == self.max || (self.min.wrapping_add(1) == self.max && (self.openmin() || self.openmax())))
    }
    /// The value of a single interval.
    pub fn value(&self) -> u32 { if self.openmin() && !self.openmax() { self.max } else { self.min } }
    pub fn test(&self, v: u32) -> bool {
        !((self.min > v || (self.min == v && self.openmin())) || (self.max < v || (self.max == v && self.openmax())))
    }

    /// snd_interval_refine: intersect with `v`. Ok(changed), EINVAL if empty.
    pub fn refine(&mut self, v: &Interval) -> Result<bool, i64> {
        if self.empty() || v.empty() { *self = Interval::none(); return Err(EINVAL); }
        let mut changed = false;
        if self.min < v.min {
            self.min = v.min;
            self.set(OPENMIN, v.openmin());
            changed = true;
        } else if self.min == v.min && !self.openmin() && v.openmin() {
            self.set(OPENMIN, true);
            changed = true;
        }
        if self.max > v.max {
            self.max = v.max;
            self.set(OPENMAX, v.openmax());
            changed = true;
        } else if self.max == v.max && !self.openmax() && v.openmax() {
            self.set(OPENMAX, true);
            changed = true;
        }
        if !self.integer() && v.integer() { self.set(INTEGER, true); changed = true; }
        if self.integer() {
            if self.openmin() { self.min = self.min.saturating_add(1); self.set(OPENMIN, false); }
            if self.openmax() { self.max = self.max.saturating_sub(1); self.set(OPENMAX, false); }
        } else if !self.openmin() && !self.openmax() && self.min == self.max {
            self.set(INTEGER, true);
        }
        if self.checkempty() { *self = Interval::none(); return Err(EINVAL); }
        Ok(changed)
    }

    /// snd_interval_step: both ends to multiples of `step`.
    fn step(&mut self, step: u32) -> Result<bool, i64> {
        let mut changed = false;
        let n = self.min % step;
        if n != 0 || self.openmin() {
            self.min = self.min.saturating_add(step - n);
            self.set(OPENMIN, false);
            changed = true;
        }
        let n = self.max % step;
        if n != 0 || self.openmax() {
            self.max -= n;
            self.set(OPENMAX, false);
            changed = true;
        }
        if self.checkempty() { *self = Interval::none(); return Err(EINVAL); }
        Ok(changed)
    }

    /// Narrow to the members of `list` inside the interval.
    fn list(&mut self, list: &[u32]) -> Result<bool, i64> {
        let inside: alloc::vec::Vec<u32> = list.iter().copied().filter(|&v| self.test(v)).collect();
        let (Some(&lo), Some(&hi)) = (inside.iter().min(), inside.iter().max()) else {
            *self = Interval::none();
            return Err(EINVAL);
        };
        self.refine(&Interval::int_range(lo, hi))
    }

    fn refine_first(&mut self) -> bool {
        if self.single() { return false; }
        let last_max = self.max;
        self.max = self.min;
        if self.openmin() { self.max = self.max.saturating_add(1); }
        let om = self.openmax() && self.max >= last_max;
        self.set(OPENMAX, om);
        true
    }

    fn refine_last(&mut self) -> bool {
        if self.single() { return false; }
        let last_min = self.min;
        self.min = self.max;
        if self.openmax() { self.min = self.min.saturating_sub(1); }
        let om = self.openmin() && self.min <= last_min;
        self.set(OPENMIN, om);
        true
    }
}

fn mul32(a: u32, b: u32) -> u32 { (a as u64 * b as u64).min(u32::MAX as u64) as u32 }
/// (quotient, remainder); x/0 = MAX.
fn div32(a: u32, b: u32) -> (u32, u32) { if b == 0 { (u32::MAX, 0) } else { (a / b, a % b) } }
fn muldiv32(a: u32, b: u32, c: u32) -> (u32, u32) {
    if c == 0 { return (u32::MAX, 0); }
    let n = a as u64 * b as u64;
    let (q, r) = (n / c as u64, (n % c as u64) as u32);
    if q >= u32::MAX as u64 { (u32::MAX, 0) } else { (q as u32, r) }
}

fn i_mul(a: &Interval, b: &Interval) -> Interval {
    if a.empty() || b.empty() { return Interval::none(); }
    let mut c = Interval { min: mul32(a.min, b.min), max: mul32(a.max, b.max), flags: 0 };
    c.set(OPENMIN, a.openmin() || b.openmin());
    c.set(OPENMAX, a.openmax() || b.openmax());
    c.set(INTEGER, a.integer() && b.integer());
    c
}

fn i_div(a: &Interval, b: &Interval) -> Interval {
    if a.empty() || b.empty() { return Interval::none(); }
    let mut c = Interval::default();
    let (q, r) = div32(a.min, b.max);
    c.min = q;
    c.set(OPENMIN, r != 0 || a.openmin() || b.openmax());
    if b.min > 0 {
        let (q, r) = div32(a.max, b.min);
        c.max = q;
        if r != 0 { c.max = c.max.saturating_add(1); c.set(OPENMAX, true); } else { c.set(OPENMAX, a.openmax() || b.openmin()); }
    } else {
        c.max = u32::MAX;
    }
    c
}

/// a * b / k
fn i_muldivk(a: &Interval, b: &Interval, k: u32) -> Interval {
    if a.empty() || b.empty() { return Interval::none(); }
    let mut c = Interval::default();
    let (q, r) = muldiv32(a.min, b.min, k);
    c.min = q;
    c.set(OPENMIN, r != 0 || a.openmin() || b.openmin());
    let (q, r) = muldiv32(a.max, b.max, k);
    c.max = q;
    if r != 0 { c.max = c.max.saturating_add(1); c.set(OPENMAX, true); } else { c.set(OPENMAX, a.openmax() || b.openmax()); }
    c
}

/// a * k / b
fn i_mulkdiv(a: &Interval, k: u32, b: &Interval) -> Interval {
    if a.empty() || b.empty() { return Interval::none(); }
    let mut c = Interval::default();
    let (q, r) = muldiv32(a.min, k, b.max);
    c.min = q;
    c.set(OPENMIN, r != 0 || a.openmin() || b.openmax());
    if b.min > 0 {
        let (q, r) = muldiv32(a.max, k, b.min);
        c.max = q;
        if r != 0 { c.max = c.max.saturating_add(1); c.set(OPENMAX, true); } else { c.set(OPENMAX, a.openmax() || b.openmin()); }
    } else {
        c.max = u32::MAX;
    }
    c
}

/// struct snd_pcm_hw_params (608 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HwParams {
    pub flags: u32,
    pub masks: [Mask; 3],
    pub mres: [Mask; 5],
    pub intervals: [Interval; 12],
    pub ires: [Interval; 9],
    pub rmask: u32,
    pub cmask: u32,
    pub info: u32,
    pub msbits: u32,
    pub rate_num: u32,
    pub rate_den: u32,
    pub fifo_size: u64,
    pub sync: [u8; 16],
    pub reserved: [u8; 48],
}
const _: () = assert!(core::mem::size_of::<HwParams>() == 608);
const _: () = assert!(core::mem::offset_of!(HwParams, intervals) == 260);
const _: () = assert!(core::mem::offset_of!(HwParams, rmask) == 512);
const _: () = assert!(core::mem::offset_of!(HwParams, fifo_size) == 536);

impl HwParams {
    /// Everything allowed (alsa-lib's snd_pcm_hw_params_any before refining).
    pub fn any() -> HwParams {
        HwParams {
            flags: 0, masks: [Mask { bits: [!0; 8] }; 3], mres: [Mask::default(); 5],
            intervals: [Interval::ANY; 12], ires: [Interval::default(); 9],
            rmask: !0, cmask: 0, info: !0, msbits: 0, rate_num: 0, rate_den: 0, fifo_size: 0,
            sync: [0; 16], reserved: [0; 48],
        }
    }
    pub fn mask(&self, k: usize) -> &Mask { &self.masks[k] }
    pub fn mask_mut(&mut self, k: usize) -> &mut Mask { &mut self.masks[k] }
    pub fn iv(&self, k: usize) -> &Interval { &self.intervals[k - SAMPLE_BITS] }
    pub fn iv_mut(&mut self, k: usize) -> &mut Interval { &mut self.intervals[k - SAMPLE_BITS] }
}

/// What a PCM's hardware supports.
#[derive(Clone, Debug)]
pub struct HwCaps {
    pub access: Mask,
    pub formats: Mask,
    pub channels: (u32, u32),
    pub rates: alloc::vec::Vec<u32>,
    pub period_bytes: (u32, u32),
    pub periods: (u32, u32),
    pub buffer_bytes_max: u32,
    /// Period and buffer sizes in bytes must be multiples of this.
    pub byte_step: u32,
    pub info: u32,
}

#[derive(Clone, Copy)]
enum Op { Mul(usize, usize), Div(usize, usize), MulDivK(usize, usize, u32), MulKDiv(usize, u32, usize) }

/// Linux's built-in rules (snd_pcm_hw_constraints_init): (variable, how it follows).
const RULES: &[(usize, Op)] = &[
    (SAMPLE_BITS, Op::Div(FRAME_BITS, CHANNELS)),
    (FRAME_BITS, Op::Mul(SAMPLE_BITS, CHANNELS)),
    (FRAME_BITS, Op::MulKDiv(PERIOD_BYTES, 8, PERIOD_SIZE)),
    (FRAME_BITS, Op::MulKDiv(BUFFER_BYTES, 8, BUFFER_SIZE)),
    (CHANNELS, Op::Div(FRAME_BITS, SAMPLE_BITS)),
    (RATE, Op::MulKDiv(PERIOD_SIZE, 1_000_000, PERIOD_TIME)),
    (RATE, Op::MulKDiv(BUFFER_SIZE, 1_000_000, BUFFER_TIME)),
    (PERIODS, Op::Div(BUFFER_SIZE, PERIOD_SIZE)),
    (PERIOD_SIZE, Op::Div(BUFFER_SIZE, PERIODS)),
    (PERIOD_SIZE, Op::MulKDiv(PERIOD_BYTES, 8, FRAME_BITS)),
    (PERIOD_SIZE, Op::MulDivK(PERIOD_TIME, RATE, 1_000_000)),
    (BUFFER_SIZE, Op::Mul(PERIOD_SIZE, PERIODS)),
    (BUFFER_SIZE, Op::MulKDiv(BUFFER_BYTES, 8, FRAME_BITS)),
    (BUFFER_SIZE, Op::MulDivK(BUFFER_TIME, RATE, 1_000_000)),
    (PERIOD_BYTES, Op::MulDivK(PERIOD_SIZE, FRAME_BITS, 8)),
    (PERIOD_TIME, Op::MulKDiv(PERIOD_SIZE, 1_000_000, RATE)),
    (BUFFER_BYTES, Op::MulDivK(BUFFER_SIZE, FRAME_BITS, 8)),
    (BUFFER_TIME, Op::MulKDiv(BUFFER_SIZE, 1_000_000, RATE)),
];

/// Apply every rule (and the driver's own) until nothing changes.
fn run_rules(p: &mut HwParams, caps: &HwCaps) -> Result<(), i64> {
    for _ in 0..1000 {
        let mut changed = false;
        // FORMAT <- SAMPLE_BITS: drop formats of another width.
        let sb = *p.iv(SAMPLE_BITS);
        let fm = p.mask(FORMAT).clone();
        for f in fm.values() {
            if let Some(w) = physical_width(f) { if !sb.test(w) { p.mask_mut(FORMAT).reset(f); changed = true; } }
        }
        if p.mask(FORMAT).is_empty() { return Err(EINVAL); }
        // SAMPLE_BITS <- FORMAT
        let widths: alloc::vec::Vec<u32> = p.mask(FORMAT).values().filter_map(physical_width).collect();
        if let (Some(&lo), Some(&hi)) = (widths.iter().min(), widths.iter().max()) {
            changed |= p.iv_mut(SAMPLE_BITS).refine(&Interval::int_range(lo, hi))?;
        }
        for &(var, op) in RULES {
            let t = match op {
                Op::Mul(a, b) => i_mul(p.iv(a), p.iv(b)),
                Op::Div(a, b) => i_div(p.iv(a), p.iv(b)),
                Op::MulDivK(a, b, k) => i_muldivk(p.iv(a), p.iv(b), k),
                Op::MulKDiv(a, k, b) => i_mulkdiv(p.iv(a), k, p.iv(b)),
            };
            changed |= p.iv_mut(var).refine(&t)?;
        }
        // The driver's: discrete rates, byte granularity.
        changed |= p.iv_mut(RATE).list(&caps.rates)?;
        changed |= p.iv_mut(PERIOD_BYTES).step(caps.byte_step)?;
        changed |= p.iv_mut(BUFFER_BYTES).step(caps.byte_step)?;
        if !changed { return Ok(()); }
    }
    Ok(())
}

/// HW_REFINE: narrow `p` to what `caps` allows.
pub fn refine(p: &mut HwParams, caps: &HwCaps) -> Result<(), i64> {
    let before = *p;
    p.mask_mut(ACCESS).refine(&caps.access)?;
    p.mask_mut(FORMAT).refine(&caps.formats)?;
    p.mask_mut(SUBFORMAT).refine(&Mask::of(&[0]))?;
    let rmin = caps.rates.iter().copied().min().unwrap_or(0);
    let rmax = caps.rates.iter().copied().max().unwrap_or(0);
    let constraints = [
        (CHANNELS, Interval::int_range(caps.channels.0, caps.channels.1)),
        (RATE, Interval::range(rmin, rmax)),
        (PERIOD_BYTES, Interval::range(caps.period_bytes.0, caps.period_bytes.1)),
        (PERIODS, Interval::int_range(caps.periods.0, caps.periods.1)),
        (BUFFER_BYTES, Interval::int_range(caps.period_bytes.0 * caps.periods.0, caps.buffer_bytes_max)),
        (BUFFER_SIZE, Interval { flags: INTEGER, ..Interval::ANY }),
        (SAMPLE_BITS, Interval { flags: INTEGER, ..Interval::ANY }),
        (FRAME_BITS, Interval { flags: INTEGER, ..Interval::ANY }),
    ];
    for (k, c) in constraints { p.iv_mut(k).refine(&c)?; }
    run_rules(p, caps)?;
    // What changed (alsa-lib looks at cmask).
    let mut cmask = 0u32;
    for k in 0..3 { if p.masks[k] != before.masks[k] { cmask |= 1 << k; } }
    for k in SAMPLE_BITS..=TICK_TIME { if p.iv(k) != before.iv(k) { cmask |= 1 << k; } }
    p.cmask = cmask;
    p.rmask = 0;
    if p.msbits == 0 && p.iv(SAMPLE_BITS).single() { p.msbits = p.iv(SAMPLE_BITS).value(); }
    if p.rate_den == 0 && p.iv(RATE).single() { p.rate_num = p.iv(RATE).value(); p.rate_den = 1; }
    p.info = caps.info;
    Ok(())
}

/// HW_PARAMS: refine, then pick a single value for everything.
pub fn choose(p: &mut HwParams, caps: &HwCaps) -> Result<(), i64> {
    refine(p, caps)?;
    for k in [ACCESS, FORMAT, SUBFORMAT] {
        let v = p.mask(k).min().ok_or(EINVAL)?;
        *p.mask_mut(k) = Mask::of(&[v]);
        run_rules(p, caps)?;
    }
    for k in [CHANNELS, RATE, PERIOD_TIME, BUFFER_SIZE, TICK_TIME] {
        let iv = p.iv_mut(k);
        if k == BUFFER_SIZE { iv.refine_last(); } else { iv.refine_first(); }
        if iv.checkempty() { return Err(EINVAL); }
        run_rules(p, caps)?;
    }
    // The rest follow; make sure they ended single.
    for k in [PERIOD_SIZE, PERIODS, BUFFER_SIZE, CHANNELS, RATE, SAMPLE_BITS, FRAME_BITS] {
        if !p.iv(k).single() { p.iv_mut(k).refine_first(); run_rules(p, caps)?; }
    }
    let sb = p.iv(SAMPLE_BITS).value();
    p.msbits = if p.msbits == 0 { sb } else { p.msbits.min(sb) };
    p.rate_num = p.iv(RATE).value();
    p.rate_den = 1;
    p.info = caps.info;
    Ok(())
}
