//! The VGA text console as a VT100/ANSI terminal (enough of xterm's dialect for
//! BusyBox's line editor, vi, less and top), plus print!/println! for the kernel.
//!
//! Row 0 belongs to the status bar; the terminal is rows 1..25 (24 x 80).
//! Supported: cursor movement and addressing, erase in line/display, insert/delete
//! lines and characters, scroll regions, SGR colors (16 colors, bold, reverse),
//! save/restore cursor, the alternate screen (?1049), cursor visibility (?25), cursor
//! position and device attribute reports, deferred autowrap like real terminals.
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;
use lazy_static::lazy_static;
use spin::Mutex;
use x86_64::instructions::port::Port;

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Color {
    Black = 0, Blue = 1, Green = 2, Cyan = 3, Red = 4, Magenta = 5, Brown = 6, LightGray = 7,
    DarkGray = 8, LightBlue = 9, LightGreen = 10, LightCyan = 11, LightRed = 12, Pink = 13, Yellow = 14, White = 15,
}

const fn color_code(fg: Color, bg: Color) -> u8 { (bg as u8) << 4 | fg as u8 }

pub const HEIGHT: usize = 25;
pub const WIDTH: usize = 80;
/// Terminal rows (everything below the status bar).
pub const ROWS: usize = HEIGHT - 1;
const BUFFER: *mut u16 = 0xb8000 as *mut u16;
/// ANSI color number -> VGA color number.
const ANSI_TO_VGA: [u8; 8] = [0, 4, 2, 6, 1, 5, 3, 7];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parse { Normal, Esc, Csi, Skip1 }

pub struct Writer {
    row: usize,
    col: usize,
    wrap_pending: bool,
    default_fg: u8,
    default_bg: u8,
    fg: u8,
    bg: u8,
    bold: bool,
    reverse: bool,
    top: usize,
    bottom: usize,
    saved: (usize, usize),
    state: Parse,
    params: [u16; 16],
    nparams: usize,
    private: bool,
    cursor_visible: bool,
    alt_saved: Option<(Box<[u16]>, usize, usize)>,
    /// Bytes the terminal sends back (cursor position reports), for the tty to inject.
    pub responses: Vec<u8>,
}

impl Writer {
    fn put(row: usize, col: usize, cell: u16) {
        unsafe { BUFFER.add(row * WIDTH + col).write_volatile(cell) }
    }
    pub fn get(row: usize, col: usize) -> u16 {
        unsafe { BUFFER.add(row * WIDTH + col).read_volatile() }
    }
    /// Terminal row -> screen row.
    fn cell(&self, r: usize, c: usize, v: u16) { Self::put(r + 1, c, v) }
    fn cell_get(&self, r: usize, c: usize) -> u16 { Self::get(r + 1, c) }

    fn attr(&self) -> u8 {
        let fg = self.fg | if self.bold { 8 } else { 0 };
        let (f, b) = if self.reverse { (self.bg, fg & 7) } else { (fg, self.bg) };
        (b & 7) << 4 | f
    }
    fn blank(&self) -> u16 { (self.attr() as u16) << 8 | b' ' as u16 }

    pub fn row(&self) -> usize { self.row + 1 }

    // ---------------- primitives ----------------

    fn scroll_up(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for r in top..=bottom {
            for c in 0..WIDTH {
                let v = if r + n <= bottom { self.cell_get(r + n, c) } else { self.blank() };
                self.cell(r, c, v);
            }
        }
    }

    fn scroll_down(&mut self, top: usize, bottom: usize, n: usize) {
        let n = n.min(bottom + 1 - top);
        for r in (top..=bottom).rev() {
            for c in 0..WIDTH {
                let v = if r >= top + n { self.cell_get(r - n, c) } else { self.blank() };
                self.cell(r, c, v);
            }
        }
    }

    fn line_feed(&mut self) {
        if self.row == self.bottom { self.scroll_up(self.top, self.bottom, 1); }
        else if self.row < ROWS - 1 { self.row += 1; }
    }

    fn erase(&mut self, r: usize, from: usize, to: usize) {
        for c in from..to.min(WIDTH) { self.cell(r, c, self.blank()); }
    }

    fn print_char(&mut self, b: u8) {
        if self.wrap_pending {
            self.wrap_pending = false;
            self.col = 0;
            self.line_feed();
        }
        self.cell(self.row, self.col, (self.attr() as u16) << 8 | b as u16);
        if self.col == WIDTH - 1 { self.wrap_pending = true; } else { self.col += 1; }
    }

    // ---------------- the escape-sequence parser ----------------

    pub fn feed(&mut self, b: u8) {
        match self.state {
            Parse::Normal => match b {
                0x1b => self.state = Parse::Esc,
                b'\n' | 0x0b | 0x0c => { self.col = 0; self.wrap_pending = false; self.line_feed(); } // \n implies \r (ONLCR)
                b'\r' => { self.col = 0; self.wrap_pending = false; }
                0x08 => { self.wrap_pending = false; self.col = self.col.saturating_sub(1); }
                b'\t' => { self.col = ((self.col / 8 + 1) * 8).min(WIDTH - 1); }
                0x07 | 0x00 | 0x0e | 0x0f => {}
                0x20..=0x7e => self.print_char(b),
                0x80..=0xbf => {} // UTF-8 continuation bytes: the lead byte already drew a box
                _ => self.print_char(0xfe), // ■ for what code page 437 can't show
            },
            Parse::Esc => {
                self.state = Parse::Normal;
                match b {
                    b'[' => { self.state = Parse::Csi; self.params = [0; 16]; self.nparams = 0; self.private = false; }
                    b'7' => self.saved = (self.row, self.col),
                    b'8' => { (self.row, self.col) = self.saved; self.wrap_pending = false; }
                    b'M' => { if self.row == self.top { self.scroll_down(self.top, self.bottom, 1) } else { self.row = self.row.saturating_sub(1) } }
                    b'D' => self.line_feed(),
                    b'E' => { self.col = 0; self.line_feed(); }
                    b'c' => self.reset(),
                    b'(' | b')' | b'#' => self.state = Parse::Skip1,
                    _ => {} // = > (keypad modes) and others: ignore
                }
            }
            Parse::Skip1 => self.state = Parse::Normal,
            Parse::Csi => match b {
                b'0'..=b'9' => {
                    if self.nparams == 0 { self.nparams = 1; }
                    let p = &mut self.params[self.nparams - 1];
                    *p = p.saturating_mul(10).saturating_add((b - b'0') as u16);
                }
                b';' => { if self.nparams == 0 { self.nparams = 1; } if self.nparams < 16 { self.nparams += 1; } }
                b'?' | b'>' | b'=' => self.private = true,
                0x40..=0x7e => { self.state = Parse::Normal; self.csi(b); }
                _ => {} // intermediate bytes
            },
        }
    }

    fn p(&self, i: usize, default: usize) -> usize {
        let v = if i < self.nparams { self.params[i] as usize } else { 0 };
        if v == 0 { default } else { v }
    }

    fn csi(&mut self, cmd: u8) {
        let n = self.p(0, 1);
        if cmd != b'm' { self.wrap_pending = false; }
        match cmd {
            b'A' => self.row = self.row.saturating_sub(n).max(if self.row >= self.top { self.top } else { 0 }),
            b'B' => self.row = (self.row + n).min(if self.row <= self.bottom { self.bottom } else { ROWS - 1 }),
            b'C' => self.col = (self.col + n).min(WIDTH - 1),
            b'D' => self.col = self.col.saturating_sub(n),
            b'E' => { self.row = (self.row + n).min(ROWS - 1); self.col = 0; }
            b'F' => { self.row = self.row.saturating_sub(n); self.col = 0; }
            b'G' | b'`' => self.col = (n - 1).min(WIDTH - 1),
            b'd' => self.row = (n - 1).min(ROWS - 1),
            b'H' | b'f' => { self.row = (self.p(0, 1) - 1).min(ROWS - 1); self.col = (self.p(1, 1) - 1).min(WIDTH - 1); }
            b'J' => match self.p(0, 0) {
                0 => { self.erase(self.row, self.col, WIDTH); for r in self.row + 1..ROWS { self.erase(r, 0, WIDTH); } }
                1 => { for r in 0..self.row { self.erase(r, 0, WIDTH); } self.erase(self.row, 0, self.col + 1); }
                _ => for r in 0..ROWS { self.erase(r, 0, WIDTH); },
            },
            b'K' => match self.p(0, 0) {
                0 => self.erase(self.row, self.col, WIDTH),
                1 => self.erase(self.row, 0, self.col + 1),
                _ => self.erase(self.row, 0, WIDTH),
            },
            b'L' => if (self.top..=self.bottom).contains(&self.row) { self.scroll_down(self.row, self.bottom, n) },
            b'M' => if (self.top..=self.bottom).contains(&self.row) { self.scroll_up(self.row, self.bottom, n) },
            b'S' => self.scroll_up(self.top, self.bottom, n),
            b'T' => self.scroll_down(self.top, self.bottom, n),
            b'P' => {
                for c in self.col..WIDTH {
                    let v = if c + n < WIDTH { self.cell_get(self.row, c + n) } else { self.blank() };
                    self.cell(self.row, c, v);
                }
            }
            b'@' => {
                for c in (self.col..WIDTH).rev() {
                    let v = if c >= self.col + n { self.cell_get(self.row, c - n) } else { self.blank() };
                    self.cell(self.row, c, v);
                }
            }
            b'X' => self.erase(self.row, self.col, self.col + n),
            b'r' => {
                let (t, b) = (self.p(0, 1) - 1, self.p(1, ROWS) - 1);
                if t < b && b < ROWS { self.top = t; self.bottom = b; }
                self.row = 0; self.col = 0;
            }
            b's' => self.saved = (self.row, self.col),
            b'u' => (self.row, self.col) = self.saved,
            b'm' => self.sgr(),
            b'n' => match self.p(0, 0) {
                6 => {
                    let r = alloc::format!("\x1b[{};{}R", self.row + 1, self.col + 1);
                    self.responses.extend_from_slice(r.as_bytes());
                }
                5 => self.responses.extend_from_slice(b"\x1b[0n"),
                _ => {}
            },
            b'c' if !self.private => self.responses.extend_from_slice(b"\x1b[?6c"), // "I'm a VT102"
            b'h' | b'l' if self.private => {
                let on = cmd == b'h';
                for i in 0..self.nparams.max(1) {
                    match self.params[i] {
                        25 => { self.cursor_visible = on; }
                        47 | 1047 | 1049 => self.alt_screen(on),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn sgr(&mut self) {
        let mut i = 0;
        let count = self.nparams.max(1);
        while i < count {
            let v = self.params[i];
            match v {
                0 => { self.fg = self.default_fg; self.bg = self.default_bg; self.bold = false; self.reverse = false; }
                1 => self.bold = true,
                7 => self.reverse = true,
                22 => self.bold = false,
                27 => self.reverse = false,
                30..=37 => self.fg = ANSI_TO_VGA[(v - 30) as usize],
                39 => self.fg = self.default_fg,
                40..=47 => self.bg = ANSI_TO_VGA[(v - 40) as usize],
                49 => self.bg = self.default_bg,
                90..=97 => self.fg = ANSI_TO_VGA[(v - 90) as usize] | 8,
                100..=107 => self.bg = ANSI_TO_VGA[(v - 100) as usize],
                38 | 48 => {
                    // 256-color (38;5;n) or truecolor (38;2;r;g;b): approximate / skip.
                    if i + 2 < count && self.params[i + 1] == 5 {
                        let n = self.params[i + 2];
                        if n < 16 {
                            let c = ANSI_TO_VGA[(n % 8) as usize] | if n >= 8 { 8 } else { 0 };
                            if v == 38 { self.fg = c } else { self.bg = c & 7 }
                        }
                        i += 2;
                    } else if i + 1 < count && self.params[i + 1] == 2 {
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn alt_screen(&mut self, on: bool) {
        if on && self.alt_saved.is_none() {
            let mut buf = alloc::vec![0u16; ROWS * WIDTH].into_boxed_slice();
            for r in 0..ROWS { for c in 0..WIDTH { buf[r * WIDTH + c] = self.cell_get(r, c); } }
            self.alt_saved = Some((buf, self.row, self.col));
            for r in 0..ROWS { self.erase(r, 0, WIDTH); }
        } else if !on {
            if let Some((buf, r0, c0)) = self.alt_saved.take() {
                for r in 0..ROWS { for c in 0..WIDTH { self.cell(r, c, buf[r * WIDTH + c]); } }
                self.row = r0; self.col = c0;
            }
        }
    }

    fn reset(&mut self) {
        self.fg = self.default_fg; self.bg = self.default_bg; self.bold = false; self.reverse = false;
        self.top = 0; self.bottom = ROWS - 1; self.cursor_visible = true;
        for r in 0..ROWS { self.erase(r, 0, WIDTH); }
        self.row = 0; self.col = 0; self.wrap_pending = false;
    }

    /// Move the blinking hardware cursor to where the terminal cursor is.
    pub fn update_hw_cursor(&self) {
        unsafe {
            let mut idx = Port::<u8>::new(0x3D4);
            let mut data = Port::<u8>::new(0x3D5);
            if !self.cursor_visible {
                idx.write(0x0A); data.write(0x20);
                return;
            }
            idx.write(0x0A); data.write(13); // cursor: scanlines 13..14 (an underline)
            idx.write(0x0B); data.write(14);
            let pos = ((self.row + 1) * WIDTH + self.col.min(WIDTH - 1)) as u16;
            idx.write(0x0F); data.write(pos as u8);
            idx.write(0x0E); data.write((pos >> 8) as u8);
        }
    }

    // ---------------- kernel-facing API ----------------

    pub fn write_byte(&mut self, byte: u8) { self.feed(byte) }

    pub fn write_string(&mut self, s: &str) {
        for byte in s.bytes() { self.feed(byte); }
        self.update_hw_cursor();
    }

    /// Default colors (what SGR 0 returns to).
    pub fn set_color(&mut self, fg: Color, bg: Color) {
        self.default_fg = fg as u8; self.default_bg = bg as u8;
        self.fg = fg as u8; self.bg = bg as u8;
    }

    /// Write text at a fixed screen position without moving the cursor (the status bar).
    pub fn write_at(&mut self, row: usize, col: usize, text: &str, fg: Color, bg: Color) {
        let color = color_code(fg, bg) as u16;
        for (i, b) in text.bytes().enumerate().take(WIDTH.saturating_sub(col)) {
            Self::put(row, col + i, color << 8 | b as u16);
        }
    }

    pub fn disable_hw_cursor(&mut self) { self.cursor_visible = false; self.update_hw_cursor(); }

    pub fn clear_screen(&mut self) {
        for r in 0..ROWS { self.erase(r, 0, WIDTH); }
        self.row = 0; self.col = 0;
        self.cursor_visible = true;
        self.update_hw_cursor();
    }
}

impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result { self.write_string(s); Ok(()) }
}

lazy_static! {
    pub static ref WRITER: Mutex<Writer> = Mutex::new(Writer {
        row: 0, col: 0, wrap_pending: false,
        default_fg: Color::LightGreen as u8, default_bg: 0, fg: Color::LightGreen as u8, bg: 0,
        bold: false, reverse: false, top: 0, bottom: ROWS - 1, saved: (0, 0),
        state: Parse::Normal, params: [0; 16], nparams: 0, private: false, cursor_visible: true,
        alt_saved: None, responses: Vec::new(),
    });
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::vga::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    // Disable interrupts while holding the lock, or an interrupt handler that
    // also prints would deadlock spinning on a lock we already hold.
    x86_64::instructions::interrupts::without_interrupts(|| {
        WRITER.lock().write_fmt(args).unwrap();
    });
}

/// Terminal output from user programs (escape sequences interpreted). Returns any
/// reply the terminal generated (e.g. a cursor position report) for the tty input.
pub fn print_bytes(bytes: &[u8]) -> Vec<u8> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = WRITER.lock();
        for &b in bytes { w.feed(b); }
        w.update_hw_cursor();
        core::mem::take(&mut w.responses)
    })
}

#[test_case]
fn println_does_not_panic() {
    println!("test output");
}

#[test_case]
fn println_lands_on_screen() {
    use core::fmt::Write;
    let s = "Some test string that fits on a single line";
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut w = WRITER.lock();
        write!(w, "\n{}", s).unwrap();
        let row = w.row();
        for (i, c) in s.chars().enumerate() {
            assert_eq!(char::from(Writer::get(row, i) as u8), c);
        }
        writeln!(w).unwrap();
    });
}

#[test_case]
fn escape_sequences() {
    // (No heap in this test kernel, so no cursor-report check here: see tests/terminal.rs.)
    // Clear, move to row 3 col 5, write in reverse video, then insert a char before it.
    print_bytes(b"\x1b[2J\x1b[3;5H\x1b[7mX\x1b[0m");
    assert_eq!(char::from(Writer::get(3, 4) as u8), 'X');
    assert_eq!(Writer::get(3, 4) >> 8, 0x20); // reversed light green on black: black on green
    print_bytes(b"\x1b[3;5H\x1b[@Y");
    assert_eq!(char::from(Writer::get(3, 4) as u8), 'Y');
    assert_eq!(char::from(Writer::get(3, 5) as u8), 'X');
    print_bytes(b"\x1b[2J\x1b[H");
}
