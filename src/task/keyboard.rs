//! Keyboard input as an async stream of decoded keys.
//!
//! The interrupt handler only pushes raw scancodes into a lock-free queue (no allocation,
//! no locks, so it can't deadlock) and wakes whichever task is waiting.
use conquer_once::spin::OnceCell;
use core::pin::Pin;
use core::task::{Context, Poll};
use crossbeam_queue::ArrayQueue;
use futures_util::stream::{Stream, StreamExt};
use futures_util::task::AtomicWaker;
use pc_keyboard::{layouts, DecodedKey, HandleControl, Keyboard, ScancodeSet1};

static SCANCODE_QUEUE: OnceCell<ArrayQueue<u8>> = OnceCell::uninit();
static WAKER: AtomicWaker = AtomicWaker::new();

/// One decoder shared by the async shell and the blocking tty read() syscall,
/// so modifier state (shift, ctrl) stays consistent between them.
static DECODER: crate::sync::SpinLock<Option<Keyboard<layouts::Us104Key, ScancodeSet1>>> = crate::sync::SpinLock::new(None);

fn decode(sc: u8) -> Option<char> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut guard = DECODER.lock();
        let kb = guard.get_or_insert_with(|| {
            // Ctrl+letter decodes to ASCII control codes (Ctrl+D = 0x04), like a terminal.
            Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::MapLettersToUnicode)
        });
        match kb.add_byte(sc) {
            Ok(Some(ev)) => match kb.process_keyevent(ev) {
                Some(DecodedKey::Unicode(c)) => Some(c),
                _ => None,
            },
            _ => None,
        }
    })
}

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
    let Ok(queue) = SCANCODE_QUEUE.try_get() else { return };
    while let Some(sc) = queue.pop() { decode_bytes(sc, out); }
}

/// Non-blocking: decode queued scancodes until one yields a character.
pub fn try_read_char() -> Option<char> {
    let queue = SCANCODE_QUEUE.try_get().ok()?;
    while let Some(sc) = queue.pop() {
        if let Some(c) = decode(sc) { return Some(c); }
    }
    None
}

/// Raw Ctrl tracking inside the IRQ handler, so Ctrl+C works even when no task reads input.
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
/// translated by usb/hid.rs. Ctrl+C/Z/\\ become signals right here (so they work even when
/// nobody reads input); everything else is queued for the tty. Returns the interrupt
/// action. Interrupt context: no allocation, no locks.
pub fn feed_scancode(sc: u8) -> u8 {
    use crate::interrupts::{IRQ_NONE, IRQ_SIGNALS};
    let delivered = ctrl_signal_byte(sc).is_some_and(crate::tty::interrupt);
    if !delivered { add_scancode(sc); }
    if delivered { IRQ_SIGNALS } else { IRQ_NONE }
}

/// Called from the keyboard interrupt handler. Must not allocate or block.
pub(crate) fn add_scancode(scancode: u8) {
    if let Ok(queue) = SCANCODE_QUEUE.try_get() {
        if queue.push(scancode).is_err() {
            crate::serial_println!("WARNING: scancode queue full; dropping input");
        } else {
            WAKER.wake();
            crate::process::LEGACY_WQ.wake_all();
        }
    }
    // Queue not created yet: nobody is listening, so drop the key.
}

/// Create the scancode queue (before enabling keyboard input).
pub fn init() {
    let _ = SCANCODE_QUEUE.try_init_once(|| ArrayQueue::new(256));
}

pub fn has_scancodes() -> bool {
    SCANCODE_QUEUE.try_get().map(|q| !q.is_empty()).unwrap_or(false)
}

/// Raw scancodes as an async stream.
pub struct ScancodeStream { _private: () }

impl ScancodeStream {
    pub fn new() -> Self {
        init();
        ScancodeStream { _private: () }
    }
}

impl Default for ScancodeStream {
    fn default() -> Self { Self::new() }
}

impl Stream for ScancodeStream {
    type Item = u8;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<u8>> {
        let queue = SCANCODE_QUEUE.try_get().expect("not initialized");
        if let Some(sc) = queue.pop() {
            return Poll::Ready(Some(sc)); // fast path, no waker registration
        }
        WAKER.register(cx.waker());
        // Re-check: a scancode may have arrived between the pop and the register.
        match queue.pop() {
            Some(sc) => { WAKER.take(); Poll::Ready(Some(sc)) }
            None => Poll::Pending,
        }
    }
}

/// Decoded key stream (US layout).
pub struct KeyStream {
    scancodes: ScancodeStream,
}

impl KeyStream {
    pub fn new() -> Self { KeyStream { scancodes: ScancodeStream::new() } }

    /// Wait for the next key that produces a character.
    pub async fn next_char(&mut self) -> char {
        loop {
            let sc = self.scancodes.next().await.expect("scancode stream never ends");
            if let Some(c) = decode(sc) { return c; }
        }
    }
}

impl Default for KeyStream {
    fn default() -> Self { Self::new() }
}
