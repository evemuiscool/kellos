//! Minimal 16550 UART driver on COM1 (0x3F8). QEMU forwards it to your terminal.
use core::fmt;
use lazy_static::lazy_static;
use crate::sync::SpinLock;
use x86_64::instructions::port::Port;

pub struct Serial { base: u16 }

impl Serial {
    fn port(&self, off: u16) -> Port<u8> { Port::new(self.base + off) }

    fn init(&mut self) {
        unsafe {
            self.port(1).write(0x00); // disable UART interrupts
            self.port(3).write(0x80); // enable DLAB to set baud divisor
            self.port(0).write(0x03); // divisor 3 -> 38400 baud
            self.port(1).write(0x00);
            self.port(3).write(0x03); // 8 bits, no parity, 1 stop bit
            self.port(2).write(0xC7); // enable + clear FIFOs
            self.port(4).write(0x0B); // DTR, RTS, OUT2
        }
    }

    fn send(&mut self, byte: u8) {
        unsafe {
            while self.port(5).read() & 0x20 == 0 {} // wait until transmit buffer empty
            self.port(0).write(byte);
        }
    }
}

impl fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() { self.send(b); }
        Ok(())
    }
}

lazy_static! {
    pub static ref SERIAL1: SpinLock<Serial> = {
        let mut s = Serial { base: 0x3F8 };
        s.init();
        SpinLock::new(s)
    };
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    // Everything goes to the kernel log as well (dmesg, /proc/kmsg, netconsole).
    struct Tee<'a>(&'a mut Serial);
    impl fmt::Write for Tee<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            crate::klog::write(s);
            self.0.write_str(s)
        }
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut s = SERIAL1.lock();
        let _ = Tee(&mut s).write_fmt(args);
    });
}

pub fn print_bytes(bytes: &[u8]) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut s = SERIAL1.lock();
        for &b in bytes {
            if b == b'\n' { s.send(b'\r'); }
            s.send(b);
        }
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
