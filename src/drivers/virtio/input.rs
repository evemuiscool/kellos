//! virtio-input (virtio 1.2 section 5.8): keyboards, mice and tablets, as evdev devices.
//!
//! The device describes itself in Linux's evdev terms and sends evdev events, so this
//! hands them to the input layer as they are. Keys also go to the console, as scancodes,
//! unless a program has grabbed the keyboard.
use super::pci::{self, Transport};
use super::queue::{Buf, Queue};
use crate::dma::{self, BusAddr};
use crate::drivers::input::{self, AbsAxis, DeviceInfo, InputId, EV_ABS, EV_KEY, EV_REL, EV_SYN, SYN_REPORT};
use crate::drivers::usb::hid;
use crate::sync::SpinLockNoIrq;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

const CFG_NAME: u8 = 0x01;
const CFG_IDS: u8 = 0x03;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

const EVENTS: u16 = 64;
const EVENT_LEN: usize = 8;
/// Events of one frame passed on (the input layer takes no longer ones).
const FRAME: usize = 16;

struct Dev {
    /// Kept: dropping it would be harmless, but it owns the registers.
    _t: Transport,
    q: Queue,
    mem: (u64, BusAddr),
    /// The event buffer of each outstanding chain.
    owner: Vec<u16>,
    handle: input::Handle,
    keyboard: bool,
    frame: [(u16, u16, i32); FRAME],
    n: usize,
}

static DEVS: SpinLockNoIrq<Vec<Dev>> = SpinLockNoIrq::new(Vec::new());
static TASKLET: crate::tasklet::Tasklet = crate::tasklet::Tasklet::new("virtio-input", poll);

fn irq() -> u8 {
    pci::IRQS.fetch_add(1, Ordering::Relaxed);
    TASKLET.schedule();
    crate::interrupts::IRQ_NONE
}

pub fn init() {
    for d in pci::find_all(super::INPUT) {
        match attach(d) {
            Ok(v) => DEVS.lock().push(v),
            Err(e) => pci::failed("input", &d, e),
        }
    }
    // What came before it was on the list.
    TASKLET.schedule();
}

/// A configuration item: up to 128 bytes.
fn config(t: &Transport, select: u8, sub: u8) -> Vec<u8> {
    t.set_cfg8(0, select);
    t.set_cfg8(1, sub);
    let n = t.cfg8(2).min(128) as u32;
    (0..n).map(|i| t.cfg8(8 + i)).collect()
}

/// The codes set in a bitmap.
fn bits(b: &[u8]) -> Vec<u16> {
    (0..b.len() * 8).filter(|i| b[i / 8] >> (i % 8) & 1 != 0).map(|i| i as u16).collect()
}

fn attach(d: crate::pci::Device) -> Result<Dev, &'static str> {
    let mut t = Transport::open(d, "virtio-input", 0)?;
    t.enable_irq(irq);
    let mut q = t.queue(0, EVENTS)?;
    let mem = dma::dma_alloc_coherent(&t.dma, q.size() as usize * EVENT_LEN, false).map_err(|_| "no DMA memory")?;
    let name = config(&t, CFG_NAME, 0);
    let ids = config(&t, CFG_IDS, 0);
    let id16 = |i: usize| ids.get(2 * i..2 * i + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
    let keys = bits(&config(&t, CFG_EV_BITS, EV_KEY as u8));
    let rels = bits(&config(&t, CFG_EV_BITS, EV_REL as u8));
    let abs = bits(&config(&t, CFG_EV_BITS, EV_ABS as u8)).into_iter().map(|code| {
        let i = config(&t, CFG_ABS_INFO, code as u8);
        let v = |k: usize| i.get(4 * k..4 * k + 4).map_or(0, |b| i32::from_le_bytes(b.try_into().unwrap()));
        AbsAxis { code, value: 0, min: v(0), max: v(1), fuzz: v(2), flat: v(3), res: v(4) }
    }).collect();
    // Letters make a keyboard, for the console.
    let keyboard = (16..=25).all(|k| keys.contains(&k));
    let handle = input::register(DeviceInfo {
        name: String::from_utf8_lossy(&name).trim_end_matches('\0').into(),
        phys: alloc::format!("virtio-{:02x}:{:02x}.{}/input0", d.bus, d.dev, d.func),
        id: InputId { bustype: id16(0), vendor: id16(1), product: id16(2), version: id16(3) },
        // Devices are never removed: their descriptions may live forever.
        keys: Vec::leak(keys), rels: Vec::leak(rels), abs,
    }).ok_or("too many input devices")?;
    let mut owner = alloc::vec![0; q.size() as usize];
    for i in 0..q.size() {
        if let Some(h) = q.add(&[Buf::from_device(mem.1 + i as u64 * EVENT_LEN as u64, EVENT_LEN)]) { owner[h as usize] = i; }
    }
    t.driver_ok();
    q.kick();
    Ok(Dev { _t: t, q, mem, owner, handle, keyboard, frame: [(0, 0, 0); FRAME], n: 0 })
}

/// Bottom half: pass on everything that came.
fn poll() {
    for d in DEVS.lock().iter_mut() {
        let mut any = false;
        while let Some((h, len)) = d.q.pop() {
            any = true;
            let b = d.owner[h as usize];
            let at = b as u64 * EVENT_LEN as u64;
            let e = unsafe { core::ptr::read_volatile((d.mem.0 + at) as *const [u8; EVENT_LEN]) };
            if let Some(h) = d.q.add(&[Buf::from_device(d.mem.1 + at, EVENT_LEN)]) { d.owner[h as usize] = b; }
            if len as usize >= EVENT_LEN {
                d.event(u16::from_le_bytes([e[0], e[1]]), u16::from_le_bytes([e[2], e[3]]), i32::from_le_bytes([e[4], e[5], e[6], e[7]]));
            }
        }
        if any { d.q.kick(); }
    }
}

impl Dev {
    fn event(&mut self, ty: u16, code: u16, value: i32) {
        if ty != EV_SYN {
            if self.n < FRAME { self.frame[self.n] = (ty, code, value); self.n += 1; }
            return;
        }
        if code != SYN_REPORT { return; }
        let n = core::mem::take(&mut self.n);
        self.handle.report(&self.frame[..n]);
        if !self.keyboard { return; }
        for &(ty, code, value) in &self.frame[..n] {
            // (The device doesn't repeat keys: hid.rs does, as for USB keyboards.)
            if ty == EV_KEY && value != 2 { hid::console_key(code, value != 0, self.handle); }
        }
    }
}

#[test_case]
fn bitmaps_become_codes() {
    assert_eq!(bits(&[0b1000_0001, 0, 0b10]), [0, 7, 17]);
    assert!(bits(&[]).is_empty());
}
