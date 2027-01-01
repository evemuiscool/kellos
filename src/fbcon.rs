//! Framebuffer text renderer for the console (`vga.rs` keeps the cell grid).
//!
//! * Font: Terminus 8x16 (PSF1 with a Unicode table, SIL OFL 1.1, see font/), scaled 2x
//!   on screens at least 2560 pixels wide. Cells hold code page 437 bytes like VGA text
//!   mode; they are mapped to glyphs through CP437 -> Unicode -> the font's table.
//! * Any pixel format the bootloader reports: RGB/BGR/grey or arbitrary bit positions,
//!   1-4 bytes per pixel, any stride.
//! * Write-only: `shown` remembers what each cell on screen currently holds, so a flush
//!   draws only cells that differ, and the framebuffer (write-combining once
//!   `remap_wc` ran) is never read back. Scrolling is a redraw from the grid.
use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use crate::vga::{MAX_COLS, MAX_ROWS};
use crate::sync::SpinLock;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// What /dev/fb0 reports and maps: the boot framebuffer.
#[derive(Clone, Copy, Debug)]
pub struct FbInfo {
    pub phys: u64,
    pub width: usize,
    pub height: usize,
    /// Bytes per line.
    pub pitch: usize,
    pub bytes_per_pixel: usize,
    pub format: PixelFormat,
    /// Kernel mapping (write-combining once remapped).
    pub virt: u64,
}

static INFO: SpinLock<Option<FrameBufferInfo>> = SpinLock::new(None);
static PHYS: AtomicU64 = AtomicU64::new(0);
/// The framebuffer is ordinary memory (virtio-gpu): its driver must be told of changes.
static IN_RAM: AtomicBool = AtomicBool::new(false);

/// The framebuffer was drawn on.
pub fn drawn() { if IN_RAM.load(Ordering::Relaxed) { crate::drivers::virtio::gpu::dirty(); } }

pub fn in_ram() -> bool { IN_RAM.load(Ordering::Relaxed) }
/// KD_GRAPHICS: a program owns the screen; the console doesn't draw.
static GRAPHICS: AtomicBool = AtomicBool::new(false);

static FONT_DATA: &[u8] = include_bytes!("font/ter-u16.psf");

/// Code page 437, 0x80..=0xFF (0x00..0x7F are ASCII here; control codes never reach cells).
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// VGA palette (index = VGA color number).
const PALETTE: [(u8, u8, u8); 16] = [
    (0x00, 0x00, 0x00), (0x00, 0x00, 0xAA), (0x00, 0xAA, 0x00), (0x00, 0xAA, 0xAA),
    (0xAA, 0x00, 0x00), (0xAA, 0x00, 0xAA), (0xAA, 0x55, 0x00), (0xAA, 0xAA, 0xAA),
    (0x55, 0x55, 0x55), (0x55, 0x55, 0xFF), (0x55, 0xFF, 0x55), (0x55, 0xFF, 0xFF),
    (0xFF, 0x55, 0x55), (0xFF, 0x55, 0xFF), (0xFF, 0xFF, 0x55), (0xFF, 0xFF, 0xFF),
];

struct Font {
    glyphs: &'static [u8],
    bytes_per_glyph: usize,
    bytes_per_row: usize,
    width: usize,
    height: usize,
    /// CP437 byte -> glyph index.
    map: [u16; 256],
}

impl Font {
    fn parse(d: &'static [u8]) -> Font {
        // (glyph count, height, width, header size, unicode table offset if any)
        let (count, height, width, hdr, utab) = if d[0] == 0x36 && d[1] == 0x04 {
            let mode = d[2];
            let count = if mode & 1 != 0 { 512 } else { 256 };
            let h = d[3] as usize;
            (count, h, 8, 4, if mode & 0x06 != 0 { Some(4 + count * h) } else { None })
        } else if d[0..4] == [0x72, 0xb5, 0x4a, 0x86] {
            let u = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as usize;
            let (hdr, flags, count, bpg, h, w) = (u(8), u(12), u(16), u(20), u(24), u(28));
            assert_eq!(bpg, h * w.div_ceil(8), "odd PSF2 glyph size");
            (count, h, w, hdr, if flags & 1 != 0 { Some(hdr + count * bpg) } else { None })
        } else {
            panic!("console font is not PSF1/PSF2");
        };
        let bpr = width.div_ceil(8);
        let mut f = Font {
            glyphs: &d[hdr..hdr + count * height * bpr], bytes_per_glyph: height * bpr, bytes_per_row: bpr,
            width, height, map: [0; 256],
        };
        // Unicode -> glyph, for the code points CP437 needs.
        let mut want = [0u32; 256];
        for (i, w) in want.iter_mut().enumerate().take(0x80) { *w = i as u32; }
        for (i, ch) in CP437_HIGH.chars().enumerate() { want[0x80 + i] = ch as u32; }
        let mut found = [u16::MAX; 256];
        if let Some(mut o) = utab {
            let psf1 = d[0] == 0x36;
            let mut glyph = 0u16;
            while o < d.len() && (glyph as usize) < count {
                // PSF1: u16 entries, 0xFFFF ends a glyph, 0xFFFE starts sequences.
                // PSF2: UTF-8, 0xFF ends a glyph, 0xFE starts sequences.
                let (cp, len, end, seq) = if psf1 {
                    let v = u16::from_le_bytes([d[o], d[o + 1]]);
                    (v as u32, 2, v == 0xFFFF, v == 0xFFFE)
                } else {
                    let b = d[o];
                    let n = match b { 0..=0x7F => 1, 0xC0..=0xDF => 2, 0xE0..=0xEF => 3, 0xF0..=0xF7 => 4, _ => 1 };
                    let cp = core::str::from_utf8(&d[o..(o + n).min(d.len())]).ok().and_then(|s| s.chars().next()).map(|c| c as u32).unwrap_or(0);
                    (cp, n, b == 0xFF, b == 0xFE)
                };
                o += len;
                if end { glyph += 1; continue; }
                if seq {
                    // Skip combining sequences up to the glyph terminator.
                    while o < d.len() && !(if psf1 { d[o] == 0xFF && d[o + 1] == 0xFF } else { d[o] == 0xFF }) { o += if psf1 { 2 } else { 1 }; }
                    continue;
                }
                for (i, &w) in want.iter().enumerate() {
                    if w == cp && found[i] == u16::MAX { found[i] = glyph; }
                }
            }
        }
        let fallback = if found[b'?' as usize] != u16::MAX { found[b'?' as usize] } else { b'?' as u16 };
        for i in 0..256 {
            f.map[i] = if found[i] != u16::MAX { found[i] } else if utab.is_none() { i as u16 } else { fallback };
        }
        f
    }
}

struct Fb {
    base: u64,
    pitch: usize,
    bpp: usize,
    width: usize,
    height: usize,
    scale: usize,
    palette: [u32; 16],
    font: Font,
    info: FrameBufferInfo,
}

struct State {
    fb: Option<Fb>,
    /// What each cell on screen shows (cell | SHOWN [| CURSOR]), 0 = unknown.
    shown: [u32; MAX_COLS * MAX_ROWS],
    shown_cursor: Option<(usize, usize)>,
}
const SHOWN: u32 = 1 << 16;
const CURSOR: u32 = 1 << 17;

/// Statically allocated (the `shown` array is 128 KiB): no heap needed, so the console
/// works from the first instruction of the kernel.
static FB: SpinLock<State> = SpinLock::new(State { fb: None, shown: [0; MAX_COLS * MAX_ROWS], shown_cursor: None });

fn pixel_value(info: &FrameBufferInfo, (r, g, b): (u8, u8, u8)) -> u32 {
    let (r, g, b) = (r as u32, g as u32, b as u32);
    match info.pixel_format {
        PixelFormat::Rgb => r | g << 8 | b << 16,
        PixelFormat::Bgr => b | g << 8 | r << 16,
        PixelFormat::U8 => (r * 77 + g * 150 + b * 29) >> 8,
        PixelFormat::Unknown { red_position, green_position, blue_position } => {
            r << red_position | g << green_position | b << blue_position
        }
        _ => b | g << 8 | r << 16,
    }
}

/// Take over the framebuffer at `virt` and clear it. Returns the grid size (columns,
/// rows) that fits.
pub fn init(virt: u64, info: FrameBufferInfo) -> (usize, usize) {
    let font = Font::parse(FONT_DATA);
    let scale = if info.width >= 2560 { 2 } else { 1 };
    let mut palette = [0u32; 16];
    for (i, p) in palette.iter_mut().enumerate() { *p = pixel_value(&info, PALETTE[i]); }
    let cols = (info.width / (font.width * scale)).min(MAX_COLS);
    let rows = (info.height / (font.height * scale)).min(MAX_ROWS);
    let fb = Fb {
        base: virt, pitch: info.stride * info.bytes_per_pixel, bpp: info.bytes_per_pixel,
        width: info.width, height: info.height, scale, palette, font, info,
    };
    // Clear the whole screen once (margins included).
    for y in 0..fb.height {
        for x in 0..fb.width { fb.put_pixel(x, y, palette[0]); }
    }
    crate::serial_println!("[fbcon] {}x{} {:?}, {} B/pixel, stride {}: {}x{} cells (font {}x{} x{})",
        info.width, info.height, info.pixel_format, info.bytes_per_pixel, info.stride, cols, rows,
        fb.font.width, fb.font.height, scale);
    let mut st = FB.lock();
    st.fb = Some(fb);
    st.shown.fill(0);
    st.shown_cursor = None;
    *INFO.lock() = Some(info);
    (cols, rows)
}

// ---------------- moving to a display driver's framebuffer ----------------

/// The boot framebuffer (mapping, physical address, format) while `detach`ed.
static DETACHED: SpinLock<Option<(u64, u64, FrameBufferInfo)>> = SpinLock::new(None);

/// A driver takes over the device whose memory is `[base, base + len)`: if the console's
/// framebuffer is in it, stop drawing there. What is printed until `attach` or `restore`
/// goes to the grid (and the serial console). True if it was.
pub fn detach(base: u64, len: u64) -> bool {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let _w = crate::vga::WRITER.lock(); // nothing is being drawn
        let phys = PHYS.load(Ordering::Relaxed);
        if phys == 0 || phys < base || phys - base >= len { return false; }
        let Some(fb) = FB.lock().fb.take() else { return false };
        PHYS.store(0, Ordering::Relaxed);
        *INFO.lock() = None;
        *DETACHED.lock() = Some((fb.base, phys, fb.info));
        true
    })
}

/// The driver that made the console `detach` failed: draw on the old framebuffer again.
pub fn restore() {
    let Some((virt, phys, info)) = x86_64::instructions::interrupts::without_interrupts(|| DETACHED.lock().take()) else { return };
    if !present() { switch_to(virt, phys, info, false); }
}

/// Draw on (and offer as /dev/fb0) a 32-bit XRGB framebuffer in device memory.
pub fn attach(phys: u64, width: usize, height: usize, pitch: usize) -> Result<(), &'static str> {
    if width == 0 || height == 0 || pitch < width * 4 || pitch % 4 != 0 { return Err("bad geometry"); }
    let virt = crate::vmm::ioremap(phys, (pitch * height) as u64, crate::pat::CacheType::WriteCombining)?;
    x86_64::instructions::interrupts::without_interrupts(|| *DETACHED.lock() = None);
    switch_to(virt, phys, FrameBufferInfo {
        byte_len: pitch * height, width, height, pixel_format: PixelFormat::Bgr, bytes_per_pixel: 4, stride: pitch / 4,
    }, false);
    Ok(())
}

/// Draw on a 32-bit XRGB framebuffer in ordinary memory (contiguous, never freed), which
/// a driver copies to the screen when told (`drawn`).
pub fn attach_ram(virt: u64, phys: u64, width: usize, height: usize) {
    x86_64::instructions::interrupts::without_interrupts(|| *DETACHED.lock() = None);
    switch_to(virt, phys, FrameBufferInfo {
        byte_len: width * height * 4, width, height, pixel_format: PixelFormat::Bgr, bytes_per_pixel: 4, stride: width,
    }, true);
    drawn();
}

fn switch_to(virt: u64, phys: u64, info: FrameBufferInfo, ram: bool) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = crate::vga::WRITER.lock();
        IN_RAM.store(ram, Ordering::Relaxed);
        let (cols, rows) = init(virt, info);
        set_phys(phys);
        w.attach(crate::vga::Backend::Framebuffer, cols, rows);
        w.flush();
    });
    if crate::splash::active() {
        crate::splash::begin();
        crate::splash::show_logo();
    }
}

/// Record where the framebuffer is in physical memory (for /dev/fb0).
pub fn set_phys(phys: u64) { PHYS.store(phys, Ordering::Relaxed); }

/// The framebuffer, if there is one and its physical address is known.
pub fn info() -> Option<FbInfo> {
    let phys = PHYS.load(Ordering::Relaxed);
    if phys == 0 { return None; }
    let i = (*INFO.lock())?;
    let virt = FB.lock().fb.as_ref()?.base;
    Some(FbInfo { phys, width: i.width, height: i.height, pitch: i.stride * i.bytes_per_pixel,
                  bytes_per_pixel: i.bytes_per_pixel, format: i.pixel_format, virt })
}

/// KDSETMODE: in graphics mode the console stops drawing (a program has the screen);
/// back in text mode it redraws everything.
pub fn set_graphics(on: bool) {
    if on { crate::splash::end_quietly(); } // the program draws over it
    let was = GRAPHICS.swap(on, Ordering::AcqRel);
    if was && !on { redraw(); }
}

/// Clear the whole screen (the margins around the cell grid too) and redraw the
/// console: after graphics mode or the splash.
pub fn redraw() {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = crate::vga::WRITER.lock();
        {
            let mut st = FB.lock();
            if let Some(fb) = st.fb.as_ref() {
                for y in 0..fb.height { for x in 0..fb.width { fb.put_pixel(x, y, fb.palette[0]); } }
            }
            st.shown.fill(0);
            st.shown_cursor = None;
        }
        w.invalidate();
        w.flush();
    });
    drawn();
}

/// The framebuffer's size in pixels, if there is one.
pub fn screen_size() -> Option<(usize, usize)> {
    FB.lock().fb.as_ref().map(|f| (f.width, f.height))
}

/// The boot splash: draw pixels `x0..x1` of row `y` straight onto the screen, colour
/// `f(x)` each, while the splash is up. Checked under the lock `redraw` takes, so once
/// the splash has ended (and the console was drawn) nothing of it is drawn any more.
pub fn draw_splash_row(y: usize, x0: usize, x1: usize, mut f: impl FnMut(usize) -> (u8, u8, u8)) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let st = FB.lock();
        let Some(fb) = st.fb.as_ref() else { return };
        if graphics() || !crate::splash::active() || y >= fb.height { return; }
        for x in x0..x1.min(fb.width) { fb.put_pixel(x, y, pixel_value(&fb.info, f(x))); }
    });
    drawn();
}

pub fn graphics() -> bool { GRAPHICS.load(Ordering::Acquire) }

/// Point the renderer at another mapping of the same framebuffer (the WC ioremap).
pub fn set_base(virt: u64) {
    if let Some(fb) = FB.lock().fb.as_mut() { fb.base = virt; }
}

/// A framebuffer console is set up.
pub fn present() -> bool { FB.lock().fb.is_some() }

/// The current mapping's address and size in bytes.
pub fn mapping() -> Option<(u64, usize)> {
    FB.lock().fb.as_ref().map(|f| (f.base, f.pitch * f.height))
}

/// Used by the panic handler: the panicking code may hold the lock.
///
/// # Safety
/// Only when nothing else can run any more.
pub unsafe fn force_unlock() { if FB.is_locked() { unsafe { FB.force_unlock() } } }

impl Fb {
    #[inline]
    fn put_pixel(&self, x: usize, y: usize, v: u32) {
        let p = (self.base as usize + y * self.pitch + x * self.bpp) as *mut u8;
        unsafe {
            match self.bpp {
                4 => (p as *mut u32).write_volatile(v),
                3 => { p.write_volatile(v as u8); p.add(1).write_volatile((v >> 8) as u8); p.add(2).write_volatile((v >> 16) as u8); }
                2 => (p as *mut u16).write_volatile(v as u16),
                _ => p.write_volatile(v as u8),
            }
        }
    }

    fn draw_cell(&self, row: usize, col: usize, cell: u16, cursor: bool) {
        let attr = (cell >> 8) as usize;
        let (fg, bg) = (self.palette[attr & 0xF], self.palette[(attr >> 4) & 0xF]);
        let f = &self.font;
        let g = f.map[(cell & 0xFF) as usize] as usize;
        let glyph = &f.glyphs[g * f.bytes_per_glyph..(g + 1) * f.bytes_per_glyph];
        let (cw, ch) = (f.width * self.scale, f.height * self.scale);
        let (x0, y0) = (col * cw, row * ch);
        for y in 0..ch {
            let gy = y / self.scale;
            let line = &glyph[gy * f.bytes_per_row..(gy + 1) * f.bytes_per_row];
            let underline = cursor && gy + 2 >= f.height;
            for x in 0..cw {
                let gx = x / self.scale;
                let on = underline || line[gx / 8] & (0x80 >> (gx % 8)) != 0;
                self.put_pixel(x0 + x, y0 + y, if on { fg } else { bg });
            }
        }
    }
}

/// Draw the cells of dirty rows that changed, plus the old and new cursor cells.
pub fn render(cells: &[u16], stride: usize, dirty: &mut [bool], width: usize, cursor: Option<(usize, usize)>) {
    // In graphics mode or under the boot splash rows stay dirty: they are drawn when
    // the console is shown again.
    if graphics() || crate::splash::active() { return; }
    let mut guard = FB.lock();
    let st = &mut *guard;
    let Some(fb) = st.fb.as_ref() else { return };
    if st.shown_cursor != cursor {
        for (r, c) in [st.shown_cursor, cursor].into_iter().flatten() {
            if r < dirty.len() { st.shown[r * MAX_COLS + c] = 0; dirty[r] = true; }
        }
    }
    let mut any = false;
    for (r, d) in dirty.iter_mut().enumerate() {
        if !*d { continue; }
        *d = false;
        any = true;
        for c in 0..width {
            let cell = cells[r * stride + c];
            let i = r * MAX_COLS + c;
            let is_cursor = cursor == Some((r, c));
            let want = cell as u32 | SHOWN | if is_cursor { CURSOR } else { 0 };
            if st.shown[i] != want {
                fb.draw_cell(r, c, cell, is_cursor);
                st.shown[i] = want;
            }
        }
    }
    st.shown_cursor = cursor;
    drop(guard);
    if any { drawn(); }
}
