//! Boot splash: the rust-os wordmark and a progress bar on the framebuffer instead of the boot log.
//!
//! While it is up the console keeps its text (and the USB/serial/klog copies get
//! everything as usual) but does not draw it. It ends, showing the console with the
//! whole log, when:
//! * a program takes the screen (KDSETMODE KD_GRAPHICS: the GUI): quietly, the console
//!   is drawn when the program gives the screen back;
//! * something reads the console tty (a shell prompt: there was no GUI to start);
//! * Esc is pressed;
//! * the kernel panics;
//! * nothing took the screen within `GIVE_UP_MS` of the last boot step (`done()`).
//!
//! The background is the GUI's (the compositor's vertical gradient), so the GUI seems
//! to appear on top of it. The logo is src/splash/logo.svg rendered by tools/splash
//! into logo.rle (premultiplied RGBA, run-length coded) and scaled down here to about
//! a third of the screen height.
use crate::sync::SpinLock;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

static LOGO_RLE: &[u8] = include_bytes!("splash/logo.rle");

/// The splash is (still) on screen.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Progress the bar is heading for, and what it shows, in thousandths.
static TARGET: AtomicU32 = AtomicU32::new(0);
static SHOWN: AtomicU32 = AtomicU32::new(0);
/// uptime when the last boot step finished (0: not yet).
static DONE_MS: AtomicU64 = AtomicU64::new(0);
const GIVE_UP_MS: u64 = 20_000;
/// Animation period.
const FRAME_MS: u64 = 33;

struct Layout {
    height: usize,
    /// Scaled logo (premultiplied RGBA) and where it goes.
    logo: Vec<u32>,
    lw: usize,
    lh: usize,
    lx: usize,
    ly: usize,
    /// Progress bar: left, top, length, thickness.
    bx: usize,
    by: usize,
    bw: usize,
    bh: usize,
}

static LAYOUT: SpinLock<Option<Layout>> = SpinLock::new(None);

pub fn active() -> bool { ACTIVE.load(Ordering::Acquire) }

/// The GUI's background at row `y` of `h` (compositor/src/comp.rs, `Comp::new`).
fn background(y: usize, h: usize) -> (u32, u32, u32) {
    let t = (y * 255 / h.max(1)) as u32;
    (0x2E + t * 0x10 / 255, 0x34 + t * 0x08 / 255, 0x40 + t * 0x18 / 255)
}

/// Put the splash up: the background now, the logo once `show_logo` runs (it needs
/// the heap). Called right after the console is set up; nothing without a framebuffer.
pub fn begin() {
    let Some((w, h)) = crate::fbcon::screen_size() else { return };
    ACTIVE.store(true, Ordering::Release);
    for y in 0..h {
        let (r, g, b) = background(y, h);
        crate::fbcon::draw_splash_row(y, 0, w, |_| (r as u8, g as u8, b as u8));
    }
}

/// Decode and scale the logo, draw it and the bar, and start the animation. Needs the heap.
pub fn show_logo() {
    if !active() { return; }
    let Some((width, height)) = crate::fbcon::screen_size() else { return };
    let (mw, mh, master) = decode(LOGO_RLE);
    // The wordmark: about 6% of the screen height, at most 60% of its width, never
    // scaled up.
    let mut lh = (height * 6 / 100).min(mh);
    let mut lw = (mw * lh / mh).max(1);
    if lw > width * 60 / 100 { lw = width * 60 / 100; lh = (mh * lw / mw).max(1); }
    let logo = scale_down(&master, mw, mh, lw, lh);
    drop(master);
    let bh = (height / 270).max(3);
    let gap = height * 6 / 100;
    let bw = lw * 8 / 10;
    let total = lh + gap + bh;
    let ly = (height.saturating_sub(total) / 2).saturating_sub(height * 3 / 100);
    let l = Layout {
        height, logo, lw, lh, lx: (width - lw) / 2, ly,
        bx: (width - bw) / 2, by: ly + lh + gap, bw, bh,
    };
    draw_logo(&l);
    draw_bar(&l, SHOWN.load(Ordering::Relaxed), 0);
    *LAYOUT.lock() = Some(l);

    static WORK: spin::Once<crate::workqueue::DelayedWork> = spin::Once::new();
    let work = WORK.call_once(|| crate::workqueue::DelayedWork::new("splash", || {
        if animate() { WORK.get().unwrap().queue(FRAME_MS); }
    }));
    work.queue(FRAME_MS);
}

/// Boot progress, in percent: the bar moves there smoothly.
pub fn progress(percent: u32) {
    TARGET.fetch_max(percent.min(100) * 10, Ordering::Relaxed);
}

/// The kernel's part of booting is done: the GUI should take the screen soon.
pub fn done() {
    progress(90);
    DONE_MS.store(crate::task::timer::uptime_ms().max(1), Ordering::Relaxed);
}

/// One animation frame. Returns whether to keep going.
fn animate() -> bool {
    if !active() { return false; }
    let done = DONE_MS.load(Ordering::Relaxed);
    let now = crate::task::timer::uptime_ms();
    if done != 0 && now.saturating_sub(done) > GIVE_UP_MS {
        crate::serial_println!("[splash] nothing took the screen in {} s: showing the console", GIVE_UP_MS / 1000);
        end();
        return false;
    }
    let (target, shown) = (TARGET.load(Ordering::Relaxed), SHOWN.load(Ordering::Relaxed));
    let next = if shown < target { shown + ((target - shown) / 8).max(2).min(target - shown) } else { shown };
    SHOWN.store(next, Ordering::Relaxed);
    let guard = LAYOUT.lock();
    if let Some(l) = guard.as_ref() { draw_bar(l, next, now); }
    true
}

/// Take the splash down and show the console with everything logged so far.
pub fn end() {
    if ACTIVE.swap(false, Ordering::AcqRel) { crate::fbcon::redraw(); }
}

/// A program is taking the screen: stop drawing, but don't draw the console under it.
pub fn end_quietly() { ACTIVE.store(false, Ordering::Release); }

/// For the panic handler (locks may be held; fbcon's were broken already): returns
/// whether the splash was up, i.e. the screen needs clearing.
pub fn end_for_panic() -> bool {
    unsafe { if LAYOUT.is_locked() { LAYOUT.force_unlock(); } }
    ACTIVE.swap(false, Ordering::AcqRel)
}

/// An Esc press while the splash is up shows the log (and is used up).
pub fn key(scancode: u8) -> bool {
    if scancode == 0x01 && active() { end(); true } else { false }
}

fn decode(d: &[u8]) -> (usize, usize, Vec<u32>) {
    assert!(&d[..4] == b"RSPL", "splash: bad logo");
    let w = u16::from_le_bytes([d[4], d[5]]) as usize;
    let h = u16::from_le_bytes([d[6], d[7]]) as usize;
    let mut px = Vec::with_capacity(w * h);
    let mut i = 8;
    let pixel = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    while i < d.len() && px.len() < w * h {
        let n = d[i] as usize;
        i += 1;
        if n < 128 {
            for k in 0..=n { px.push(pixel(i + 4 * k)); }
            i += 4 * (n + 1);
        } else {
            let p = pixel(i);
            for _ in 0..n - 126 { px.push(p); }
            i += 4;
        }
    }
    px.resize(w * h, 0);
    (w, h, px)
}

/// Area-average (box filter) downscale of premultiplied RGBA.
fn scale_down(src: &[u32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(dw * dh);
    for y in 0..dh {
        let (y0, y1) = (y * sh / dh, ((y + 1) * sh).div_ceil(dh).min(sh));
        for x in 0..dw {
            let (x0, x1) = (x * sw / dw, ((x + 1) * sw).div_ceil(dw).min(sw));
            let mut acc = [0u32; 4];
            for sy in y0..y1 {
                for &p in &src[sy * sw + x0..sy * sw + x1] {
                    for (c, a) in acc.iter_mut().enumerate() { *a += p >> (8 * c) & 0xFF; }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)).max(1) as u32;
            out.push((0..4).fold(0, |v, c| v | ((acc[c] + n / 2) / n) << (8 * c)));
        }
    }
    out
}

fn draw_logo(l: &Layout) {
    for y in 0..l.lh {
        let sy = l.ly + y;
        let (br, bg, bb) = background(sy, l.height);
        let row = &l.logo[y * l.lw..(y + 1) * l.lw];
        crate::fbcon::draw_splash_row(sy, l.lx, l.lx + l.lw, |x| {
            let p = row[x - l.lx];
            let inv = 255 - (p >> 24);
            let over = |c: u32, bgc: u32| ((p >> (8 * c) & 0xFF) + (bgc * inv + 127) / 255).min(255) as u8;
            (over(0, br), over(1, bg), over(2, bb))
        });
    }
}

/// The bar: a rounded track, filled to `shown`/1000, with a soft glint sweeping across
/// the filled part (so it visibly lives while a long step runs).
fn draw_bar(l: &Layout, shown: u32, now_ms: u64) {
    const TRACK: (u32, u32, u32) = (0x55, 0x5A, 0x6E);
    const FILL: (u32, u32, u32) = (0xF0, 0x95, 0x5A);
    let r = l.bh as i64 * 8; // radius, in 1/16 pixels
    let (left, right) = ((l.bx as i64) * 16 + r, (l.bx + l.bw) as i64 * 16 - r);
    let fill_end = l.bx as i64 * 16 + l.bw as i64 * 16 * shown as i64 / 1000;
    let gw = l.bh as i64 * 16 * 6; // the glint's half width
    let glint = l.bx as i64 * 16 - gw + (now_ms as i64 % 1600) * (l.bw as i64 * 16 + 2 * gw) / 1600;
    let cy = l.by as i64 * 16 + r;
    for y in l.by..l.by + l.bh {
        let (br, bgg, bb) = background(y, l.height);
        let py = y as i64 * 16 + 8;
        crate::fbcon::draw_splash_row(y, l.bx, l.bx + l.bw, |x| {
            let px = x as i64 * 16 + 8;
            // Distance (1/16 px) from the capsule's centre line, then its coverage.
            let dx = if px < left { left - px } else if px > right { px - right } else { 0 };
            let dy = py - cy;
            let d = isqrt(dx * dx + dy * dy) - r;
            let cover = (8 - d).clamp(0, 16) as u32; // of 16
            // How much of the pixel is filled (anti-aliased edge).
            let f = (fill_end - (px - 8)).clamp(0, 16) as u32;
            let mut c = [0u32; 3];
            for (i, ci) in c.iter_mut().enumerate() {
                let (t, fl) = ([TRACK.0, TRACK.1, TRACK.2][i], [FILL.0, FILL.1, FILL.2][i]);
                *ci = (fl * f + t * (16 - f)) / 16;
            }
            if f > 0 {
                let g = ((gw - (px - glint).abs()).max(0) * 70 / gw) as u32;
                for ci in c.iter_mut() { *ci += (255 - *ci) * g * f / 16 / 255; }
            }
            let bgc = [br, bgg, bb];
            let mix = |i: usize| ((c[i] * cover + bgc[i] * (16 - cover)) / 16) as u8;
            (mix(0), mix(1), mix(2))
        });
    }
}

fn isqrt(v: i64) -> i64 {
    if v <= 0 { return 0; }
    let (mut x, mut y) = (v, (v + 1) / 2);
    while y < x { x = y; y = (x + v / x) / 2; }
    x
}
