//! 8042 PS/2 controller: probe and initialise it, then route its keyboard interrupt.
//!
//! Nothing here may hang on a board without one, so:
//! - the ACPI FADT's IAPC_BOOT_ARCH "8042" flag is checked first (revision 2+ FADTs);
//! - a controller that isn't there reads 0xFF from the status port (floating bus);
//! - every wait for the controller is bounded (TSC deadline).
//!
//! On real boards the "8042" may be System Management Mode emulating one on top of the
//! USB keyboard; that stops once the OS takes the xHCI controller from the firmware, so
//! `usb::handoff_all` runs before this probe.
//!
//! Set-up: disable both ports, flush, controller self-test (0xAA -> 0x55), then config:
//! port 1 interrupt on, port 1 clock on, scancode translation to set 1 on, port 2 off.
//! The keyboard gets "enable scanning" (0xF4). Scancodes go to the same queue as USB
//! keyboards (task/keyboard.rs).
use crate::interrupts::{request_irq, IrqSource};
use x86_64::instructions::port::Port;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const CMD: u16 = 0x64;
const ST_OUT_FULL: u8 = 1;
const ST_IN_FULL: u8 = 2;

fn inb(p: u16) -> u8 { unsafe { Port::<u8>::new(p).read() } }
fn outb(p: u16, v: u8) { unsafe { Port::<u8>::new(p).write(v) } }

fn wait(mut f: impl FnMut() -> bool, ms: u64) -> bool {
    let end = crate::time::tsc_deadline_ms(ms);
    loop {
        if f() { return true; }
        if crate::time::tsc_passed(end) { return f(); }
        crate::sync::cpu_relax();
    }
}

fn command(c: u8) -> Result<(), &'static str> {
    if !wait(|| inb(STATUS) & ST_IN_FULL == 0, 50) { return Err("controller input buffer stuck full"); }
    outb(CMD, c);
    Ok(())
}

fn write_data(v: u8) -> Result<(), &'static str> {
    if !wait(|| inb(STATUS) & ST_IN_FULL == 0, 50) { return Err("controller input buffer stuck full"); }
    outb(DATA, v);
    Ok(())
}

fn read_data(ms: u64) -> Option<u8> {
    wait(|| inb(STATUS) & ST_OUT_FULL != 0, ms).then(|| inb(DATA))
}

fn flush() { for _ in 0..64 { if inb(STATUS) & ST_OUT_FULL == 0 { break; } inb(DATA); } }

static PRESENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// A PS/2 controller was found and its keyboard interrupt routed.
pub fn present() -> bool { PRESENT.load(core::sync::atomic::Ordering::Relaxed) }

/// Probe and initialise. Idempotent.
pub fn init() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(|| match probe() {
        Ok(desc) => {
            match request_irq(IrqSource::Isa(1), keyboard_irq) {
                Ok(v) => {
                    PRESENT.store(true, core::sync::atomic::Ordering::Relaxed);
                    crate::serial_println!("[ps2] {}; keyboard IRQ 1 -> vector {:#x}", desc, v);
                }
                Err(e) => crate::hw::skipped("ps2", e),
            }
        }
        Err(e) => crate::hw::skipped("ps2", e),
    });
}

fn probe() -> Result<&'static str, &'static str> {
    if let Some(f) = crate::acpi::get().and_then(|a| a.fadt) {
        if !f.has_8042() { return Err("ACPI FADT IAPC_BOOT_ARCH says there is no 8042"); }
    }
    if inb(STATUS) == 0xFF { return Err("no controller at port 0x64 (reads 0xFF)"); }
    command(0xAD)?; // disable port 1
    command(0xA7)?; // disable port 2
    flush();
    command(0x20)?;
    let cfg = read_data(50).ok_or("no answer to READ CONFIG")?;
    // Interrupts and translation off while testing.
    command(0x60)?;
    write_data(cfg & !(1 << 0 | 1 << 1 | 1 << 6))?;
    command(0xAA)?;
    match read_data(500) {
        Some(0x55) => {}
        Some(_) => return Err("controller self-test failed"),
        None => return Err("no answer to the controller self-test"),
    }
    // Port 1: interrupt on, clock on, translate to scancode set 1; port 2 clock off.
    let cfg = (cfg | 1 << 0 | 1 << 6 | 1 << 5) & !(1 << 1 | 1 << 4);
    command(0x60)?;
    write_data(cfg)?;
    command(0xAB)?; // interface test, port 1
    let port_ok = read_data(100) == Some(0x00);
    command(0xAE)?; // enable port 1
    flush();
    if !port_ok { return Ok("controller ok, port 1 interface test failed (no keyboard?)"); }
    // Enable scanning on the keyboard (it may already be; an ACK either way).
    write_data(0xF4)?;
    let ack = read_data(100);
    flush();
    Ok(if ack == Some(0xFA) { "controller and keyboard ok" } else { "controller ok, keyboard silent" })
}

fn keyboard_irq() -> u8 {
    let scancode = inb(DATA);
    crate::task::keyboard::feed_scancode(scancode)
}
