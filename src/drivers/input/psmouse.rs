//! PS/2 mouse on the 8042's aux port (second port, IRQ 12).
//!
//! Probe (`probe`, from ps2.rs while port 1 is disabled, so no keyboard byte can be
//! mistaken for an answer): the controller must have a second port (enabling it clears
//! the config byte's "port 2 clock disabled" bit) that passes its interface test; then
//! the mouse is reset (0xFF: ACK, 0xAA self-test passed, ID 0x00). The IntelliMouse
//! knock (sample rate 200, 100, 80, then GET ID) turns on the wheel when the mouse
//! answers ID 3: packets become 4 bytes. Then 100 samples/s, 8 counts/mm, 1:1 scaling,
//! and streaming on (0xF4). Every command goes through the controller (0xD4 prefix) and
//! waits at most 100 ms for its ACK (the reset 1 s for its self-test), so a controller
//! without a mouse costs little and can't hang the boot.
//!
//! Packets (interrupt context, `irq` -> `feed`):
//!   byte 0: Y overflow, X overflow, Y sign, X sign, 1, middle, right, left
//!   byte 1, 2: X and Y movement (9-bit two's complement with the sign bits; +Y up)
//!   byte 3 (ImPS/2): wheel, signed (+ toward the user)
//! Byte 0 always has bit 3 set: a byte without it can't start a packet and is thrown
//! away (resync after a lost byte), and a packet left half-done for more than 100 ms
//! is dropped, as Linux's psmouse does. Motion with an overflow bit set is dropped
//! (buttons still count). Complete packets go to the input layer (evdev directions:
//! +Y down, +wheel up).
//!
//! The device is registered with the input layer later than the probe (the probe runs
//! before the heap exists): `register`, from `input::init`. Packets before that are
//! dropped.
use super::{Handle, MouseReport};
use crate::sync::SpinLock;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// Mouse ID found by the probe: 0 = plain PS/2 (3-byte packets), 3 = IntelliMouse
/// wheel (4 bytes); `NONE` = no mouse.
static ID: AtomicU8 = AtomicU8::new(NONE);
const NONE: u8 = 0xff;
static HANDLE: spin::Once<Handle> = spin::Once::new();

/// Counters (tests, /proc/hardware): complete packets, bytes thrown away to resync.
pub static PACKETS: AtomicU64 = AtomicU64::new(0);
pub static RESYNCS: AtomicU64 = AtomicU64::new(0);

/// A PS/2 mouse was found and its interrupt routed.
pub fn present() -> bool { ID.load(Ordering::Relaxed) != NONE }
/// It has a wheel (ImPS/2).
pub fn has_wheel() -> bool { ID.load(Ordering::Relaxed) == 3 }

/// Called by ps2::init once the interrupt is routed.
pub(super) fn set_present(id: u8) { ID.store(id, Ordering::Relaxed); }

/// Packet assembly state (only the IRQ 12 handler touches it).
struct Asm { buf: [u8; 4], n: usize, last_tsc: u64 }
static ASM: SpinLock<Asm> = SpinLock::new(Asm { buf: [0; 4], n: 0, last_tsc: 0 });

/// Interrupt handler: one byte from the aux port.
pub(super) fn irq() -> u8 {
    feed(super::ps2::read_byte());
    crate::interrupts::IRQ_NONE
}

/// One byte from the mouse.
pub(super) fn feed(b: u8) {
    let size = if has_wheel() { 4 } else { 3 };
    let now = unsafe { core::arch::x86_64::_rdtsc() };
    let packet = {
        let mut a = ASM.lock();
        if a.n > 0 && now.wrapping_sub(a.last_tsc) > crate::time::ns_to_tsc(100_000_000) {
            RESYNCS.fetch_add(a.n as u64, Ordering::Relaxed);
            a.n = 0;
        }
        a.last_tsc = now;
        if a.n == 0 && b & 0x08 == 0 {
            RESYNCS.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let n = a.n;
        a.buf[n] = b;
        a.n += 1;
        if a.n < size { return; }
        a.n = 0;
        a.buf
    };
    PACKETS.fetch_add(1, Ordering::Relaxed);
    if let (Some(h), Some(r)) = (HANDLE.get(), decode(&packet[..size])) { h.report_mouse(r); }
}

/// A complete packet as a report (evdev directions). None if byte 0 isn't one.
pub fn decode(p: &[u8]) -> Option<MouseReport> {
    let b0 = *p.first()?;
    if b0 & 0x08 == 0 || p.len() < 3 { return None; }
    let overflow = b0 & 0xC0 != 0;
    let dx = p[1] as i32 - ((b0 as i32) << 4 & 0x100);
    let dy = p[2] as i32 - ((b0 as i32) << 3 & 0x100);
    let wheel = p.get(3).map_or(0, |&z| -(z as i8 as i32));
    Some(MouseReport {
        dx: if overflow { 0 } else { dx },
        dy: if overflow { 0 } else { -dy },
        wheel,
        buttons: b0 & 7,
    })
}

const KEYS: [u16; 3] = [super::BTN_LEFT, super::BTN_RIGHT, super::BTN_MIDDLE];
const RELS_WHEEL: [u16; 3] = [super::REL_X, super::REL_Y, super::REL_WHEEL];
const RELS: [u16; 2] = [super::REL_X, super::REL_Y];

/// Register the mouse with the input layer (once the heap exists).
pub(super) fn register() {
    if !present() { return; }
    HANDLE.call_once(|| {
        let wheel = has_wheel();
        super::register(super::DeviceInfo {
            // Linux's names and ids (psmouse protocols PS/2 = 1, ImPS/2 = 3).
            name: alloc::string::String::from(if wheel { "ImPS/2 Generic Wheel Mouse" } else { "PS/2 Generic Mouse" }),
            phys: alloc::string::String::from("isa0060/serio1/input0"),
            id: super::InputId { bustype: super::BUS_I8042, vendor: 0x0002, product: if wheel { 3 } else { 1 }, version: 0 },
            keys: &KEYS,
            rels: if wheel { &RELS_WHEEL } else { &RELS },
            abs: alloc::vec::Vec::new(),
        }).expect("first input device")
    });
}

/// Probe for a mouse on the aux port (ps2.rs, port 1 disabled, interrupts of both
/// ports off). Returns the mouse ID; streaming is on when it returns Ok.
pub(super) fn probe() -> Result<u8, &'static str> {
    use super::ps2::{command, read_data};
    command(0xA8)?; // enable port 2
    command(0x20)?;
    let cfg = read_data(50).ok_or("no answer to READ CONFIG")?;
    if cfg & 1 << 5 != 0 { return Err("single-port controller (no aux port)"); }
    command(0xA9)?; // interface test, port 2
    if read_data(100) != Some(0x00) { return Err("aux port interface test failed"); }
    command(0xA8)?;
    super::ps2::flush();
    // Reset: ACK, then the self-test result (it may take a while) and the ID.
    cmd(0xFF).map_err(|_| "no mouse answered on the aux port")?;
    if read_data(1000) != Some(0xAA) { return Err("mouse self-test failed"); }
    let _ = read_data(100); // ID 0x00
    // IntelliMouse knock: sample rates 200, 100, 80, then GET ID.
    for rate in [200, 100, 80] { cmd(0xF3)?; cmd(rate)?; }
    cmd(0xF2)?;
    let id = read_data(100).ok_or("no answer to GET ID")?;
    let id = if id == 3 { 3 } else { 0 };
    cmd(0xF3)?; cmd(100)?; // 100 samples/s
    cmd(0xE8)?; cmd(3)?;   // 8 counts/mm
    cmd(0xE6)?;            // 1:1 scaling
    cmd(0xF4)?;            // streaming on
    Ok(id)
}

/// Send one byte to the mouse and wait for its ACK (one resend on 0xFE).
fn cmd(b: u8) -> Result<(), &'static str> {
    use super::ps2::{command, read_data, write_data};
    for _ in 0..2 {
        command(0xD4)?; // next data byte goes to port 2
        write_data(b)?;
        match read_data(100) {
            Some(0xFA) => return Ok(()),
            Some(0xFE) => continue,
            _ => break,
        }
    }
    Err("mouse didn't acknowledge a command")
}

#[test_case]
fn ps2_packets_decode_and_resync() {
    // Left button, +5 right, -3 (down): Y sign set, 9-bit value 0x1FD.
    assert_eq!(decode(&[0x08 | 0x20 | 1, 5, 0xFD]), Some(MouseReport { dx: 5, dy: 3, wheel: 0, buttons: 1 }));
    // X negative (sign bit 4), wheel byte -1 = up (one notch away from the user).
    assert_eq!(decode(&[0x08 | 0x10, 0xF6, 0, 0xFF]), Some(MouseReport { dx: -10, dy: 0, wheel: 1, buttons: 0 }));
    // Overflow: motion dropped, buttons kept.
    assert_eq!(decode(&[0x08 | 0x40 | 2, 0x7F, 0, 0]), Some(MouseReport { dx: 0, dy: 0, wheel: 0, buttons: 2 }));
    assert_eq!(decode(&[0x01, 0, 0]), None);
    // Assembly: a stray byte without bit 3 is dropped, then a 3-byte packet completes.
    let (p0, r0) = (PACKETS.load(Ordering::Relaxed), RESYNCS.load(Ordering::Relaxed));
    let id = ID.swap(0, Ordering::Relaxed);
    for b in [0x00, 0x09, 1, 1] { feed(b); }
    ID.store(id, Ordering::Relaxed);
    assert_eq!(PACKETS.load(Ordering::Relaxed) - p0, 1);
    assert_eq!(RESYNCS.load(Ordering::Relaxed) - r0, 1);
}
