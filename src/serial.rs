//! 16550 UART driver on COM1 (0x3F8), 115200 baud. QEMU forwards it to your terminal.
//!
//! Output goes into a 64 KiB ring and from there into the UART's 16-byte FIFO, never
//! waiting for the line: a writer copies its bytes in, fills the FIFO with as much as
//! it takes right now, and leaves the rest to the transmitter-empty interrupt (IRQ 4).
//! At 115200 baud a line takes ~7 ms to send; before, every writer (the console tty
//! included) spun for that long with interrupts off. If the ring fills up, new bytes
//! are dropped and counted, and a "[serial: N bytes dropped]" note is sent once there
//! is room again (the kernel log keeps everything regardless).
//!
//! Synchronous (each write waits until it is sent, like before) until `init_irq` has
//! routed the interrupt, after a panic (`panic_mode`), and in `flush` (before QEMU's
//! exit port, so test output isn't cut short).
//!
//! A machine with no UART at 0x3F8 (many new boards) is detected with the scratch
//! register and never touched: the port would read 0xFF and look ready forever.
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sync::SpinLock;
use x86_64::instructions::port::Port;

const BASE: u16 = 0x3F8;
const DATA: u16 = 0;
const IER: u16 = 1;
const IIR: u16 = 2;
const FCR: u16 = 2;
const LCR: u16 = 3;
const MCR: u16 = 4;
const LSR: u16 = 5;
const SCR: u16 = 7;
const LSR_THRE: u8 = 0x20;
const IER_THRE: u8 = 0x02;
const FIFO: usize = 16;
const RING: usize = 64 * 1024;

/// The transmit ring. (The lock keeps its old name: lock order `SERIAL1` -> klog.)
pub struct Serial {
    buf: [u8; RING],
    head: usize, // next byte to send
    len: usize,
    dropped: u64,
    /// IER's transmitter-empty interrupt is on.
    irq_armed: bool,
}

pub static SERIAL1: SpinLock<Serial> = SpinLock::new(Serial { buf: [0; RING], head: 0, len: 0, dropped: 0, irq_armed: false });

static PRESENT: AtomicBool = AtomicBool::new(false);
static INIT: spin::Once<()> = spin::Once::new();
/// Interrupt-driven: writers don't wait.
static ASYNC: AtomicBool = AtomicBool::new(false);
pub static DROPPED: AtomicU64 = AtomicU64::new(0);

fn inb(off: u16) -> u8 { unsafe { Port::<u8>::new(BASE + off).read() } }
fn outb(off: u16, v: u8) { unsafe { Port::<u8>::new(BASE + off).write(v) } }

fn init() {
    INIT.call_once(|| {
        // Scratch register: a real 16550 keeps what's written; nothing there reads 0xFF.
        outb(SCR, 0x5A);
        let a = inb(SCR);
        outb(SCR, 0xA5);
        let b = inb(SCR);
        if a != 0x5A || b != 0xA5 { return; }
        outb(IER, 0x00); // no UART interrupts (yet)
        outb(LCR, 0x80); // DLAB: baud divisor
        outb(DATA, 0x01); // 115200 / 1
        outb(IER, 0x00);
        outb(LCR, 0x03); // 8 bits, no parity, 1 stop bit
        outb(FCR, 0xC7); // enable + clear FIFOs
        outb(MCR, 0x0B); // DTR, RTS, OUT2 (OUT2 gates the IRQ line on PCs)
        PRESENT.store(true, Ordering::Relaxed);
    });
}

/// Is there a UART at COM1?
pub fn present() -> bool { init(); PRESENT.load(Ordering::Relaxed) }

impl Serial {
    fn push(&mut self, b: u8) {
        if self.len == RING { self.dropped += 1; return; }
        let i = (self.head + self.len) % RING;
        self.buf[i] = b;
        self.len += 1;
    }

    fn push_bytes(&mut self, s: &[u8]) {
        if self.dropped != 0 && RING - self.len >= 64 {
            let n = core::mem::take(&mut self.dropped);
            DROPPED.fetch_add(n, Ordering::Relaxed);
            let mut note = NoteBuf([0; 48], 0);
            let _ = fmt::Write::write_fmt(&mut note, format_args!("\r\n[serial: {} bytes dropped]\r\n", n));
            for &c in &note.0[..note.1] { self.push(c); }
        }
        for &b in s { self.push(b); }
    }

    /// Move what the UART takes right now from the ring to its FIFO.
    fn pump(&mut self) {
        while self.len > 0 && inb(LSR) & LSR_THRE != 0 {
            // THR empty: the whole FIFO is free.
            for _ in 0..FIFO.min(self.len) {
                outb(DATA, self.buf[self.head]);
                self.head = (self.head + 1) % RING;
                self.len -= 1;
            }
            if ASYNC.load(Ordering::Relaxed) { break; } // the interrupt does the rest
        }
        let want = ASYNC.load(Ordering::Relaxed) && self.len > 0;
        if want != self.irq_armed {
            self.irq_armed = want;
            outb(IER, if want { IER_THRE } else { 0 });
        }
    }

    /// Send everything now (spinning), at most ~2 s.
    fn drain(&mut self) {
        let mut spins: u64 = 0;
        while self.len > 0 {
            if inb(LSR) & LSR_THRE != 0 {
                outb(DATA, self.buf[self.head]);
                self.head = (self.head + 1) % RING;
                self.len -= 1;
                spins = 0;
            } else {
                spins += 1;
                if spins > 2_000_000 { self.len = 0; break; } // the line is stuck (~2 s of port reads)
                core::hint::spin_loop();
            }
        }
    }

    fn write(&mut self, s: &[u8]) {
        if !PRESENT.load(Ordering::Relaxed) { return; }
        self.push_bytes(s);
        if ASYNC.load(Ordering::Relaxed) { self.pump(); } else { self.drain(); }
    }
}

struct NoteBuf([u8; 48], usize);
impl fmt::Write for NoteBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.0.len() - self.1);
        self.0[self.1..self.1 + n].copy_from_slice(&s.as_bytes()[..n]);
        self.1 += n;
        Ok(())
    }
}

impl fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result { self.write(s.as_bytes()); Ok(()) }
}

/// IRQ 4: the FIFO ran empty.
fn irq() -> u8 {
    let _ = inb(IIR); // acknowledge
    let mut s = SERIAL1.lock();
    s.pump();
    0
}

/// Route IRQ 4 and stop waiting for the line. Once the interrupt controllers are up.
pub fn init_irq() {
    if !present() { return; }
    match crate::interrupts::request_irq(crate::interrupts::IrqSource::Isa(4), irq) {
        Ok(v) => {
            x86_64::instructions::interrupts::without_interrupts(|| {
                let mut s = SERIAL1.lock();
                s.drain();
                ASYNC.store(true, Ordering::Relaxed);
            });
            crate::serial_println!("[serial] COM1 115200 baud, IRQ 4 -> vector {:#x}, buffered", v);
        }
        Err(e) => crate::serial_println!("[serial] COM1: no IRQ ({}), writes wait for the line", e),
    }
}

/// Send everything buffered before returning (QEMU exit, shutdown).
pub fn flush() {
    if !present() { return; }
    x86_64::instructions::interrupts::without_interrupts(|| SERIAL1.lock().drain());
}

/// From a panic (interrupts off, other CPUs stopped): back to waiting writes, and out
/// with whatever is still buffered.
pub fn panic_mode() {
    ASYNC.store(false, Ordering::Relaxed);
    if PRESENT.load(Ordering::Relaxed) {
        let mut s = SERIAL1.lock();
        outb(IER, 0);
        s.irq_armed = false;
        s.drain();
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    init();
    // Everything goes to the kernel log as well (dmesg, /proc/kmsg, netconsole).
    struct Tee<'a>(&'a mut Serial);
    impl fmt::Write for Tee<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            crate::klog::write(s);
            self.0.write_str(s)
        }
    }
    // Re-entered on this CPU: an NMI (the hung-task dump syzkaller asks for) or a fault
    // while formatting landed in a print. Waiting for the lock would wait for ourselves, so
    // straight to the port, ahead of what the ring still holds.
    struct Direct;
    impl fmt::Write for Direct {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            crate::klog::write(s);
            if PRESENT.load(Ordering::Relaxed) {
                for &b in s.as_bytes() {
                    let mut spins = 0u32;
                    while inb(LSR) & LSR_THRE == 0 && spins < 100_000 { spins += 1; core::hint::spin_loop(); }
                    outb(DATA, b);
                }
            }
            Ok(())
        }
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        if SERIAL1.held_here() { let _ = Direct.write_fmt(args); return; }
        let mut s = SERIAL1.lock();
        let _ = Tee(&mut s).write_fmt(args);
    });
}

#[test_case]
fn print_reentered_on_the_same_cpu_goes_straight_out() {
    // What an NMI arriving mid-print does: print again with the lock held. This used to
    // panic ("SpinLock<Serial> taken recursively").
    struct Nested;
    impl fmt::Display for Nested {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            crate::serial_println!("[serial test] nested print");
            f.write_str("outer print")
        }
    }
    crate::serial_println!("[serial test] {}", Nested);
}

/// Raw bytes (the console tty), `\n` sent as `\r\n`.
pub fn print_bytes(bytes: &[u8]) {
    if !present() { return; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut s = SERIAL1.lock();
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                s.push_bytes(&bytes[start..i]);
                s.push_bytes(b"\r\n");
                start = i + 1;
            }
        }
        s.push_bytes(&bytes[start..]);
        if ASYNC.load(Ordering::Relaxed) { s.pump(); } else { s.drain(); }
    });
}

#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => ($crate::serial::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! serial_println {
    () => ($crate::serial_print!("\n"));
    ($($arg:tt)*) => ($crate::serial_print!("{}\n", format_args!($($arg)*)));
}
