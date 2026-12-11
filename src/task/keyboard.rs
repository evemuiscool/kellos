//! Keyboard input: scancodes from the PS/2 interrupt or USB HID, decoded for the tty.
//!
//! Interrupt context only queues the raw byte (`feed_scancode`: a fixed ring, no
//! allocation) and schedules the keyboard tasklet. The tasklet turns Ctrl+C/Z/\\ into
//! signals (so they work even when nobody reads input) and queues everything else for
//! the tty, waking its readers.
use crate::sync::SpinLock;
use pc_keyboard::{layouts, DecodedKey, HandleControl, Keyboard, ScancodeSet1};

/// A fixed-size byte ring (no allocation: filled from interrupt context).
struct Ring { buf: [u8; 256], head: usize, len: usize }
impl Ring {
    const fn new() -> Ring { Ring { buf: [0; 256], head: 0, len: 0 } }
    fn push(&mut self, b: u8) -> bool {
        if self.len == self.buf.len() { return false; }
        self.buf[(self.head + self.len) % self.buf.len()] = b;
        self.len += 1;
        true
    }
    fn pop(&mut self) -> Option<u8> {
        if self.len == 0 { return None; }
        let b = self.buf[self.head];
        self.head = (self.head + 1) % self.buf.len();
        self.len -= 1;
        Some(b)
    }
}

/// Raw scancodes from interrupts, for the tasklet.
static RAW: SpinLock<Ring> = SpinLock::new(Ring::new());
/// Scancodes for the tty (signals already taken out).
static QUEUE: SpinLock<Ring> = SpinLock::new(Ring::new());

static KBD_TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("keyboard", keyboard_bh);

/// One decoder shared by the async shell and the blocking tty read() syscall,
/// so modifier state (shift, ctrl) stays consistent between them.
static DECODER: crate::sync::SpinLock<Option<Keyboard<layouts::Us104Key, ScancodeSet1>>> = crate::sync::SpinLock::new(None);

/// Decode one scancode into the bytes a Linux console would send for that key
/// (arrows etc. as escape sequences, Backspace as DEL, Enter as CR).
fn decode_bytes(sc: u8, out: &mut alloc::vec::Vec<u8>) {
    use pc_keyboard::KeyCode;
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut guard = DECODER.lock();
        let kb = guard.get_or_insert_with(|| {
            Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::MapLettersToUnicode)
        });
        let Ok(Some(ev)) = kb.add_byte(sc) else { return };
        match kb.process_keyevent(ev) {
            Some(DecodedKey::Unicode(c)) => match c {
                '\x08' => out.push(0x7f),
                '\x7f' => out.extend_from_slice(b"\x1b[3~"), // the Delete key
                '\n' => out.push(b'\r'),
                c => { let mut b = [0; 4]; out.extend_from_slice(c.encode_utf8(&mut b).as_bytes()); }
            },
            Some(DecodedKey::RawKey(k)) => out.extend_from_slice(match k {
                KeyCode::ArrowUp => b"\x1b[A",
                KeyCode::ArrowDown => b"\x1b[B",
                KeyCode::ArrowRight => b"\x1b[C",
                KeyCode::ArrowLeft => b"\x1b[D",
                KeyCode::Home => b"\x1b[H",
                KeyCode::End => b"\x1b[F",
                KeyCode::Insert => b"\x1b[2~",
                KeyCode::PageUp => b"\x1b[5~",
                KeyCode::PageDown => b"\x1b[6~",
                KeyCode::F1 => b"\x1bOP",
                KeyCode::F2 => b"\x1bOQ",
                KeyCode::F3 => b"\x1bOR",
                KeyCode::F4 => b"\x1bOS",
                _ => b"",
            }),
            None => {}
        }
    })
}

/// Non-blocking: decode queued scancodes into terminal input bytes.
pub fn read_bytes(out: &mut alloc::vec::Vec<u8>) {
    loop {
        let Some(sc) = QUEUE.lock().pop() else { break };
        decode_bytes(sc, out);
    }
}

/// Non-blocking: decode queued scancodes until one yields a character (tests).
pub fn try_read_char() -> Option<char> {
    loop {
        let sc = QUEUE.lock().pop()?;
        let mut b = alloc::vec::Vec::new();
        decode_bytes(sc, &mut b);
        if let Some(c) = core::str::from_utf8(&b).ok().and_then(|s| s.chars().next()) { return Some(c); }
    }
}

/// Raw Ctrl tracking, so Ctrl+C works even when no task reads input.
static CTRL_DOWN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// If this scancode completes Ctrl+C / Ctrl+Z / Ctrl+\, the control byte it types
/// (0x03, 0x1a, 0x1c), so the tty can turn it into SIGINT / SIGTSTP / SIGQUIT.
pub(crate) fn ctrl_signal_byte(scancode: u8) -> Option<u8> {
    use core::sync::atomic::Ordering;
    match scancode {
        0x1D => { CTRL_DOWN.store(true, Ordering::Relaxed); None }
        0x9D => { CTRL_DOWN.store(false, Ordering::Relaxed); None }
        0x2E if CTRL_DOWN.load(Ordering::Relaxed) => Some(0x03), // C
        0x2C if CTRL_DOWN.load(Ordering::Relaxed) => Some(0x1a), // Z
        0x2B if CTRL_DOWN.load(Ordering::Relaxed) => Some(0x1c), // backslash
        _ => None,
    }
}

/// One scancode-set-1 byte from any keyboard: the PS/2 interrupt, or a USB HID report
/// translated by drivers/usb/hid.rs. Interrupt context: queue it for the tasklet. Returns the
/// interrupt action.
pub fn feed_scancode(sc: u8) -> u8 {
    if !RAW.lock().push(sc) { crate::serial_println!("WARNING: scancode queue full; dropping input"); }
    KBD_TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

/// Bottom half: Ctrl+C/Z/\\ become signals for the foreground group; the rest goes to
/// the tty.
fn keyboard_bh() {
    let mut any = false;
    loop {
        let Some(sc) = RAW.lock().pop() else { break };
        if crate::splash::key(sc) { continue; }
        let delivered = ctrl_signal_byte(sc).is_some_and(crate::tty::interrupt);
        if !delivered && QUEUE.lock().push(sc) { any = true; }
    }
    if any { crate::tty::TTY_WQ.wake_all(); }
}

/// Kept for callers that set up input early; the queues are static now.
pub fn init() {}

pub fn has_scancodes() -> bool { QUEUE.lock().len != 0 }
