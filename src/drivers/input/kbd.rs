//! Keyboards in the input layer: /dev/input/eventN for keys, next to the console.
//!
//! Both keyboard drivers already speak scancode set 1 (the 8042 translates PS/2
//! keyboards to it, drivers/usb/hid.rs turns USB boot reports into it), so one decoder
//! (`Set1`) turns those bytes into Linux key codes (linux/input-event-codes.h) for
//! evdev, per keyboard. For codes 0x01..=0x58 the key code is the scancode (that's how
//! Linux numbered its keys); E0-prefixed codes go through `E0_KEYS`. Pause (E1 1D 45 /
//! E1 9D C5) is KEY_PAUSE.
//!
//! Values are as in Linux: 1 press, 0 release, 2 autorepeat (a make code for a key
//! that's already down: PS/2 typematic, or hid.rs's software repeat for USB).
//!
//! The console (task/keyboard.rs, the tty) still gets every byte, except while an evdev
//! client has grabbed the keyboard (EVIOCGRAB): then it gets no presses, so a GUI that
//! owns the keyboard doesn't type into the shell underneath. Releases still reach it,
//! so it never thinks Ctrl is stuck after the grab ends. The E0 prefix is held back
//! until its key is known, so the console never sees a lone E0.
use super::{DeviceInfo, Handle, InputId, EV_KEY, KEY_LONGS};
use crate::sync::SpinLock;

pub const KEY_PAUSE: u16 = 119;

/// E0 xx (make code, without the E0) -> key code.
const E0_KEYS: [(u8, u16); 18] = [
    (0x1C, 96),  // KEY_KPENTER
    (0x1D, 97),  // KEY_RIGHTCTRL
    (0x35, 98),  // KEY_KPSLASH
    (0x37, 99),  // KEY_SYSRQ (Print Screen)
    (0x38, 100), // KEY_RIGHTALT
    (0x47, 102), // KEY_HOME
    (0x48, 103), // KEY_UP
    (0x49, 104), // KEY_PAGEUP
    (0x4B, 105), // KEY_LEFT
    (0x4D, 106), // KEY_RIGHT
    (0x4F, 107), // KEY_END
    (0x50, 108), // KEY_DOWN
    (0x51, 109), // KEY_PAGEDOWN
    (0x52, 110), // KEY_INSERT
    (0x53, 111), // KEY_DELETE
    (0x5B, 125), // KEY_LEFTMETA
    (0x5C, 126), // KEY_RIGHTMETA
    (0x5D, 127), // KEY_COMPOSE (Menu)
];

/// Every key code a keyboard can send (EVIOCGBIT(EV_KEY)).
pub static KEYS: [u16; 88 + 18 + 1] = {
    let mut t = [0u16; 88 + 18 + 1];
    let mut i = 0;
    while i < 88 { t[i] = i as u16 + 1; i += 1; }
    let mut j = 0;
    while j < 18 { t[88 + j] = E0_KEYS[j].1; j += 1; }
    t[88 + 18] = KEY_PAUSE;
    t
};

/// A set-1 make code (0x100: E0-prefixed, as hid.rs writes them) -> key code.
pub fn set1_to_key(code: u16) -> Option<u16> {
    let c = (code & 0x7F) as u8;
    if code & 0x100 != 0 {
        E0_KEYS.iter().find(|&&(s, _)| s == c).map(|&(_, k)| k)
    } else {
        (1..=0x58).contains(&c).then_some(c as u16)
    }
}

/// One keyboard's decoder state.
pub struct Set1 {
    e0: bool,
    /// Bytes of an E1 (Pause) sequence still to come.
    e1: u8,
    down: [u64; KEY_LONGS],
}

/// Up to 3 bytes the console should get.
pub struct Forward { buf: [u8; 3], n: usize }
impl Forward {
    pub fn bytes(&self) -> &[u8] { &self.buf[..self.n] }
    fn push(&mut self, b: u8) { self.buf[self.n] = b; self.n += 1; }
}

impl Set1 {
    pub const fn new() -> Set1 { Set1 { e0: false, e1: 0, down: [0; KEY_LONGS] } }

    fn is_down(&self, k: u16) -> bool { self.down[k as usize / 64] & 1 << (k % 64) != 0 }
    fn set_down(&mut self, k: u16, d: bool) {
        if d { self.down[k as usize / 64] |= 1 << (k % 64) } else { self.down[k as usize / 64] &= !(1 << (k % 64)) }
    }

    /// Decode one byte: (key code, value 0/1/2) once a key is complete.
    fn decode(&mut self, b: u8) -> Option<(u16, i32)> {
        if self.e1 > 0 {
            self.e1 -= 1;
            // E1 1D 45 (press) / E1 9D C5 (release): the second byte says which.
            return (self.e1 == 0).then(|| {
                let press = b & 0x80 == 0;
                let v = if !press { 0 } else if self.is_down(KEY_PAUSE) { 2 } else { 1 };
                self.set_down(KEY_PAUSE, press);
                (KEY_PAUSE, v)
            });
        }
        match b {
            0xE0 => { self.e0 = true; return None; }
            0xE1 => { self.e0 = false; self.e1 = 2; return None; }
            // Keyboard answers (ACK, resend, errors, echo), not keys. (0xAA is LShift's
            // release here, not a self-test pass: that only follows a reset.)
            0x00 if !self.e0 => return None, // overrun
            0xFA | 0xFE | 0xFF | 0xEE => { self.e0 = false; return None; }
            _ => {}
        }
        let e0 = core::mem::replace(&mut self.e0, false);
        let make = b & 0x80 == 0;
        // E0 2A / E0 AA / E0 36 / E0 B6: the fake shifts some keys add; no key.
        let k = set1_to_key(if e0 { 0x100 | (b & 0x7F) as u16 } else { (b & 0x7F) as u16 })?;
        let v = if !make { 0 } else if self.is_down(k) { 2 } else { 1 };
        self.set_down(k, make);
        Some((k, v))
    }

    /// Feed one scancode byte from this keyboard: the key goes to `dev`'s evdev readers;
    /// returns the bytes the console should get (see the module comment).
    pub fn feed(&mut self, b: u8, dev: Option<Handle>) -> Forward {
        let mut f = Forward { buf: [0; 3], n: 0 };
        let was_e0 = self.e0;
        let in_e1 = self.e1 > 0 || b == 0xE1;
        let key = self.decode(b);
        if let (Some(h), Some((k, v))) = (dev, key) { h.report(&[(EV_KEY, k, v)]); }
        if self.e0 { return f; } // an E0 waiting for its key
        let grabbed = dev.is_some_and(|h| h.grabbed());
        if !grabbed || (b & 0x80 != 0 && !in_e1) {
            if was_e0 { f.push(0xE0); }
            f.push(b);
        }
        f
    }
}

/// How a keyboard registers with the input layer.
pub fn info(name: alloc::string::String, phys: alloc::string::String, id: InputId) -> DeviceInfo {
    DeviceInfo { name, phys, id, keys: &KEYS, rels: &[], abs: alloc::vec::Vec::new() }
}

// ---------- the PS/2 keyboard ----------

static PS2: SpinLock<(Set1, Option<Handle>)> = SpinLock::new((Set1::new(), None));

/// Register the PS/2 keyboard with the input layer (from `input::init`, once there is a
/// heap), with Linux's name and ids for it.
pub(super) fn register_ps2() {
    if !super::ps2::present() { return; }
    let h = super::register(info(
        alloc::string::String::from("AT Translated Set 2 keyboard"),
        alloc::string::String::from("isa0060/serio0/input0"),
        InputId { bustype: super::BUS_I8042, vendor: 0x0001, product: 0x0001, version: 0xab41 },
    ));
    PS2.lock().1 = h;
}

/// A byte from the PS/2 keyboard (interrupt context): evdev, then the console.
pub(super) fn ps2_byte(b: u8) -> u8 {
    let f = { let mut s = PS2.lock(); let (dec, h) = &mut *s; dec.feed(b, *h) };
    let mut action = crate::interrupts::IRQ_NONE;
    for &b in f.bytes() { action |= crate::task::keyboard::feed_scancode(b); }
    action
}

#[test_case]
fn set1_bytes_become_key_codes() {
    let mut d = Set1::new();
    let mut keys = |bytes: &[u8]| -> alloc::vec::Vec<(u16, i32)> { bytes.iter().filter_map(|&b| d.decode(b)).collect() };
    // a down, a down again (typematic), a up.
    assert_eq!(keys(&[0x1E, 0x1E, 0x9E]), alloc::vec![(30, 1), (30, 2), (30, 0)]);
    // Up arrow (E0 48 / E0 C8), Right Ctrl, the fake shift around Print Screen.
    assert_eq!(keys(&[0xE0, 0x48, 0xE0, 0xC8]), alloc::vec![(103, 1), (103, 0)]);
    assert_eq!(keys(&[0xE0, 0x1D]), alloc::vec![(97, 1)]);
    assert_eq!(keys(&[0xE0, 0x2A, 0xE0, 0x37, 0xE0, 0xB7, 0xE0, 0xAA]), alloc::vec![(99, 1), (99, 0)]);
    // Pause.
    assert_eq!(keys(&[0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5]), alloc::vec![(KEY_PAUSE, 1), (KEY_PAUSE, 0)]);
    // F12, keypad Enter; an ACK is not a key.
    assert_eq!(keys(&[0x58, 0xFA, 0xE0, 0x1C]), alloc::vec![(88, 1), (96, 1)]);
    assert_eq!(set1_to_key(0x100 | 0x48), Some(103));
    assert_eq!(set1_to_key(0x59), None);
}

#[test_case]
fn console_gets_every_byte_without_a_device() {
    let mut d = Set1::new();
    let mut all = alloc::vec::Vec::new();
    for b in [0xE0, 0x48, 0x1E, 0xE0, 0xC8, 0x9E] { all.extend_from_slice(d.feed(b, None).bytes()); }
    assert_eq!(all, alloc::vec![0xE0, 0x48, 0x1E, 0xE0, 0xC8, 0x9E]);
}
