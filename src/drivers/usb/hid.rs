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
//! further bytes are vendor-specific and ignored.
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
        phys, id, keys: &MOUSE_KEYS, rels: &MOUSE_RELS,
    }
}

#[test_case]
fn boot_mouse_reports() {
    assert_eq!(mouse_report(&[0x05, 0xFE, 0x03]), Some(MouseReport { dx: -2, dy: 3, wheel: 0, buttons: 5 }));
    assert_eq!(mouse_report(&[0x00, 1, 0, 0xFF, 0x77]), Some(MouseReport { dx: 1, dy: 0, wheel: -1, buttons: 0 }));
    assert_eq!(mouse_report(&[0x01, 1]), None);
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
