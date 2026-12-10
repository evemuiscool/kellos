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
//! With port 1 still disabled, psmouse.rs looks for a mouse on port 2 (the aux port);
//! if there is one, port 2's clock and interrupt are turned on too (IRQ 12). Then port 1
//! is enabled and the keyboard gets "enable scanning" (0xF4). Scancodes go to the same
//! queue as USB keyboards (task/keyboard.rs) and to the input layer (kbd.rs);
//! mouse packets to the input layer.
//!
//! A controller without a second port, or without a mouse on it, only loses the mouse:
//! "ps2 mouse" goes on the skipped-hardware list (hw.rs, /proc/hardware).
use crate::interrupts::{request_irq, IrqSource};
use x86_64::instructions::port::Port;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const CMD: u16 = 0x64;
const ST_OUT_FULL: u8 = 1;
const ST_IN_FULL: u8 = 2;
/// The byte in the output buffer came from port 2 (the mouse).
const ST_AUX: u8 = 0x20;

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

pub(super) fn command(c: u8) -> Result<(), &'static str> {
    if !wait(|| inb(STATUS) & ST_IN_FULL == 0, 50) { return Err("controller input buffer stuck full"); }
    outb(CMD, c);
    Ok(())
}

pub(super) fn write_data(v: u8) -> Result<(), &'static str> {
    if !wait(|| inb(STATUS) & ST_IN_FULL == 0, 50) { return Err("controller input buffer stuck full"); }
    outb(DATA, v);
    Ok(())
}

pub(super) fn read_data(ms: u64) -> Option<u8> {
    wait(|| inb(STATUS) & ST_OUT_FULL != 0, ms).then(|| inb(DATA))
}

pub(super) fn flush() { for _ in 0..64 { if inb(STATUS) & ST_OUT_FULL == 0 { break; } inb(DATA); } }

static PRESENT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// A PS/2 controller was found and its keyboard interrupt routed.
pub fn present() -> bool { PRESENT.load(core::sync::atomic::Ordering::Relaxed) }

/// Probe and initialise. Idempotent.
pub fn init() {
    static DONE: spin::Once<()> = spin::Once::new();
    DONE.call_once(|| match probe() {
        Ok((desc, mouse)) => {
            match request_irq(IrqSource::Isa(1), keyboard_irq) {
                Ok(v) => {
                    PRESENT.store(true, core::sync::atomic::Ordering::Relaxed);
                    crate::serial_println!("[ps2] {}; keyboard IRQ 1 -> vector {:#x}", desc, v);
                }
                Err(e) => crate::hw::skipped("ps2", e),
            }
            match mouse.and_then(|id| request_irq(IrqSource::Isa(12), super::psmouse::irq).map(|v| (id, v))) {
                Ok((id, v)) => {
                    super::psmouse::set_present(id);
                    crate::serial_println!("[ps2] mouse on the aux port ({}); IRQ 12 -> vector {:#x}",
                        if id == 3 { "ImPS/2 wheel" } else { "PS/2" }, v);
                }
                Err(e) => {
                    // Port 2 off again, so a mouse nobody listens to can't fill the
                    // controller's one output buffer.
                    if command(0xA7).is_ok() { flush(); }
                    crate::hw::skipped("ps2 mouse", e);
                }
            }
            // A byte that arrived before the interrupts were routed would block the
            // output buffer (and with it both ports) forever: hand it out now.
            x86_64::instructions::interrupts::without_interrupts(|| {
                let st = inb(STATUS);
                if st & ST_OUT_FULL != 0 {
                    if st & ST_AUX != 0 { super::psmouse::irq(); } else { keyboard_irq(); }
                }
            });
        }
        Err(e) => crate::hw::skipped("ps2", e),
    });
}

/// The byte in the output buffer (interrupt handlers).
pub(super) fn read_byte() -> u8 { inb(DATA) }

/// Set up the controller: (what was found, for the log; the mouse probe's result).
fn probe() -> Result<(&'static str, Result<u8, &'static str>), &'static str> {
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
    // The mouse, while port 1 is quiet. Then port 2's clock and interrupt on (or off).
    let mouse = super::psmouse::probe();
    let cfg = if mouse.is_ok() { (cfg | 1 << 1) & !(1 << 5) } else { (cfg | 1 << 5) & !(1 << 1) };
    if mouse.is_err() { command(0xA7)?; }
    command(0x60)?;
    write_data(cfg)?;
    command(0xAE)?; // enable port 1
    flush();
    if !port_ok { return Ok(("controller ok, port 1 interface test failed (no keyboard?)", mouse)); }
    // Enable scanning on the keyboard (it may already be; an ACK either way). A mouse
    // byte read here instead is lost; the packet resync copes.
    write_data(0xF4)?;
    let ack = read_data(100);
    flush();
    Ok((if ack == Some(0xFA) { "controller and keyboard ok" } else { "controller ok, keyboard silent" }, mouse))
}

fn keyboard_irq() -> u8 {
    let scancode = inb(DATA);
    super::kbd::ps2_byte(scancode)
}
