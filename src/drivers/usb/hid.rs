//! USB HID boot-protocol keyboards -> the PS/2 key path, and through it (drivers/input/
//! kbd.rs, one decoder per keyboard) /dev/input/eventN.
//!
//! A boot keyboard reports 8 bytes: modifier bits, a reserved byte, and up to six usage
//! IDs of keys held down. Comparing each report with the previous one gives key-down /
//! key-up events, which are turned into the scancode-set-1 bytes a PS/2 keyboard (with
//! the 8042's translation) would send and fed to `keyboard::feed_scancode`. So the tty,
//! termios, Ctrl+C and the shell can't tell the difference.
//!
//! USB keyboards don't repeat keys themselves (PS/2 ones do), so the last key pressed
//! repeats from the timer tick: after 500 ms, then every 30 ms, like Linux's defaults.
//!
//! USB HID boot-protocol mice -> the input layer (drivers/input: /dev/input/eventN and
//! /dev/input/mice). A boot mouse report is: buttons (bit 0 left, 1 right, 2 middle;
//! bits 3, 4 side/extra on mice that have them), X and Y movement (signed bytes, +Y
//! down), and on most mice a fourth byte, the wheel (signed, + away from the user).
//! Like Linux's usbmouse driver, the fourth byte is taken as the wheel when it's there;
//! further bytes are vendor-specific and ignored. That's only the fallback: mice whose
//! report descriptor parses run in report protocol (`MouseLayout`, below), since many
//! send no wheel in boot protocol.
use crate::drivers::input::{self, InputId, MouseReport};
use crate::interrupts::IRQ_NONE;
use crate::task::keyboard::feed_scancode;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// HID usage (0x04..=0x65) -> set-1 make code; 0x100 marks an E0-prefixed code.
const USAGE: [u16; 0x66] = {
    let mut t = [0u16; 0x66];
    let letters = [0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
                   0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C];
    let mut i = 0;
    while i < 26 { t[0x04 + i] = letters[i]; i += 1; }
    // 1..9, 0
    let mut i = 0;
    while i < 10 { t[0x1E + i] = 0x02 + i as u16; i += 1; }
    t[0x28] = 0x1C; t[0x29] = 0x01; t[0x2A] = 0x0E; t[0x2B] = 0x0F; t[0x2C] = 0x39;
    t[0x2D] = 0x0C; t[0x2E] = 0x0D; t[0x2F] = 0x1A; t[0x30] = 0x1B; t[0x31] = 0x2B;
    t[0x32] = 0x2B; t[0x33] = 0x27; t[0x34] = 0x28; t[0x35] = 0x29; t[0x36] = 0x33;
    t[0x37] = 0x34; t[0x38] = 0x35; t[0x39] = 0x3A;
    // F1..F10, F11, F12
    let mut i = 0;
    while i < 10 { t[0x3A + i] = 0x3B + i as u16; i += 1; }
    t[0x44] = 0x57; t[0x45] = 0x58;
    t[0x46] = 0x137; t[0x47] = 0x46; // PrintScreen (simplified: E0 37), ScrollLock
    t[0x49] = 0x152; t[0x4A] = 0x147; t[0x4B] = 0x149; t[0x4C] = 0x153; t[0x4D] = 0x14F;
    t[0x4E] = 0x151; t[0x4F] = 0x14D; t[0x50] = 0x14B; t[0x51] = 0x150; t[0x52] = 0x148;
    t[0x53] = 0x45; t[0x54] = 0x135; t[0x55] = 0x37; t[0x56] = 0x4A; t[0x57] = 0x4E;
    t[0x58] = 0x11C; t[0x59] = 0x4F; t[0x5A] = 0x50; t[0x5B] = 0x51; t[0x5C] = 0x4B;
    t[0x5D] = 0x4C; t[0x5E] = 0x4D; t[0x5F] = 0x47; t[0x60] = 0x48; t[0x61] = 0x49;
    t[0x62] = 0x52; t[0x63] = 0x53; t[0x64] = 0x56; t[0x65] = 0x15D;
    t
};

/// Modifier bit -> set-1 code: LCtrl LShift LAlt LGUI RCtrl RShift RAlt RGUI.
const MODIFIERS: [u16; 8] = [0x1D, 0x2A, 0x38, 0x15B, 0x11D, 0x36, 0x138, 0x15C];

pub fn usage_to_set1(usage: u8) -> Option<u16> {
    USAGE.get(usage as usize).copied().filter(|&c| c != 0)
}

/// Emit make (or break) bytes for a set-1 code from the tables.
fn emit(code: u16, make: bool, out: &mut impl FnMut(u8) -> u8) -> u8 {
    let mut action = IRQ_NONE;
    if code & 0x100 != 0 { action |= out(0xE0); }
    action | out((code as u8 & 0x7F) | if make { 0 } else { 0x80 })
}

/// Compare a new boot report with the previous one, emitting scancodes through `out`.
/// Returns the OR of `out`'s results, and updates the repeat state.
/// `dev`: the keyboard's input-layer device, for the repeats of its keys (`tick`).
pub fn process_report(prev: &mut [u8; 8], report: &[u8], now: u64, dev: Option<input::Handle>, out: &mut impl FnMut(u8) -> u8) -> u8 {
    if report.len() < 3 { return IRQ_NONE; }
    let mut new = [0u8; 8];
    let n = report.len().min(8);
    new[..n].copy_from_slice(&report[..n]);
    // ErrorRollOver (too many keys): every slot reads 0x01. Keep the old state.
    if new[2..].iter().all(|&k| k == 0x01) { return IRQ_NONE; }
    let mut action = IRQ_NONE;
    let (om, nm) = (prev[0], new[0]);
    for bit in 0..8 {
        let (was, is) = (om & 1 << bit != 0, nm & 1 << bit != 0);
        if was != is { action |= emit(MODIFIERS[bit], is, out); }
    }
    // Released keys first, then pressed ones (a fast roll A->B gives A up, B down).
    for &k in &prev[2..] {
        if k > 3 && !new[2..].contains(&k) {
            if let Some(c) = usage_to_set1(k) {
                action |= emit(c, false, out);
                if REPEAT_KEY.load(Ordering::Relaxed) == c as u32 { REPEAT_KEY.store(0, Ordering::Relaxed); }
            }
        }
    }
    for &k in &new[2..] {
        if k > 3 && !prev[2..].contains(&k) {
            if let Some(c) = usage_to_set1(k) {
                action |= emit(c, true, out);
                // Modifier-like keys (Caps/Num/Scroll Lock) don't repeat.
                if !matches!(k, 0x39 | 0x47 | 0x53) {
                    *REPEAT_DEV.lock() = dev;
                    REPEAT_KEY.store(c as u32, Ordering::Relaxed);
                    REPEAT_NEXT.store(now + REPEAT_DELAY_TICKS, Ordering::Relaxed);
                }
            }
        }
    }
    *prev = new;
    action
}

/// Key repeat (in timer ticks, 100 Hz): first after 500 ms, then every 30 ms.
const REPEAT_DELAY_TICKS: u64 = 50;
const REPEAT_RATE_TICKS: u64 = 3;
static REPEAT_KEY: AtomicU32 = AtomicU32::new(0);
static REPEAT_NEXT: AtomicU64 = AtomicU64::new(0);
pub static REPEATS: AtomicU64 = AtomicU64::new(0);
/// The keyboard whose key repeats (its evdev readers get value 2).
static REPEAT_DEV: crate::sync::SpinLock<Option<input::Handle>> = crate::sync::SpinLock::new(None);

/// A keyboard went away: stop repeating whatever it held.
/// A held key is auto-repeating (the tick must keep running).
pub fn repeat_active() -> bool { REPEAT_KEY.load(Ordering::Relaxed) != 0 }

pub fn cancel_repeat() { REPEAT_KEY.store(0, Ordering::Relaxed); *REPEAT_DEV.lock() = None; }

/// A key (evdev code) of a keyboard that isn't USB and doesn't repeat by itself
/// (virtio-input) went down or up: pass it to the console and have it repeated. Keys
/// without a scancode only go to evdev readers.
pub fn console_key(key: u16, down: bool, dev: input::Handle) {
    let Some(c) = (1..0x180u16).find(|&c| input::kbd::set1_to_key(c) == Some(key)) else { return };
    // A grabbed keyboard is the program's alone, but releases still come through.
    if !down || !dev.grabbed() { emit(c, down, &mut feed_scancode); }
    if down && !matches!(key, 29 | 42 | 54 | 56 | 58 | 69 | 70 | 97 | 100 | 125 | 126) { // not modifiers and locks
        *REPEAT_DEV.lock() = Some(dev);
        REPEAT_NEXT.store(crate::interrupts::TICKS.load(Ordering::Relaxed) + REPEAT_DELAY_TICKS, Ordering::Relaxed);
        REPEAT_KEY.store(c as u32, Ordering::Relaxed);
    } else if REPEAT_KEY.load(Ordering::Relaxed) == c as u32 {
        cancel_repeat();
    }
}

/// From the timer interrupt: repeat the held key when it's due.
pub fn tick(now: u64) -> u8 {
    let k = REPEAT_KEY.load(Ordering::Relaxed);
    if k == 0 || now < REPEAT_NEXT.load(Ordering::Relaxed) { return IRQ_NONE; }
    REPEAT_NEXT.store(now + REPEAT_RATE_TICKS, Ordering::Relaxed);
    REPEATS.fetch_add(1, Ordering::Relaxed);
    let dev = *REPEAT_DEV.lock();
    if let Some(h) = dev {
        if let Some(key) = input::kbd::set1_to_key(k as u16) { h.report(&[(input::EV_KEY, key, 2)]); }
        // Grabbed: the console doesn't get its keys.
        if h.grabbed() { return IRQ_NONE; }
    }
    emit(k as u16, true, &mut feed_scancode)
}

/// A boot mouse report as a mouse report for the input layer (evdev directions are
/// HID's). None if it's too short.
pub fn mouse_report(r: &[u8]) -> Option<MouseReport> {
    if r.len() < 3 { return None; }
    Some(MouseReport {
        dx: r[1] as i8 as i32,
        dy: r[2] as i8 as i32,
        wheel: r.get(3).map_or(0, |&w| w as i8 as i32),
        buttons: r[0] & 0x1F,
    })
}

// ---------- report protocol: the HID report descriptor ----------
//
// In boot protocol a mouse only has to send buttons, X and Y; many send no wheel byte
// there at all. So, like Linux's usbhid, a mouse is kept in report protocol and its
// reports are decoded with the layout its report descriptor gives (HID 1.11 section
// 6.2.2): where the buttons, X, Y and the wheel are, their sizes, and the report ID.
// Mice whose descriptor has no relative X and Y in one report fall back to boot protocol.

/// One value in an input report: its first bit (after the report ID byte), its size in
/// bits, and whether it's signed (logical minimum below 0).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Field { pub bit: u16, pub size: u8, pub signed: bool }

impl Field {
    /// The value in `data` (the report without its ID byte); None if the report is short.
    fn get(&self, data: &[u8]) -> Option<i32> {
        let (bit, size) = (self.bit as usize, self.size as usize);
        if size == 0 || size > 32 || bit + size > data.len() * 8 { return None; }
        let mut v: u64 = 0;
        for i in 0..size {
            let b = bit + i;
            v |= ((data[b / 8] >> (b % 8) & 1) as u64) << i;
        }
        if self.signed && size < 64 && v >> (size - 1) & 1 != 0 { v |= !0u64 << size; }
        Some(v as i64 as i32)
    }
}

/// Where a report-protocol mouse puts things. `report_id` 0: reports have no ID byte.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MouseLayout {
    pub report_id: u8,
    /// Buttons 1..=5 (left, right, middle, side, extra), one bit each.
    pub buttons: [Option<u16>; 5],
    pub x: Field,
    pub y: Field,
    pub wheel: Option<Field>,
}

const PAGE_DESKTOP: u32 = 0x01;
const PAGE_BUTTON: u32 = 0x09;
const USAGE_X: u32 = PAGE_DESKTOP << 16 | 0x30;
const USAGE_Y: u32 = PAGE_DESKTOP << 16 | 0x31;
const USAGE_WHEEL: u32 = PAGE_DESKTOP << 16 | 0x38;

/// Parse a report descriptor for a mouse's layout. None if it has no relative X and Y
/// input fields in one report.
pub fn parse_mouse_layout(desc: &[u8]) -> Option<MouseLayout> {
    use alloc::vec::Vec;
    #[derive(Clone, Copy, Default)]
    struct Globals { page: u32, lmin: i32, size: u32, count: u32, id: u8 }
    // (report id, usage, field, relative)
    let mut fields: Vec<(u8, u32, Field, bool)> = Vec::new();
    // Bits used so far in each report's input, by report ID.
    let mut offsets: Vec<(u8, u32)> = Vec::new();
    let mut g = Globals::default();
    let mut stack: Vec<Globals> = Vec::new();
    let (mut usages, mut umin, mut umax): (Vec<u32>, Option<u32>, Option<u32>) = (Vec::new(), None, None);
    let mut i = 0;
    while i < desc.len() {
        let p = desc[i];
        if p == 0xFE {
            // Long item: size, tag, data.
            let n = *desc.get(i + 1)? as usize;
            i += 3 + n;
            continue;
        }
        let n = [0, 1, 2, 4][(p & 3) as usize];
        if i + 1 + n > desc.len() { break; }
        let d = &desc[i + 1..i + 1 + n];
        let mut u: u32 = 0;
        for (k, &b) in d.iter().enumerate() { u |= (b as u32) << (8 * k); }
        // Sign-extended, for logical minimum.
        let s: i32 = match n { 1 => d[0] as i8 as i32, 2 => u as u16 as i16 as i32, _ => u as i32 };
        let (ty, tag) = ((p >> 2) & 3, p >> 4);
        // A usage without a page in it takes the current usage page.
        let full = |u: u32| if n == 4 { u } else { g.page << 16 | u };
        match (ty, tag) {
            // Main: Input.
            (0, 8) => {
                let off = match offsets.iter_mut().find(|o| o.0 == g.id) {
                    Some(o) => o,
                    None => { offsets.push((g.id, 0)); offsets.last_mut()? }
                };
                let constant = u & 1 != 0;
                let variable = u & 2 != 0;
                let relative = u & 4 != 0;
                for k in 0..g.count {
                    let usage = if let Some(lo) = umin {
                        let u = lo + k;
                        if umax.is_some_and(|hi| u > hi) { None } else { Some(u) }
                    } else {
                        usages.get(k as usize).or(usages.last()).copied()
                    };
                    if !constant && variable && g.size <= 32 {
                        if let Some(usage) = usage {
                            let f = Field { bit: (off.1 + k * g.size) as u16, size: g.size as u8, signed: g.lmin < 0 };
                            fields.push((g.id, usage, f, relative));
                        }
                    }
                }
                off.1 += g.size * g.count;
                if off.1 > 0xFFFF { return None; }
            }
            // Other main items (Output, Feature, Collection, End Collection) only end
            // the local items.
            (0, _) => {}
            // Global items.
            (1, 0) => g.page = u,
            (1, 1) => g.lmin = s,
            (1, 7) => g.size = u,
            (1, 8) => g.id = u as u8,
            (1, 9) => g.count = u,
            (1, 10) => if stack.len() < 8 { stack.push(g) },
            (1, 11) => if let Some(top) = stack.pop() { g = top },
            (1, _) => {}
            // Local items.
            (2, 0) => usages.push(full(u)),
            (2, 1) => umin = Some(full(u)),
            (2, 2) => umax = Some(full(u)),
            _ => {}
        }
        if ty == 0 { usages.clear(); umin = None; umax = None; }
        i += 1 + n;
    }
    // The report with relative X: Y, the wheel and the buttons must be in it too.
    let &(id, _, x, _) = fields.iter().find(|f| f.1 == USAGE_X && f.3)?;
    let find = |usage: u32| fields.iter().find(|f| f.0 == id && f.1 == usage).map(|f| f.2);
    let y = fields.iter().find(|f| f.0 == id && f.1 == USAGE_Y && f.3)?.2;
    let wheel = fields.iter().find(|f| f.0 == id && f.1 == USAGE_WHEEL && f.3).map(|f| f.2);
    let mut buttons = [None; 5];
    for (n, b) in buttons.iter_mut().enumerate() {
        *b = find(PAGE_BUTTON << 16 | (n as u32 + 1)).filter(|f| f.size == 1).map(|f| f.bit);
    }
    Some(MouseLayout { report_id: id, buttons, x, y, wheel })
}

impl MouseLayout {
    /// A report-protocol input report as a mouse report (evdev directions are HID's).
    /// None if it's another report (another ID) or too short.
    pub fn decode(&self, r: &[u8]) -> Option<MouseReport> {
        let data = if self.report_id != 0 {
            if *r.first()? != self.report_id { return None; }
            &r[1..]
        } else { r };
        let mut buttons = 0u8;
        for (n, b) in self.buttons.iter().enumerate() {
            if let Some(bit) = b {
                let f = Field { bit: *bit, size: 1, signed: false };
                if f.get(data)? != 0 { buttons |= 1 << n; }
            }
        }
        Some(MouseReport {
            dx: self.x.get(data)?,
            dy: self.y.get(data)?,
            wheel: self.wheel.and_then(|w| w.get(data)).unwrap_or(0),
            buttons,
        })
    }
}

const MOUSE_KEYS: [u16; 5] = input::MOUSE_BUTTONS;
const MOUSE_RELS: [u16; 3] = [input::REL_X, input::REL_Y, input::REL_WHEEL];

/// How a boot keyboard registers with the input layer.
pub fn keyboard_info(id: InputId, phys: alloc::string::String) -> input::DeviceInfo {
    input::kbd::info(alloc::format!("USB HID boot keyboard {:04x}:{:04x}", id.vendor, id.product), phys, id)
}

/// How a boot mouse registers with the input layer.
pub fn mouse_info(id: InputId, phys: alloc::string::String) -> input::DeviceInfo {
    input::DeviceInfo {
        name: alloc::format!("USB HID boot mouse {:04x}:{:04x}", id.vendor, id.product),
        phys, id, keys: &MOUSE_KEYS, rels: &MOUSE_RELS, abs: alloc::vec::Vec::new(),
    }
}

#[test_case]
fn boot_mouse_reports() {
    assert_eq!(mouse_report(&[0x05, 0xFE, 0x03]), Some(MouseReport { dx: -2, dy: 3, wheel: 0, buttons: 5 }));
    assert_eq!(mouse_report(&[0x00, 1, 0, 0xFF, 0x77]), Some(MouseReport { dx: 1, dy: 0, wheel: -1, buttons: 0 }));
    assert_eq!(mouse_report(&[0x01, 1]), None);
}

#[test_case]
fn report_protocol_mouse_layouts() {
    // QEMU's usb-mouse: 3 buttons + 5 bits pad, X, Y, wheel (8-bit, relative).
    let qemu: [u8; 52] = [
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01,
        0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01,
        0x75, 0x05, 0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81,
        0x25, 0x7F, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06, 0xC0, 0xC0,
    ];
    let l = parse_mouse_layout(&qemu).unwrap();
    assert_eq!(l.report_id, 0);
    assert_eq!(l.wheel, Some(Field { bit: 24, size: 8, signed: true }));
    assert_eq!(l.decode(&[0x05, 0xFE, 3, 0xFF]), Some(MouseReport { dx: -2, dy: 3, wheel: -1, buttons: 5 }));
    // A gaming-style mouse: report ID 2, 16 buttons, 16-bit X/Y, 8-bit wheel.
    let big: [u8; 50] = [
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x02, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09,
        0x19, 0x01, 0x29, 0x10, 0x15, 0x00, 0x25, 0x01, 0x95, 0x10, 0x75, 0x01, 0x81, 0x02,
        0x05, 0x01, 0x16, 0x01, 0x80, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x09, 0x30,
        0x09, 0x31, 0x81, 0x06, 0x09, 0x38, 0xC0, 0xC0,
    ];
    // (that one is cut before its wheel's Input item: no wheel, still a mouse)
    let l = parse_mouse_layout(&big).unwrap();
    assert_eq!((l.report_id, l.wheel), (2, None));
    assert_eq!(l.decode(&[2, 0x02, 0x00, 0x00, 0x01, 0xFF, 0xFF]), Some(MouseReport { dx: 256, dy: -1, wheel: 0, buttons: 2 }));
    assert_eq!(l.decode(&[3, 0, 0, 0, 0, 0, 0]), None); // another report
    let mut with_wheel = alloc::vec::Vec::from(&big[..48]);
    with_wheel.extend_from_slice(&[0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xC0, 0xC0]);
    let l = parse_mouse_layout(&with_wheel).unwrap();
    assert_eq!(l.wheel, Some(Field { bit: 48, size: 8, signed: true }));
    assert_eq!(l.decode(&[2, 0, 0, 0, 0, 0, 0, 0x01]).map(|r| r.wheel), Some(1));
    // A keyboard's descriptor: no X/Y.
    assert_eq!(parse_mouse_layout(&[0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7,
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0]), None);
}

#[test_case]
fn report_protocol_side_buttons() {
    // Report ID 1: 5 buttons (left right middle back forward) + 3 bits pad, 12-bit X/Y,
    // 8-bit wheel.
    let d: [u8; 66] = [
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09,
        0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02,
        0x95, 0x01, 0x75, 0x03, 0x81, 0x01, 0x05, 0x01, 0x16, 0x01, 0xF8, 0x26, 0xFF, 0x07,
        0x75, 0x0C, 0x95, 0x02, 0x09, 0x30, 0x09, 0x31, 0x81, 0x06, 0x15, 0x81, 0x25, 0x7F,
        0x75, 0x08, 0x95, 0x01, 0x09, 0x38, 0x81, 0x06, 0xC0, 0xC0,
    ];
    let l = parse_mouse_layout(&d).unwrap();
    // Back + forward held (BTN_SIDE, BTN_EXTRA), X -1, Y 2, wheel -1.
    assert_eq!(l.decode(&[1, 0x18, 0xFF, 0x2F, 0x00, 0xFF]), Some(MouseReport { dx: -1, dy: 2, wheel: -1, buttons: 0x18 }));
}

#[test_case]
fn boot_reports_become_set1_scancodes() {
    let mut prev = [0u8; 8];
    let mut got = alloc::vec::Vec::new();
    let mut out = |b: u8| { got.push(b); IRQ_NONE };
    // Shift down + 'a' -> LShift make, A make.
    process_report(&mut prev, &[0x02, 0, 0x04, 0, 0, 0, 0, 0], 0, None, &mut out);
    // Add Up arrow (E0 48), release 'a'.
    process_report(&mut prev, &[0x02, 0, 0x52, 0, 0, 0, 0, 0], 0, None, &mut out);
    // Rollover error: ignored.
    process_report(&mut prev, &[0x02, 0, 1, 1, 1, 1, 1, 1], 0, None, &mut out);
    // Everything up; Right Ctrl down.
    process_report(&mut prev, &[0x10, 0, 0, 0, 0, 0, 0, 0], 0, None, &mut out);
    assert_eq!(got, alloc::vec![0x2A, 0x1E, 0x9E, 0xE0, 0x48, 0xAA, 0xE0, 0x1D, 0xE0, 0xC8]);
    assert_eq!(usage_to_set1(0x28), Some(0x1C)); // Enter
    assert_eq!(usage_to_set1(0x06), Some(0x2E)); // C (so Ctrl+C is 1D 2E, as on PS/2)
    cancel_repeat();
}
